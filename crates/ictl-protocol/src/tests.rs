use serde::Deserialize;

use super::*;

#[test]
fn empty_input_only_sends_a_key_with_submit() {
    let reply = Response::text("ok");
    for (submit, delivery) in [(false, Delivery::NotSent), (true, Delivery::Sent)] {
        assert_eq!(reply.delivery(&Request::TypeText { text: String::new(), submit }), delivery);
    }
}

/// 不带 count 的点击（旧版本客户端）按 1 下；count 为 1 时不写进请求，旧版本守护进程收到的和以前一样
#[test]
fn a_tap_without_count_is_one_tap_on_the_wire() {
    let old: Request = serde_json::from_str(r#"{"op":"tap","x":1.0,"y":2.0}"#).unwrap();
    assert_eq!(old, Request::Tap { x: 1.0, y: 2.0, count: 1 });
    assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"op":"tap","x":1.0,"y":2.0}"#);
    let five = Request::Tap { x: 1.0, y: 2.0, count: 5 };
    assert_eq!(serde_json::to_string(&five).unwrap(), r#"{"op":"tap","x":1.0,"y":2.0,"count":5}"#);
}

/// A daemon that is restarting (it left the marker just now) is waited for; one that isn't running is reported
/// at once
#[tokio::test]
async fn clients_wait_for_a_restarting_daemon_only() {
    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let socket = dir.path().join("ctl.sock");
    let t = std::time::Instant::now();
    assert_eq!(connect(&socket).await.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert!(t.elapsed() < std::time::Duration::from_millis(100), "not running: at once");

    std::fs::write(stopping_marker(&socket), b"").unwrap();
    let up = {
        let socket = socket.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            let l = crate::ipc::Listener::bind(&socket).unwrap();
            let _ = std::fs::remove_file(stopping_marker(&socket));
            l.accept().await.unwrap()
        })
    };
    let t = std::time::Instant::now();
    connect(&socket).await.expect("connects once it is back");
    assert!(t.elapsed() >= std::time::Duration::from_millis(600));
    up.await.unwrap();
}

#[test]
fn requests_round_trip_as_tagged_json() {
    let r = Request::TapElement {
        text: "x".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Auto,
    };
    // without a scroll search, selector, or explicit method the request is what it always was on the wire
    assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"op":"tap_element","text":"x","index":0,"max_age_ms":0}"#);
    let r = Request::TapElement {
        text: "x".into(),
        index: 0,
        max_age_ms: 0,
        scroll: Some(ScrollSearch { down: true, max: 8 }),
        selector: ElementSelector {
            kind: Some("Button".into()),
            id: Some("ok-btn".into()),
            mode: MatchMode::Exact,
            within: Some("Alice".into()),
            within_kind: Some("Cell".into()),
        },
        method: TapMethod::Auto,
    };
    assert_eq!(serde_json::from_str::<Request>(&serde_json::to_string(&r).unwrap()).unwrap(), r);
    // empty text is allowed when kind or id is provided, and rejected when only within/within_kind is given
    let id_only = Request::WaitFor {
        text: String::new(),
        timeout_ms: 5000,
        selector: ElementSelector { id: Some("done".into()), within: Some("Sheet".into()), ..Default::default() },
    };
    assert!(id_only.check_required_text().is_ok());
    let within_only = Request::TapElement {
        text: String::new(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector {
            within: Some("Alice".into()),
            within_kind: Some("Cell".into()),
            ..Default::default()
        },
        method: TapMethod::Auto,
    };
    assert!(within_only.check_required_text().is_err());
    let empty_wait = Request::WaitFor { text: String::new(), timeout_ms: 5000, selector: ElementSelector::default() };
    assert!(empty_wait.check_required_text().is_err());
    let r = Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.3, hold: 0.0 };
    let s = serde_json::to_string(&r).unwrap();
    // a plain swipe is what it always was on the wire: older daemons and clients see no change
    assert_eq!(s, r#"{"op":"swipe","from":[1.0,2.0],"to":[3.0,4.0],"seconds":0.3}"#);
    assert_eq!(serde_json::from_str::<Request>(&s).unwrap(), r);
    let r = Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.7, hold: 0.6 };
    let s = serde_json::to_string(&r).unwrap();
    assert!(s.ends_with(r#""hold":0.6}"#), "{s}");
    assert_eq!(serde_json::from_str::<Request>(&s).unwrap(), r);
    let r = Request::TapSequence { points: vec![(60.0, 548.0), (23.0, 548.0)] };
    let s = serde_json::to_string(&r).unwrap();
    assert_eq!(s, r#"{"op":"tap_sequence","points":[[60.0,548.0],[23.0,548.0]]}"#);
    assert_eq!(serde_json::from_str::<Request>(&s).unwrap(), r);
    let e: Response = serde_json::from_str(r#"{"kind":"error","message":"x"}"#).unwrap();
    assert_eq!(e, Response::error("x"));
}

/// Outcome travels as fields; flags that are off and a missing outcome (older daemons) stay off the wire,
/// and older clients that don't know the field ignore it
#[test]
fn outcome_is_optional_on_the_wire() {
    let s = serde_json::to_string(&Response::text("x")).unwrap();
    assert_eq!(s, r#"{"kind":"text","text":"x"}"#);
    let s = serde_json::to_string(&Response::text_with("x", Outcome::default())).unwrap();
    assert_eq!(s, r#"{"kind":"text","text":"x","outcome":{}}"#);
    let missed = Response::text_with("Not found", Outcome { tapped_nothing: true, ..Default::default() });
    let s = serde_json::to_string(&missed).unwrap();
    assert_eq!(serde_json::from_str::<Response>(&s).unwrap(), missed);

    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum OldResponse {
        Text { text: String },
    }
    let OldResponse::Text { text } = serde_json::from_str(&s).unwrap();
    assert_eq!(text, "Not found");
}

#[test]
fn old_list_devices_requests_only_receive_the_text_format() {
    assert!(matches!(
        serde_json::from_str::<Request>(r#"{"op":"list_devices"}"#).unwrap(),
        Request::ListDevices { links: false }
    ));
    let v = serde_json::to_value(Request::ListDevices { links: true }).unwrap();
    assert_eq!(v["links"], true);
}

/// Data travels tagged by its type, and only when there is some
#[test]
fn data_travels_with_the_text() {
    let status = Data::Status(StatusData {
        wda_ready: true,
        locked: Some(false),
        foreground: Some("com.apple.springboard".into()),
        width: Some(430.0),
        height: Some(932.0),
        ..Default::default()
    });
    let r = Response::text_data("WDA ready: True", Outcome::default(), Some(status));
    let s = serde_json::to_string(&r).unwrap();
    assert!(s.contains(r#""data":{"type":"status","wda_ready":true"#), "{s}");
    assert_eq!(serde_json::from_str::<Response>(&s).unwrap(), r);
    let el = ElementData { kind: "Button".into(), label: "OK".into(), x: 1.0, y: 2.0, width: 3.0, height: 4.0 };
    let v = serde_json::to_value(Data::Elements {
        elements: vec![el.clone()],
        matched_count: Some(1),
        truncated: Some(false),
        incomplete: None,
        incomplete_reason: None,
        sparse_tree: None,
    })
    .unwrap();
    assert_eq!(v["elements"][0]["type"], "Button", "the page reads `type`");
    assert!(v.get("incomplete").is_none(), "complete trees omit incomplete metadata");
    assert!(v.get("sparse_tree").is_none(), "non-sparse trees omit sparse_tree metadata");
    let inc = serde_json::to_value(Data::Elements {
        elements: vec![el],
        matched_count: Some(1),
        truncated: Some(false),
        incomplete: Some(true),
        incomplete_reason: Some("element_limit".into()),
        sparse_tree: None,
    })
    .unwrap();
    assert_eq!(inc["incomplete"], true);
    assert_eq!(inc["incomplete_reason"], "element_limit");
    assert!(!serde_json::to_string(&Response::text_with("x", Outcome::default())).unwrap().contains("data"));
}

/// Delivery follows [`Outcome::tapped_nothing`], never the human-readable wording
#[test]
fn outcome_decides_delivery_not_text() {
    let tap = Request::TapElement {
        text: "x".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Auto,
    };
    let missed = Response::text_with("Not found", Outcome { tapped_nothing: true, ..Default::default() });
    assert_eq!(missed.delivery(&tap), Delivery::NotSent);
    let sent_cn = Response::text_with("没找到包含 \"x\" 的元素", Outcome::default());
    assert_eq!(sent_cn.delivery(&tap), Delivery::Sent);
    let no_outcome =
        Response::Text { text: "没找到包含 \"x\" 的元素".into(), outcome: None, data: None, device: None };
    assert_eq!(no_outcome.delivery(&tap), Delivery::Sent);
}

/// 旧版本守护进程直接反序列化请求：多出来的 cancel_on_close、lang 键不能让它报错（含没有字段的请求）
#[test]
fn extra_cancel_key_is_ignored_when_parsing() {
    for s in [
        r#"{"op":"status","cancel_on_close":true}"#,
        r#"{"op":"tap","x":1.0,"y":2.0,"cancel_on_close":true}"#,
        r#"{"op":"status","cancel_on_close":true,"lang":"en"}"#,
    ] {
        serde_json::from_str::<Request>(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
}

/// The per-device reset is a request of its own: a daemon of 0.3.2 or earlier can't parse it, so it refuses it
/// instead of dropping the device and re-enabling every one; what older clients send still parses
#[test]
fn a_reset_for_one_device_is_refused_by_older_daemons() {
    #[derive(Debug, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    #[allow(dead_code)]
    enum OldRequest {
        Status,
        UnlockReset,
    }
    for r in [Request::UnlockResetDevice { udid: None }, Request::UnlockResetDevice { udid: Some("A".into()) }] {
        let s = serde_json::to_string(&r).unwrap();
        assert!(serde_json::from_str::<OldRequest>(&s).is_err(), "{s}");
        assert_eq!(serde_json::from_str::<Request>(&s).unwrap(), r);
    }
    assert_eq!(serde_json::from_str::<Request>(r#"{"op":"unlock_reset"}"#).unwrap(), Request::UnlockReset);
    // and a field on the old request, as #231 first had it, is what an older daemon would drop
    assert!(matches!(
        serde_json::from_str::<OldRequest>(r#"{"op":"unlock_reset","udid":"A"}"#),
        Ok(OldRequest::UnlockReset)
    ));
}

/// `say` (#146) and `steer` leave the other requests as they were on the wire; an older daemon reads `say` as an
/// action it refuses, and its answer to a step (the number alone) still reads as one
#[test]
fn steering_leaves_the_other_task_requests_as_they_were() {
    let pause = Request::TaskControl {
        id: "t1".into(),
        action: "pause".into(),
        step: None,
        approve: false,
        by: None,
        for_pid: None,
        text: None,
    };
    let s = serde_json::to_string(&pause).unwrap();
    assert_eq!(s, r#"{"op":"task_control","id":"t1","action":"pause","step":null,"approve":false}"#);
    let step = Request::TaskStep { tool: "iphone_tap".into(), args: serde_json::json!({}), steer: false };
    assert_eq!(serde_json::to_string(&step).unwrap(), r#"{"op":"task_step","tool":"iphone_tap","args":{}}"#);
    let steer = Request::TaskStep { tool: "iphone_tap".into(), args: serde_json::json!({}), steer: true };
    assert_eq!(serde_json::from_str::<Request>(&serde_json::to_string(&steer).unwrap()).unwrap(), steer);
    assert_eq!(TaskStepGo::parse(" 7\n"), TaskStepGo { step: 7, said: vec![] });
    let go = TaskStepGo { step: 3, said: vec!["用第二个账号".into()] };
    assert_eq!(TaskStepGo::parse(&go.text()), go);
    assert_eq!(TaskStepGo { step: 3, said: vec![] }.text(), "3", "nothing said: what older clients read");
    let done = Request::TaskStepDone { step: 3, ok: true, ms: 1, text: "x".into(), steer: false };
    assert_eq!(
        serde_json::to_string(&done).unwrap(),
        r#"{"op":"task_step_done","step":3,"ok":true,"ms":1,"text":"x"}"#
    );
}

#[test]
fn screenshot_max_age_is_omitted_when_zero_and_roundtrips() {
    let fresh = Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false };
    let wire = serde_json::to_string(&fresh).unwrap();
    assert_eq!(wire, r#"{"op":"screenshot","region":null}"#, "zero max_age_ms stays wire-identical for older daemons");
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), fresh);
    let cached = Request::Screenshot {
        region: Some((0.0, 10.0, 100.0, 200.0)),
        max_age_ms: 1500,
        grid: false,
        mark_last_tap: false,
    };
    let wire = serde_json::to_string(&cached).unwrap();
    assert!(wire.contains(r#""max_age_ms":1500"#), "{wire}");
    assert!(!wire.contains("grid") && !wire.contains("mark_last_tap"), "{wire}");
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), cached);
}

#[test]
fn screenshot_overlay_flags_are_omitted_when_false_and_roundtrip() {
    let legacy: Request = serde_json::from_str(r#"{"op":"screenshot","region":null}"#).unwrap();
    assert_eq!(legacy, Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false });
    assert_eq!(serde_json::to_string(&legacy).unwrap(), r#"{"op":"screenshot","region":null}"#);

    let with_overlays = Request::Screenshot { region: None, max_age_ms: 0, grid: true, mark_last_tap: true };
    let wire = serde_json::to_string(&with_overlays).unwrap();
    assert_eq!(wire, r#"{"op":"screenshot","region":null,"grid":true,"mark_last_tap":true}"#);
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), with_overlays);

    // An older daemon ignoring unknown fields still decodes the request cleanly.
    #[derive(Deserialize, PartialEq, Debug)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum OldRequest {
        Screenshot {
            region: Option<(f64, f64, f64, f64)>,
            #[serde(default)]
            max_age_ms: u64,
        },
    }
    let decoded: OldRequest = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded, OldRequest::Screenshot { region: None, max_age_ms: 0 });
}

#[test]
fn select_device_source_is_optional_on_the_wire() {
    let legacy = Request::SelectDevice { device: "auto".into(), source: None };
    let wire = serde_json::to_string(&legacy).unwrap();
    assert_eq!(wire, r#"{"op":"select_device","device":"auto"}"#);
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), legacy);

    let sourced = Request::SelectDevice { device: "00008130-AAAA".into(), source: Some("cli".into()) };
    let wire = serde_json::to_string(&sourced).unwrap();
    assert_eq!(wire, r#"{"op":"select_device","device":"00008130-AAAA","source":"cli"}"#);
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), sourced);
}

#[test]
fn response_device_is_omitted_when_none_and_roundtrips() {
    let plain = Response::text("ok");
    let wire = serde_json::to_string(&plain).unwrap();
    assert_eq!(wire, r#"{"kind":"text","text":"ok"}"#);
    assert_eq!(serde_json::from_str::<Response>(&wire).unwrap(), plain);

    let dev = ResponseDevice { udid: "PHONE-A".into(), name: "iPhone".into() };
    let tagged = Response::image("AAAA".into(), "430x932".into(), None).with_device(Some(dev.clone()));
    let wire = serde_json::to_string(&tagged).unwrap();
    assert!(wire.contains(r#""device":{"udid":"PHONE-A","name":"iPhone"}"#), "{wire}");
    let decoded: Response = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded.device(), Some(&dev));
}

#[test]
fn outcome_alert_checked_is_omitted_when_false_and_roundtrips() {
    let default_wire = serde_json::to_string(&Outcome::default()).unwrap();
    assert_eq!(default_wire, "{}", "default Outcome must omit alert_checked for wire compatibility");
    let from_legacy: Outcome = serde_json::from_str(r#"{"alert_reported":false}"#).unwrap();
    assert!(!from_legacy.alert_checked);
    assert!(!from_legacy.paste_prompt_unconfirmed);

    let checked = Outcome { alert_checked: true, ..Default::default() };
    let wire = serde_json::to_string(&checked).unwrap();
    assert_eq!(wire, r#"{"alert_checked":true}"#);
    assert_eq!(serde_json::from_str::<Outcome>(&wire).unwrap(), checked);

    let unconfirmed = Outcome { paste_prompt_unconfirmed: true, ..Default::default() };
    let unconfirmed_wire = serde_json::to_string(&unconfirmed).unwrap();
    assert_eq!(unconfirmed_wire, r#"{"paste_prompt_unconfirmed":true}"#);
    assert_eq!(serde_json::from_str::<Outcome>(&unconfirmed_wire).unwrap(), unconfirmed);
    let resp = Response::text_with("Typed", unconfirmed);
    assert!(resp.paste_prompt_unconfirmed());
    assert!(!Response::text("Typed").paste_prompt_unconfirmed());
}

#[test]
fn foreground_app_keep_locked_is_omitted_when_false() {
    for (keep_locked, wire) in
        [(false, r#"{"op":"foreground_app"}"#), (true, r#"{"op":"foreground_app","keep_locked":true}"#)]
    {
        let req = Request::ForegroundApp { keep_locked };
        assert_eq!(serde_json::to_string(&req).unwrap(), wire);
        assert_eq!(serde_json::from_str::<Request>(wire).unwrap(), req);
    }
}

/// It is the `Err` of many functions: clippy's `result_large_err` starts at 128 bytes
#[test]
fn response_stays_small() {
    assert!(std::mem::size_of::<Response>() < 128, "{}", std::mem::size_of::<Response>());
}

fn all_request_variant_samples() -> Vec<Request> {
    vec![
        Request::Status,
        Request::ScreenStream,
        Request::MjpegStream,
        Request::Screenshot { region: Some((1.0, 2.0, 30.0, 40.0)), max_age_ms: 500, grid: true, mark_last_tap: true },
        Request::ListElements { filter: "ok".into(), limit: 50, max_age_ms: 200, keep_locked: true },
        Request::ElementAt { x: 120.5, y: 240.0 },
        Request::QueryElement {
            text: "Done".into(),
            index: 1,
            max_age_ms: 5000,
            selector: ElementSelector {
                kind: Some("Button".into()),
                id: Some("btn_done".into()),
                mode: MatchMode::Exact,
                within: None,
                within_kind: None,
            },
        },
        Request::ScrollCollect(ScrollCollect {
            down: true,
            max_scrolls: 5,
            filter: String::new(),
            until: "Done".into(),
            limit: 20,
            x: Some(120.0),
        }),
        Request::Tap { x: 10.0, y: 20.0, count: 2 },
        Request::TapSequence { points: vec![(1.0, 2.0), (3.0, 4.0)] },
        Request::TapElement {
            text: "OK".into(),
            index: 0,
            max_age_ms: 0,
            scroll: Some(ScrollSearch { down: true, max: 3 }),
            selector: ElementSelector {
                kind: Some("Button".into()),
                id: None,
                mode: MatchMode::Exact,
                within: None,
                within_kind: None,
            },
            method: TapMethod::Auto,
        },
        Request::LongPress { x: 10.0, y: 20.0, seconds: 1.5 },
        Request::Swipe { from: (10.0, 200.0), to: (10.0, 50.0), seconds: 0.3, hold: 0.2 },
        Request::Pinch { x: 200.0, y: 400.0, scale: 2.0, rotation_deg: 45.0, duration_ms: 350 },
        Request::TypeText { text: "hello".into(), submit: true },
        Request::ReplaceText { text: "world".into(), submit: false },
        Request::FillSecret { handle: format!("{SECRET_HANDLE_SCHEME}{}DEMO", env::SECRET_ENV_PREFIX), submit: true },
        Request::PressButton { button: "home".into() },
        Request::Touch { phase: TouchPhase::Move, x: 5.0, y: 6.0 },
        Request::Keys {
            keys: vec![KeyChord { key: 0x04, modifiers: vec![0xE1, 0xE3] }, KeyChord { key: 0x2A, modifiers: vec![] }],
        },
        Request::ListApps { include_system: false },
        Request::LaunchApp { app: "com.apple.Preferences".into() },
        Request::TerminateApp { app: "com.apple.Preferences".into() },
        Request::OpenUrl { url: "https://example.com".into() },
        Request::Settle { max_ms: 1500 },
        Request::AlertCheck,
        Request::ForegroundApp { keep_locked: true },
        Request::WaitFor { text: "Ready".into(), timeout_ms: 3000, selector: ElementSelector::default() },
        Request::WaitForDisappearance {
            text: "Loading".into(),
            timeout_ms: 3000,
            selector: ElementSelector::default(),
        },
        Request::WaitAuth { reason: "Face ID login".into(), timeout_ms: 120_000, expect_text: Some("Home".into()) },
        Request::Daemon,
        Request::Doctor,
        Request::Resign { force: true },
        Request::UnlockReset,
        Request::UnlockResetDevice { udid: Some("PHONE-1".into()) },
        Request::SetupStep { udid: "PHONE-1".into(), step: SetupStepKind::PairStatus },
        Request::PinCurrent { udid: "PHONE-1".into(), expect_token: "boot:1".into() },
        Request::WdaForward { udid: "PHONE-1".into() },
        Request::ListDevices { links: true },
        Request::Wifi { udid: Some("PHONE-1".into()), on: true },
        Request::WifiList,
        Request::SelectDevice { device: "PHONE-1".into(), source: Some("cli".into()) },
        Request::AppLogs {
            process: "Safari".into(),
            grep: "err".into(),
            since_secs: 60,
            limit: 50,
            errors_only: true,
            after_seq: Some(42),
        },
        Request::CrashReports { filter: "WDA".into(), name: String::new() },
        Request::InstallApp { path: "/tmp/app.ipa".into() },
        Request::UninstallApp { app: "com.example.app".into() },
        Request::WebTargets,
        Request::WebEval { target: "1".into(), expression: "document.title".into(), timeout_ms: 5000 },
        Request::AfcPull { remote_path: "/Downloads/a.txt".into(), local_rel_path: Some("pull/a.txt".into()) },
        Request::AfcPush { local_rel_path: "push/a.txt".into(), remote_path: "/Downloads/a.txt".into() },
        Request::Annotate(AnnotationSpec {
            kind: AnnotationKind::Box,
            x: Some(10.0),
            y: Some(20.0),
            width: Some(80.0),
            height: Some(40.0),
            x2: None,
            y2: None,
            label: Some("Tap here".into()),
            ttl_ms: Some(3000),
        }),
        Request::AnnotationEvents,
        Request::TaskOpen {
            title: "demo".into(),
            owner: "claude".into(),
            apps: vec!["com.apple.Preferences".into()],
            mode: ControlMode::Drive,
            udid: None,
        },
        Request::TaskEvents { id: "t1".into() },
        Request::TaskList,
        Request::TaskControl {
            id: "t1".into(),
            action: "say".into(),
            step: Some(2),
            approve: true,
            by: Some("viewer".into()),
            for_pid: Some(42),
            text: Some("hi".into()),
        },
        Request::TaskAgent,
        Request::TaskCheck,
        Request::TaskStep { tool: "iphone_tap".into(), args: serde_json::json!({"x": 1}), steer: true },
        Request::TaskStepDone { step: 1, ok: true, ms: 12, text: "done".into(), steer: true },
        Request::TaskConfirm { action: "pay".into(), detail: "confirm".into() },
        Request::TaskNote { text: "checking".into() },
        Request::TaskFinish { ok: true, summary: "all good".into() },
    ]
}

/// Golden test pinning every `Request` variant's wire `op` name and round-trip serialization.
/// The exhaustive match intentionally has no wildcard arm so adding a variant forces adding a golden fixture.
#[test]
fn all_request_variants_keep_stable_wire_op_names() {
    fn expected_op(r: &Request) -> &'static str {
        match r {
            Request::Status => "status",
            Request::ScreenStream => "screen_stream",
            Request::MjpegStream => "mjpeg_stream",
            Request::Screenshot { .. } => "screenshot",
            Request::ListElements { .. } => "list_elements",
            Request::ElementAt { .. } => "element_at",
            Request::QueryElement { .. } => "query_element",
            Request::ScrollCollect(_) => "scroll_collect",
            Request::Tap { .. } => "tap",
            Request::TapSequence { .. } => "tap_sequence",
            Request::TapElement { .. } => "tap_element",
            Request::LongPress { .. } => "long_press",
            Request::Swipe { .. } => "swipe",
            Request::Pinch { .. } => "pinch",
            Request::TypeText { .. } => "type_text",
            Request::ReplaceText { .. } => "replace_text",
            Request::FillSecret { .. } => "fill_secret",
            Request::PressButton { .. } => "press_button",
            Request::Touch { .. } => "touch",
            Request::Keys { .. } => "keys",
            Request::ListApps { .. } => "list_apps",
            Request::LaunchApp { .. } => "launch_app",
            Request::TerminateApp { .. } => "terminate_app",
            Request::OpenUrl { .. } => "open_url",
            Request::Settle { .. } => "settle",
            Request::AlertCheck => "alert_check",
            Request::ForegroundApp { .. } => "foreground_app",
            Request::WaitFor { .. } => "wait_for",
            Request::WaitForDisappearance { .. } => "wait_for_disappearance",
            Request::WaitAuth { .. } => "wait_auth",
            Request::Daemon => "daemon",
            Request::Doctor => "doctor",
            Request::Resign { .. } => "resign",
            Request::UnlockReset => "unlock_reset",
            Request::UnlockResetDevice { .. } => "unlock_reset_device",
            Request::SetupStep { .. } => "setup_step",
            Request::PinCurrent { .. } => "pin_current",
            Request::WdaForward { .. } => "wda_forward",
            Request::ListDevices { .. } => "list_devices",
            Request::Wifi { .. } => "wifi",
            Request::WifiList => "wifi_list",
            Request::SelectDevice { .. } => "select_device",
            Request::AppLogs { .. } => "app_logs",
            Request::CrashReports { .. } => "crash_reports",
            Request::InstallApp { .. } => "install_app",
            Request::UninstallApp { .. } => "uninstall_app",
            Request::WebTargets => "web_targets",
            Request::WebEval { .. } => "web_eval",
            Request::AfcPull { .. } => "afc_pull",
            Request::AfcPush { .. } => "afc_push",
            Request::Annotate(_) => "annotate",
            Request::AnnotationEvents => "annotation_events",
            Request::TaskOpen { .. } => "task_open",
            Request::TaskEvents { .. } => "task_events",
            Request::TaskList => "task_list",
            Request::TaskControl { .. } => "task_control",
            Request::TaskAgent => "task_agent",
            Request::TaskCheck => "task_check",
            Request::TaskStep { .. } => "task_step",
            Request::TaskStepDone { .. } => "task_step_done",
            Request::TaskConfirm { .. } => "task_confirm",
            Request::TaskNote { .. } => "task_note",
            Request::TaskFinish { .. } => "task_finish",
        }
    }

    let cases = all_request_variant_samples();

    let mut ops = std::collections::HashSet::new();
    for req in &cases {
        let want_op = expected_op(req);
        assert!(ops.insert(want_op), "duplicate Request case for op={want_op}");
        let wire = serde_json::to_string(req).unwrap();
        let val: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(val["op"].as_str(), Some(want_op), "unexpected op wire tag for {req:?}: {wire}");
        let roundtrip: Request = serde_json::from_str(&wire).unwrap();
        assert_eq!(&roundtrip, req, "round-trip mismatch for op={want_op}");
    }
    assert_eq!(ops.len(), 63, "update golden test list whenever Request variants change");
}

#[test]
fn fill_secret_request_wire_validation_and_delivery() {
    let handle = format!("{SECRET_HANDLE_SCHEME}{}LOGIN", env::SECRET_ENV_PREFIX);
    let no_submit = Request::FillSecret { handle: handle.clone(), submit: false };
    assert!(no_submit.is_device_action());
    assert!(no_submit.reports_delivery());
    assert!(no_submit.check_required_text().is_ok());

    let wire = serde_json::to_string(&no_submit).unwrap();
    assert!(!wire.contains("submit"), "submit=false must be omitted on wire: {wire}");
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), no_submit);

    let with_submit = Request::FillSecret { handle: handle.clone(), submit: true };
    let wire_submit = serde_json::to_string(&with_submit).unwrap();
    assert!(wire_submit.contains(r#""submit":true"#), "{wire_submit}");
    assert_eq!(serde_json::from_str::<Request>(&wire_submit).unwrap(), with_submit);

    // Invalid handles fail check_required_text cleanly.
    let bad = Request::FillSecret { handle: "env://HOME".into(), submit: false };
    assert!(bad.check_required_text().is_err());

    // Delivery & field readback semantics: Sent on normal text, NotSent on dry_run / Preflight error, unverified readback.
    let ok_resp = Response::text_with("ok", Outcome { field_verified: Some(false), ..Default::default() });
    assert_eq!(ok_resp.delivery(&no_submit), Delivery::Sent);
    assert_eq!(ok_resp.field_readback(&no_submit), Some("unverified"));

    let dry_resp =
        Response::text_with("dry", Outcome { dry_run: true, delivery: Some(Delivery::NotSent), ..Default::default() });
    assert_eq!(dry_resp.delivery(&no_submit), Delivery::NotSent);

    let err_resp = Response::error("refused").with_failure(Delivery::NotSent, FailureStage::Preflight);
    assert_eq!(err_resp.delivery(&no_submit), Delivery::NotSent);
    assert_eq!(err_resp.failure_stage(), Some(FailureStage::Preflight));

    // Zero size growth on Response (`< 128` bytes, baseline `<= 120`).
    assert!(std::mem::size_of::<Response>() <= 120, "Response grew: {}", std::mem::size_of::<Response>());
    assert!(env::is_secret_env_key(&format!("{}TOKEN", env::SECRET_ENV_PREFIX)));
    assert!(env::is_secret_env_key("ictl_secret_lowercase"));
    assert!(!env::is_secret_env_key(env::VIEWER_TOKEN));
}

#[test]
fn wait_auth_request_timeout_classification_and_validation() {
    let req = Request::WaitAuth {
        reason: "Complete Face ID payment".into(),
        timeout_ms: 180_000,
        expect_text: Some("Paid".into()),
    };
    assert!(!req.is_device_action());
    assert!(!req.reports_delivery());
    assert_eq!(req.client_timeout(std::time::Duration::from_secs(150)), std::time::Duration::from_secs(210));
    assert!(req.check_required_text().is_ok());

    let no_expect = Request::WaitAuth { reason: "2FA".into(), timeout_ms: 120_000, expect_text: None };
    let wire = serde_json::to_string(&no_expect).unwrap();
    assert!(!wire.contains("expect_text"), "None expect_text should be omitted: {wire}");
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), no_expect);

    assert!(
        Request::WaitAuth { reason: "   ".into(), timeout_ms: 120_000, expect_text: None }
            .check_required_text()
            .is_err()
    );
    assert!(
        Request::WaitAuth {
            reason: "x".repeat(MAX_WAIT_AUTH_REASON_CHARS + 1),
            timeout_ms: 120_000,
            expect_text: None
        }
        .check_required_text()
        .is_err()
    );
    assert!(
        Request::WaitAuth { reason: "OK".into(), timeout_ms: 120_000, expect_text: Some("  ".into()) }
            .check_required_text()
            .is_err()
    );
}

#[test]
fn all_data_variants_round_trip_and_never_fall_into_unknown() {
    // Exhaustive match with no `_` wildcard forces any newly added `Data` variant to be added here, which in turn
    // catches forgetting to update the known-tag list inside `Data::deserialize`.
    fn expected_tag(d: &Data) -> &'static str {
        match d {
            Data::Status(_) => "status",
            Data::Devices { .. } => "devices",
            Data::Elements { .. } => "elements",
            Data::Element { .. } => "element",
            Data::ScrollCollection { .. } => "scroll_collection",
            Data::Apps { .. } => "apps",
            Data::Alert { .. } => "alert",
            Data::Doctor(_) => "doctor",
            Data::AppLogs(_) => "app_logs",
            Data::AfcTransfer(_) => "afc_transfer",
            Data::Busy => "busy",
            Data::Unknown(_) => panic!("golden cases must not include Data::Unknown"),
        }
    }

    let cases: Vec<Data> = vec![
        Data::Status(StatusData {
            wda_ready: true,
            locked: Some(false),
            possibly_locked: false,
            foreground: Some("com.apple.Preferences".into()),
            width: Some(430.0),
            height: Some(932.0),
            native: true,
        }),
        Data::Devices {
            devices: vec![ListedDevice { udid: "u1".into(), name: "iPhone".into(), links: vec!["usb".into()] }],
        },
        Data::Elements {
            elements: vec![ElementData {
                kind: "Button".into(),
                label: "OK".into(),
                x: 10.0,
                y: 20.0,
                width: 80.0,
                height: 44.0,
            }],
            matched_count: Some(1),
            truncated: Some(false),
            incomplete: Some(false),
            incomplete_reason: None,
            sparse_tree: Some(true),
        },
        Data::Element {
            element: Some(Box::new(HitElementData {
                element: ElementData {
                    kind: "Button".into(),
                    label: "Wi-Fi".into(),
                    x: 16.0,
                    y: 120.0,
                    width: 358.0,
                    height: 44.0,
                },
                name: "WIFI".into(),
                value: "Home".into(),
                pid: Some(42),
                object_id: Some(7001),
                traits: Some(1),
                enabled: Some(true),
            })),
            absence_unverified: false,
        },
        Data::ScrollCollection {
            stop_reason: ScrollStop::Found,
            scrolls: 2,
            rows: vec![ScrollRow {
                kind: "StaticText".into(),
                label: "Row".into(),
                name: "row-1".into(),
                value: "1".into(),
            }],
            matched: Some(Box::new(ScrollMatch {
                element: ElementData {
                    kind: "Button".into(),
                    label: "Target".into(),
                    x: 10.0,
                    y: 20.0,
                    width: 50.0,
                    height: 30.0,
                },
                point: (35.0, 35.0),
            })),
        },
        Data::Apps { apps: vec![AppData { name: "Settings".into(), bundle_id: "com.apple.Preferences".into() }] },
        Data::Alert { text: Some("Allow?".into()) },
        Data::Doctor(Box::new(DoctorReport {
            schema_version: DoctorReport::SCHEMA_VERSION,
            version: "0.7.0".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            instance: None,
            device: Some(DoctorDevice {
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
                    message: "usbmuxd is running".into(),
                    hints: Vec::new(),
                }],
            }],
            summary: DoctorSummary { ok: true, failures: 0, warnings: 0, reconnecting: false },
            redacted: false,
        })),
        Data::AppLogs(Box::new(AppLogsData {
            cursor: 12,
            dropped: 0,
            more: true,
            cursor_reset: false,
            started_now: false,
            lines: vec![AppLogLine {
                seq: 12,
                age_secs: 3,
                process: "Safari".into(),
                pid: 421,
                level: "error".into(),
                subsystem: Some("com.apple.WebKit".into()),
                message: "timeout".into(),
            }],
        })),
        Data::AfcTransfer(Box::new(AfcTransferData {
            direction: AfcDirection::Pull,
            remote_path: "/Downloads/demo.bin".into(),
            local_rel_path: "pull/demo.bin".into(),
            host_path: "/tmp/files/pull/demo.bin".into(),
            bytes: 128,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        })),
        Data::Busy,
    ];

    let mut tags = std::collections::HashSet::new();
    for case in &cases {
        let want_tag = expected_tag(case);
        assert!(tags.insert(want_tag), "duplicate Data case for type={want_tag}");
        let val = serde_json::to_value(case).unwrap();
        assert_eq!(val["type"].as_str(), Some(want_tag), "unexpected type wire tag for {case:?}: {val}");
        let roundtrip: Data = serde_json::from_value(val).unwrap();
        assert!(!matches!(roundtrip, Data::Unknown(_)), "known Data variant {want_tag} fell into Data::Unknown");
        assert_eq!(&roundtrip, case, "round-trip mismatch for Data type={want_tag}");
    }
    assert_eq!(tags.len(), 11, "update golden test list whenever Data variants change");
    // Also verify empty hit-test round-trips cleanly (omitting `absence_unverified` when false)
    // and `absence_unverified: true` round-trips faithfully.
    let empty_hit = Data::Element { element: None, absence_unverified: false };
    let val = serde_json::to_value(&empty_hit).unwrap();
    assert_eq!(val["type"], "element");
    assert!(val.get("absence_unverified").is_none(), "false absence_unverified must be omitted on wire: {val}");
    assert_eq!(serde_json::from_value::<Data>(val).unwrap(), empty_hit);

    let legacy_empty: Data = serde_json::from_str(r#"{"type":"element","element":null}"#).unwrap();
    assert_eq!(legacy_empty, empty_hit);

    let unverified = Data::Element { element: None, absence_unverified: true };
    let uval = serde_json::to_value(&unverified).unwrap();
    assert_eq!(uval["type"], "element");
    assert_eq!(uval["absence_unverified"], true);
    assert_eq!(serde_json::from_value::<Data>(uval).unwrap(), unverified);
}

#[test]
fn protocol_enums_and_data_tolerate_unknown_future_variants() {
    // Unknown Delivery degrades fail-safely to Delivery::Unknown.
    assert_eq!(serde_json::from_str::<Delivery>(r#""queued_later""#).unwrap(), Delivery::Unknown);
    assert_eq!(serde_json::from_str::<Delivery>(r#""unknown""#).unwrap(), Delivery::Unknown);
    assert_eq!(serde_json::to_string(&Delivery::Unknown).unwrap(), r#""unknown""#);

    // Unknown FailureStage and ScrollStop deserialize to Unknown without breaking Responses.
    assert_eq!(serde_json::from_str::<FailureStage>(r#""rate_limit""#).unwrap(), FailureStage::Unknown);
    assert_eq!(serde_json::from_str::<ScrollStop>(r#""timeout""#).unwrap(), ScrollStop::Unknown);
    let future_err: Response = serde_json::from_str(
        r#"{"kind":"error","message":"later","failure":{"delivery":"deferred","stage":"handshake"}}"#,
    )
    .unwrap();
    assert_eq!(
        future_err,
        Response::Error {
            message: "later".into(),
            retry_as_gesture: false,
            failure: Some(ActionFailure::new(Delivery::Unknown, FailureStage::Unknown)),
        }
    );

    // Unknown DeviceState (with or without extra fields) deserializes to DeviceState::Unknown, including inside snapshots.
    assert_eq!(serde_json::from_str::<DeviceState>(r#"{"state":"calibrating"}"#).unwrap(), DeviceState::Unknown);
    assert_eq!(
        serde_json::from_str::<DeviceState>(r#"{"state":"calibrating","progress":42,"detail":"step"}"#).unwrap(),
        DeviceState::Unknown
    );
    assert!(!DeviceState::Unknown.describe().is_empty());
    let snap: DaemonSnapshot = serde_json::from_str(r#"{"state":{"state":"future_phase","extra":true}}"#).unwrap();
    assert_eq!(snap.state, DeviceState::Unknown);

    // Unknown Data variant inside Response::Text preserves raw JSON losslessly and round-trips cleanly.
    let raw_data = serde_json::json!({"type": "future_metrics", "fps": 60, "tags": ["a", "b"]});
    let resp_json = serde_json::json!({"kind": "text", "text": "metrics", "data": raw_data}).to_string();
    let decoded: Response = serde_json::from_str(&resp_json).unwrap();
    assert_eq!(
        decoded,
        Response::Text {
            text: "metrics".into(),
            outcome: None,
            data: Some(Data::Unknown(raw_data.clone())),
            device: None
        }
    );
    let reencoded: serde_json::Value = serde_json::from_str(&serde_json::to_string(&decoded).unwrap()).unwrap();
    assert_eq!(reencoded["data"], raw_data);

    // Known Data variants still validate strictly; missing "type" is rejected rather than hidden as Unknown.
    assert!(serde_json::from_str::<Data>(r#"{"type":"apps","apps":"not_an_array"}"#).is_err());
    assert!(serde_json::from_str::<Data>(r#"{"apps":[]}"#).is_err());
    assert!(serde_json::from_str::<Data>(r#"42"#).is_err());
}

#[test]
fn app_logs_after_seq_wire_compat_and_doctor_report_summary_and_redaction() {
    // Older callers omit `after_seq`; deserializing must default to `None` and serializing `None` omits the key.
    let legacy_req: Request = serde_json::from_str(
        r#"{"op":"app_logs","process":"Safari","grep":"","since_secs":60,"limit":50,"errors_only":false}"#,
    )
    .unwrap();
    assert_eq!(
        legacy_req,
        Request::AppLogs {
            process: "Safari".into(),
            grep: String::new(),
            since_secs: 60,
            limit: 50,
            errors_only: false,
            after_seq: None,
        }
    );
    let wire_without_cursor: serde_json::Value = serde_json::to_value(&legacy_req).unwrap();
    assert!(wire_without_cursor.get("after_seq").is_none(), "{wire_without_cursor}");

    // `DoctorReport::compute_summary`: reference_only sections exclude both Fail and Warn; reconnecting forces ok=false.
    let sections = vec![
        DoctorSection {
            id: "connection".into(),
            title: "Device connection".into(),
            reference_only: false,
            checks: vec![
                DoctorCheck { id: "usbmuxd".into(), severity: DoctorSeverity::Ok, message: "ok".into(), hints: vec![] },
                DoctorCheck {
                    id: "wifi".into(),
                    severity: DoctorSeverity::Warn,
                    message: "warn".into(),
                    hints: vec![],
                },
            ],
        },
        DoctorSection {
            id: "signing".into(),
            title: "Signing (reference)".into(),
            reference_only: true,
            checks: vec![
                DoctorCheck {
                    id: "apple_id".into(),
                    severity: DoctorSeverity::Fail,
                    message: "fail".into(),
                    hints: vec![],
                },
                DoctorCheck {
                    id: "anisette".into(),
                    severity: DoctorSeverity::Warn,
                    message: "warn".into(),
                    hints: vec![],
                },
            ],
        },
    ];
    let normal = DoctorReport::compute_summary(&sections, false);
    assert_eq!(normal, DoctorSummary { ok: true, failures: 0, warnings: 1, reconnecting: false });
    let reconn = DoctorReport::compute_summary(&sections, true);
    assert_eq!(reconn, DoctorSummary { ok: false, failures: 0, warnings: 1, reconnecting: true });

    // `DoctorReport::redact_with` redacts device UDID, messages, and hints and sets `redacted = true`.
    let mut report = DoctorReport {
        schema_version: DoctorReport::SCHEMA_VERSION,
        version: "0.7.0".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        instance: Some("phone-1".into()),
        device: Some(DoctorDevice {
            udid: "SECRET_UDID".into(),
            product_type: "iPhone16,2".into(),
            ios_version: "27.3".into(),
            link: Some("usb".into()),
            state: "Ready at SECRET_IP".into(),
            native: true,
        }),
        sections: vec![DoctorSection {
            id: "connection".into(),
            title: "Connection SECRET_IP".into(),
            reference_only: false,
            checks: vec![DoctorCheck {
                id: "usbmuxd".into(),
                severity: DoctorSeverity::Warn,
                message: "See SECRET_UDID".into(),
                hints: vec!["Check SECRET_IP".into()],
            }],
        }],
        summary: normal,
        redacted: false,
    };
    let changed = report.redact_with(|s| {
        let out = s.replace("SECRET_UDID", "<udid>").replace("SECRET_IP", "<ip>");
        let c = out != s;
        (out, c)
    });
    assert!(changed);
    assert!(report.redacted);
    assert_eq!(report.device.as_ref().unwrap().udid, "<udid>");
    assert_eq!(report.device.as_ref().unwrap().state, "Ready at <ip>");
    assert_eq!(report.sections[0].title, "Connection <ip>");
    assert_eq!(report.sections[0].checks[0].message, "See <udid>");
    assert_eq!(report.sections[0].checks[0].hints, vec!["Check <ip>"]);
}

#[test]
fn step_timings_ms_omits_zero_human_wait_and_roundtrips() {
    let no_wait =
        StepTimingsMs { admit: 2, human_wait: 0, lock_wait: 1, observe: 95, dispatch: 38, settle: 180, total: 320 };
    let wire = serde_json::to_value(no_wait).unwrap();
    assert!(wire.get("human_wait").is_none(), "zero human_wait must be omitted on the wire: {wire}");
    assert_eq!(wire["admit"], 2);
    assert_eq!(wire["total"], 320);
    assert_eq!(no_wait.stage_sum(), 316);
    assert_eq!(no_wait.auto_ms(), 320);
    assert_eq!(serde_json::from_value::<StepTimingsMs>(wire).unwrap(), no_wait);

    let with_wait = StepTimingsMs {
        admit: 1205,
        human_wait: 1200,
        lock_wait: 4,
        observe: 40,
        dispatch: 25,
        settle: 0,
        total: 1280,
    };
    let wire = serde_json::to_value(with_wait).unwrap();
    assert_eq!(wire["human_wait"], 1200);
    assert_eq!(with_wait.auto_ms(), 80);
    assert_eq!(serde_json::from_value::<StepTimingsMs>(wire).unwrap(), with_wait);

    // Partial legacy object deserializes missing fields as 0.
    let partial: StepTimingsMs = serde_json::from_str(r#"{"observe":50,"total":55}"#).unwrap();
    assert_eq!(partial.observe, 50);
    assert_eq!(partial.human_wait, 0);
    assert_eq!(partial.total, 55);
}

#[test]
fn legacy_wire_fixtures_deserialize_compatibly() {
    // Legacy client requests omitting newer optional fields.
    assert_eq!(
        serde_json::from_str::<Request>(r#"{"op":"screenshot","region":null}"#).unwrap(),
        Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false }
    );
    assert_eq!(
        serde_json::from_str::<Request>(r#"{"op":"list_elements","filter":"","limit":50}"#).unwrap(),
        Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false }
    );
    assert_eq!(
        serde_json::from_str::<Request>(r#"{"op":"list_devices"}"#).unwrap(),
        Request::ListDevices { links: false }
    );
    assert_eq!(
        serde_json::from_str::<Request>(r#"{"op":"select_device","device":"auto"}"#).unwrap(),
        Request::SelectDevice { device: "auto".into(), source: None }
    );
    assert_eq!(
        serde_json::from_str::<Request>(r#"{"op":"task_step","tool":"iphone_tap"}"#).unwrap(),
        Request::TaskStep { tool: "iphone_tap".into(), args: serde_json::Value::Null, steer: false }
    );

    // Legacy daemon responses omitting newer fields (outcome/data/device/geometry/failure/native/matched_count).
    assert_eq!(
        serde_json::from_str::<Response>(r#"{"kind":"text","text":"ok"}"#).unwrap(),
        Response::Text { text: "ok".into(), outcome: None, data: None, device: None }
    );
    assert_eq!(
        serde_json::from_str::<Response>(r#"{"kind":"image","jpeg_base64":"AA==","caption":"cap"}"#).unwrap(),
        Response::Image {
            jpeg_base64: "AA==".into(),
            caption: "cap".into(),
            geometry: None,
            device: None,
            screen_gen: None,
        }
    );
    let legacy_status: Data = serde_json::from_str(
        r#"{"type":"status","wda_ready":true,"locked":false,"possibly_locked":false,"foreground":null,"width":393.0,"height":852.0}"#,
    )
    .unwrap();
    assert_eq!(
        legacy_status,
        Data::Status(StatusData {
            wda_ready: true,
            locked: Some(false),
            possibly_locked: false,
            foreground: None,
            width: Some(393.0),
            height: Some(852.0),
            native: false,
        })
    );
    let legacy_elements: Data = serde_json::from_str(r#"{"type":"elements","elements":[]}"#).unwrap();
    assert_eq!(
        legacy_elements,
        Data::Elements {
            elements: Vec::new(),
            matched_count: None,
            truncated: None,
            incomplete: None,
            incomplete_reason: None,
            sparse_tree: None,
        }
    );
    let legacy_snap: DaemonSnapshot = serde_json::from_str(r#"{"state":{"state":"ready"}}"#).unwrap();
    assert_eq!(legacy_snap.state, DeviceState::Ready);
    assert_eq!(legacy_snap.attachment_endpoint(), AttachmentEndpoint::Legacy);
}

#[test]
fn constant_time_eq_handles_equal_empty_and_mismatched_inputs() {
    assert!(constant_time_eq("", ""));
    assert!(constant_time_eq("abc123", "abc123"));
    assert!(!constant_time_eq("abc123", "bbc123"));
    assert!(!constant_time_eq("abc123", "abc124"));
    assert!(!constant_time_eq("abc123", "abc12"));
    assert!(!constant_time_eq("", "a"));
}

/// B1-6: `open_stream` must time out instead of hanging forever if a daemon accepts the socket but never replies.
#[tokio::test]
async fn open_stream_times_out_when_daemon_never_sends_first_line() {
    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let sock = dir.path().join("silent.sock");
    let listener = crate::ipc::Listener::bind(&sock).unwrap();
    let server = tokio::spawn(async move {
        let (_conn, _) = listener.accept().await.unwrap();
        // Hold the accepted connection open silently without sending any reply line.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    });

    let req = Request::TaskEvents { id: "missing".into() };
    let err = crate::client::open_stream_with_timeout(&sock, &req, std::time::Duration::from_millis(60))
        .await
        .err()
        .expect("silent daemon must trigger timeout");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err:?}");

    server.abort();
}

#[derive(Debug, Deserialize)]
struct GoldenFixtureFile {
    source_commit: String,
    client_wire: Vec<GoldenWireCase>,
    legacy_and_external_wire: Vec<LegacyWireCase>,
}

#[derive(Debug, Deserialize)]
struct GoldenWireCase {
    name: String,
    wire: String,
}

#[derive(Debug, Deserialize)]
struct LegacyWireCase {
    name: String,
    source: String,
    wire: String,
}

/// Captures exact raw wire lines emitted over a real Unix socket by every production client encoding path in
/// `client.rs`. Used to verify byte-for-byte wire compatibility against `testdata/ipc_envelope_golden.json`
/// (generated directly from untouched `main` `d2e654e`).
async fn capture_client_wire_cases() -> Vec<GoldenWireCase> {
    use ictl_l10n::{Lang, scope};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const FAKE_UDID: &str = "00008130-00000000000000AA";
    let dir = ictl_fs::short_temp_dir("pg");
    let sock = dir.join("g.sock");
    let listener = crate::ipc::Listener::bind(&sock).unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        let reply = format!("{}\n", serde_json::to_string(&Response::text(r#"{"id":"t1","token":"tok"}"#)).unwrap());
        while let Ok((conn, _)) = listener.accept().await {
            let mut conn = BufReader::new(conn);
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            let _ = tx.send(line);
            let _ = conn.get_mut().write_all(reply.as_bytes()).await;
        }
    });

    let mut out = Vec::new();
    let mut record = |name: &str, rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>| {
        let wire = rx.try_recv().unwrap_or_else(|e| panic!("missing captured wire line for {name}: {e}"));
        out.push(GoldenWireCase { name: name.to_owned(), wire });
    };

    let t = Some(std::time::Duration::from_secs(5));

    // 1–8: `call` across representative `Request` shapes and both languages.
    let _ = scope(Lang::Zh, call(&sock, &Request::Status, t)).await.unwrap();
    record("call_status_zh", &mut rx);

    let _ = scope(Lang::En, call(&sock, &Request::Status, t)).await.unwrap();
    record("call_status_en", &mut rx);

    let _ = scope(Lang::Zh, call(&sock, &Request::Tap { x: 1.0, y: 2.0, count: 1 }, t)).await.unwrap();
    record("call_tap_default_count_zh", &mut rx);

    let _ =
        scope(Lang::En, call(&sock, &Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.3, hold: 0.0 }, t))
            .await
            .unwrap();
    record("call_swipe_default_hold_en", &mut rx);

    let _ = scope(
        Lang::Zh,
        call(&sock, &Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false }, t),
    )
    .await
    .unwrap();
    record("call_screenshot_zero_max_age_zh", &mut rx);

    let _ = scope(
        Lang::Zh,
        call(
            &sock,
            &Request::TapElement {
                text: "OK".into(),
                index: 0,
                max_age_ms: 0,
                scroll: None,
                selector: ElementSelector::default(),
                method: TapMethod::Auto,
            },
            t,
        ),
    )
    .await
    .unwrap();
    record("call_tap_element_default_selector_zh", &mut rx);

    let _ = scope(
        Lang::En,
        call(
            &sock,
            &Request::ScrollCollect(ScrollCollect {
                down: true,
                max_scrolls: 5,
                filter: String::new(),
                until: "Done".into(),
                limit: 20,
                x: Some(120.0),
            }),
            t,
        ),
    )
    .await
    .unwrap();
    record("call_scroll_collect_en", &mut rx);

    let _ = scope(
        Lang::Zh,
        as_task(
            Some("tok-1".into()),
            None,
            call(
                &sock,
                &Request::TaskStep {
                    tool: "iphone_tap".into(),
                    args: serde_json::json!({"z": 1, "a": 2}),
                    steer: true,
                },
                t,
            ),
        ),
    )
    .await
    .unwrap();
    record("call_task_step_args_zh", &mut rx);

    // 9–15: scoped / flagged / task-stepped / on_endpoint exchanges.
    let _ = scope(Lang::En, call_expecting(&sock, &Request::Status, t, Some(FAKE_UDID))).await.unwrap();
    record("call_expecting_udid_en", &mut rx);

    let _ = scope(Lang::Zh, call_background_expecting(&sock, &Request::AlertCheck, t, Some(FAKE_UDID))).await.unwrap();
    record("call_background_expecting_zh", &mut rx);

    let _ = scope(Lang::Zh, call_watched(&sock, &Request::PressButton { button: "home".into() }, t, Some(FAKE_UDID)))
        .await
        .unwrap();
    record("call_watched_zh", &mut rx);

    let _ =
        scope(Lang::En, call_in_view(&sock, &Request::Tap { x: 42.5, y: 88.0, count: 1 }, t, FAKE_UDID, "v:430x932:0"))
            .await
            .unwrap();
    record("call_in_view_en", &mut rx);

    let _ = scope(
        Lang::Zh,
        as_task(
            Some("tok-2".into()),
            Some(7),
            call_expecting(&sock, &Request::Tap { x: 10.0, y: 20.0, count: 2 }, t, Some(FAKE_UDID)),
        ),
    )
    .await
    .unwrap();
    record("exchange_as_task_with_step_zh", &mut rx);

    let _ = scope(
        Lang::Zh,
        as_task(
            Some("tok-3".into()),
            Some(42),
            exchange_on_endpoint(
                &sock,
                &Request::Tap { x: 1.0, y: 2.0, count: 1 },
                t,
                Some(FAKE_UDID),
                Some("v:1"),
                Some(RequestFlag::Watched),
                Some("boot:5"),
            ),
        ),
    )
    .await
    .unwrap();
    record("exchange_on_endpoint_tap_full_zh", &mut rx);

    let _ = scope(
        Lang::En,
        exchange_on_endpoint(
            &sock,
            &Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.3, hold: 0.5 },
            t,
            Some(FAKE_UDID),
            None,
            None,
            Some("boot:9"),
        ),
    )
    .await
    .unwrap();
    record("exchange_on_endpoint_swipe_en", &mut rx);

    // 16–19: `stream_request_line` callers (`ScreenStream`, `MjpegStream`, `WdaForward`).
    let _ = scope(Lang::Zh, open_screen_stream(&sock, Some(FAKE_UDID), false)).await.unwrap().unwrap();
    record("open_screen_stream_normal_zh", &mut rx);

    let _ = scope(Lang::En, open_screen_stream(&sock, Some(FAKE_UDID), true)).await.unwrap().unwrap();
    record("open_screen_stream_low_bandwidth_en", &mut rx);

    let _ = scope(Lang::Zh, open_mjpeg_stream(&sock, Some(FAKE_UDID))).await.unwrap().unwrap();
    record("open_mjpeg_stream_zh", &mut rx);

    let _ = scope(Lang::Zh, open_wda_forward(&sock, FAKE_UDID)).await.unwrap().unwrap();
    record("open_wda_forward_zh", &mut rx);

    // 20–22: `open_stream_with_timeout` callers (`TaskOpen`, `TaskEvents`).
    let apps = vec!["com.apple.Preferences".to_owned()];
    let _ = scope(Lang::Zh, open_task(&sock, "看设置", "claude", &apps)).await.unwrap();
    record("open_task_plain_zh", &mut rx);

    let _ = scope(Lang::En, as_task(Some("tok-parent".into()), Some(9), open_task(&sock, "sub", "codex", &[])))
        .await
        .unwrap();
    record("open_task_with_task_ctx_en", &mut rx);

    let _ = scope(Lang::Zh, task_events(&sock, "t-99")).await.unwrap();
    record("task_events_zh", &mut rx);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// Frozen copy of the legacy daemon parser copied verbatim from `main` commit `d2e654e`,
/// `crates/ictl-daemon/src/lib.rs:491-538` (excluding the daemon-side `core::checks_endpoint` check).
/// Used to prove that wire lines emitted by the new strongly-typed `RequestEnvelope` client remain 100% readable
/// by older daemons during rolling upgrades for operations that existed in the older protocol.
fn legacy_main_parse_request(
    line: &[u8],
) -> serde_json::Result<(Request, Option<String>, RequestMeta, ictl_l10n::Lang)> {
    let mut v: serde_json::Value = serde_json::from_slice(line)?;
    let (cancel, udid, view, app, lang, task, task_step, background, watched, low_bandwidth) = match v.as_object_mut() {
        Some(o) => (
            o.remove(CANCEL_ON_CLOSE).is_some_and(|c| c == true),
            o.remove(EXPECT_UDID).and_then(|u| u.as_str().map(str::to_owned)),
            o.remove(EXPECT_VIEW).and_then(|v| v.as_str().map(str::to_owned)),
            o.remove(EXPECT_APP).and_then(|a| a.as_str().map(str::to_owned)),
            o.remove(LANG).and_then(|l| l.as_str().and_then(ictl_l10n::parse)),
            o.remove(TASK).and_then(|t| t.as_str().map(str::to_owned)),
            o.remove(TASK_STEP).and_then(|s| s.as_u64()),
            o.remove(BACKGROUND).is_some_and(|b| b == true),
            o.remove(WATCHED).is_some_and(|b| b == true),
            o.remove(LOW_BANDWIDTH).is_some_and(|b| b == true),
        ),
        None => (false, None, None, None, None, None, None, false, false, false),
    };
    let (req, expect_endpoint) = if v["op"] == ON_ENDPOINT {
        #[derive(Deserialize)]
        struct Guarded {
            endpoint: String,
            request: Request,
        }
        let guarded: Guarded = serde_json::from_value(v)?;
        (guarded.request, Some(guarded.endpoint))
    } else {
        (serde_json::from_value(v)?, None)
    };
    let resolved = lang.unwrap_or(ictl_l10n::Lang::Zh);
    Ok((
        req,
        expect_endpoint,
        RequestMeta {
            cancel_on_close: cancel,
            expect_udid: udid,
            expect_view: view,
            expect_app: app,
            expect_screen_gen: None,
            control_mode: None,
            lang,
            task,
            task_step,
            background,
            watched,
            low_bandwidth,
        },
        resolved,
    ))
}

#[tokio::test]
async fn client_wire_matches_golden_fixtures_byte_for_byte() {
    let actual = capture_client_wire_cases().await;
    let expected: GoldenFixtureFile =
        serde_json::from_str(include_str!("../testdata/ipc_envelope_golden.json")).unwrap();
    assert_eq!(expected.source_commit, "d2e654e");
    assert_eq!(actual.len(), expected.client_wire.len(), "golden client_wire case count changed");

    // Direction 1 (New client -> Old wire & Old daemon): byte-for-byte match against untouched `main` fixtures,
    // plus decode verification through the frozen `main` parser and raw `Request` deserialization.
    for (got, want) in actual.iter().zip(expected.client_wire.iter()) {
        assert_eq!(got.name, want.name);
        assert_eq!(got.wire, want.wire, "wire byte mismatch for golden case `{}`", want.name);

        // New decoder vs frozen `main` (`d2e654e`) decoder must agree on every single field.
        let env = RequestEnvelope::from_slice(got.wire.as_bytes())
            .unwrap_or_else(|e| panic!("new decoder failed on `{}`: {e}", got.name));
        let (old_req, old_ep, old_meta, old_lang) = legacy_main_parse_request(got.wire.as_bytes())
            .unwrap_or_else(|e| panic!("frozen legacy parser failed on `{}`: {e}", got.name));
        assert_eq!(env.request, old_req, "request mismatch on `{}`", got.name);
        assert_eq!(env.endpoint, old_ep, "endpoint mismatch on `{}`", got.name);
        assert_eq!(env.meta, old_meta, "meta mismatch on `{}`", got.name);
        assert_eq!(env.meta.resolved_lang(), old_lang, "lang mismatch on `{}`", got.name);

        // Even calling `serde_json::to_string(&env)` directly must match the trimmed golden wire byte-for-byte
        // (kills A1 canonical BTreeMap ordering and A2 skip_serializing_if mutations).
        let reencoded = serde_json::to_string(&env).unwrap();
        assert_eq!(reencoded, want.wire.trim_end_matches('\n'), "Serialize impl byte mismatch on `{}`", got.name);

        // Non-`on_endpoint` lines must still parse directly as `Request` for pre-envelope daemons.
        if env.endpoint.is_none() {
            let direct: Request = serde_json::from_str(&got.wire)
                .unwrap_or_else(|e| panic!("direct Request decode failed on `{}`: {e}", got.name));
            assert_eq!(direct, env.request, "direct Request mismatch on `{}`", got.name);
        }
    }

    // Direction 2 (Old / legacy / `tests/device/tasks.py` wire -> New decoder): every fixture decodes identically
    // to frozen `main` (`d2e654e`), with missing / unknown / null `lang` resolving to Chinese (`Lang::Zh`).
    assert_eq!(expected.legacy_and_external_wire.len(), 10);
    for case in &expected.legacy_and_external_wire {
        assert!(!case.name.is_empty() && !case.source.is_empty() && case.wire.ends_with('\n'));
        let env = RequestEnvelope::from_slice(case.wire.as_bytes())
            .unwrap_or_else(|e| panic!("new decoder failed on legacy `{}`: {e}", case.name));
        let (old_req, old_ep, old_meta, old_lang) = legacy_main_parse_request(case.wire.as_bytes())
            .unwrap_or_else(|e| panic!("frozen legacy parser failed on legacy `{}`: {e}", case.name));
        assert_eq!(env.request, old_req, "legacy request mismatch on `{}`", case.name);
        assert_eq!(env.endpoint, old_ep, "legacy endpoint mismatch on `{}`", case.name);
        assert_eq!(env.meta, old_meta, "legacy meta mismatch on `{}`", case.name);
        assert_eq!(env.meta.resolved_lang(), old_lang, "legacy lang mismatch on `{}`", case.name);
        assert_eq!(env.meta.lang, None, "legacy `{}` has no recognized wire lang", case.name);
        assert_eq!(env.meta.resolved_lang(), ictl_l10n::Lang::Zh, "legacy `{}` must default to Zh", case.name);
    }
}

#[test]
fn ipc_envelope_rejects_wrong_type_metadata_and_malformed_on_endpoint() {
    use ictl_l10n::Lang;

    // Wrong JSON types for metadata fields must be rejected instead of silently dropped (kills silent task escape).
    for bad in [
        r#"{"op":"status","task":123}"#,
        r#"{"op":"status","task_step":"abc"}"#,
        r#"{"op":"status","cancel_on_close":"yes"}"#,
        r#"{"op":"status","expect_udid":42}"#,
        r#"{"op":"status","expect_view":true}"#,
        r#"{"op":"status","expect_screen_gen":"5"}"#,
        r#"{"op":"status","expect_screen_gen":-1}"#,
        r#"{"op":"status","background":1}"#,
        r#"{"op":"status","watched":"true"}"#,
        r#"{"op":"status","low_bandwidth":0}"#,
        r#"{"op":"status","lang":123}"#,
        // Malformed `on_endpoint`: missing `endpoint` or wrong `op` tag.
        r#"{"op":"on_endpoint","request":{"op":"tap","x":1,"y":1}}"#,
        r#"{"op":"bogus","endpoint":"boot:5","request":{"op":"tap","x":1,"y":1}}"#,
        // Non-object JSON or truncated JSON.
        r#"[1,2,3]"#,
        r#"{"#,
    ] {
        assert!(bad.parse::<RequestEnvelope>().is_err(), "expected error for `{bad}`");
    }

    // Unrecognized language strings and explicit null still fall back to Chinese (kills A6).
    for fallback_zh in [r#"{"op":"status"}"#, r#"{"op":"status","lang":"klingon"}"#, r#"{"op":"status","lang":null}"#] {
        let env: RequestEnvelope = fallback_zh.parse().unwrap_or_else(|e| panic!("{fallback_zh}: {e}"));
        assert_eq!(env.meta.lang, None, "{fallback_zh}");
        assert_eq!(env.meta.resolved_lang(), Lang::Zh, "{fallback_zh}");
    }

    // Explicit `zh` / `en` (and locale aliases accepted by `ictl_l10n::parse`) decode cleanly.
    let en: RequestEnvelope = r#"{"op":"status","lang":"en_US"}"#.parse().unwrap();
    assert_eq!(en.meta.lang, Some(Lang::En));
    assert_eq!(en.meta.resolved_lang(), Lang::En);
}

/// Verifies none of the 52 `Request` variants has a field name colliding with any of the 9 flat `RequestMeta` keys,
/// and that every variant round-trips cleanly through `RequestEnvelope` with all metadata fields populated.
#[test]
fn all_request_variants_round_trip_through_envelope_with_all_meta_fields() {
    use ictl_l10n::Lang;

    let full_meta = RequestMeta {
        cancel_on_close: true,
        expect_udid: Some("00008130-00000000000000AA".into()),
        expect_view: Some("v:430x932:0".into()),
        expect_app: Some("com.apple.Preferences".into()),
        expect_screen_gen: None,
        control_mode: None,
        lang: Some(Lang::En),
        task: Some("tok-all".into()),
        task_step: Some(99),
        background: true,
        watched: true,
        low_bandwidth: true,
    };

    let cases = all_request_variant_samples();
    assert_eq!(cases.len(), 63);

    for req in cases {
        let env = RequestEnvelope::new(req.clone(), full_meta.clone());
        let line = env.to_json_line().unwrap();
        let decoded = RequestEnvelope::from_slice(line.as_bytes()).unwrap();
        assert_eq!(decoded, env, "envelope round-trip mismatch for {req:?}: {line}");
        let (old_req, old_ep, old_meta, _) = legacy_main_parse_request(line.as_bytes()).unwrap();
        assert_eq!(old_req, req, "legacy parse mismatch for {req:?}: {line}");
        assert_eq!(old_ep, None);
        assert_eq!(old_meta, full_meta);
    }
}

/// Clients outside this repository write this by hand: the modifiers are optional, and left out when there are none
#[test]
fn keys_keep_their_wire_shape() {
    let wire = r#"{"op":"keys","keys":[{"key":4,"modifiers":[225,227]},{"key":42}]}"#;
    let req: Request = serde_json::from_str(wire).unwrap();
    let chord = |key, modifiers: &[u64]| KeyChord { key, modifiers: modifiers.to_vec() };
    assert_eq!(req, Request::Keys { keys: vec![chord(4, &[225, 227]), chord(42, &[])] });
    assert_eq!(serde_json::to_string(&req).unwrap(), wire);
}

#[test]
fn scoped_requests_refuse_legacy_daemons_and_preserve_endpoint() {
    let selector = ElementSelector { within_kind: Some("Alert".into()), ..Default::default() };
    let text = "Delete".to_owned();
    for req in [
        Request::TapElement {
            text: text.clone(),
            index: 0,
            max_age_ms: 0,
            scroll: None,
            selector: selector.clone(),
            method: TapMethod::Auto,
        },
        Request::WaitFor { text: text.clone(), timeout_ms: 10, selector: selector.clone() },
        Request::WaitForDisappearance { text, timeout_ms: 10, selector },
    ] {
        for ep in [None, Some("phone".to_owned())] {
            let env =
                RequestEnvelope::on_endpoint(req.clone(), ep, RequestMeta { watched: true, ..Default::default() });
            let wire = env.to_json_line().unwrap();
            assert!(legacy_main_parse_request(wire.as_bytes()).is_err());
            assert_eq!(RequestEnvelope::from_slice(wire.as_bytes()).unwrap(), env);
        }
    }
    let blank = Request::WaitFor {
        text: "Save".into(),
        timeout_ms: 10,
        selector: ElementSelector { within: Some("  ".into()), ..Default::default() },
    };
    assert!(blank.check_required_text().is_err());
    for bad in [r#"{"within":null}"#, r#"{"within_kind":"  "}"#, r#"{"within":123}"#] {
        assert!(serde_json::from_str::<ElementSelector>(bad).is_err());
    }
    assert!(RequestEnvelope::from_slice(br#"{"op":"scoped","request":{"op":"status"}}"#).is_err());
}

#[test]
fn screen_guarded_envelope_roundtrips_without_duplicate_keys_and_rejects_invalid() {
    let req = Request::Tap { x: 10.0, y: 20.0, count: 1 };
    let env = RequestEnvelope::on_endpoint(
        req.clone(),
        Some("usb:1".into()),
        RequestMeta { expect_screen_gen: Some(7), expect_udid: Some("U1".into()), ..Default::default() },
    );
    let wire = env.to_json_value().unwrap();
    assert_eq!(wire["op"], SCREEN_GUARDED);
    assert_eq!(wire["endpoint"], "usb:1");
    assert_eq!(wire["screen_gen"], 7);
    assert_eq!(wire["request"]["op"], "tap");
    assert!(
        wire.get(EXPECT_SCREEN_GEN).is_none(),
        "top-level expect_screen_gen must not be duplicated alongside ScreenGuarded: {wire}"
    );
    let decoded: RequestEnvelope = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded, env);

    // Scoped selector + expect_screen_gen encodes under ScreenGuarded (older daemons still reject it cleanly).
    let scoped = Request::TapElement {
        text: "Delete".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector { within: Some("Row 1".into()), ..Default::default() },
        method: TapMethod::Auto,
    };
    let scoped_env = RequestEnvelope::on_endpoint(
        scoped,
        Some("usb:2".into()),
        RequestMeta { expect_screen_gen: Some(12), ..Default::default() },
    );
    let scoped_wire = scoped_env.to_json_value().unwrap();
    assert_eq!(scoped_wire["op"], SCREEN_GUARDED);
    assert_eq!(scoped_wire["screen_gen"], 12);
    assert_eq!(scoped_wire["request"]["op"], "tap_element");
    assert_eq!(scoped_wire["request"]["selector"]["within"], "Row 1");
    assert!(scoped_wire.get(EXPECT_SCREEN_GEN).is_none());
    let decoded_scoped: RequestEnvelope = serde_json::from_value(scoped_wire).unwrap();
    assert_eq!(decoded_scoped, scoped_env);

    // Direct flat top-level expect_screen_gen is also accepted if >= 1.
    let flat: RequestEnvelope = serde_json::from_str(r#"{"op":"tap","x":1.0,"y":2.0,"expect_screen_gen":4}"#).unwrap();
    assert_eq!(flat.meta.expect_screen_gen, Some(4));

    // Reject zero or conflicting screen_gen values.
    for bad in [
        r#"{"op":"screen_guarded","screen_gen":0,"request":{"op":"tap","x":1.0,"y":2.0}}"#,
        r#"{"op":"screen_guarded","screen_gen":5,"expect_screen_gen":6,"request":{"op":"tap","x":1.0,"y":2.0}}"#,
        r#"{"op":"tap","x":1.0,"y":2.0,"expect_screen_gen":0}"#,
    ] {
        assert!(RequestEnvelope::from_slice(bad.as_bytes()).is_err(), "expected rejection for {bad}");
    }
}

#[test]
fn screen_gen_and_stale_screen_response_helpers_and_wire_compat() {
    assert!(Request::TapSequence { points: vec![(1.0, 2.0)] }.reports_delivery());

    // Outcome::default() stays empty JSON object on wire.
    assert_eq!(serde_json::to_string(&Outcome::default()).unwrap(), "{}");

    let text = Response::text("ok").with_screen_gen(11);
    assert_eq!(text.screen_gen(), Some(11));
    assert!(!text.is_stale_screen());
    let text_wire = serde_json::to_value(&text).unwrap();
    assert_eq!(text_wire["outcome"]["screen_gen"], 11);
    assert_eq!(serde_json::from_value::<Response>(text_wire).unwrap(), text);

    let img = Response::image("AA==".into(), "cap".into(), None).with_screen_gen(12);
    assert_eq!(img.screen_gen(), Some(12));
    assert!(!img.is_stale_screen());
    let img_wire = serde_json::to_value(&img).unwrap();
    assert_eq!(img_wire["screen_gen"], 12);
    assert_eq!(serde_json::from_value::<Response>(img_wire).unwrap(), img);

    // Image without screen_gen omits the key.
    let plain_img_wire = serde_json::to_value(Response::image("AA==".into(), "cap".into(), None)).unwrap();
    assert!(plain_img_wire.get("screen_gen").is_none());

    let stale = Response::error("changed").with_stale_screen(15);
    assert!(stale.is_stale_screen());
    assert_eq!(stale.screen_gen(), Some(15));
    assert_eq!(stale.delivery(&Request::Tap { x: 1.0, y: 2.0, count: 1 }), Delivery::NotSent);
    assert_eq!(stale.failure_stage(), Some(FailureStage::Preflight));
    let stale_wire = serde_json::to_value(&stale).unwrap();
    assert_eq!(stale_wire["failure"]["stale_screen"], true);
    assert_eq!(stale_wire["failure"]["screen_gen"], 15);
    assert_eq!(serde_json::from_value::<Response>(stale_wire).unwrap(), stale);

    // Plain ActionFailure omits stale_screen and screen_gen for wire compatibility.
    let plain_err = Response::error("fail").with_failure(Delivery::NotSent, FailureStage::Preflight);
    let plain_wire = serde_json::to_value(&plain_err).unwrap();
    assert!(plain_wire["failure"].get("stale_screen").is_none());
    assert!(plain_wire["failure"].get("screen_gen").is_none());
    assert!(!plain_err.is_stale_screen());
    assert_eq!(plain_err.screen_gen(), None);

    // Kills M04: `with_failure(NotSent, Preflight)` preserves an already-set `stale_screen` + `screen_gen`,
    // whereas any other `(delivery, stage)` pair clears them.
    let preserved =
        Response::error("stale").with_stale_screen(7).with_failure(Delivery::NotSent, FailureStage::Preflight);
    assert!(preserved.is_stale_screen());
    assert_eq!(preserved.screen_gen(), Some(7));
    assert_eq!(preserved.delivery(&Request::Tap { x: 1.0, y: 2.0, count: 1 }), Delivery::NotSent);
    assert_eq!(preserved.failure_stage(), Some(FailureStage::Preflight));

    let cleared_send =
        Response::error("stale").with_stale_screen(7).with_failure(Delivery::Unknown, FailureStage::Send);
    assert!(!cleared_send.is_stale_screen());
    assert_eq!(cleared_send.screen_gen(), None);
    assert_eq!(cleared_send.delivery(&Request::Tap { x: 1.0, y: 2.0, count: 1 }), Delivery::Unknown);
    assert_eq!(cleared_send.failure_stage(), Some(FailureStage::Send));

    let cleared_connect =
        Response::error("stale").with_stale_screen(7).with_failure(Delivery::NotSent, FailureStage::Connect);
    assert!(!cleared_connect.is_stale_screen());
    assert_eq!(cleared_connect.screen_gen(), None);
    assert_eq!(cleared_connect.failure_stage(), Some(FailureStage::Connect));
}

#[test]
fn query_element_wire_envelope_validation_and_classification() {
    // 1. Minimal QueryElement omits zero/empty default fields and keeps Response < 128 bytes.
    assert!(std::mem::size_of::<Response>() < 128, "Response grew to {}", std::mem::size_of::<Response>());
    let plain =
        Request::QueryElement { text: "Next".into(), index: 0, max_age_ms: 0, selector: ElementSelector::default() };
    assert!(!plain.is_device_action());
    assert!(!plain.reports_delivery());
    plain.check_required_text().unwrap();
    let plain_wire = serde_json::to_string(&plain).unwrap();
    assert_eq!(plain_wire, r#"{"op":"query_element","text":"Next"}"#);
    assert_eq!(serde_json::from_str::<Request>(&plain_wire).unwrap(), plain);

    // 2. Empty/whitespace text without kind/id is rejected; kind or id alone is accepted.
    for bad in [
        Request::QueryElement { text: String::new(), index: 0, max_age_ms: 0, selector: ElementSelector::default() },
        Request::QueryElement { text: "   ".into(), index: 0, max_age_ms: 0, selector: ElementSelector::default() },
        Request::QueryElement {
            text: "  ".into(),
            index: 0,
            max_age_ms: 0,
            selector: ElementSelector { kind: Some("   ".into()), ..Default::default() },
        },
        Request::QueryElement {
            text: "OK".into(),
            index: 0,
            max_age_ms: 0,
            selector: ElementSelector { within: Some("   ".into()), ..Default::default() },
        },
    ] {
        assert!(bad.check_required_text().is_err(), "must reject {bad:?}");
    }
    for ok in [
        Request::QueryElement {
            text: String::new(),
            index: 0,
            max_age_ms: 0,
            selector: ElementSelector { kind: Some("TextField".into()), ..Default::default() },
        },
        Request::QueryElement {
            text: String::new(),
            index: 2,
            max_age_ms: 10_000,
            selector: ElementSelector { id: Some("order_id".into()), ..Default::default() },
        },
    ] {
        ok.check_required_text().unwrap();
        let w = serde_json::to_string(&ok).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&w).unwrap(), ok);
    }

    // 3. Scoped QueryElement wraps in `scoped`; adding `expect_screen_gen` wraps in `screen_guarded`.
    let scoped = Request::QueryElement {
        text: "Delete".into(),
        index: 0,
        max_age_ms: 0,
        selector: ElementSelector { within: Some("Alice".into()), ..Default::default() },
    };
    let scoped_env = RequestEnvelope::on_endpoint(scoped.clone(), Some("usb:1".into()), RequestMeta::default());
    let scoped_val = scoped_env.to_json_value().unwrap();
    assert_eq!(scoped_val["op"], "scoped");
    assert_eq!(scoped_val["endpoint"], "usb:1");
    assert_eq!(scoped_val["request"]["op"], "query_element");
    assert_eq!(scoped_val["request"]["within"], "Alice");
    assert_eq!(serde_json::from_value::<RequestEnvelope>(scoped_val).unwrap(), scoped_env);

    let guarded_env = RequestEnvelope::on_endpoint(
        scoped,
        Some("usb:1".into()),
        RequestMeta { expect_screen_gen: Some(9), ..Default::default() },
    );
    let guarded_val = guarded_env.to_json_value().unwrap();
    assert_eq!(guarded_val["op"], SCREEN_GUARDED);
    assert_eq!(guarded_val["screen_gen"], 9);
    assert_eq!(guarded_val["request"]["op"], "query_element");
    assert_eq!(serde_json::from_value::<RequestEnvelope>(guarded_val).unwrap(), guarded_env);
}

#[test]
fn pinch_tap_method_envelope_and_afc_wire_contracts() {
    // 0. Response size stays strictly < 128 bytes.
    assert!(std::mem::size_of::<Response>() < 128, "Response grew to {}", std::mem::size_of::<Response>());

    // 1. TapElement(method=Auto) keeps legacy wire shape; method=Ax/Hid ALWAYS wraps in `tap_method` even when
    //    combined with `within` scope and/or `expect_screen_gen`, so older daemons fail closed at parse time.
    for method in [TapMethod::Ax, TapMethod::Hid] {
        for with_scope in [false, true] {
            for expect_sg in [None, Some(7u64)] {
                let req = Request::TapElement {
                    text: "Alarm".into(),
                    index: 0,
                    max_age_ms: 0,
                    scroll: None,
                    selector: ElementSelector { within: with_scope.then(|| "TabBar".into()), ..Default::default() },
                    method,
                };
                let env = RequestEnvelope::on_endpoint(
                    req,
                    Some("usb:3".into()),
                    RequestMeta { expect_screen_gen: expect_sg, watched: true, ..Default::default() },
                );
                let val = env.to_json_value().unwrap();
                assert_eq!(val["op"], TAP_METHOD_GUARDED, "non-auto method must use tap_method envelope: {val}");
                assert_eq!(val["endpoint"], "usb:3");
                assert_eq!(val["request"]["op"], "tap_element");
                assert_eq!(val["request"]["method"], if method == TapMethod::Ax { "ax" } else { "hid" });
                assert!(val.get(EXPECT_SCREEN_GEN).is_none(), "no top-level duplicate expect_screen_gen: {val}");
                match expect_sg {
                    Some(sg) => assert_eq!(val["screen_gen"], sg),
                    None => assert!(val.get("screen_gen").is_none()),
                }
                let wire = env.to_json_line().unwrap();
                assert!(legacy_main_parse_request(wire.as_bytes()).is_err(), "older daemon must reject {wire}");
                assert_eq!(RequestEnvelope::from_slice(wire.as_bytes()).unwrap(), env);
            }
        }
    }

    // Invalid `tap_method` envelopes are rejected at decode time.
    for bad in [
        r#"{"op":"tap_method","request":{"op":"status"}}"#,
        r#"{"op":"tap_method","request":{"op":"tap_element","text":"OK","index":0,"max_age_ms":0}}"#,
        r#"{"op":"tap_method","screen_gen":0,"request":{"op":"tap_element","text":"OK","index":0,"max_age_ms":0,"method":"ax"}}"#,
        r#"{"op":"tap_method","screen_gen":5,"expect_screen_gen":6,"request":{"op":"tap_element","text":"OK","index":0,"max_age_ms":0,"method":"ax"}}"#,
    ] {
        assert!(RequestEnvelope::from_slice(bad.as_bytes()).is_err(), "must reject invalid tap_method: {bad}");
    }

    // 2. Request::Pinch classification, validation, and rotation_deg=0 wire omission.
    let pinch_plain = Request::Pinch { x: 200.0, y: 400.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 350 };
    assert!(pinch_plain.is_device_action());
    assert!(pinch_plain.reports_delivery());
    pinch_plain.check_required_text().unwrap();
    let p_wire = serde_json::to_string(&pinch_plain).unwrap();
    assert!(!p_wire.contains("rotation_deg"), "zero rotation_deg must be omitted: {p_wire}");
    assert_eq!(serde_json::from_str::<Request>(&p_wire).unwrap(), pinch_plain);

    for bad_pinch in [
        Request::Pinch { x: 200.0, y: 400.0, scale: 1.0, rotation_deg: 0.0, duration_ms: 350 },
        Request::Pinch { x: f64::NAN, y: 400.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 350 },
        Request::Pinch { x: 200.0, y: 400.0, scale: 0.05, rotation_deg: 0.0, duration_ms: 350 },
        Request::Pinch { x: 200.0, y: 400.0, scale: 2.0, rotation_deg: 400.0, duration_ms: 350 },
        Request::Pinch { x: 200.0, y: 400.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 50 },
    ] {
        assert!(bad_pinch.check_required_text().is_err(), "must reject invalid pinch: {bad_pinch:?}");
    }

    // 3. AFC pull/push classification, timeout, and validation.
    let pull = Request::AfcPull { remote_path: "/Downloads/a.bin".into(), local_rel_path: None };
    let push = Request::AfcPush { local_rel_path: "a.bin".into(), remote_path: "/Downloads/a.bin".into() };
    assert!(!pull.is_device_action());
    assert!(push.is_device_action());
    assert_eq!(pull.client_timeout(std::time::Duration::from_secs(30)), std::time::Duration::from_secs(15 * 60));
    assert_eq!(push.client_timeout(std::time::Duration::from_secs(30)), std::time::Duration::from_secs(15 * 60));
    pull.check_required_text().unwrap();
    push.check_required_text().unwrap();
    assert!(Request::AfcPull { remote_path: "  ".into(), local_rel_path: None }.check_required_text().is_err());
    assert!(Request::AfcPull { remote_path: "/a\0b".into(), local_rel_path: None }.check_required_text().is_err());
    assert!(
        Request::AfcPush { local_rel_path: "".into(), remote_path: "/Downloads/a".into() }
            .check_required_text()
            .is_err()
    );
}

/// g4.8: button names and gesture durations live in the shared preflight, so the daemon and the MCP batch preflight
/// refuse the same requests
#[test]
fn button_names_and_gesture_durations_are_checked_shared() {
    let swipe = |seconds: f64, hold: f64| Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds, hold };
    swipe(0.3, 0.0).check_required_text().unwrap();
    swipe(4.0, MAX_GESTURE_SECONDS - 4.0).check_required_text().unwrap();
    for bad in [swipe(-0.1, 0.0), swipe(0.5, -1.0), swipe(MAX_GESTURE_SECONDS, 1.0), swipe(0.3, f64::NAN)] {
        assert!(bad.check_required_text().is_err(), "must reject {bad:?}");
    }
    assert!(Request::LongPress { x: 1.0, y: 2.0, seconds: 1.0 }.check_required_text().is_ok());
    assert!(Request::LongPress { x: 1.0, y: 2.0, seconds: MAX_GESTURE_SECONDS + 0.5 }.check_required_text().is_err());
    for button in ["home", "lock", "volume_up", "volume-up", "volume_down", "volume-down"] {
        assert!(Request::PressButton { button: button.into() }.check_required_text().is_ok(), "{button}");
    }
    assert!(Request::PressButton { button: "hom".into() }.check_required_text().is_err());
}

#[test]
fn sparse_tree_wire_compat_and_zero_size_growth() {
    // 1. Memory layout zero-growth assertions: `sparse_tree: Option<bool>` packs into the existing
    //    `Option<bool>` alignment slot alongside `truncated` and `incomplete`, adding 0 bytes to `Data` and `Response`.
    assert!(std::mem::size_of::<Data>() <= 72, "Data grew to {}", std::mem::size_of::<Data>());
    assert!(std::mem::size_of::<Response>() < 128, "Response grew to {}", std::mem::size_of::<Response>());
    assert!(
        std::mem::size_of::<Response>() <= 120,
        "Response exceeded baseline 120 bytes: {}",
        std::mem::size_of::<Response>()
    );

    // 2. `sparse_tree: None` and `Some(false)` MUST both omit `"sparse_tree"` from the wire JSON.
    for val in [None, Some(false)] {
        let wire = serde_json::to_value(Data::Elements {
            elements: Vec::new(),
            matched_count: Some(0),
            truncated: Some(false),
            incomplete: None,
            incomplete_reason: None,
            sparse_tree: val,
        })
        .unwrap();
        assert!(wire.get("sparse_tree").is_none(), "sparse_tree={val:?} must be omitted on wire: {wire}");
    }

    // 3. `sparse_tree: Some(true)` serializes `"sparse_tree": true` and round-trips losslessly.
    let sparse = Data::Elements {
        elements: Vec::new(),
        matched_count: Some(0),
        truncated: Some(false),
        incomplete: None,
        incomplete_reason: None,
        sparse_tree: Some(true),
    };
    let wire = serde_json::to_value(&sparse).unwrap();
    assert_eq!(wire["sparse_tree"], true);
    assert_eq!(serde_json::from_value::<Data>(wire).unwrap(), sparse);

    // 4. Deserializing legacy JSON (absent) or explicit `"sparse_tree": false` normalizes to `None`.
    for raw in [r#"{"type":"elements","elements":[]}"#, r#"{"type":"elements","elements":[],"sparse_tree":false}"#] {
        let parsed: Data = serde_json::from_str(raw).unwrap();
        assert_eq!(
            parsed,
            Data::Elements {
                elements: Vec::new(),
                matched_count: None,
                truncated: None,
                incomplete: None,
                incomplete_reason: None,
                sparse_tree: None,
            },
            "raw={raw}"
        );
    }
}
