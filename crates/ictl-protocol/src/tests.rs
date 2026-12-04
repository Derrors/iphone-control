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
    let dir = std::env::temp_dir().join(format!("ictl-connect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("ctl.sock");
    let t = std::time::Instant::now();
    assert_eq!(connect(&socket).await.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert!(t.elapsed() < std::time::Duration::from_millis(100), "not running: at once");

    std::fs::write(stopping_marker(&socket), b"").unwrap();
    let up = {
        let socket = socket.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            let l = tokio::net::UnixListener::bind(&socket).unwrap();
            let _ = std::fs::remove_file(stopping_marker(&socket));
            l.accept().await.unwrap()
        })
    };
    let t = std::time::Instant::now();
    connect(&socket).await.expect("connects once it is back");
    assert!(t.elapsed() >= std::time::Duration::from_millis(600));
    up.await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn requests_round_trip_as_tagged_json() {
    let r = Request::TapElement {
        text: "x".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector::default(),
    };
    // without a scroll search or selector the request is what it always was on the wire
    assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"op":"tap_element","text":"x","index":0,"max_age_ms":0}"#);
    let r = Request::TapElement {
        text: "x".into(),
        index: 0,
        max_age_ms: 0,
        scroll: Some(ScrollSearch { down: true, max: 8 }),
        selector: ElementSelector { kind: Some("Button".into()), id: Some("ok-btn".into()), mode: MatchMode::Exact },
    };
    assert_eq!(serde_json::from_str::<Request>(&serde_json::to_string(&r).unwrap()).unwrap(), r);
    // empty text is allowed when kind or id is provided, and rejected when both are absent
    let id_only = Request::WaitFor {
        text: String::new(),
        timeout_ms: 5000,
        selector: ElementSelector { id: Some("done".into()), ..Default::default() },
    };
    assert!(id_only.check_required_text().is_ok());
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
    })
    .unwrap();
    assert_eq!(v["elements"][0]["type"], "Button", "the page reads `type`");
    assert!(v.get("incomplete").is_none(), "complete trees omit incomplete metadata");
    let inc = serde_json::to_value(Data::Elements {
        elements: vec![el],
        matched_count: Some(1),
        truncated: Some(false),
        incomplete: Some(true),
        incomplete_reason: Some("element_limit".into()),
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
    let fresh = Request::Screenshot { region: None, max_age_ms: 0 };
    let wire = serde_json::to_string(&fresh).unwrap();
    assert_eq!(wire, r#"{"op":"screenshot","region":null}"#, "zero max_age_ms stays wire-identical for older daemons");
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), fresh);
    let cached = Request::Screenshot { region: Some((0.0, 10.0, 100.0, 200.0)), max_age_ms: 1500 };
    let wire = serde_json::to_string(&cached).unwrap();
    assert!(wire.contains(r#""max_age_ms":1500"#), "{wire}");
    assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), cached);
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
