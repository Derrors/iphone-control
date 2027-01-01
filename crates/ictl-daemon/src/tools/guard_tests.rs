//! The app guard of `iphone_batch(stop_on_app_change)` and the tap mark of `iphone_screenshot(mark_last_tap)`, driven
//! through [`Daemon::handle`] against a pretend WDA

use super::*;
use crate::core::CallCtx;
use crate::protocol::{Outcome, Request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const UDID: &str = "00008020-00CC00CC00CC00CC";
const SETTINGS: &str = "com.apple.Preferences";
const SAFARI: &str = "com.apple.mobilesafari";
const PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="A" x="0" y="0" width="430" height="932"><XCUIElementTypeButton type="XCUIElementTypeButton" label="Go" x="20" y="100" width="100" height="44"/></XCUIElementTypeApplication>"#;

struct Screen {
    front: String,
    /// Optional override for `GET /source` XML (defaults to `PAGE` when `None`).
    page: Option<String>,
    /// `/wda/locked` reply.
    locked: bool,
    /// `/rotation`'s z
    rotation: f64,
    /// Ending an app: how many more reads still name it (`None`: it never leaves the front)
    quit_lag: Option<usize>,
    /// Reads left until the home screen shows
    leaving: Option<usize>,
    /// Paths that act on the phone, in order
    acted: Vec<String>,
    /// When set, the next `POST .../actions` replaces `page` with this XML (simulates dismissing a banner).
    page_after_actions: Option<String>,
    /// When set, the next `POST .../actions` switches `front` to this bundle ID (simulates app switch on dismiss).
    front_after_actions: Option<String>,
    /// Fault-injection toggles for fail-closed guard testing (`1E` Round-2).
    fail_source: bool,
    fail_locked: bool,
    fail_active_app: bool,
    fail_active_app_after_actions: bool,
    source_calls: usize,
    screenshot_calls: usize,
    /// Optional artificial delay for `GET /source` (observe stage testing).
    source_delay: Duration,
    /// Optional artificial delay for `POST .../actions` (tap dispatch stage testing).
    actions_delay: Duration,
    /// Optional keyboard / focused-field mock state for `iphone_fill_secret` (`1C`) E2E tests.
    keyboard_shown: bool,
    focused_id: Option<String>,
    focused_type: Option<String>,
    focused_enabled: bool,
    focused_placeholder: String,
    focused_rect: Option<(f64, f64, f64, f64)>,
    keys_received: Vec<String>,
    value_reads: usize,
    fail_keys_echo: Option<String>,
}

struct Phone {
    d: crate::core::tests::TestDaemon,
    screen: Arc<std::sync::Mutex<Screen>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Phone {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn answer(
    screen: &std::sync::Mutex<Screen>,
    png: &str,
    method: &str,
    path: &str,
    req_body: &str,
) -> (u16, serde_json::Value) {
    use serde_json::json;
    let mut s = screen.lock().unwrap();
    let ends = |p: &str| path.ends_with(p);
    if method == "POST" && path != "/session" {
        s.acted.push(path.rsplit('/').next().unwrap_or_default().to_owned());
        if ends("/actions") {
            if let Some(next_page) = s.page_after_actions.take() {
                s.page = Some(next_page);
            }
            if let Some(next_front) = s.front_after_actions.take() {
                s.front = next_front;
            }
            if s.fail_active_app_after_actions {
                s.fail_active_app_after_actions = false;
                s.fail_active_app = true;
            }
        }
    }
    let value = if path == "/status" {
        return (200, json!({"value": {"ready": true}, "sessionId": "s"}));
    } else if path == "/session" {
        json!({"sessionId": "s"})
    } else if ends("/wda/locked") {
        if s.fail_locked {
            return (500, json!({"value": {"error": "unknown error", "message": "locked check failed"}}));
        }
        json!(s.locked)
    } else if ends("/elements") && req_body.contains("XCUIElementTypeKeyboard") {
        if s.keyboard_shown { json!([{"ELEMENT": "kb-1"}]) } else { json!([]) }
    } else if ends("/element/active") {
        match &s.focused_id {
            Some(id) => json!({"ELEMENT": id}),
            None => return (404, json!({"value": {"error": "no such element", "message": "no active element"}})),
        }
    } else if path.contains("/element/") && path.contains("/attribute/") {
        let attr = path.rsplit('/').next().unwrap_or_default();
        match attr {
            "type" => json!(s.focused_type.clone().unwrap_or_default()),
            "placeholderValue" => json!(s.focused_placeholder.clone()),
            "enabled" => json!(if s.focused_enabled { "true" } else { "false" }),
            "rect" => match s.focused_rect {
                Some((x, y, width, height)) => json!({"x": x, "y": y, "width": width, "height": height}),
                None => json!(null),
            },
            "value" => {
                s.value_reads += 1;
                json!("")
            }
            _ => json!(null),
        }
    } else if ends("/wda/keys") {
        let typed = serde_json::from_str::<serde_json::Value>(req_body)
            .ok()
            .and_then(|v| {
                v.get("value")?.as_array().map(|arr| arr.iter().filter_map(|c| c.as_str()).collect::<String>())
            })
            .unwrap_or_default();
        if let Some(prefix) = s.fail_keys_echo.take() {
            return (500, json!({"value": {"error": "unknown error", "message": format!("{prefix}: {typed}")}}));
        }
        s.keys_received.push(typed);
        json!(null)
    } else if ends("/wda/screen") {
        json!({"screenSize": {"width": 430, "height": 932}})
    } else if ends("/rotation") {
        json!({"z": s.rotation})
    } else if ends("/screenshot") {
        s.screenshot_calls += 1;
        json!(png)
    } else if path.starts_with("/source") {
        s.source_calls += 1;
        if s.fail_source {
            return (500, json!({"value": {"error": "unknown error", "message": "source failed"}}));
        }
        json!(s.page.as_deref().unwrap_or(PAGE))
    } else if ends("/wda/activeAppInfo") {
        if s.fail_active_app {
            return (500, json!({"value": {"error": "unknown error", "message": "activeAppInfo failed"}}));
        }
        match s.leaving {
            Some(0) => {
                s.leaving = None;
                s.front = SPRINGBOARD.into();
            }
            Some(n) => s.leaving = Some(n - 1),
            None => {}
        }
        json!({"bundleId": s.front})
    } else if ends("/wda/apps/terminate") {
        s.leaving = s.quit_lag;
        json!(true)
    } else if ends("/wda/performIoHidEvent") {
        s.front = SPRINGBOARD.into();
        json!(null)
    } else if ends("/alert/text") {
        return (404, json!({"value": {"error": "no such alert", "message": "no alert"}}));
    } else {
        json!(null)
    };
    (200, json!({"value": value}))
}

async fn phone(name: &str) -> Phone {
    phone_with_cfg(name, |_| {}).await
}

async fn phone_with_cfg(name: &str, f: impl FnOnce(&mut crate::config::Config)) -> Phone {
    let png =
        base64::engine::general_purpose::STANDARD.encode(imaging::solid_png_for_test(430, 932, [40, 80, 120, 255]));
    let screen = Arc::new(std::sync::Mutex::new(Screen {
        front: SETTINGS.into(),
        page: None,
        locked: false,
        rotation: 0.0,
        quit_lag: Some(0),
        leaving: None,
        acted: Vec::new(),
        page_after_actions: None,
        front_after_actions: None,
        fail_source: false,
        fail_locked: false,
        fail_active_app: false,
        fail_active_app_after_actions: false,
        source_calls: 0,
        screenshot_calls: 0,
        source_delay: Duration::ZERO,
        actions_delay: Duration::ZERO,
        keyboard_shown: false,
        focused_id: None,
        focused_type: None,
        focused_enabled: true,
        focused_placeholder: String::new(),
        focused_rect: None,
        keys_received: Vec::new(),
        value_reads: 0,
        fail_keys_echo: None,
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = Arc::clone(&screen);
    let server = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let (screen, png) = (Arc::clone(&served), png.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let head_end = loop {
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        match s.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let body = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, v)| v.trim().parse::<usize>().unwrap());
                    while buf.len() < head_end + body {
                        match s.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let req_body = String::from_utf8_lossy(&buf[head_end..head_end + body]).into_owned();
                    buf.drain(..head_end + body);
                    let mut first = head.split_whitespace();
                    let (method, path) = (first.next().unwrap(), first.next().unwrap());
                    let delay = {
                        let s = screen.lock().unwrap();
                        if path.starts_with("/source") {
                            s.source_delay
                        } else if method == "POST" && path.ends_with("/actions") {
                            s.actions_delay
                        } else {
                            Duration::ZERO
                        }
                    };
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let (status, value) = answer(&screen, &png, method, path, &req_body);
                    let value = value.to_string();
                    let http = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{value}",
                        value.len()
                    );
                    if s.write_all(http.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let d = crate::core::tests::test_daemon_with(name, f);
    let (runner, wda, _) =
        ictl_wda::WdaRunner::attach(DeviceTransport::for_test_tcp(addr), Duration::from_secs(2), None).await.unwrap();
    {
        let mut g = d.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: UDID.into(),
            device_id: 9,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.state = crate::protocol::DeviceState::Ready;
        g.session.runner = Some(runner);
        g.session.wda = Some(wda);
    }
    Phone { d, screen, server }
}

impl Phone {
    async fn ask(&self, req: Request, ctx: CallCtx) -> Response {
        // confirmed unlocked, so that no test waits for the lock screen
        self.d.inner.lock().await.cache.unlocked_at = Some(Instant::now());
        let asked = ictl_l10n::scope(ictl_l10n::Lang::En, self.d.handle(req, Instant::now(), ctx));
        tokio::time::timeout(Duration::from_secs(10), asked).await.expect("answered without waiting for anyone")
    }

    async fn done(&self, req: Request) -> Outcome {
        self.done_with(req, CallCtx::default()).await
    }

    async fn done_with(&self, req: Request, ctx: CallCtx) -> Outcome {
        match self.ask(req, ctx).await {
            Response::Text { outcome, .. } => *outcome.expect("an outcome"),
            r => panic!("{r:?}"),
        }
    }

    async fn caption(&self, grid: bool, mark_last_tap: bool) -> String {
        let req = Request::Screenshot { region: None, max_age_ms: 0, grid, mark_last_tap };
        match self.ask(req, CallCtx::default()).await {
            Response::Image { caption, geometry: Some(_), .. } => caption,
            r => panic!("{r:?}"),
        }
    }

    async fn last_tap(&self) -> Option<(f64, f64)> {
        self.d.inner.lock().await.cache.last_tap
    }

    fn turn_to(&self, front: &str) {
        self.screen.lock().unwrap().front = front.into();
    }

    fn acted(&self) -> Vec<String> {
        std::mem::take(&mut self.screen.lock().unwrap().acted)
    }
}

fn expecting(app: &str) -> CallCtx {
    CallCtx { expect_app: Some(app.into()), ..Default::default() }
}

fn tap(x: f64, y: f64) -> Request {
    Request::Tap { x, y, count: 1 }
}

fn assert_app_changed(r: &Response) {
    let not_sent = crate::protocol::ActionFailure::new(Delivery::NotSent, FailureStage::Preflight);
    assert!(
        matches!(r, Response::Error { message, failure: Some(f), .. }
            if *f == not_sent && message.contains(SAFARI) && message.contains(SETTINGS)),
        "{r:?}"
    );
}

#[tokio::test]
async fn every_kind_of_tap_is_marked_and_only_when_asked() {
    let p = phone("mark-taps").await;
    assert!(!p.caption(false, true).await.contains("last tap"), "nothing tapped yet");

    p.done(tap(120.0, 340.0)).await;
    let marked = p.caption(true, true).await;
    assert!(marked.contains("50 pt grid") && marked.contains("last tap (120,340)"), "{marked}");
    let plain = p.caption(false, false).await;
    assert!(!plain.contains("grid") && !plain.contains("last tap"), "{plain}");

    p.done(Request::LongPress { x: 200.0, y: 500.0, seconds: 0.5 }).await;
    assert_eq!(p.last_tap().await, Some((200.0, 500.0)));
    p.done(Request::TapSequence { points: vec![(10.0, 20.0), (88.0, 99.0)] }).await;
    assert_eq!(p.last_tap().await, Some((88.0, 99.0)), "the last of the points");
    let by_name = Request::TapElement {
        text: "Go".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: crate::protocol::ElementSelector::default(),
        method: Default::default(),
    };
    assert!(!p.done(by_name).await.tapped_nothing);
    assert_eq!(p.last_tap().await, Some((70.0, 122.0)), "where the tap by name landed");
}

#[tokio::test]
async fn the_mark_goes_with_the_screen_it_was_made_on() {
    let p = phone("mark-cleared").await;
    let mark = async || p.d.inner.lock().await.cache.last_tap = Some((50.0, 60.0));

    mark().await;
    p.done(Request::PressButton { button: "volume_up".into() }).await;
    assert_eq!(p.last_tap().await, Some((50.0, 60.0)), "a volume key leaves the screen as it is");

    for leaves in [
        Request::PressButton { button: "home".into() },
        Request::Swipe { from: (200.0, 700.0), to: (200.0, 300.0), seconds: 0.2, hold: 0.0 },
        Request::TerminateApp { app: SETTINGS.into() },
    ] {
        mark().await;
        let what = format!("{leaves:?}");
        p.done(leaves).await;
        assert_eq!(p.last_tap().await, None, "{what}");
    }

    // turned meanwhile: the same coordinates are another spot. The screenshot itself finds that out
    p.done(tap(120.0, 340.0)).await;
    assert!(p.caption(false, true).await.contains("last tap (120,340)"));
    p.screen.lock().unwrap().rotation = 90.0;
    assert!(!p.caption(false, true).await.contains("last tap"));
    assert_eq!(p.last_tap().await, None);

    let mut g = p.d.inner.lock().await;
    g.cache.last_tap = Some((50.0, 60.0));
    p.d.locked_now(&mut g).unwrap();
    assert_eq!(g.cache.last_tap, None, "locked");
}

/// Natively a screenshot says nothing about the rotation, so marking asks SpringBoard; when it can't tell, no spot is
/// marked rather than perhaps a wrong one
#[tokio::test]
async fn without_wda_the_rotation_is_asked_for_before_marking() {
    let d = crate::core::tests::test_daemon("mark-native");
    let turned = Arc::new(std::sync::Mutex::new(Some(Rotation::Portrait)));
    let hook = Arc::clone(&turned);
    *d.test_interface_rotation.lock().unwrap() = Some(Arc::new(move || *hook.lock().unwrap()));
    let mut g = d.inner.lock().await;
    g.cache.last_tap = Some((50.0, 60.0));
    assert_eq!(d.tap_to_mark(&mut g, false).await, None, "not asked for");
    assert_eq!(d.tap_to_mark(&mut g, true).await, Some((50.0, 60.0)));
    *turned.lock().unwrap() = None;
    assert_eq!(d.tap_to_mark(&mut g, true).await, None, "unknown");
    *turned.lock().unwrap() = Some(Rotation::UpsideDown);
    assert_eq!(d.tap_to_mark(&mut g, true).await, None, "turned");
    assert_eq!(g.cache.last_tap, None);
}

#[tokio::test]
async fn the_app_in_front_is_answered_as_data_and_an_unknown_one_is_an_error() {
    let p = phone("foreground-app").await;
    for keep_locked in [false, true] {
        let o = p.done(Request::ForegroundApp { keep_locked }).await;
        assert_eq!(o.foreground_app.as_deref(), Some(SETTINGS));
    }
    p.turn_to("");
    let r = p.ask(Request::ForegroundApp { keep_locked: true }, CallCtx::default()).await;
    assert!(matches!(r, Response::Error { .. }), "{r:?}");
}

#[tokio::test]
async fn a_guarded_action_is_not_done_in_another_app() {
    let p = phone("expect-app").await;
    p.done_with(tap(88.0, 99.0), expecting(SETTINGS)).await;
    p.acted();
    p.turn_to(SAFARI);
    let r = p.ask(tap(300.0, 400.0), expecting(SETTINGS)).await;
    assert_app_changed(&r);
    assert_eq!(p.acted(), Vec::<String>::new());
    assert_eq!(p.last_tap().await, Some((88.0, 99.0)), "nothing was tapped");
}

/// The user isn't asked about an app the batch didn't mean to be in: whatever they answer the step isn't done, and a
/// yes would let the task into that app
#[tokio::test]
async fn a_scoped_task_is_told_the_app_changed_without_asking_the_user() {
    let p = phone("expect-app-scoped").await;
    let (task, token) = p.d.tasks.open("x", "test", Some(UDID), vec![SETTINGS.into()], None).unwrap();
    p.turn_to(SAFARI);
    for req in [
        tap(10.0, 20.0),
        Request::LaunchApp { app: "com.example.other".into() },
        Request::OpenUrl { url: "https://example.com".into() },
    ] {
        let r = p.ask(req, CallCtx { task: Some(token.clone()), ..expecting(SETTINGS) }).await;
        assert_app_changed(&r);
    }
    assert_eq!(p.acted(), Vec::<String>::new());
    for app in [SAFARI, "com.example.other"] {
        assert!(!task.within_scope(&ictl_tasks::Target::Foreground(app.into())), "{app} joined the scope");
    }
}

#[tokio::test]
async fn quitting_the_app_in_front_answers_what_came_after_it() {
    let p = phone("quit-foreground").await;
    let quit = |app: &str| Request::TerminateApp { app: app.into() };

    // the phone goes on naming the app for a few reads after it ended
    p.screen.lock().unwrap().quit_lag = Some(3);
    let o = p.done_with(quit(SETTINGS), expecting(SETTINGS)).await;
    assert_eq!((o.foreground_app.as_deref(), o.app_switch_unconfirmed), (Some(SPRINGBOARD), false));

    // one in the background: the app in front stays
    p.turn_to(SETTINGS);
    p.screen.lock().unwrap().quit_lag = None;
    let o = p.done_with(quit(SAFARI), expecting(SETTINGS)).await;
    assert_eq!((o.foreground_app.as_deref(), o.app_switch_unconfirmed), (Some(SETTINGS), false));

    // it never leaves the front: said so, not taken for the app to go on in
    let o = p.done_with(quit(SETTINGS), expecting(SETTINGS)).await;
    assert_eq!((o.foreground_app.as_deref(), o.app_switch_unconfirmed), (None, true));

    // nobody asked: nothing is looked up (only screen_gen is stamped)
    let o = p.done(quit(SETTINGS)).await;
    assert!(o.screen_gen.is_some());
    assert_eq!(Outcome { screen_gen: None, ..o }, Outcome::default());
}

/// Verifies `Request::TapElement` splits element observation (`GET /source`) and tap execution (`POST /actions`)
/// cleanly into `StepTimingsMs.observe` vs `StepTimingsMs.dispatch` on the successful tap path.
#[tokio::test]
async fn tap_element_splits_observe_and_dispatch_step_timings() {
    let p = phone("tap-element-timing-split").await;
    let (task, token) = p.d.tasks.open("tap-split", "test", Some(UDID), Vec::new(), None).unwrap();

    async fn run_tap_step(p: &Phone, token: &str, source_delay: Duration, actions_delay: Duration) -> u64 {
        let token = token.to_owned();
        {
            let mut s = p.screen.lock().unwrap();
            s.source_delay = source_delay;
            s.actions_delay = actions_delay;
        }
        let step_resp = p
            .ask(
                Request::TaskStep {
                    tool: "iphone_tap_element".into(),
                    args: serde_json::json!({"text": "Go"}),
                    steer: true,
                },
                CallCtx { task: Some(token.clone()), ..Default::default() },
            )
            .await;
        let Response::Text { text, .. } = step_resp else { panic!("{step_resp:?}") };
        let step = crate::protocol::TaskStepGo::parse(&text).step;

        let tap_resp = p
            .ask(
                Request::TapElement {
                    text: "Go".into(),
                    index: 0,
                    max_age_ms: 0,
                    scroll: None,
                    selector: Default::default(),
                    method: Default::default(),
                },
                CallCtx { task: Some(token.clone()), task_step: Some(step), ..Default::default() },
            )
            .await;
        assert!(
            matches!(&tap_resp, Response::Text { outcome: Some(o), .. } if !o.tapped_nothing),
            "TapElement must succeed and tap 'Go': {tap_resp:?}"
        );

        let _ = p
            .ask(
                Request::TaskStepDone { step, ok: true, ms: 80, text: "tapped Go".into(), steer: true },
                CallCtx { task: Some(token), ..Default::default() },
            )
            .await;
        step
    }

    // Case A: slow observation (70 ms on `/source`), fast tap dispatch (0 ms on `/actions`).
    let step_a = run_tap_step(&p, &token, Duration::from_millis(70), Duration::ZERO).await;
    // Case B: fast observation (0 ms on `/source`), slow tap dispatch (70 ms on `/actions`).
    let step_b = run_tap_step(&p, &token, Duration::ZERO, Duration::from_millis(70)).await;

    task.end(ictl_tasks::End::Completed, "done");
    let events: Vec<_> = task.subscribe().await.events.into_iter().map(|(_, e)| e).collect();
    let report = ictl_tasks::replay::TaskReplayReport::from_events(&events, None).unwrap();

    let tm_a = report.steps.iter().find(|s| s.id == step_a).unwrap().timings_ms.expect("step A timings");
    assert!(
        tm_a.observe >= 50 && tm_a.observe > tm_a.dispatch + 30 && tm_a.settle == 0,
        "slow /source must land in observe, not dispatch: {tm_a:?}"
    );

    let tm_b = report.steps.iter().find(|s| s.id == step_b).unwrap().timings_ms.expect("step B timings");
    assert!(
        tm_b.dispatch >= 50 && tm_b.dispatch > tm_b.observe + 30 && tm_b.settle == 0,
        "slow /actions must land in dispatch, not observe: {tm_b:?}"
    );
}

#[tokio::test]
async fn screen_gen_bumps_on_mutations_skips_not_sent_and_blocks_stale_requests() {
    let p = phone("screen-gen-lifecycle").await;

    // 1. Observations return current screen_gen without advancing it (including Screenshot -> Response::Image).
    let list_r = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx::default(),
        )
        .await;
    let g1 = list_r.screen_gen().expect("ListElements must report screen_gen");
    assert!(g1 >= 1);

    let shot_r = p
        .ask(Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false }, CallCtx::default())
        .await;
    assert_eq!(shot_r.screen_gen(), Some(g1), "Screenshot must return unchanged screen_gen: {shot_r:?}");

    // 2. Non-mutating / NotSent actions (tapped_nothing, empty TypeText submit=false) must NOT bump screen_gen.
    let miss_r = p
        .ask(
            Request::TapElement {
                text: "DoesNotExist".into(),
                index: 0,
                max_age_ms: 0,
                scroll: None,
                selector: Default::default(),
                method: Default::default(),
            },
            CallCtx::default(),
        )
        .await;
    assert_eq!(miss_r.screen_gen(), Some(g1), "tapped_nothing must not bump screen_gen: {miss_r:?}");

    let empty_type = p.ask(Request::TypeText { text: String::new(), submit: false }, CallCtx::default()).await;
    assert_eq!(
        empty_type.delivery(&Request::TypeText { text: String::new(), submit: false }),
        Delivery::NotSent,
        "NotSent TypeText must report Delivery::NotSent: {empty_type:?}"
    );
    assert_eq!(p.d.inner.lock().await.screen_gen, g1, "NotSent TypeText must not bump screen_gen");

    // 3. Matching expect_screen_gen succeeds and bumps screen_gen.
    let ok_tap = p.ask(tap(50.0, 120.0), CallCtx { expect_screen_gen: Some(g1), ..Default::default() }).await;
    let g2 = ok_tap.screen_gen().expect("mutating Tap must return bumped screen_gen");
    assert_eq!(g2, g1 + 1, "Tap must increment screen_gen by 1");

    // 4. Reusing stale g1 rejects at preflight with stale_screen=true, Delivery::NotSent, FailureStage::Preflight,
    //    and sends ZERO WDA actions.
    let acted_before = p.screen.lock().unwrap().acted.len();
    let stale = p.ask(tap(50.0, 120.0), CallCtx { expect_screen_gen: Some(g1), ..Default::default() }).await;
    assert!(stale.is_stale_screen(), "stale expect_screen_gen must mark stale_screen: {stale:?}");
    assert_eq!(stale.screen_gen(), Some(g2));
    assert_eq!(stale.delivery(&tap(50.0, 120.0)), Delivery::NotSent);
    assert_eq!(stale.failure_stage(), Some(FailureStage::Preflight));
    assert_eq!(p.screen.lock().unwrap().acted.len(), acted_before, "stale request must not send any device action");

    // 5. Geometry/rotation change, lock, and session/tunnel reset all bump screen_gen monotonically.
    {
        let mut g = p.d.inner.lock().await;
        let before = g.screen_gen;
        let changed =
            p.d.update_display(&mut g, Some((ScreenSize { width: 430.0, height: 932.0 }, Rotation::TopToRight))).await;
        assert!(changed);
        assert_eq!(g.screen_gen, before + 1, "display rotation change must bump screen_gen");

        let before = g.screen_gen;
        let _ = p.d.locked_now(&mut g);
        assert_eq!(g.screen_gen, before + 1, "locked_now must bump screen_gen");

        let before = g.screen_gen;
        crate::core::close_tunnel_only(&mut g).await;
        assert_eq!(g.screen_gen, before + 1, "close_tunnel_only must bump screen_gen");

        let before = g.screen_gen;
        p.d.clear_wda_session(&mut g);
        assert_eq!(g.screen_gen, before + 1, "clear_wda_session must bump screen_gen");
    }
}

#[tokio::test]
async fn expect_screen_gen_rechecks_after_human_confirmation_to_prevent_toctou() {
    let p = phone("screen-gen-confirm-toctou").await;
    // Task scoped only to Safari; foreground is Settings -> tap triggers ScopeGate::Foreground confirmation.
    let (task, token) = p.d.tasks.open("confirm-toctou", "test", Some(UDID), vec![SAFARI.into()], None).unwrap();
    let mut sub = task.subscribe().await;
    let g1 = p.d.inner.lock().await.screen_gen;

    let tap_fut = p.d.handle(
        tap(50.0, 120.0),
        Instant::now(),
        CallCtx { task: Some(token), expect_screen_gen: Some(g1), ..Default::default() },
    );

    let approve_fut = async {
        // Wait for the confirmation prompt event while the lock is dropped.
        let confirm_step = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (_, ev) = sub.rx.recv().await.unwrap();
                if ev.event == "confirm" {
                    return ev.data["step"].as_u64().unwrap();
                }
            }
        })
        .await
        .expect("must prompt user for out-of-scope foreground tap");

        // Simulate screen changing while human takes time to approve!
        let g2 = p.d.inner.lock().await.bump_screen_gen();
        let acted_before = p.screen.lock().unwrap().acted.len();

        // Approve the confirmation; on re-locking Inner, check_screen_gen must reject with stale_screen!
        let ctrl =
            p.d.handle(
                Request::TaskControl {
                    id: task.id().to_owned(),
                    action: "confirm".into(),
                    step: Some(confirm_step),
                    approve: true,
                    by: Some("user".into()),
                    for_pid: None,
                    text: None,
                },
                Instant::now(),
                CallCtx::default(),
            )
            .await;
        assert!(matches!(ctrl, Response::Text { .. }), "confirm control must succeed: {ctrl:?}");
        (g2, acted_before)
    };

    let (resp, (g2, acted_before)) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(tap_fut, approve_fut) }).await.unwrap();
    assert!(resp.is_stale_screen(), "post-confirmation recheck must reject stale screen: {resp:?}");
    assert_eq!(resp.screen_gen(), Some(g2));
    assert_eq!(resp.delivery(&tap(50.0, 120.0)), Delivery::NotSent);
    assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
    assert_eq!(p.screen.lock().unwrap().acted.len(), acted_before, "stale post-confirm tap must not execute");
    task.end(ictl_tasks::End::Completed, "done");
}

#[tokio::test]
async fn wait_for_reuses_fresh_element_cache_and_populates_cache_on_fresh_read() {
    let p = phone("wait-for-cache").await;

    // 1. Fresh read via WaitFor (cache empty) populates g.cache.elements with the unredacted tree.
    assert!(p.d.inner.lock().await.cache.elements.is_none());
    let w1 = p
        .ask(Request::WaitFor { text: "Go".into(), timeout_ms: 0, selector: Default::default() }, CallCtx::default())
        .await;
    assert!(matches!(&w1, Response::Text { .. }), "WaitFor(Go, 0ms) must succeed: {w1:?}");
    assert!(w1.screen_gen().is_some());
    assert!(p.d.inner.lock().await.cache.elements.is_some(), "WaitFor must populate g.cache.elements on match");

    // 2. Subsequent WaitFor(Go, 0ms) hits the fresh cache without hitting WDA `/source` (delay would make it slow).
    p.screen.lock().unwrap().source_delay = Duration::from_millis(250);
    let t0 = Instant::now();
    let w2 = p
        .ask(Request::WaitFor { text: "Go".into(), timeout_ms: 0, selector: Default::default() }, CallCtx::default())
        .await;
    let elapsed = t0.elapsed();
    assert!(matches!(&w2, Response::Text { .. }), "{w2:?}");
    assert!(elapsed < Duration::from_millis(120), "WaitFor should hit fresh cache (0 RTT), took {elapsed:?}");

    // 3. Zero-timeout WaitFor for missing text also resolves directly from fresh cache without RTT.
    let t1 = Instant::now();
    let w3 = p
        .ask(
            Request::WaitFor { text: "NoSuchLabel".into(), timeout_ms: 0, selector: Default::default() },
            CallCtx::default(),
        )
        .await;
    let elapsed3 = t1.elapsed();
    assert!(matches!(&w3, Response::Error { .. }), "missing text must time out: {w3:?}");
    assert!(elapsed3 < Duration::from_millis(120), "0ms missing WaitFor should hit fresh cache, took {elapsed3:?}");

    // 4. Must-Fix #1 (WDA): a cached tree captured BEFORE `g.cache.acted_at` (`at < acted_at`) must NEVER be reused
    //    even if younger than 500ms (e.g. `iphone_batch(reuse_elements=true)` followed by `expect_text`).
    p.screen.lock().unwrap().source_delay = Duration::ZERO;
    let pre_action_tree = elements::parse_tree(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="A" x="0" y="0" width="430" height="932"><XCUIElementTypeButton type="XCUIElementTypeButton" label="OnlyInStalePreActionCache" x="20" y="100" width="100" height="44"/></XCUIElementTypeApplication>"#,
        ScreenSize { width: 430.0, height: 932.0 },
    );
    {
        let mut g = p.d.inner.lock().await;
        let now = Instant::now();
        g.cache.elements = Some((now - Duration::from_millis(50), pre_action_tree.clone()));
        g.cache.acted_at = Some(now);
    }
    let stale_hit = p
        .ask(
            Request::WaitFor { text: "OnlyInStalePreActionCache".into(), timeout_ms: 0, selector: Default::default() },
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(&stale_hit, Response::Error { .. }),
        "WDA wait_for must ignore pre-action cache (at < acted_at): {stale_hit:?}"
    );
    // Live WDA `/source` still has "Go" and succeeds despite stale pre-action cache lacking "Go".
    {
        let mut g = p.d.inner.lock().await;
        let now = Instant::now();
        g.cache.elements = Some((now - Duration::from_millis(50), pre_action_tree.clone()));
        g.cache.acted_at = Some(now);
    }
    let live_hit = p
        .ask(Request::WaitFor { text: "Go".into(), timeout_ms: 0, selector: Default::default() }, CallCtx::default())
        .await;
    assert!(matches!(&live_hit, Response::Text { .. }), "live WDA source must satisfy Go: {live_hit:?}");

    // 5. Must-Fix #1 (Native): `native_wait_for` reuses post-action cache (`at >= acted_at`) and rejects pre-action
    //    cache (`at < acted_at`).
    let nd = crate::core::tests::test_daemon("native-wait-for-acted-at");
    {
        let mut g = nd.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: "NATIVE-WAIT-TEST".into(),
            device_id: 1,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.3".into(),
        });
        g.conn.state = crate::machine::DeviceState::Ready;
        g.cache.unlocked_at = Some(Instant::now());
        let (tunnel, _peer) = ictl_device::Tunnel::for_test_duplex();
        g.session.tunnel = Some(tunnel);

        // Post-action cache (`at >= acted_at`) hits directly with 0 AX RPCs.
        let now = Instant::now();
        g.cache.acted_at = Some(now - Duration::from_millis(20));
        g.cache.elements = Some((now, pre_action_tree.clone()));
        let ok_res = nd
            .wait_for(
                &mut g,
                "OnlyInStalePreActionCache",
                &Default::default(),
                Duration::ZERO,
                false,
                PrivacyCtx { active: false, approved_task: None },
                crate::protocol::ControlMode::Drive,
                &mut || true,
            )
            .await;
        assert!(ok_res.is_ok(), "native_wait_for should reuse post-action cache (at >= acted_at): {ok_res:?}");

        // Pre-action cache (`at < acted_at`) MUST NOT be reused; falls through to live AX (which fails on stub tunnel).
        let now2 = Instant::now();
        g.cache.elements = Some((now2 - Duration::from_millis(50), pre_action_tree));
        g.cache.acted_at = Some(now2);
        let stale_native = nd
            .wait_for(
                &mut g,
                "OnlyInStalePreActionCache",
                &Default::default(),
                Duration::ZERO,
                false,
                PrivacyCtx { active: false, approved_task: None },
                crate::protocol::ControlMode::Drive,
                &mut || true,
            )
            .await;
        assert!(
            stale_native.is_err(),
            "native_wait_for must NOT reuse pre-action cache (at < acted_at): {stale_native:?}"
        );
    }
}

/// Kills Must-Fix #2 (scrolled `TapElement` ending in `tapped_nothing` still bumps `screen_gen`) and M10
/// (0-scroll `ScrollCollect` must NOT bump `screen_gen`, while >=1-scroll `ScrollCollect` DOES bump it).
#[tokio::test]
async fn scroll_screen_gen_bumps_on_real_scroll_even_when_missed_and_skips_zero_scroll_collect() {
    let p = phone("scroll-screen-gen").await;

    // 1. M10: `ScrollCollect` whose stop condition (`until: "Go"`) is satisfied on the first viewport (0 scrolls)
    //    must NOT bump `screen_gen`.
    let g_init = p.d.inner.lock().await.screen_gen;
    let zero_scroll = p
        .ask(
            Request::ScrollCollect(crate::protocol::ScrollCollect {
                down: true,
                max_scrolls: 3,
                filter: String::new(),
                until: "Go".into(),
                limit: 20,
                x: None,
            }),
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(
            &zero_scroll,
            Response::Text { data: Some(crate::protocol::Data::ScrollCollection { scrolls: 0, .. }), .. }
        ),
        "expected 0-scroll ScrollCollection: {zero_scroll:?}"
    );
    assert_eq!(zero_scroll.screen_gen(), Some(g_init), "0-scroll ScrollCollect must not bump screen_gen");
    assert_eq!(p.d.inner.lock().await.screen_gen, g_init);

    // 2. `ScrollCollect` that actually scrolls (`scrolls >= 1`) MUST bump `screen_gen`.
    let real_scroll = p
        .ask(
            Request::ScrollCollect(crate::protocol::ScrollCollect {
                down: true,
                max_scrolls: 2,
                filter: String::new(),
                until: "NeverFound".into(),
                limit: 20,
                x: None,
            }),
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(
            &real_scroll,
            Response::Text { data: Some(crate::protocol::Data::ScrollCollection { scrolls: s, .. }), .. } if *s >= 1
        ),
        "expected >=1-scroll ScrollCollection: {real_scroll:?}"
    );
    let g_after_collect = real_scroll.screen_gen().expect("ScrollCollect must report screen_gen");
    assert!(g_after_collect > g_init, "real ScrollCollect must bump screen_gen ({g_after_collect} > {g_init})");

    // 3. Must-Fix #2: `TapElement` with `scroll: Some(..)` that scrolls >=1 times and ends with `tapped_nothing: true`
    //    MUST still advance `screen_gen` so stale coordinates are rejected.
    let acted_before = p.screen.lock().unwrap().acted.len();
    let scrolled_miss = p
        .ask(
            Request::TapElement {
                text: "NeverFoundAnywhere".into(),
                index: 0,
                max_age_ms: 0,
                scroll: Some(crate::protocol::ScrollSearch { down: true, max: 2 }),
                selector: Default::default(),
                method: Default::default(),
            },
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(&scrolled_miss, Response::Text { outcome: Some(o), .. } if o.tapped_nothing),
        "expected tapped_nothing on scrolled miss: {scrolled_miss:?}"
    );
    assert!(
        p.screen.lock().unwrap().acted.len() > acted_before,
        "scrolled TapElement must have executed at least one swipe"
    );
    let g_after_miss = scrolled_miss.screen_gen().expect("scrolled miss must report updated screen_gen");
    assert!(
        g_after_miss > g_after_collect,
        "scrolled TapElement miss must bump screen_gen ({g_after_miss} > {g_after_collect})"
    );
}

/// Kills Must-Fix #3: pre-send errors in `launch_app`, `terminate_app`, `open_url`, `press_button`, and `lock_screen`
/// must return `Delivery::NotSent` + `FailureStage::Preflight` and must NOT bump `screen_gen`.
#[tokio::test]
async fn launch_terminate_open_url_and_button_pre_send_errors_report_not_sent_preflight() {
    let p = phone("action-preflight-errors").await;
    // Seed empty cached user & system app lists so `resolve_app("NoSuchApp")` fails cleanly in preflight.
    {
        let mut g = p.d.inner.lock().await;
        g.dev.insert_apps(false, Vec::new());
        g.dev.insert_apps(true, Vec::new());
    }
    let g_before = p.d.inner.lock().await.screen_gen;

    for req in [
        Request::LaunchApp { app: "NoSuchAppInstalled".into() },
        Request::TerminateApp { app: "NoSuchAppInstalled".into() },
        Request::PressButton { button: "not_a_real_button".into() },
    ] {
        let resp = p.ask(req.clone(), CallCtx::default()).await;
        assert!(
            matches!(
                &resp,
                Response::Error {
                    failure: Some(f),
                    ..
                } if f.delivery == Delivery::NotSent && f.stage == FailureStage::Preflight
            ),
            "expected NotSent/Preflight for {req:?}, got {resp:?}"
        );
    }
    assert_eq!(p.d.inner.lock().await.screen_gen, g_before, "preflight errors must not bump screen_gen");

    // Unavailable route (WDA down, iOS < 27 -> Route::Unavailable) also returns NotSent/Preflight for all 5 actions.
    let ud = crate::core::tests::test_daemon("unavailable-preflight-errors");
    {
        let mut g = ud.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: "UNAVAIL-PHONE".into(),
            device_id: 2,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "Old iPhone".into(),
            product_type: "iPhone14,2".into(),
            product_version: "18.5".into(),
        });
        g.conn.state = crate::machine::DeviceState::WdaStarting { last_error: None };
        g.cache.unlocked_at = Some(Instant::now());
        g.dev.insert_apps(false, Vec::new());
        g.dev.insert_apps(true, Vec::new());
    }
    let g_unavail = ud.inner.lock().await.screen_gen;
    for req in [
        Request::LaunchApp { app: "com.apple.Preferences".into() },
        Request::TerminateApp { app: "com.apple.Preferences".into() },
        Request::OpenUrl { url: "https://example.com".into() },
        Request::PressButton { button: "home".into() },
        Request::PressButton { button: "lock".into() },
    ] {
        let resp = ud.handle(req.clone(), Instant::now(), CallCtx::default()).await;
        assert!(
            matches!(
                &resp,
                Response::Error {
                    failure: Some(f),
                    ..
                } if f.delivery == Delivery::NotSent && f.stage == FailureStage::Preflight
            ),
            "expected NotSent/Preflight on Unavailable for {req:?}, got {resp:?}"
        );
    }
    assert_eq!(ud.inner.lock().await.screen_gen, g_unavail, "Unavailable preflight errors must not bump screen_gen");

    // Native `open_url` with unregistered custom scheme (`native_app_for_url` miss) returns NotSent/Preflight.
    let nd = crate::core::tests::test_daemon("native-open-url-preflight");
    {
        let mut g = nd.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: "NATIVE-URL-TEST".into(),
            device_id: 3,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.3".into(),
        });
        g.conn.state = crate::machine::DeviceState::Ready;
        g.cache.unlocked_at = Some(Instant::now());
        g.dev.insert_apps(false, Vec::new());
        g.dev.insert_apps(true, Vec::new());
    }
    let g_nat = nd.inner.lock().await.screen_gen;
    let url_resp =
        nd.handle(Request::OpenUrl { url: "nosuchscheme://item/1".into() }, Instant::now(), CallCtx::default()).await;
    assert!(
        matches!(
            &url_resp,
            Response::Error {
                failure: Some(f),
                ..
            } if f.delivery == Delivery::NotSent && f.stage == FailureStage::Preflight
        ),
        "expected NotSent/Preflight for unhandled native URL scheme, got {url_resp:?}"
    );
    assert_eq!(nd.inner.lock().await.screen_gen, g_nat);
}

/// Kills M08: `ScopeGate::Always` (`UninstallApp`) with a stale `expect_screen_gen` must fail closed at `complete_gate`
/// BEFORE emitting any human confirmation prompt.
#[tokio::test]
async fn scope_gate_always_rejects_stale_screen_gen_before_prompting_user() {
    let p = phone("always-gate-stale-screen").await;
    let (task, token) = p.d.tasks.open("always-stale", "test", Some(UDID), Vec::new(), None).unwrap();
    let g1 = p.d.inner.lock().await.screen_gen;
    let g2 = p.d.inner.lock().await.bump_screen_gen();

    let req = Request::UninstallApp { app: "com.example.demo".into() };
    let resp = tokio::time::timeout(
        Duration::from_secs(2),
        p.d.handle(
            req.clone(),
            Instant::now(),
            CallCtx { task: Some(token), expect_screen_gen: Some(g1), ..Default::default() },
        ),
    )
    .await
    .expect("stale UninstallApp must reject immediately without waiting for human confirmation");

    assert!(resp.is_stale_screen(), "expected stale_screen rejection, got {resp:?}");
    assert_eq!(resp.screen_gen(), Some(g2));
    assert_eq!(resp.delivery(&req), Delivery::NotSent);
    assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));

    let events = task.subscribe().await.events;
    assert_eq!(
        events.iter().filter(|(_, e)| e.event == "confirm").count(),
        0,
        "stale UninstallApp must never emit a confirmation prompt"
    );
    task.end(ictl_tasks::End::Completed, "done");
}

async fn task_ctrl(
    tasks: &ictl_tasks::Tasks,
    id: &str,
    action: &str,
    step: Option<u64>,
    approve: bool,
    text: Option<&str>,
) {
    let req = Request::TaskControl {
        id: id.into(),
        action: action.into(),
        step,
        approve,
        by: Some("viewer".into()),
        for_pid: None,
        text: text.map(str::to_owned),
    };
    let resp = tasks.handle(&req, None, None, &mut None).await.expect("TaskControl handled");
    assert!(matches!(resp, Response::Text { .. }), "TaskControl({action}) failed: {resp:?}");
}

#[tokio::test]
async fn call_guard_blocks_incall_pauses_scoped_task_before_confirm_and_respects_exemptions() {
    let p = phone("call-guard-e2e").await;
    p.screen.lock().unwrap().front = crate::tools::env_guard::INCALL_SERVICE_BUNDLE.into();

    // 1. Scoped AI task (`--app com.apple.Preferences`): `Tap`, `LaunchApp`, and `OpenUrl` MUST be blocked by
    //    `call_guard` BEFORE `complete_gate` pops an out-of-scope confirmation for `InCallService`, and the task
    //    must atomically pause with both `state: paused` and `control(action=pause, by=call_guard)`.
    let (task, token) = p.d.tasks.open("Call Test", "claude", Some(UDID), vec![SETTINGS.into()], None).unwrap();

    for (idx, req) in [
        Request::Tap { x: 200.0, y: 500.0, count: 1 },
        Request::LaunchApp { app: SAFARI.into() },
        Request::OpenUrl { url: "https://example.com".into() },
    ]
    .into_iter()
    .enumerate()
    {
        // Ensure task is Running before each gate check (`Foreground`, `Launch`, `Url`), and verify `pause_by_system`
        // set `recheck = true` (after resuming, agent must observe before acting).
        if task.wait_state() == ictl_tasks::TaskWaitState::Held {
            task_ctrl(&p.d.tasks, task.id(), "resume", None, false, None).await;
            if idx == 1 {
                let need_look = p.ask(req.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }).await;
                assert!(matches!(&need_look, Response::Error { .. }), "resume must require recheck: {need_look:?}");
                assert_eq!(task.wait_state(), ictl_tasks::TaskWaitState::Running);
            }
            task.observed();
        }
        p.acted();
        let resp = tokio::time::timeout(
            Duration::from_secs(2),
            p.ask(req.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }),
        )
        .await
        .expect("call_guard must refuse immediately without hanging on scope confirmation");
        assert!(matches!(&resp, Response::Error { .. }), "expected call_guard refusal for {req:?}: {resp:?}");
        assert_eq!(resp.delivery(&req), Delivery::NotSent, "call_guard must report NotSent");
        assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
        assert_eq!(task.wait_state(), ictl_tasks::TaskWaitState::Held, "task must be paused by call_guard");
        assert!(p.acted().is_empty(), "zero WDA actions must be sent during call_guard block");
    }

    let events = task.subscribe().await.events;
    assert_eq!(
        events.iter().filter(|(_, e)| e.event == "confirm").count(),
        0,
        "call_guard must intercept BEFORE ScopeGate::Foreground/Launch/Url emits any confirm prompt"
    );
    assert!(
        events.iter().any(|(_, e)| e.event == "state" && e.data["state"] == "paused"),
        "pause_by_system must emit state=paused"
    );
    assert!(
        events.iter().any(|(_, e)| e.event == "control" && e.data["action"] == "pause" && e.data["by"] == "call_guard"),
        "pause_by_system must emit control(action=pause, by=call_guard)"
    );
    assert!(p.screen.lock().unwrap().acted.is_empty(), "zero WDA actions must be sent during call_guard block");
    task.end(ictl_tasks::End::Completed, "done");

    // 2. Non-exempt standalone MCP `Tap` is blocked with Delivery::NotSent, while read-only `Status` & watched
    //    human viewer `Tap` are allowed.
    let tap = Request::Tap { x: 200.0, y: 500.0, count: 1 };
    let r_standalone = p.ask(tap.clone(), CallCtx::default()).await;
    assert!(matches!(&r_standalone, Response::Error { .. }), "{r_standalone:?}");
    assert_eq!(r_standalone.delivery(&tap), Delivery::NotSent);
    assert!(p.screen.lock().unwrap().acted.is_empty());

    let r_status = p.ask(Request::Status, CallCtx::default()).await;
    assert!(matches!(&r_status, Response::Text { .. }), "read-only Status must pass during call: {r_status:?}");

    let r_watched = p.ask(tap.clone(), CallCtx { watched: true, ..Default::default() }).await;
    assert!(matches!(&r_watched, Response::Text { .. }), "watched human viewer tap must be exempt: {r_watched:?}");
    assert!(!p.screen.lock().unwrap().acted.is_empty());

    // 3. When `IPHONE_CONTROL_CALL_GUARD` is disabled (`call_guard = false`), standalone `Tap` passes through.
    let p_off = phone_with_cfg("call-guard-off", |cfg| cfg.call_guard = false).await;
    p_off.screen.lock().unwrap().front = crate::tools::env_guard::INCALL_SERVICE_BUNDLE.into();
    let r_off = p_off.ask(tap, CallCtx::default()).await;
    assert!(matches!(&r_off, Response::Text { .. }), "call_guard=false must allow tap: {r_off:?}");
}

#[tokio::test]
async fn banner_guard_block_dismiss_swipe_from_only_tap_element_and_sensitive_screen_gen() {
    const WITH_BANNER: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="A" x="0" y="0" width="430" height="932">
        <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="SecretMsg from Bank now" x="16" y="54" width="398" height="86"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Go" x="20" y="70" width="100" height="44"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Bottom" x="20" y="600" width="100" height="44"/>
    </XCUIElementTypeApplication>"#;
    const WITHOUT_BANNER: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="A" x="0" y="0" width="430" height="932">
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Go" x="20" y="70" width="100" height="44"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Bottom" x="20" y="600" width="100" height="44"/>
    </XCUIElementTypeApplication>"#;
    const SENSITIVE_UNDER_BANNER: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="A" x="0" y="0" width="430" height="932">
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="立即支付" x="20" y="70" width="140" height="44"/>
    </XCUIElementTypeApplication>"#;

    // --- Mode A: BannerGuardMode::Block (default) ---
    let p_block = phone("banner-block").await;
    p_block.screen.lock().unwrap().page = Some(WITH_BANNER.into());
    p_block.acted();

    // 1. Top tap hitting banner -> blocked without leaking banner text!
    let top_tap = Request::Tap { x: 100.0, y: 90.0, count: 1 };
    let r1 = p_block.ask(top_tap.clone(), CallCtx::default()).await;
    assert!(matches!(&r1, Response::Error { message, .. } if !message.contains("SecretMsg")), "{r1:?}");
    assert_eq!(r1.delivery(&top_tap), Delivery::NotSent);
    assert_eq!(r1.failure_stage(), Some(FailureStage::Preflight));
    assert!(!p_block.acted().iter().any(|a| a == "actions"), "banner_guard Block must never send WDA tap actions");

    // 2. Lower-screen tap (y=620 >= 0.30*932) -> succeeds!
    let r2 = p_block.ask(Request::Tap { x: 100.0, y: 620.0, count: 1 }, CallCtx::default()).await;
    assert!(matches!(&r2, Response::Text { .. }), "lower-screen tap must succeed: {r2:?}");

    // 3. Swipe starting in lower screen (`from_y=700`) and ending inside top banner (`to_y=80`) -> SUCCEEDS!
    //    Proves `Swipe` inspects `from` ONLY (iOS binds touch targets on touch-down).
    let swipe_up = Request::Swipe { from: (215.0, 700.0), to: (215.0, 80.0), seconds: 0.3, hold: 0.0 };
    let r3 = p_block.ask(swipe_up, CallCtx::default()).await;
    assert!(matches!(&r3, Response::Text { .. }), "Swipe from lower screen to top must NOT be blocked: {r3:?}");

    // 4. Swipe starting INSIDE top banner (`from_y=80`) -> BLOCKED!
    let swipe_from_banner = Request::Swipe { from: (215.0, 80.0), to: (215.0, 400.0), seconds: 0.3, hold: 0.0 };
    let r4 = p_block.ask(swipe_from_banner.clone(), CallCtx::default()).await;
    assert!(matches!(&r4, Response::Error { .. }), "Swipe starting on banner must be blocked: {r4:?}");
    assert_eq!(r4.delivery(&swipe_from_banner), Delivery::NotSent);

    // 5. TapElement("Go") resolving inside top banner -> BLOCKED!
    let tap_el = Request::TapElement {
        text: "Go".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: Default::default(),
        method: Default::default(),
    };
    let r5 = p_block.ask(tap_el.clone(), CallCtx::default()).await;
    assert!(matches!(&r5, Response::Error { .. }), "TapElement hitting banner must be blocked: {r5:?}");
    assert_eq!(r5.delivery(&tap_el), Delivery::NotSent);

    // 6. Watched human viewer tap on banner -> ALLOWED!
    let r6 = p_block.ask(top_tap.clone(), CallCtx { watched: true, ..Default::default() }).await;
    assert!(matches!(&r6, Response::Text { .. }), "watched tap must be exempt from banner_guard: {r6:?}");

    // --- Mode B: BannerGuardMode::Dismiss ---
    let p_dis = phone_with_cfg("banner-dismiss", |cfg| {
        cfg.banner_guard = crate::config::BannerGuardMode::Dismiss;
    })
    .await;

    // 1. Successful dismiss on TapElement("Go"): swipes banner away, re-reads fresh tree, then taps "Go"!
    {
        let mut s = p_dis.screen.lock().unwrap();
        s.page = Some(WITH_BANNER.into());
        s.page_after_actions = Some(WITHOUT_BANNER.into());
        s.acted.clear();
    }
    let g_before = p_dis.d.inner.lock().await.screen_gen;
    let rd1 = p_dis.ask(tap_el.clone(), CallCtx::default()).await;
    assert!(matches!(&rd1, Response::Text { .. }), "Dismiss + TapElement must succeed: {rd1:?}");
    assert!(rd1.screen_gen().unwrap() > g_before);
    assert_eq!(
        p_dis.screen.lock().unwrap().acted.iter().filter(|a| a.as_str() == "actions").count(),
        2,
        "expected 1 dismiss swipe + 1 target tap"
    );

    // 2. Dismiss + sensitive_gate + expect_screen_gen anchoring: dismissing the banner bumps `screen_gen` and reveals
    //    a sensitive "立即支付" button; after the human approves, the re-entered loop MUST NOT self-reject as stale!
    {
        let mut s = p_dis.screen.lock().unwrap();
        s.page = Some(WITH_BANNER.into());
        s.page_after_actions = Some(SENSITIVE_UNDER_BANNER.into());
        s.acted.clear();
    }
    let (task, token) = p_dis.d.tasks.open("Pay", "claude", Some(UDID), vec![], None).unwrap();
    let g_snap = p_dis.d.inner.lock().await.screen_gen;
    let mut sub = task.subscribe().await;
    let approver = {
        let d_arc = Arc::clone(&p_dis.d);
        let tid = task.id().to_owned();
        tokio::spawn(async move {
            while let Ok((_, ev)) = sub.rx.recv().await {
                if ev.event == "confirm" {
                    let step = ev.data["step"].as_u64();
                    task_ctrl(&d_arc.tasks, &tid, "confirm", step, true, None).await;
                    break;
                }
            }
        })
    };
    let rd_sens = tokio::time::timeout(
        Duration::from_secs(3),
        p_dis
            .ask(top_tap.clone(), CallCtx { task: Some(token), expect_screen_gen: Some(g_snap), ..Default::default() }),
    )
    .await
    .expect("Dismiss + sensitive confirmation must complete without deadlock");
    approver.await.unwrap();
    assert!(
        matches!(&rd_sens, Response::Text { .. }),
        "Dismiss + sensitive confirmation with expect_screen_gen must NOT self-reject as stale: {rd_sens:?}"
    );
    task.end(ictl_tasks::End::Completed, "done");

    // 3. Dismiss fails when banner remains covering target -> Delivery::NotSent, only 1 swipe sent (no target tap).
    {
        let mut s = p_dis.screen.lock().unwrap();
        s.page = Some(WITH_BANNER.into());
        s.page_after_actions = None;
        s.acted.clear();
    }
    let rd_stuck = p_dis.ask(top_tap.clone(), CallCtx::default()).await;
    assert!(matches!(&rd_stuck, Response::Error { .. }), "still-covered banner must fail: {rd_stuck:?}");
    assert_eq!(rd_stuck.delivery(&top_tap), Delivery::NotSent);
    assert_eq!(p_dis.screen.lock().unwrap().acted.iter().filter(|a| a.as_str() == "actions").count(), 1);

    // 4. Dismiss fails when foreground app changes after swipe -> Delivery::NotSent, target tap NOT sent.
    {
        let mut s = p_dis.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.page = Some(WITH_BANNER.into());
        s.page_after_actions = Some(WITHOUT_BANNER.into());
        s.front_after_actions = Some(SAFARI.into());
        s.acted.clear();
    }
    let rd_fg = p_dis.ask(top_tap.clone(), CallCtx::default()).await;
    assert!(matches!(&rd_fg, Response::Error { .. }), "app jump during dismiss must fail: {rd_fg:?}");
    assert_eq!(rd_fg.delivery(&top_tap), Delivery::NotSent);
    assert_eq!(p_dis.screen.lock().unwrap().acted.iter().filter(|a| a.as_str() == "actions").count(), 1);
}

#[tokio::test]
async fn wait_auth_expect_text_takeover_say_stop_cancel_privacy_and_timeout() {
    const LOGIN_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Please sign in" x="20" y="200" width="200" height="40"/></XCUIElementTypeApplication>"#;
    const DONE_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Welcome Home" x="20" y="200" width="200" height="40"/></XCUIElementTypeApplication>"#;

    let p = phone("wait-auth-e2e").await;

    // 1. CoreAuthUI -> Welcome Home with `expect_text`: completes, bumps `screen_gen`, calls `Task::observed()`
    //    (clearing `recheck`), and records `human_wait` in `StepTimingDelta`.
    {
        let mut s = p.screen.lock().unwrap();
        s.front = crate::tools::env_guard::CORE_AUTH_UI_BUNDLE.into();
        s.page = Some(LOGIN_PAGE.into());
    }
    let (task, token) = p.d.tasks.open("Auth Flow", "claude", Some(UDID), vec![], None).unwrap();
    // Force `recheck = true` via Takeover -> Handback to verify WaitAuth clears it via `Task::observed()`.
    task_ctrl(&p.d.tasks, task.id(), "takeover", None, false, None).await;
    task_ctrl(&p.d.tasks, task.id(), "handback", None, false, None).await;

    let screen_clone = Arc::clone(&p.screen);
    let shifter = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut s = screen_clone.lock().unwrap();
        s.front = SETTINGS.into();
        s.page = Some(DONE_PAGE.into());
    });
    let req = Request::WaitAuth {
        reason: "Complete Face ID".into(),
        timeout_ms: 10_000,
        expect_text: Some("Welcome Home".into()),
    };
    let g_before = p.d.inner.lock().await.screen_gen;
    let mut ctx = CallCtx { task: Some(token.clone()), ..Default::default() };
    let admission = ictl_tasks::TaskPermit::test_actor(task.clone());
    let mut timing = ictl_tasks::StepTimingDelta::default();
    let resp =
        p.d.run_wait_auth(
            &req,
            "Complete Face ID",
            Duration::from_secs(3),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &admission,
            false,
            &mut timing,
        )
        .await;
    shifter.await.unwrap();
    assert!(matches!(&resp, Response::Text { .. }), "WaitAuth must succeed on expect_text: {resp:?}");
    assert!(resp.screen_gen().unwrap() > g_before, "WaitAuth must bump screen_gen");
    assert!(timing.human_wait > Duration::ZERO && timing.admit >= timing.human_wait, "{timing:?}");
    // Because `Task::observed()` ran, a subsequent `Tap` is NOT refused with `look_first`.
    let after_tap = p
        .ask(Request::Tap { x: 200.0, y: 500.0, count: 1 }, CallCtx { task: Some(token.clone()), ..Default::default() })
        .await;
    assert!(matches!(&after_tap, Response::Text { .. }), "recheck must be cleared by WaitAuth: {after_tap:?}");

    // 2. `Takeover` -> `handback` without `expect_text`: skips probing while held, completes after 2 clean ticks.
    {
        let mut s = p.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.page = Some(LOGIN_PAGE.into());
    }
    let d_takeover = Arc::clone(&p.d);
    let tid_takeover = task.id().to_owned();
    let sc_takeover = Arc::clone(&p.screen);
    let human = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        task_ctrl(&d_takeover.tasks, &tid_takeover, "takeover", None, false, None).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        sc_takeover.lock().unwrap().page = Some(DONE_PAGE.into());
        task_ctrl(&d_takeover.tasks, &tid_takeover, "handback", None, false, None).await;
    });
    let req_no_exp = Request::WaitAuth { reason: "Enter password".into(), timeout_ms: 10_000, expect_text: None };
    let r_takeover =
        p.d.run_wait_auth(
            &req_no_exp,
            "Enter password",
            Duration::from_secs(3),
            Duration::from_millis(25),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &admission,
            false,
            &mut timing,
        )
        .await;
    human.await.unwrap();
    assert!(matches!(&r_takeover, Response::Text { .. }), "WaitAuth must survive Takeover/handback: {r_takeover:?}");

    // 3. `task say` wakes `run_wait_auth` with ZERO sleep delay (even with 5 s poll interval!) and consumes note.
    let d_say = Arc::clone(&p.d);
    let tid_say = task.id().to_owned();
    let sayer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        task_ctrl(&d_say.tasks, &tid_say, "say", None, false, Some("use backup email")).await;
    });
    let t0 = Instant::now();
    let r_say =
        p.d.run_wait_auth(
            &req_no_exp,
            "Wait for 2FA",
            Duration::from_secs(10),
            Duration::from_secs(5),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &admission,
            false,
            &mut timing,
        )
        .await;
    sayer.await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(1), "task say must wake WaitAuth immediately, took {:?}", t0.elapsed());
    assert!(
        matches!(&r_say, Response::Error { message, .. } if message.contains("use backup email")),
        "WaitAuth must surface user say message: {r_say:?}"
    );
    assert_eq!(task.wait_state(), ictl_tasks::TaskWaitState::Running, "say note must be consumed once");

    // 4. Client disconnect (`ctx.gone`) wakes `run_wait_auth` immediately.
    let (tx_gone, rx_gone) = tokio::sync::oneshot::channel();
    let mut ctx_gone = CallCtx { task: Some(token.clone()), gone: Some(rx_gone), ..Default::default() };
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = tx_gone.send(());
    });
    let t_cancel = Instant::now();
    let r_cancel =
        p.d.run_wait_auth(
            &req_no_exp,
            "Wait for 2FA",
            Duration::from_secs(10),
            Duration::from_secs(5),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx_gone,
            &admission,
            false,
            &mut timing,
        )
        .await;
    canceller.await.unwrap();
    assert!(t_cancel.elapsed() < Duration::from_secs(1));
    assert!(matches!(&r_cancel, Response::Error { .. }), "{r_cancel:?}");

    // 5. `1A` privacy isolation: unapproved protected app (`com.agilebits.onepassword-ios`) containing `expect_text`
    //    MUST NOT match `expect_text`, MUST NOT echo bundle ID, and times out cleanly!
    {
        let mut s = p.screen.lock().unwrap();
        s.front = "com.agilebits.onepassword-ios".into();
        s.page = Some(DONE_PAGE.into());
    }
    let r_priv =
        p.d.run_wait_auth(
            &req,
            "Unlock vault",
            Duration::from_millis(120),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &admission,
            false,
            &mut timing,
        )
        .await;
    assert!(
        matches!(&r_priv, Response::Error { message, .. } if !message.contains("onepassword")),
        "unapproved protected app must never match expect_text or leak bundle ID: {r_priv:?}"
    );

    // 6. `task stop` wakes `run_wait_auth` immediately and returns ended refusal.
    let d_stop = Arc::clone(&p.d);
    let tid_stop = task.id().to_owned();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        task_ctrl(&d_stop.tasks, &tid_stop, "stop", None, false, None).await;
    });
    let t_st = Instant::now();
    let r_stop =
        p.d.run_wait_auth(
            &req_no_exp,
            "Wait for 2FA",
            Duration::from_secs(10),
            Duration::from_secs(5),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &admission,
            false,
            &mut timing,
        )
        .await;
    stopper.await.unwrap();
    assert!(t_st.elapsed() < Duration::from_secs(1));
    assert!(matches!(&r_stop, Response::Error { .. }), "{r_stop:?}");
}

/// A standalone WaitAuth stays bound to its initial attachment even without a task endpoint witness.
#[tokio::test]
async fn standalone_wait_auth_refuses_after_attachment_generation_changes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            const LOGIN_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Please sign in" x="20" y="200" width="200" height="40"/></XCUIElementTypeApplication>"#;
            const DONE_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Welcome Home" x="20" y="200" width="200" height="40"/></XCUIElementTypeApplication>"#;

            let p = phone("wait-auth-attachment-generation").await;
            p.screen.lock().unwrap().page = Some(LOGIN_PAGE.into());
            let req = Request::WaitAuth { reason: "Sign in".into(), timeout_ms: 5000, expect_text: Some("Welcome Home".into()) };
            let received_gen = p.d.gate.generation();
            let d = p.d.clone();
            let run = tokio::task::spawn_local(async move {
                let free = ictl_tasks::TaskPermit::test_free();
                let mut ctx = CallCtx::default();
                let mut timing = ictl_tasks::StepTimingDelta::default();
                d.run_wait_auth(
                    &req,
                    "Sign in",
                    Duration::from_secs(5),
                    Duration::from_millis(250),
                    Some("Welcome Home"),
                    Instant::now(),
                    received_gen,
                    &mut ctx,
                    &free,
                    false,
                    &mut timing,
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if p.screen.lock().unwrap().source_calls > 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("initial WaitAuth probe");
            p.screen.lock().unwrap().page = Some(DONE_PAGE.into());
            p.d.gate.advance_attachment_for_test();
            let response = tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
            assert!(matches!(response, Response::Error { .. }), "must not accept the next attachment's screen: {response:?}");
            assert_eq!(p.screen.lock().unwrap().source_calls, 1, "the changed attachment must be rejected before another probe");
        })
        .await;
}

/// Stopping a task while WaitAuth waits on a busy `Inner` is prompt and cannot let a matching phase-two probe succeed.
#[tokio::test]
async fn wait_auth_stop_during_phase_two_lock_wait_refuses_without_probing() {
    tokio::task::LocalSet::new()
        .run_until(async {
            const LOGIN_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Please sign in" x="20" y="200" width="200" height="40"/></XCUIElementTypeApplication>"#;

            let p = phone("wait-auth-stop-lock-wait").await;
            p.screen.lock().unwrap().page = Some(LOGIN_PAGE.into());
            let (task, token) = p.d.tasks.open("Stop during WaitAuth", "claude", Some(UDID), vec![], None).unwrap();
            let d = p.d.clone();
            let owner = task.clone();
            let run = tokio::task::spawn_local(async move {
                let req = Request::WaitAuth { reason: "Sign in".into(), timeout_ms: 5000, expect_text: Some("Welcome Home".into()) };
                let admission = ictl_tasks::TaskPermit::test_actor(owner);
                let mut ctx = CallCtx { task: Some(token), ..Default::default() };
                let mut timing = ictl_tasks::StepTimingDelta::default();
                d.run_wait_auth(
                    &req,
                    "Sign in",
                    Duration::from_secs(5),
                    Duration::from_millis(80),
                    Some("Welcome Home"),
                    Instant::now(),
                    d.gate.generation(),
                    &mut ctx,
                    &admission,
                    false,
                    &mut timing,
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if p.screen.lock().unwrap().source_calls > 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("initial WaitAuth probe");
            let inner = p.d.inner.lock().await;
            tokio::time::sleep(Duration::from_millis(180)).await;
            task_ctrl(&p.d.tasks, task.id(), "stop", None, false, None).await;
            let response = tokio::time::timeout(Duration::from_millis(500), run)
                .await
                .expect("stop must wake WaitAuth while the lock is still busy")
                .unwrap();
            assert!(matches!(response, Response::Error { .. }), "stopped task must not succeed: {response:?}");
            assert_eq!(p.screen.lock().unwrap().source_calls, 1, "no phase-two probe may run after stop");
            drop(inner);
        })
        .await;
}

#[tokio::test]
async fn wait_auth_fails_closed_on_errors_unknown_fg_disconnected_phase1_states_and_releases_native_hid() {
    use std::sync::atomic::Ordering;

    const LOGIN_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Please sign in" x="20" y="200" width="200" height="40"/></XCUIElementTypeApplication>"#;
    const DONE_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Welcome Home" x="20" y="200" width="200" height="40"/></XCUIElementTypeApplication>"#;
    const INCOMPLETE_DONE_PAGE: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932"><XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Welcome Home" x="20" y="200" width="200" height="40"/><broken"#;

    let p = phone("wait-auth-fail-closed").await;
    let free = ictl_tasks::TaskPermit::test_free();
    let req_no_exp = Request::WaitAuth { reason: "Face ID".into(), timeout_ms: 10_000, expect_text: None };
    let req_exp =
        Request::WaitAuth { reason: "Face ID".into(), timeout_ms: 10_000, expect_text: Some("Welcome Home".into()) };
    let mut ctx = CallCtx::default();
    let mut timing = ictl_tasks::StepTimingDelta::default();

    // 1. Must-Fix #1a: consecutive `/source` failures MUST NOT trigger false completion (even when baseline existed
    //    or after `CoreAuthUI` set `saw_auth`).
    {
        let mut s = p.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.page = Some(LOGIN_PAGE.into());
        s.fail_source = true;
    }
    let sg_before = p.d.inner.lock().await.screen_gen;
    let r_src_err =
        p.d.run_wait_auth(
            &req_no_exp,
            "Face ID",
            Duration::from_millis(120),
            Duration::from_millis(25),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(matches!(&r_src_err, Response::Error { .. }), "source errors must time out, not complete: {r_src_err:?}");
    assert_eq!(p.d.inner.lock().await.screen_gen, sg_before, "timeout must not bump screen_gen");

    // 2. Must-Fix #1b: `/wda/locked` failure (`lock_known = false`) MUST NOT complete `expect_text` even if page matches.
    {
        let mut s = p.screen.lock().unwrap();
        s.fail_source = false;
        s.fail_locked = true;
        s.page = Some(DONE_PAGE.into());
    }
    let r_lock_err =
        p.d.run_wait_auth(
            &req_exp,
            "Face ID",
            Duration::from_millis(120),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(matches!(&r_lock_err, Response::Error { .. }), "unknown lock state must not complete: {r_lock_err:?}");

    // 3. Must-Fix #1c: incomplete/truncated tree containing `expect_text` (`screen_readable = false`) MUST NOT complete.
    {
        let mut s = p.screen.lock().unwrap();
        s.fail_locked = false;
        s.page = Some(INCOMPLETE_DONE_PAGE.into());
    }
    let r_incomp =
        p.d.run_wait_auth(
            &req_exp,
            "Face ID",
            Duration::from_millis(120),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(matches!(&r_incomp, Response::Error { .. }), "incomplete tree must not complete WaitAuth: {r_incomp:?}");

    // 4. Must-Fix #1d: Phase 1 read failure followed by Phase 2 restoring a static login screen must record the first
    //    readable screen as baseline instead of misclassifying it as `changed = true`.
    {
        let mut s = p.screen.lock().unwrap();
        s.page = Some(LOGIN_PAGE.into());
        s.fail_source = true;
    }
    let sc_restore = Arc::clone(&p.screen);
    let restorer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        sc_restore.lock().unwrap().fail_source = false;
    });
    let r_base =
        p.d.run_wait_auth(
            &req_no_exp,
            "Face ID",
            Duration::from_millis(140),
            Duration::from_millis(25),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &free,
            false,
            &mut timing,
        )
        .await;
    restorer.await.unwrap();
    assert!(
        matches!(&r_base, Response::Error { .. }),
        "first readable frame after Phase 1 failure must anchor baseline, not complete: {r_base:?}"
    );

    // 5. Must-Fix #2: `privacy_active == true` with `foreground_app_now` failing (`fg == ""`) MUST fail closed
    //    without reading `/source` and without matching `expect_text`.
    {
        let mut s = p.screen.lock().unwrap();
        s.fail_source = false;
        s.fail_locked = false;
        s.fail_active_app = true;
        s.page = Some(DONE_PAGE.into());
        s.source_calls = 0;
    }
    let r_unknown_fg =
        p.d.run_wait_auth(
            &req_exp,
            "Unlock vault",
            Duration::from_millis(120),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(
        matches!(&r_unknown_fg, Response::Error { .. }),
        "unknown foreground under privacy_active must fail closed: {r_unknown_fg:?}"
    );
    assert_eq!(p.screen.lock().unwrap().source_calls, 0, "privacy_active + unknown foreground must NEVER read /source");

    // 6. Must-Fix #3a: Phase 1 task-state checks (`Held`, `Said`, `Ended`).
    {
        let mut s = p.screen.lock().unwrap();
        s.fail_active_app = false;
        s.front = SETTINGS.into();
        s.page = Some(DONE_PAGE.into());
        s.source_calls = 0;
    }
    let (task, token) = p.d.tasks.open("Phase1 Guard", "claude", Some(UDID), vec![], None).unwrap();
    let actor = ictl_tasks::TaskPermit::test_actor(task.clone());
    let mut tctx = CallCtx { task: Some(token.clone()), ..Default::default() };

    // 6a. Task already `Held` (`Takeover`): skips Phase 1 immediate `expect_text` completion and waits for handback.
    task_ctrl(&p.d.tasks, task.id(), "takeover", None, false, None).await;
    let d_hb = Arc::clone(&p.d);
    let tid_hb = task.id().to_owned();
    let handbacker = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        task_ctrl(&d_hb.tasks, &tid_hb, "handback", None, false, None).await;
    });
    let t_held = Instant::now();
    let r_held =
        p.d.run_wait_auth(
            &req_exp,
            "Enter password",
            Duration::from_secs(2),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut tctx,
            &actor,
            false,
            &mut timing,
        )
        .await;
    handbacker.await.unwrap();
    assert!(matches!(&r_held, Response::Text { .. }), "Held WaitAuth should complete after handback: {r_held:?}");
    assert!(
        t_held.elapsed() >= Duration::from_millis(50),
        "Held task must NOT complete immediately in Phase 1 before handback (elapsed {:?})",
        t_held.elapsed()
    );

    // 6b. Task already `Said`: returns user message immediately in Phase 1 with 0 `/source` reads.
    p.screen.lock().unwrap().source_calls = 0;
    task_ctrl(&p.d.tasks, task.id(), "say", None, false, Some("stop login")).await;
    let r_p1_said =
        p.d.run_wait_auth(
            &req_exp,
            "Enter password",
            Duration::from_secs(2),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut tctx,
            &actor,
            false,
            &mut timing,
        )
        .await;
    assert!(
        matches!(&r_p1_said, Response::Error { message, .. } if message.contains("stop login")),
        "Phase 1 Said must immediately return user message: {r_p1_said:?}"
    );
    assert_eq!(p.screen.lock().unwrap().source_calls, 0, "Phase 1 Said must not probe screen");

    // 6c. Task already `Ended`: returns ended refusal immediately in Phase 1 with 0 `/source` reads.
    task.end(ictl_tasks::End::Cancelled, "stopped");
    let r_p1_ended =
        p.d.run_wait_auth(
            &req_exp,
            "Enter password",
            Duration::from_secs(2),
            Duration::from_millis(25),
            Some("Welcome Home"),
            Instant::now(),
            p.d.gate.generation(),
            &mut tctx,
            &actor,
            false,
            &mut timing,
        )
        .await;
    assert!(matches!(&r_p1_ended, Response::Error { .. }), "{r_p1_ended:?}");
    assert_eq!(p.screen.lock().unwrap().source_calls, 0, "Phase 1 Ended must not probe screen");

    // 7. Must-Fix #1e (`Route::Unavailable`) & Must-Fix #3b (disconnected device fails immediately).
    let ud = crate::core::tests::test_daemon("wait-auth-unavailable-and-disconnected");
    // 7a. Disconnected device (`g.conn.device().is_none()`): fails immediately (< 500 ms) without waiting for timeout.
    let t_disc = Instant::now();
    let r_disc = ud
        .run_wait_auth(
            &req_no_exp,
            "Face ID",
            Duration::from_secs(10),
            Duration::from_secs(5),
            None,
            Instant::now(),
            ud.gate.generation(),
            &mut CallCtx::default(),
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(t_disc.elapsed() < Duration::from_millis(500), "disconnected WaitAuth must fail immediately");
    assert!(
        matches!(&r_disc, Response::Error { failure: Some(f), .. } if f.delivery == Delivery::NotSent && f.stage == FailureStage::Preflight),
        "disconnected WaitAuth must return NotSent/Preflight: {r_disc:?}"
    );

    // 7b. Connected iOS 26 device with no WDA (`Route::Unavailable`): must NOT falsely complete.
    {
        let mut g = ud.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: "UNAVAIL-AUTH-TEST".into(),
            device_id: 999_998,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPhone".into(),
            product_type: "iPhone14,2".into(),
            product_version: "26.4".into(),
        });
        g.conn.state = crate::machine::DeviceState::Ready;
    }
    let r_unavail = ud
        .run_wait_auth(
            &req_no_exp,
            "Face ID",
            Duration::from_millis(100),
            Duration::from_millis(25),
            None,
            Instant::now(),
            ud.gate.generation(),
            &mut CallCtx::default(),
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(
        matches!(&r_unavail, Response::Error { .. }),
        "Route::Unavailable must not falsely complete: {r_unavail:?}"
    );

    // 8. M20 (kills `M20_daemon_wait_auth_no_close_hid`): Native-mode `run_wait_auth` Phase 1 releases open idle HID
    //    when `screen_viewers == 0` (clearing `g.session.hid.used` and calling `close_hid`), keeps HID open when
    //    `screen_viewers > 0`, and skips `close_hid` when the owning task is already `Ended`.
    let nd = crate::core::tests::test_daemon("wait-auth-native-hid-release");
    let (mut tunnel, _peer) = ictl_device::Tunnel::for_test_duplex();
    let ax_srv = tunnel
        .attach_test_ax(
            Some(39),
            || ictl_device::ax::TestAxFrontmost::Ok(ictl_ax::ObjectRef { pid: 50, id: 1, is_app: true }),
            move |obj| match (obj.pid, obj.id) {
                (50, 1) => Some(ictl_device::ax::TestAxNode {
                    object: obj,
                    label: "Settings".into(),
                    identifier: String::new(),
                    value: String::new(),
                    xc_type: 2,
                    frame: Some((0.0, 0.0, 430.0, 932.0)),
                    children: Vec::new(),
                }),
                (39, 1) => Some(ictl_device::ax::TestAxNode {
                    object: obj,
                    label: "SpringBoard".into(),
                    identifier: String::new(),
                    value: String::new(),
                    xc_type: 2,
                    frame: Some((0.0, 0.0, 430.0, 932.0)),
                    children: Vec::new(),
                }),
                _ => None,
            },
        )
        .await;
    {
        let mut g = nd.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: "NATIVE-AUTH-HID".into(),
            device_id: 999_999,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.3".into(),
        });
        g.conn.state = crate::machine::DeviceState::Ready;
        g.dev.bundles.insert(50, SETTINGS.into());
        g.session.tunnel = Some(tunnel);
        g.session.screen_viewers = 1;
        g.session.hid.used = Some(Instant::now());
    }
    nd.test_wait_auth_hid_open.store(true, Ordering::Release);
    let r_v1 = nd
        .run_wait_auth(
            &req_no_exp,
            "Face ID",
            Duration::from_millis(60),
            Duration::from_millis(25),
            None,
            Instant::now(),
            nd.gate.generation(),
            &mut CallCtx::default(),
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(matches!(&r_v1, Response::Error { .. }), "stub native WaitAuth must time out cleanly: {r_v1:?}");
    assert_eq!(nd.test_wait_auth_hid_closes.load(Ordering::SeqCst), 0, "active viewer must prevent HID close");
    assert!(nd.inner.lock().await.session.hid.used.is_some(), "active viewer must keep hid.used intact");

    // Now drop viewers to 0 -> Phase 1 MUST call `close_hid` (clearing `g.session.hid.used` and bumping counter).
    {
        let mut g = nd.inner.lock().await;
        g.session.screen_viewers = 0;
        g.session.hid.used = Some(Instant::now());
    }
    nd.test_wait_auth_hid_open.store(true, Ordering::Release);
    let r_v0 = nd
        .run_wait_auth(
            &req_no_exp,
            "Face ID",
            Duration::from_millis(60),
            Duration::from_millis(25),
            None,
            Instant::now(),
            nd.gate.generation(),
            &mut CallCtx::default(),
            &free,
            false,
            &mut timing,
        )
        .await;
    assert!(matches!(&r_v0, Response::Error { .. }), "stub native WaitAuth must time out cleanly: {r_v0:?}");
    assert_eq!(nd.test_wait_auth_hid_closes.load(Ordering::SeqCst), 1, "viewers==0 must release native HID");
    assert!(
        nd.inner.lock().await.session.hid.used.is_none(),
        "close_hid must clear g.session.hid.used when viewers == 0"
    );

    // Phase 1 `Ended` task must NOT close HID even when `screen_viewers == 0`.
    let (ended_task, ended_tok) =
        nd.tasks.open("Ended Native", "claude", Some("NATIVE-AUTH-HID"), vec![], None).unwrap();
    ended_task.end(ictl_tasks::End::Cancelled, "done");
    {
        let mut g = nd.inner.lock().await;
        g.session.screen_viewers = 0;
        g.session.hid.used = Some(Instant::now());
    }
    nd.test_wait_auth_hid_open.store(true, Ordering::Release);
    let r_nd_end = nd
        .run_wait_auth(
            &req_no_exp,
            "Face ID",
            Duration::from_secs(2),
            Duration::from_millis(25),
            None,
            Instant::now(),
            nd.gate.generation(),
            &mut CallCtx { task: Some(ended_tok), ..Default::default() },
            &ictl_tasks::TaskPermit::test_actor(ended_task),
            false,
            &mut timing,
        )
        .await;
    assert!(matches!(&r_nd_end, Response::Error { .. }), "{r_nd_end:?}");
    assert_eq!(nd.test_wait_auth_hid_closes.load(Ordering::SeqCst), 1, "Ended task must not call close_hid");
    assert!(nd.inner.lock().await.session.hid.used.is_some(), "Ended task must preserve hid.used");
    ax_srv.abort();
}

#[tokio::test]
async fn banner_guard_skips_lock_screen_rechecks_after_dismiss_and_call_guard_catches_springboard_banner() {
    const SB_CALL_BANNER: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" label="SpringBoard" x="0" y="0" width="430" height="932">
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="拒绝" x="260" y="64" width="44" height="44"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="接听" x="320" y="64" width="44" height="44"/>
    </XCUIElementTypeApplication>"#;
    const LOCK_NOTIF_BANNER: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" label="SpringBoard" x="0" y="0" width="430" height="932">
        <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Messages: Hey" x="16" y="54" width="398" height="84"/>
    </XCUIElementTypeApplication>"#;
    const LOCK_CUE_BANNER: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.springboard" label="SpringBoard" x="0" y="0" width="430" height="932">
        <XCUIElementTypeOther type="XCUIElementTypeOther" name="proud-lock" x="195" y="20" width="40" height="40"/>
        <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Messages: Hey" x="16" y="70" width="398" height="84"/>
    </XCUIElementTypeApplication>"#;
    const APP_BANNER: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.Preferences" label="Settings" x="0" y="0" width="430" height="932">
        <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="SecretMsg: hello" x="16" y="54" width="398" height="84"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Back" x="20" y="76" width="80" height="44"/>
    </XCUIElementTypeApplication>"#;
    const APP_CLEAR: &str = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" bundleId="com.apple.Preferences" label="Settings" x="0" y="0" width="430" height="932">
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Back" x="20" y="76" width="80" height="44"/>
    </XCUIElementTypeApplication>"#;

    // 1. Must-Fix #4 (E2E): incoming-call banner hovering on SpringBoard Home Screen is caught by `call_guard`.
    let p_sb = phone("sb-call-banner").await;
    {
        let mut s = p_sb.screen.lock().unwrap();
        s.front = SPRINGBOARD.into();
        s.page = Some(SB_CALL_BANNER.into());
    }
    // Seed fresh element cache (simulating prior observation or Native overlay).
    let list_r = p_sb
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: true },
            CallCtx::default(),
        )
        .await;
    assert!(matches!(list_r, Response::Text { .. }), "{list_r:?}");
    p_sb.acted();
    let tap = Request::Tap { x: 200.0, y: 500.0, count: 1 };
    let r_sb_call = p_sb.ask(tap.clone(), CallCtx::default()).await;
    assert!(matches!(&r_sb_call, Response::Error { .. }), "SpringBoard call banner must block tap: {r_sb_call:?}");
    assert_eq!(r_sb_call.delivery(&tap), Delivery::NotSent);
    assert_eq!(r_sb_call.failure_stage(), Some(FailureStage::Preflight));
    assert!(!p_sb.acted().iter().any(|a| a == "actions"), "zero tap actions must be sent");

    // 2. Must-Fix #5a: locked phone with lock-screen `NotificationShortLookView` MUST NOT be blocked in Block mode
    //    or swiped in Dismiss mode by `check_banner_guard_coords`.
    for mode in [crate::config::BannerGuardMode::Block, crate::config::BannerGuardMode::Dismiss] {
        let p_lock = phone_with_cfg("banner-locked-skip", |cfg| cfg.banner_guard = mode).await;
        {
            let mut s = p_lock.screen.lock().unwrap();
            s.front = SPRINGBOARD.into();
            s.locked = true;
            s.page = Some(LOCK_NOTIF_BANNER.into());
        }
        p_lock.acted();
        let top_tap = Request::Tap { x: 100.0, y: 90.0, count: 1 };
        let free = ictl_tasks::TaskPermit::test_free();
        let mut g = p_lock.d.inner.lock().await;
        g.cache.unlocked_at = None;
        let mut probe =
            crate::tools::env_guard::LockProbeCache { foreground_live: Some(SPRINGBOARD.into()), overlay: None };
        let res = p_lock.d.check_banner_guard_coords(&mut g, &top_tap, &free, false, false, &mut probe).await;
        assert_eq!(res, Ok(false), "locked phone must skip banner_guard ({mode:?}): {res:?}");
        assert!(
            !p_lock.acted().iter().any(|a| a == "actions"),
            "locked phone must not receive any dismiss swipe ({mode:?})"
        );

        // Also when tree carries explicit `proud-lock` cue (even if `/wda/locked` claims unlocked).
        {
            let mut s = p_lock.screen.lock().unwrap();
            s.locked = false;
            s.page = Some(LOCK_CUE_BANNER.into());
        }
        probe.overlay = None;
        g.cache.elements = None;
        let res_cue = p_lock.d.check_banner_guard_coords(&mut g, &top_tap, &free, false, false, &mut probe).await;
        assert_eq!(res_cue, Ok(false), "proud-lock cue must skip banner_guard ({mode:?}): {res_cue:?}");
    }

    // 3. Must-Fix #5b: `Dismiss` clears screenshot/swiped caches + updates `acted_at`, fails closed when
    //    `fg_after == None`, and triggers `call_guard` if dismissing reveals `InCallService`.
    let p_dis = phone_with_cfg("banner-dismiss-hardened", |cfg| {
        cfg.banner_guard = crate::config::BannerGuardMode::Dismiss;
    })
    .await;
    let top_tap = Request::Tap { x: 100.0, y: 90.0, count: 1 };

    // 3a. `fg_after == None` (activeAppInfo fails after dismiss swipe) -> fail-closed NotSent/Preflight, only 1 swipe,
    //     and screenshot/swiped caches cleared + `acted_at` updated.
    {
        let mut s = p_dis.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.page = Some(APP_BANNER.into());
        s.page_after_actions = Some(APP_CLEAR.into());
        s.fail_active_app_after_actions = true;
        s.acted.clear();
    }
    let t_before_dismiss = Instant::now();
    {
        let raw_png = imaging::solid_png_for_test(4, 4, [40, 80, 120, 255]);
        let (decoded, thumb) = imaging::decode_with_thumb(&raw_png).unwrap();
        let mut g = p_dis.d.inner.lock().await;
        g.cache.screenshot = Some(crate::core::CachedShot {
            at: Instant::now(),
            img: Arc::new(decoded),
            thumb,
            png_len: raw_png.len(),
            via: "WDA",
            foreground_bundle: Some(SETTINGS.into()),
        });
        g.cache.swiped_tree = Some(crate::core::Swiped::now(
            ictl_ui::parse_tree(APP_BANNER, ScreenSize { width: 430.0, height: 932.0 }),
            true,
        ));
        g.cache.acted_at = None;
    }
    let r_fg_err = p_dis.ask(top_tap.clone(), CallCtx::default()).await;
    assert!(matches!(&r_fg_err, Response::Error { .. }), "unreadable fg_after must fail closed: {r_fg_err:?}");
    assert_eq!(r_fg_err.delivery(&top_tap), Delivery::NotSent);
    assert_eq!(r_fg_err.failure_stage(), Some(FailureStage::Preflight));
    assert_eq!(
        p_dis.screen.lock().unwrap().acted.iter().filter(|a| a.as_str() == "actions").count(),
        1,
        "only dismiss swipe should be sent; original tap must not fire"
    );
    {
        let g = p_dis.d.inner.lock().await;
        assert!(g.cache.screenshot.is_none(), "dismiss must clear cached screenshot");
        assert!(g.cache.swiped_tree.is_none(), "dismiss must clear swiped_tree");
        assert!(g.cache.swiped_snap.is_none(), "dismiss must clear swiped_snap");
        assert!(g.cache.acted_at.is_some_and(|t| t >= t_before_dismiss), "dismiss must update acted_at");
    }

    // 3b. Dismiss reveals `InCallService` inside an AI task -> `call_guard` pauses task and blocks original tap!
    {
        let mut s = p_dis.screen.lock().unwrap();
        s.fail_active_app = false;
        s.front = SETTINGS.into();
        s.page = Some(APP_BANNER.into());
        s.page_after_actions = Some(APP_CLEAR.into());
        s.front_after_actions = Some(crate::tools::env_guard::INCALL_SERVICE_BUNDLE.into());
        s.acted.clear();
    }
    let (task, token) = p_dis.d.tasks.open("Dismiss Call Guard", "claude", Some(UDID), vec![], None).unwrap();
    let r_incall = p_dis.ask(top_tap.clone(), CallCtx { task: Some(token), ..Default::default() }).await;
    assert!(
        matches!(&r_incall, Response::Error { message, .. } if message.contains("InCallService")),
        "dismiss revealing InCallService must trigger call_guard: {r_incall:?}"
    );
    assert_eq!(r_incall.delivery(&top_tap), Delivery::NotSent);
    assert_eq!(r_incall.failure_stage(), Some(FailureStage::Preflight));
    assert_eq!(task.wait_state(), ictl_tasks::TaskWaitState::Held, "call_guard after dismiss must pause AI task");
    assert_eq!(
        p_dis.screen.lock().unwrap().acted.iter().filter(|a| a.as_str() == "actions").count(),
        1,
        "only dismiss swipe should be sent; original tap must not fire into InCallService"
    );
    task.end(ictl_tasks::End::Completed, "done");
}

#[tokio::test]
async fn query_element_warms_cache_keeps_screen_gen_redacts_secrets_and_enforces_privacy() {
    use crate::protocol::{Data, ElementSelector, MatchMode};

    let long_order = "ORD-".to_owned() + &"9".repeat(260);
    let page = format!(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="Shop" x="0" y="0" width="430" height="932">
            <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="100" width="430" height="60">
                <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Alice" x="16" y="110" width="120" height="40"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del_alice" x="320" y="110" width="90" height="40"/>
            </XCUIElementTypeCell>
            <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="170" width="430" height="60">
                <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Bob" x="16" y="180" width="120" height="40"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del_bob" x="320" y="180" width="90" height="40"/>
            </XCUIElementTypeCell>
            <XCUIElementTypeTextField type="XCUIElementTypeTextField" label="Order" name="order_id" value="{long_order}" x="20" y="260" width="380" height="44"/>
            <XCUIElementTypeSecureTextField type="XCUIElementTypeSecureTextField" label="Password" name="pwd_labeled" value="••••••" x="20" y="320" width="380" height="44"/>
            <XCUIElementTypeSecureTextField type="XCUIElementTypeSecureTextField" value="••••••••" x="20" y="380" width="380" height="44"/>
            <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="验证码 482910" x="20" y="450" width="300" height="36"/>
            <XCUIElementTypeButton type="XCUIElementTypeButton" label="Go" x="20" y="520" width="120" height="44"/>
        </XCUIElementTypeApplication>"#
    );

    let p = phone("query-element").await;
    p.screen.lock().unwrap().page = Some(page.clone());

    let gen_before = p.d.inner.lock().await.screen_gen;
    assert!(p.d.inner.lock().await.cache.elements.is_none());

    // 1. Scoped QueryElement matches Bob's row only, returns full HitElementData, warms cache, and never bumps screen_gen.
    let q_bob = p
        .ask(
            Request::QueryElement {
                text: "Delete".into(),
                index: 0,
                max_age_ms: 0,
                selector: ElementSelector { within: Some("Bob".into()), mode: MatchMode::Exact, ..Default::default() },
            },
            CallCtx::default(),
        )
        .await;
    assert_eq!(q_bob.screen_gen(), Some(gen_before), "QueryElement must not bump screen_gen: {q_bob:?}");
    let Response::Text { data: Some(Data::Element { element: Some(hit_bob), absence_unverified: false }), .. } = q_bob
    else {
        panic!("expected matched Bob Delete button, got {q_bob:?}");
    };
    assert_eq!(hit_bob.name, "del_bob");
    assert_eq!(hit_bob.element.kind, "Button");
    assert!(p.d.inner.lock().await.cache.elements.is_some(), "QueryElement must warm g.cache.elements");

    // 2. Subsequent QueryElement(max_age_ms=10_000) and TapElement(max_age_ms=10_000) reuse the warmed cache (0 RTT).
    p.screen.lock().unwrap().source_delay = Duration::from_millis(250);
    let t0 = Instant::now();
    let q_long = p
        .ask(
            Request::QueryElement {
                text: String::new(),
                index: 0,
                max_age_ms: 10_000,
                selector: ElementSelector { id: Some("order_id".into()), ..Default::default() },
            },
            CallCtx::default(),
        )
        .await;
    let elapsed_q = t0.elapsed();
    assert!(elapsed_q < Duration::from_millis(120), "cached QueryElement should skip WDA walk, took {elapsed_q:?}");
    assert_eq!(q_long.screen_gen(), Some(gen_before));
    let Response::Text { data: Some(Data::Element { element: Some(hit_order), absence_unverified: false }), .. } =
        q_long
    else {
        panic!("expected order_id hit, got {q_long:?}");
    };
    assert_eq!(hit_order.value, long_order, "QueryElement must not truncate >200 char value");
    assert_eq!(hit_order.element.label, "Order");

    // 3. Index selection & miss behavior on the same warmed cache.
    let q_idx1 = p
        .ask(
            Request::QueryElement {
                text: "Delete".into(),
                index: 1,
                max_age_ms: 10_000,
                selector: ElementSelector::default(),
            },
            CallCtx::default(),
        )
        .await;
    let Response::Text { data: Some(Data::Element { element: Some(hit_idx1), absence_unverified: false }), .. } =
        q_idx1
    else {
        panic!("expected index 1 Delete, got {q_idx1:?}");
    };
    assert_eq!(hit_idx1.name, "del_bob");

    let q_miss = p
        .ask(
            Request::QueryElement {
                text: "Delete".into(),
                index: 2,
                max_age_ms: 10_000,
                selector: ElementSelector::default(),
            },
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(q_miss, Response::Text { data: Some(Data::Element { element: None, absence_unverified: false }), .. }),
        "out-of-range index on complete non-empty tree must return verified None: {q_miss:?}"
    );

    // 4. SecureTextField hard redaction: value is always empty, and unlabeled SecureTextField never leaks bullets via label.
    let q_pwd_labeled = p
        .ask(
            Request::QueryElement {
                text: String::new(),
                index: 0,
                max_age_ms: 10_000,
                selector: ElementSelector { kind: Some("SecureTextField".into()), ..Default::default() },
            },
            CallCtx::default(),
        )
        .await;
    let Response::Text {
        text: pwd_text,
        data: Some(Data::Element { element: Some(hit_pwd), absence_unverified: false }),
        ..
    } = q_pwd_labeled
    else {
        panic!("expected labeled SecureTextField, got {q_pwd_labeled:?}");
    };
    assert_eq!(hit_pwd.element.kind, "SecureTextField");
    assert_eq!(hit_pwd.element.label, "Password");
    assert!(hit_pwd.value.is_empty(), "SecureTextField value must be cleared: {hit_pwd:?}");
    assert!(!pwd_text.contains('•'), "summary must not leak bullets: {pwd_text}");

    let q_pwd_unlabeled = p
        .ask(
            Request::QueryElement {
                text: String::new(),
                index: 1,
                max_age_ms: 10_000,
                selector: ElementSelector { kind: Some("SecureTextField".into()), ..Default::default() },
            },
            CallCtx::default(),
        )
        .await;
    let Response::Text {
        text: pwd2_text,
        data: Some(Data::Element { element: Some(hit_pwd2), absence_unverified: false }),
        ..
    } = q_pwd_unlabeled
    else {
        panic!("expected unlabeled SecureTextField, got {q_pwd_unlabeled:?}");
    };
    assert!(hit_pwd2.value.is_empty(), "unlabeled SecureTextField value must be cleared: {hit_pwd2:?}");
    assert!(
        hit_pwd2.element.label.is_empty(),
        "unlabeled SecureTextField label must not fall back to value: {hit_pwd2:?}"
    );
    assert!(!pwd2_text.contains('•'), "summary must not leak bullets: {pwd2_text}");

    // 5. Immediately following `reuse_elements: true` TapElement reuses the QueryElement-warmed tree (0 RTT) and bumps screen_gen.
    let t_tap = Instant::now();
    let tap = p
        .ask(
            Request::TapElement {
                text: "Go".into(),
                index: 0,
                max_age_ms: 10_000,
                scroll: None,
                selector: ElementSelector::default(),
                method: Default::default(),
            },
            CallCtx::default(),
        )
        .await;
    let elapsed_tap = t_tap.elapsed();
    assert!(matches!(tap, Response::Text { .. }), "cached TapElement should succeed: {tap:?}");
    assert!(
        elapsed_tap < Duration::from_millis(120),
        "TapElement after QueryElement should reuse cache, took {elapsed_tap:?}"
    );
    assert_eq!(tap.screen_gen(), Some(gen_before + 1));

    // 6. Stale `expect_screen_gen` fails closed at preflight without bumping screen_gen.
    let stale = p
        .ask(
            Request::QueryElement { text: "Go".into(), index: 0, max_age_ms: 0, selector: ElementSelector::default() },
            CallCtx { expect_screen_gen: Some(gen_before), ..Default::default() },
        )
        .await;
    assert!(stale.is_stale_screen(), "stale QueryElement must be rejected: {stale:?}");
    assert_eq!(stale.screen_gen(), Some(gen_before + 1));

    // 7. `QueryElement` must NOT clear `must_look_first` after human takeover + handback (`ictl_tasks::observes() == false`),
    //    so an uninspected `iphone_batch` cannot bypass `look_first()` with a leading `when`/`read_field` probe; a full
    //    screen observation (`ListElements`) is still required before the subsequent `Tap` is admitted.
    p.screen.lock().unwrap().source_delay = Duration::ZERO;
    let (task, token) = p.d.tasks.open("Query Must Not Clear Recheck", "claude", Some(UDID), vec![], None).unwrap();
    task_ctrl(&p.d.tasks, task.id(), "takeover", None, false, None).await;
    task_ctrl(&p.d.tasks, task.id(), "handback", None, false, None).await;
    let blocked_tap = p
        .ask(Request::Tap { x: 40.0, y: 540.0, count: 1 }, CallCtx { task: Some(token.clone()), ..Default::default() })
        .await;
    assert!(
        matches!(blocked_tap, Response::Error { .. }),
        "tap before observing after handback must be blocked: {blocked_tap:?}"
    );
    let q_probe = p
        .ask(
            Request::QueryElement { text: "Go".into(), index: 0, max_age_ms: 0, selector: ElementSelector::default() },
            CallCtx { task: Some(token.clone()), ..Default::default() },
        )
        .await;
    assert!(matches!(q_probe, Response::Text { .. }), "QueryElement probe is read-only: {q_probe:?}");
    let still_blocked_tap = p
        .ask(Request::Tap { x: 40.0, y: 540.0, count: 1 }, CallCtx { task: Some(token.clone()), ..Default::default() })
        .await;
    assert!(
        matches!(still_blocked_tap, Response::Error { .. }),
        "QueryElement must NOT clear must_look_first before a subsequent Tap: {still_blocked_tap:?}"
    );
    let full_obs = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx { task: Some(token.clone()), ..Default::default() },
        )
        .await;
    assert!(matches!(full_obs, Response::Text { .. }), "ListElements observation should succeed: {full_obs:?}");
    let allowed_tap =
        p.ask(Request::Tap { x: 40.0, y: 540.0, count: 1 }, CallCtx { task: Some(token), ..Default::default() }).await;
    assert!(
        matches!(allowed_tap, Response::Text { .. }),
        "Tap must succeed once ListElements cleared must_look_first: {allowed_tap:?}"
    );
    task.end(ictl_tasks::End::Completed, "done");

    // 8. Privacy guard: OTP anti-oracle + protected foreground hard deny.
    let p_priv = phone_with_cfg("query-element-privacy", |cfg| cfg.privacy_policy.enabled = true).await;
    p_priv.screen.lock().unwrap().page = Some(page);

    let q_otp_oracle = p_priv
        .ask(
            Request::QueryElement {
                text: "482910".into(),
                index: 0,
                max_age_ms: 0,
                selector: ElementSelector::default(),
            },
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(
            q_otp_oracle,
            Response::Text { data: Some(Data::Element { element: None, absence_unverified: false }), .. }
        ),
        "OTP must not be queryable under privacy_active (anti-oracle): {q_otp_oracle:?}"
    );

    let q_otp_label = p_priv
        .ask(
            Request::QueryElement {
                text: "验证码".into(),
                index: 0,
                max_age_ms: 0,
                selector: ElementSelector::default(),
            },
            CallCtx::default(),
        )
        .await;
    let Response::Text { data: Some(Data::Element { element: Some(hit_otp), absence_unverified: false }), .. } =
        q_otp_label
    else {
        panic!("expected redacted OTP element, got {q_otp_label:?}");
    };
    assert!(!hit_otp.element.label.contains("482910"), "OTP must be redacted in QueryElement label: {hit_otp:?}");

    // Protected foreground app denies QueryElement without reading the tree.
    p_priv.screen.lock().unwrap().front = "com.alipay.iphoneclient".into();
    let q_protected = p_priv
        .ask(
            Request::QueryElement { text: "Go".into(), index: 0, max_age_ms: 0, selector: ElementSelector::default() },
            CallCtx::default(),
        )
        .await;
    assert!(matches!(q_protected, Response::Error { .. }), "protected app must deny QueryElement: {q_protected:?}");
    assert_eq!(
        q_protected.delivery(&Request::QueryElement {
            text: "Go".into(),
            index: 0,
            max_age_ms: 0,
            selector: ElementSelector::default(),
        }),
        Delivery::NotSent
    );
    assert_eq!(q_protected.failure_stage(), Some(FailureStage::Preflight));

    // 9. `absence_unverified`: incomplete tree, empty tree, and `scope_unsure` flat rows all set `absence_unverified: true`
    //    when `element` is `None`, while positive matches on an incomplete tree keep `absence_unverified: false`.
    let screen = ScreenSize { width: 430.0, height: 932.0 };
    let mut incomplete_tree = elements::parse_tree(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="Big" x="0" y="0" width="430" height="932"><XCUIElementTypeButton type="XCUIElementTypeButton" label="VisibleBtn" x="20" y="100" width="120" height="44"/></XCUIElementTypeApplication>"#,
        screen,
    );
    incomplete_tree.incomplete = true;
    p.d.inner.lock().await.cache.elements = Some((Instant::now(), incomplete_tree));

    let q_inc_miss = p
        .ask(
            Request::QueryElement {
                text: "CutOffItem".into(),
                index: 0,
                max_age_ms: 10_000,
                selector: ElementSelector::default(),
            },
            CallCtx::default(),
        )
        .await;
    let Response::Text { text: inc_msg, data: Some(Data::Element { element: None, absence_unverified: true }), .. } =
        q_inc_miss
    else {
        panic!("incomplete tree miss must set absence_unverified=true: {q_inc_miss:?}");
    };
    assert!(
        inc_msg.contains("未读全") || inc_msg.contains("incomplete"),
        "summary should note incomplete/empty reason: {inc_msg}"
    );

    let q_inc_hit = p
        .ask(
            Request::QueryElement {
                text: "VisibleBtn".into(),
                index: 0,
                max_age_ms: 10_000,
                selector: ElementSelector::default(),
            },
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(
            q_inc_hit,
            Response::Text { data: Some(Data::Element { element: Some(_), absence_unverified: false }), .. }
        ),
        "positive match on incomplete tree must have absence_unverified=false: {q_inc_hit:?}"
    );

    // Empty tree sets `absence_unverified: true`.
    p.screen.lock().unwrap().page =
        Some(r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="" x="0" y="0" width="430" height="932"/>"#.into());
    let q_empty = p
        .ask(
            Request::QueryElement {
                text: "Anything".into(),
                index: 0,
                max_age_ms: 0,
                selector: ElementSelector::default(),
            },
            CallCtx::default(),
        )
        .await;
    assert!(
        matches!(q_empty, Response::Text { data: Some(Data::Element { element: None, absence_unverified: true }), .. }),
        "empty tree miss must set absence_unverified=true: {q_empty:?}"
    );

    // Ambiguous flat-tree row (`scope_unsure`) sets `absence_unverified: true`.
    p.screen.lock().unwrap().page = Some(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="List" x="0" y="0" width="430" height="932">
            <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Alice" x="16" y="300" width="50" height="30"/>
            <XCUIElementTypeButton type="XCUIElementTypeButton" label="Following" x="75" y="300" width="70" height="30"/>
            <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Bob" x="215" y="300" width="50" height="30"/>
            <XCUIElementTypeButton type="XCUIElementTypeButton" label="Follow" x="275" y="300" width="70" height="30"/>
        </XCUIElementTypeApplication>"#
            .into(),
    );
    let q_unsure = p
        .ask(
            Request::QueryElement {
                text: "Follow".into(),
                index: 0,
                max_age_ms: 0,
                selector: ElementSelector {
                    within: Some("Alice".into()),
                    mode: MatchMode::Exact,
                    ..Default::default()
                },
            },
            CallCtx::default(),
        )
        .await;
    let Response::Text {
        text: unsure_msg, data: Some(Data::Element { element: None, absence_unverified: true }), ..
    } = q_unsure
    else {
        panic!("scope_unsure miss must set absence_unverified=true: {q_unsure:?}");
    };
    assert!(
        unsure_msg.contains("作用域不明确") || unsure_msg.contains("ambiguous"),
        "summary should note scope_unsure reason: {unsure_msg}"
    );
}

async fn answer_next_confirm(d: &Arc<Daemon>, id: &str, sub: &mut ictl_tasks::Subscription, approve: bool) {
    let confirm_step = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (_, ev) = sub.rx.recv().await.unwrap();
            if ev.event == "confirm" {
                return ev.data["step"].as_u64().unwrap();
            }
        }
    })
    .await
    .expect("expected confirm event");
    let _ = d
        .handle(
            Request::TaskControl {
                id: id.to_owned(),
                action: "confirm".into(),
                step: Some(confirm_step),
                approve,
                by: Some("test".into()),
                for_pid: None,
                text: None,
            },
            Instant::now(),
            CallCtx::default(),
        )
        .await;
}

#[tokio::test]
async fn pinch_wda_dispatch_edge_preflight_banner_guard_and_sensitive_check() {
    use crate::config::BannerGuardMode;
    use crate::protocol::{Delivery, FailureStage};

    let p = phone_with_cfg("pinch-guards", |cfg| {
        cfg.banner_guard = BannerGuardMode::Block;
        cfg.guard_sensitive = true;
    })
    .await;

    // 1. Protocol-level invalid/no-op pinch fails at `check_request` (`NotSent`, `Preflight`) with 0 WDA requests.
    for bad in [
        Request::Pinch { x: 215.0, y: 466.0, scale: 1.0, rotation_deg: 0.0, duration_ms: 350 },
        Request::Pinch { x: 215.0, y: 466.0, scale: 0.05, rotation_deg: 0.0, duration_ms: 350 },
        Request::Pinch { x: 215.0, y: 466.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 50 },
        Request::Pinch { x: f64::NAN, y: 466.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 350 },
    ] {
        let r = p.ask(bad.clone(), CallCtx::default()).await;
        assert!(matches!(r, Response::Error { .. }), "must reject {bad:?}: {r:?}");
        assert_eq!(r.delivery(&bad), Delivery::NotSent);
        assert_eq!(r.failure_stage(), Some(FailureStage::Preflight));
    }
    assert!(p.screen.lock().unwrap().acted.is_empty());

    // 2. Center too close to screen edge (`x = 15 < 28`) fails preflight with 0 `/actions` calls.
    let edge_req = Request::Pinch { x: 15.0, y: 500.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 350 };
    let r_edge = p.ask(edge_req.clone(), CallCtx::default()).await;
    assert!(matches!(r_edge, Response::Error { .. }), "edge center must fail: {r_edge:?}");
    assert_eq!(r_edge.delivery(&edge_req), Delivery::NotSent);
    assert_eq!(r_edge.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.screen.lock().unwrap().acted.is_empty());

    // 3. Valid center pinch dispatches WDA W3C `/actions` and bumps `screen_gen`.
    let gen_before = p.d.inner.lock().await.screen_gen;
    let ok_req = Request::Pinch { x: 215.0, y: 500.0, scale: 2.0, rotation_deg: 30.0, duration_ms: 350 };
    let r_ok = p.ask(ok_req, CallCtx::default()).await;
    assert!(matches!(r_ok, Response::Text { .. }), "valid WDA pinch should succeed: {r_ok:?}");
    assert_eq!(r_ok.screen_gen(), Some(gen_before + 1));
    assert!(p.screen.lock().unwrap().acted.iter().any(|a| a == "actions"));

    // 4. `banner_guard = Block`: pinch whose center is below the 30% line (`y = 300 > 279.6`) but rotates a finger up
    //    into a top notification banner (`y < 279.6`) MUST be blocked at preflight (`Delivery::NotSent`).
    let banner_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="App" x="0" y="0" width="430" height="932">
        <XCUIElementTypeOther type="XCUIElementTypeOther" name="NotificationShortLookView" label="Messages, now: hi" x="12" y="54" width="406" height="190"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="OK" x="160" y="600" width="100" height="44"/>
    </XCUIElementTypeApplication>"#;
    p.screen.lock().unwrap().page = Some(banner_xml.into());
    p.screen.lock().unwrap().acted.clear();
    let banner_pinch = Request::Pinch { x: 215.0, y: 300.0, scale: 2.0, rotation_deg: 90.0, duration_ms: 350 };
    let r_ban = p.ask(banner_pinch.clone(), CallCtx::default()).await;
    assert!(matches!(r_ban, Response::Error { .. }), "pinch rotating into top banner must be blocked: {r_ban:?}");
    assert_eq!(r_ban.delivery(&banner_pinch), Delivery::NotSent);
    assert!(!p.screen.lock().unwrap().acted.iter().any(|a| a == "actions"), "blocked pinch must not send WDA /actions");

    // 5. `sensitive_check`: in an AI task, a pinch hitting a high-risk button ("立即支付") triggers confirmation.
    let pay_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="Shop" x="0" y="0" width="430" height="932">
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="立即支付" x="150" y="450" width="130" height="60"/>
    </XCUIElementTypeApplication>"#;
    p.screen.lock().unwrap().page = Some(pay_xml.into());
    p.screen.lock().unwrap().acted.clear();
    let (task, token) = p.d.tasks.open("Pinch Sensitive Test", "claude", Some(UDID), vec![], None).unwrap();
    let sens_pinch = Request::Pinch { x: 215.0, y: 480.0, scale: 2.0, rotation_deg: 0.0, duration_ms: 350 };
    let mut sub = task.subscribe().await;
    let (r_denied, ()) = tokio::join!(
        p.ask(sens_pinch.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }),
        answer_next_confirm(&p.d, task.id(), &mut sub, false)
    );
    assert!(matches!(r_denied, Response::Error { .. }), "denied sensitive pinch must fail: {r_denied:?}");
    assert_eq!(r_denied.delivery(&sens_pinch), Delivery::NotSent);
    assert!(p.screen.lock().unwrap().acted.is_empty());

    let (r_approved, ()) = tokio::join!(
        p.ask(sens_pinch, CallCtx { task: Some(token.clone()), ..Default::default() }),
        answer_next_confirm(&p.d, task.id(), &mut sub, true)
    );
    assert!(matches!(r_approved, Response::Text { .. }), "approved sensitive pinch must succeed: {r_approved:?}");
    assert!(p.screen.lock().unwrap().acted.iter().any(|a| a == "actions"));

    // 5b. Kills `M10`: pinch whose center `(215, 480)` is in empty space, while finger start `s1 = (292.4, 480)`
    //     (`scale = 0.5` on 430x932 -> `r0 = 77.4`) lands inside `"立即支付"` (`x=265..355, y=455..505`), MUST still
    //     trigger human confirmation and block WDA `/actions` when denied.
    let endpoint_pay_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="Shop" x="0" y="0" width="430" height="932">
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="立即支付" x="265" y="455" width="90" height="50"/>
    </XCUIElementTypeApplication>"#;
    p.screen.lock().unwrap().page = Some(endpoint_pay_xml.into());
    p.screen.lock().unwrap().acted.clear();
    p.d.inner.lock().await.cache.elements = None;
    let endpoint_pinch = Request::Pinch { x: 215.0, y: 480.0, scale: 0.5, rotation_deg: 0.0, duration_ms: 350 };
    let (r_ep_denied, ()) = tokio::join!(
        p.ask(endpoint_pinch.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }),
        answer_next_confirm(&p.d, task.id(), &mut sub, false)
    );
    assert!(
        matches!(r_ep_denied, Response::Error { .. }),
        "pinch hitting sensitive button only at finger endpoint s1 must prompt & fail when denied: {r_ep_denied:?}"
    );
    assert_eq!(r_ep_denied.delivery(&endpoint_pinch), Delivery::NotSent);
    assert!(
        !p.screen.lock().unwrap().acted.iter().any(|a| a == "actions"),
        "denied endpoint-hit pinch must not send WDA /actions"
    );

    let (r_ep_approved, ()) = tokio::join!(
        p.ask(endpoint_pinch, CallCtx { task: Some(token), ..Default::default() }),
        answer_next_confirm(&p.d, task.id(), &mut sub, true)
    );
    assert!(
        matches!(r_ep_approved, Response::Text { .. }),
        "approved endpoint-hit sensitive pinch must succeed: {r_ep_approved:?}"
    );
    assert!(p.screen.lock().unwrap().acted.iter().any(|a| a == "actions"));
    task.end(ictl_tasks::End::Completed, "done");
}

#[tokio::test]
async fn tap_element_method_ax_wda_preflight_refusal_and_native_sensitive_permit_enforcement() {
    use crate::protocol::{Delivery, ElementSelector, FailureStage, TapMethod};
    use ictl_ui::{Node, Rect, Source, Tree, View};

    // 1. WDA route MUST preflight-reject explicit `method: TapMethod::Ax` (`NotSent`, `Preflight`, 0 WDA requests).
    let p_wda = phone("ax-method-wda-refusal").await;
    p_wda.screen.lock().unwrap().source_calls = 0;
    let ax_req = Request::TapElement {
        text: "Go".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Ax,
    };
    let r_wda = p_wda.ask(ax_req.clone(), CallCtx::default()).await;
    assert!(matches!(r_wda, Response::Error { .. }), "WDA must reject method=ax: {r_wda:?}");
    assert_eq!(r_wda.delivery(&ax_req), Delivery::NotSent);
    assert_eq!(r_wda.failure_stage(), Some(FailureStage::Preflight));
    assert_eq!(p_wda.screen.lock().unwrap().source_calls, 0, "WDA must reject method=ax before reading /source");
    assert!(p_wda.screen.lock().unwrap().acted.is_empty());

    // 2. Native iOS 27 route: seed cached tree containing `ax_object: Some(...)` for a safe button, a high-risk
    //    button ("立即支付"), a covered button, and a partially-covered button (`TapPoint::Moved`) overlapped at its
    //    center by `System Modal`.
    let nd = crate::core::tests::test_daemon_with("ax-method-native", |cfg| {
        cfg.guard_sensitive = true;
    });
    const NATIVE_UDID: &str = "NATIVE-AX-PRESS-TEST";
    let pressed: Arc<std::sync::Mutex<Vec<ictl_ax::ObjectRef>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fail_code: Arc<std::sync::Mutex<Option<i64>>> = Arc::new(std::sync::Mutex::new(None));
    {
        let pressed_c = pressed.clone();
        let fail_c = fail_code.clone();
        *nd.test_ax_press.lock().unwrap() = Some(Arc::new(move |obj| {
            pressed_c.lock().unwrap().push(obj);
            if let Some(code) = *fail_c.lock().unwrap() {
                return Err(ictl_device::DeviceError::AxActionFailed { action: 5, code });
            }
            Ok(())
        }));
    }
    let make_native_tree = || {
        let root = Node {
            kind: "Application".into(),
            label: "Clock".into(),
            name: String::new(),
            value: String::new(),
            frame: Rect { x: 0.0, y: 0.0, w: 430.0, h: 932.0 },
            ax_object: Some((42, 1, true)),
            children: vec![
                Node {
                    kind: "Button".into(),
                    label: "Alarm".into(),
                    name: "tab_alarm".into(),
                    value: String::new(),
                    frame: Rect { x: 20.0, y: 800.0, w: 90.0, h: 50.0 },
                    ax_object: Some((42, 1001, false)),
                    children: vec![],
                },
                Node {
                    kind: "Button".into(),
                    label: "立即支付".into(),
                    name: "btn_pay".into(),
                    value: String::new(),
                    frame: Rect { x: 140.0, y: 500.0, w: 150.0, h: 50.0 },
                    ax_object: Some((42, 2002, false)),
                    children: vec![],
                },
                Node {
                    kind: "Button".into(),
                    label: "HiddenBtn".into(),
                    name: "btn_hidden".into(),
                    value: String::new(),
                    frame: Rect { x: 100.0, y: 300.0, w: 120.0, h: 44.0 },
                    ax_object: Some((42, 3003, false)),
                    children: vec![],
                },
                Node {
                    kind: "Button".into(),
                    label: "PartialBtn".into(),
                    name: "btn_partial".into(),
                    value: String::new(),
                    frame: Rect { x: 10.0, y: 280.0, w: 200.0, h: 44.0 },
                    ax_object: Some((42, 5005, false)),
                    children: vec![],
                },
                Node {
                    kind: "Alert".into(),
                    label: "System Modal".into(),
                    name: String::new(),
                    value: String::new(),
                    frame: Rect { x: 50.0, y: 260.0, w: 330.0, h: 150.0 },
                    ax_object: Some((99, 4004, false)),
                    children: vec![],
                },
            ],
        };
        let src = Source {
            roots: vec![root],
            app_bundle: Some("com.apple.mobiletimer".into()),
            app_pid: Some(42),
            incomplete: false,
        };
        Tree::of(&src, View { screen: ScreenSize { width: 430.0, height: 932.0 }, rotation: None })
    };
    {
        let mut g = nd.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: NATIVE_UDID.into(),
            device_id: 1,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.3".into(),
        });
        g.conn.state = crate::machine::DeviceState::Ready;
        g.cache.unlocked_at = Some(Instant::now());
        g.cache.elements = Some((Instant::now(), make_native_tree()));
    }

    // 2a. Normal button with `method: TapMethod::Ax` invokes `native_ax_press` with exact `ObjectRef(42, 1001, false)`.
    let r_alarm = ictl_l10n::scope(
        ictl_l10n::Lang::En,
        nd.handle(
            Request::TapElement {
                text: "Alarm".into(),
                index: 0,
                max_age_ms: 10_000,
                scroll: None,
                selector: ElementSelector::default(),
                method: TapMethod::Ax,
            },
            Instant::now(),
            CallCtx::default(),
        ),
    )
    .await;
    let Response::Text { text: alarm_text, .. } = r_alarm else {
        panic!("expected native ax press success, got {r_alarm:?}");
    };
    assert!(alarm_text.contains("(ax)"), "summary must indicate ax method: {alarm_text}");
    assert_eq!(*pressed.lock().unwrap(), vec![ictl_ax::ObjectRef { pid: 42, id: 1001, is_app: false }]);

    // 2a-ii. Partially covered button (`TapPoint::Moved`) with `method: TapMethod::Ax` invokes `native_ax_press`
    //        and MUST NOT claim it "tapped an uncovered part at (x, y)" since AX activates by object ref.
    {
        let mut g = nd.inner.lock().await;
        g.cache.unlocked_at = Some(Instant::now());
        g.cache.elements = Some((Instant::now(), make_native_tree()));
    }
    pressed.lock().unwrap().clear();
    let r_partial = ictl_l10n::scope(
        ictl_l10n::Lang::En,
        nd.handle(
            Request::TapElement {
                text: "PartialBtn".into(),
                index: 0,
                max_age_ms: 10_000,
                scroll: None,
                selector: ElementSelector::default(),
                method: TapMethod::Ax,
            },
            Instant::now(),
            CallCtx::default(),
        ),
    )
    .await;
    let Response::Text { text: partial_text, .. } = r_partial else {
        panic!("expected native ax press success on PartialBtn, got {r_partial:?}");
    };
    assert!(partial_text.contains("(ax)"), "summary must indicate ax method: {partial_text}");
    assert!(
        !partial_text.contains("uncovered part") && !partial_text.contains("改点没被盖住"),
        "method=ax reply must not claim coordinate shift to uncovered part: {partial_text}"
    );
    assert_eq!(*pressed.lock().unwrap(), vec![ictl_ax::ObjectRef { pid: 42, id: 5005, is_app: false }]);

    // 2b. `TapPoint::Covered` button MUST still return `tapped_nothing: true` with 0 `native_ax_press` calls.
    {
        let mut g = nd.inner.lock().await;
        g.cache.unlocked_at = Some(Instant::now());
        g.cache.elements = Some((Instant::now(), make_native_tree()));
    }
    pressed.lock().unwrap().clear();
    let r_cov = ictl_l10n::scope(
        ictl_l10n::Lang::En,
        nd.handle(
            Request::TapElement {
                text: "HiddenBtn".into(),
                index: 0,
                max_age_ms: 10_000,
                scroll: None,
                selector: ElementSelector::default(),
                method: TapMethod::Ax,
            },
            Instant::now(),
            CallCtx::default(),
        ),
    )
    .await;
    assert!(
        matches!(r_cov, Response::Text { outcome: Some(ref o), .. } if o.tapped_nothing),
        "covered element must return tapped_nothing even with method=ax: {r_cov:?}"
    );
    assert!(pressed.lock().unwrap().is_empty());

    // 2c. D31 witness: high-risk button ("立即支付") in an AI task with `method: TapMethod::Ax` MUST ask confirmation;
    //     denial -> 0 press calls; approval -> consumes `SensitivePermit` and presses `ObjectRef(42, 2002, false)`.
    let (task, token) = nd.tasks.open("AX Press Sensitive", "claude", Some(NATIVE_UDID), vec![], None).unwrap();
    {
        let mut g = nd.inner.lock().await;
        g.cache.unlocked_at = Some(Instant::now());
        g.cache.elements = Some((Instant::now(), make_native_tree()));
    }
    let pay_ax = Request::TapElement {
        text: "立即支付".into(),
        index: 0,
        max_age_ms: 10_000,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Ax,
    };
    let mut sub = task.subscribe().await;
    let (r_pay_no, ()) = tokio::join!(
        ictl_l10n::scope(
            ictl_l10n::Lang::En,
            nd.handle(pay_ax.clone(), Instant::now(), CallCtx { task: Some(token.clone()), ..Default::default() }),
        ),
        answer_next_confirm(&nd, task.id(), &mut sub, false)
    );
    assert!(matches!(r_pay_no, Response::Error { .. }), "denied ax press must fail: {r_pay_no:?}");
    assert!(pressed.lock().unwrap().is_empty(), "denied sensitive ax press must never fire");

    {
        let mut g = nd.inner.lock().await;
        g.cache.unlocked_at = Some(Instant::now());
        g.cache.elements = Some((Instant::now(), make_native_tree()));
    }
    let (r_pay_yes, ()) = tokio::join!(
        ictl_l10n::scope(
            ictl_l10n::Lang::En,
            nd.handle(pay_ax, Instant::now(), CallCtx { task: Some(token), ..Default::default() }),
        ),
        async {
            let confirm_step = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let (_, ev) = sub.rx.recv().await.unwrap();
                    if ev.event == "confirm" {
                        return ev.data["step"].as_u64().unwrap();
                    }
                }
            })
            .await
            .expect("expected confirm event");
            // Re-seed tree cache right before approval so post-confirmation anti-TOCTOU re-check verifies live target.
            nd.inner.lock().await.cache.elements = Some((Instant::now(), make_native_tree()));
            let _ = nd
                .handle(
                    Request::TaskControl {
                        id: task.id().to_owned(),
                        action: "confirm".into(),
                        step: Some(confirm_step),
                        approve: true,
                        by: Some("test".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
        }
    );
    assert!(matches!(r_pay_yes, Response::Text { .. }), "approved ax press must succeed: {r_pay_yes:?}");
    assert_eq!(*pressed.lock().unwrap(), vec![ictl_ax::ObjectRef { pid: 42, id: 2002, is_app: false }]);
    task.end(ictl_tasks::End::Completed, "done");

    // 2d. `DeviceError::AxActionFailed` maps cleanly to `Delivery::NotSent` + `FailureStage::Send`.
    *fail_code.lock().unwrap() = Some(-25204);
    {
        let mut g = nd.inner.lock().await;
        g.cache.unlocked_at = Some(Instant::now());
        g.cache.elements = Some((Instant::now(), make_native_tree()));
    }
    let fail_req = Request::TapElement {
        text: "Alarm".into(),
        index: 0,
        max_age_ms: 10_000,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Ax,
    };
    let r_ax_err =
        ictl_l10n::scope(ictl_l10n::Lang::En, nd.handle(fail_req.clone(), Instant::now(), CallCtx::default())).await;
    assert!(matches!(r_ax_err, Response::Error { .. }), "AxActionFailed must return Error: {r_ax_err:?}");
    assert_eq!(r_ax_err.delivery(&fail_req), Delivery::NotSent);
    assert_eq!(r_ax_err.failure_stage(), Some(FailureStage::Send));
}

#[tokio::test]
async fn afc_lane_apart_pull_push_sandbox_allowlist_and_task_confirmations() {
    use crate::protocol::{AfcDirection, Data, Delivery, FailureStage};
    use std::collections::HashMap;

    let p = phone("afc-lane-apart").await;
    let store: Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>> = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let fail_pull: Arc<std::sync::atomic::AtomicBool> = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pause_on_pull: Arc<std::sync::Mutex<Option<Arc<ictl_tasks::Task>>>> = Arc::new(std::sync::Mutex::new(None));
    let pause_on_push: Arc<std::sync::Mutex<Option<Arc<ictl_tasks::Task>>>> = Arc::new(std::sync::Mutex::new(None));
    let calls: Arc<std::sync::atomic::AtomicUsize> = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let s_pull = store.clone();
        let s_push = store.clone();
        let fp = fail_pull.clone();
        let pp_pull = pause_on_pull.clone();
        let pp_push = pause_on_push.clone();
        let c_pull = calls.clone();
        let c_push = calls.clone();
        *p.d.test_afc.lock().unwrap() = Some(crate::afc::TestAfcBackend {
            pull: Arc::new(move |remote, w, max_bytes, may_continue| {
                c_pull.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(t) = pp_pull.lock().unwrap().take() {
                    let _ = w.write_all(b"partial-chunk-before-pause");
                    t.pause_by_system("test pause mid-pull");
                    assert!(!may_continue(), "may_continue() must immediately turn false after mid-pull task pause");
                    return Err(ictl_device::DeviceError::Idevice("aborted mid-stream on task pause".into()));
                }
                if fp.load(std::sync::atomic::Ordering::SeqCst) {
                    let _ = w.write_all(b"partial-bytes");
                    return Err(ictl_device::DeviceError::Idevice("simulated mid-stream abort".into()));
                }
                let data =
                    s_pull.lock().unwrap().get(remote).cloned().ok_or_else(|| {
                        ictl_device::DeviceError::InvalidInput(ictl_l10n::text!("不存在", "not found"))
                    })?;
                if data.len() as u64 > max_bytes {
                    return Err(ictl_device::DeviceError::InvalidInput(ictl_l10n::text!("超限", "oversize")));
                }
                w.write_all(&data)?;
                Ok(data.len() as u64)
            }),
            push: Arc::new(move |remote, r, max_bytes, may_continue| {
                c_push.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(t) = pp_push.lock().unwrap().take() {
                    t.pause_by_system("test pause mid-push");
                    assert!(!may_continue(), "may_continue() must immediately turn false after mid-push task pause");
                    return Err(ictl_device::DeviceError::Idevice("aborted mid-stream on task pause".into()));
                }
                let mut buf = Vec::new();
                r.read_to_end(&mut buf)?;
                if buf.len() as u64 > max_bytes {
                    return Err(ictl_device::DeviceError::InvalidInput(ictl_l10n::text!("超限", "oversize")));
                }
                let n = buf.len() as u64;
                s_push.lock().unwrap().insert(remote.to_owned(), buf);
                Ok(n)
            }),
        });
    }

    // 1. Disallowed push directories and traversal paths fail at `check_request` (`NotSent`, `Preflight`, 0 calls).
    for bad in [
        Request::AfcPush { local_rel_path: "a.bin".into(), remote_path: "/PhotoData/Photos.sqlite".into() },
        Request::AfcPush { local_rel_path: "a.bin".into(), remote_path: "/iTunes_Control/x".into() },
        Request::AfcPush { local_rel_path: "../etc/passwd".into(), remote_path: "/Downloads/x".into() },
        Request::AfcPush { local_rel_path: "/etc/passwd".into(), remote_path: "/Downloads/x".into() },
        Request::AfcPull { remote_path: "/Downloads/../PhotoData/a".into(), local_rel_path: None },
        Request::AfcPull { remote_path: "/Downloads/a.bin".into(), local_rel_path: Some("../../escape".into()) },
    ] {
        let r = p.ask(bad.clone(), CallCtx::default()).await;
        assert!(matches!(r, Response::Error { .. }), "must reject {bad:?}: {r:?}");
        assert_eq!(r.delivery(&bad), Delivery::NotSent);
        assert_eq!(r.failure_stage(), Some(FailureStage::Preflight));
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // 2. Round-trip push -> pull through `<data_dir>/files/`: SHA-256 matches, push bumps screen_gen, pull does not.
    let files_root = p.d.cfg.data_dir.join(crate::afc::FILES_SUBDIR);
    ictl_fs::ensure_private_dir(&files_root).unwrap();
    let payload = b"batch-d-pr2-afc-payload-0123456789";
    std::fs::write(files_root.join("upload.txt"), payload).unwrap();

    let gen0 = p.d.inner.lock().await.screen_gen;
    let r_push = p
        .ask(
            Request::AfcPush { local_rel_path: "upload.txt".into(), remote_path: "/Downloads/hello.txt".into() },
            CallCtx::default(),
        )
        .await;
    let Response::Text { data: Some(Data::AfcTransfer(push_data)), .. } = &r_push else {
        panic!("expected AfcTransfer push reply, got {r_push:?}");
    };
    assert_eq!(push_data.direction, AfcDirection::Push);
    assert_eq!(push_data.remote_path, "/Downloads/hello.txt");
    assert_eq!(push_data.local_rel_path, "upload.txt");
    assert_eq!(push_data.bytes, payload.len() as u64);
    assert_eq!(r_push.screen_gen(), Some(gen0 + 1), "AfcPush must bump screen_gen");

    let r_pull = p
        .ask(Request::AfcPull { remote_path: "/Downloads/hello.txt".into(), local_rel_path: None }, CallCtx::default())
        .await;
    let Response::Text { data: Some(Data::AfcTransfer(pull_data)), .. } = &r_pull else {
        panic!("expected AfcTransfer pull reply, got {r_pull:?}");
    };
    assert_eq!(pull_data.direction, AfcDirection::Pull);
    assert_eq!(pull_data.local_rel_path, "pull/hello.txt");
    assert_eq!(pull_data.bytes, payload.len() as u64);
    assert_eq!(pull_data.sha256, push_data.sha256, "round-trip SHA-256 must match");
    assert_eq!(std::fs::read(&pull_data.host_path).unwrap(), payload);
    assert_eq!(p.d.inner.lock().await.screen_gen, gen0 + 1, "AfcPull must not bump screen_gen");

    // 3. Mid-pull failure leaves NO `.tmp-afc-*` partial file behind in `<data_dir>/files/pull/`.
    fail_pull.store(true, std::sync::atomic::Ordering::SeqCst);
    let r_abort = p
        .ask(
            Request::AfcPull {
                remote_path: "/Downloads/hello.txt".into(),
                local_rel_path: Some("pull/aborted.bin".into()),
            },
            CallCtx::default(),
        )
        .await;
    assert!(matches!(r_abort, Response::Error { .. }));
    assert!(!files_root.join("pull/aborted.bin").exists());
    for ent in std::fs::read_dir(files_root.join("pull")).unwrap() {
        let name = ent.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".tmp-afc-"), "stale temp file left behind: {name}");
    }
    fail_pull.store(false, std::sync::atomic::Ordering::SeqCst);

    // 4. AI task (even unscoped): `/DCIM` pull AND any push MUST prompt for human confirmation!
    store.lock().unwrap().insert("/DCIM/100APPLE/IMG_0001.JPG".into(), b"jpeg-bytes".to_vec());
    let (task, token) = p.d.tasks.open("AFC Task Guard", "claude", Some(UDID), vec![], None).unwrap();
    let calls_before = calls.load(std::sync::atomic::Ordering::SeqCst);

    let mut sub = task.subscribe().await;
    for req in [
        Request::AfcPull { remote_path: "/DCIM/100APPLE/IMG_0001.JPG".into(), local_rel_path: Some("dcim.jpg".into()) },
        Request::AfcPush { local_rel_path: "upload.txt".into(), remote_path: "/Downloads/task.txt".into() },
    ] {
        let answer_fut = async {
            let confirm_step = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let (_, ev) = sub.rx.recv().await.unwrap();
                    if ev.event == "confirm" {
                        return ev.data["step"].as_u64().unwrap();
                    }
                }
            })
            .await
            .expect("expected AFC confirm event");
            let _ =
                p.d.handle(
                    Request::TaskControl {
                        id: task.id().to_owned(),
                        action: "confirm".into(),
                        step: Some(confirm_step),
                        approve: false,
                        by: Some("test".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
        };
        let (r, ()) =
            tokio::join!(p.ask(req.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }), answer_fut);
        assert!(matches!(r, Response::Error { .. }), "denied task AFC op must fail: {r:?}");
        assert_eq!(r.delivery(&req), Delivery::NotSent);
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), calls_before, "denied AFC ops must not hit backend");
    task.end(ictl_tasks::End::Completed, "done");

    // 5. Must-Fix #4a: queued-on-`afc_lock` AI task pause MUST drop `afc_lock` before awaiting `wait_running` so
    //    manual CLI `AfcPull` runs immediately without starvation, and stopping the paused task returns `NotSent`
    //    with 0 backend calls for the AI request.
    let (task2, token2) = p.d.tasks.open("AFC Queue Lock Test", "claude", Some(UDID), vec![], None).unwrap();
    let calls_before_q = calls.load(std::sync::atomic::Ordering::SeqCst);
    let held_afc = p.d.afc_lock.lock().await;
    let ai_req_sample = Request::AfcPull {
        remote_path: "/Downloads/hello.txt".into(),
        local_rel_path: Some("pull/ai-queued.txt".into()),
    };
    let (r_ai_stopped, r_manual) =
        tokio::join!(p.ask(ai_req_sample.clone(), CallCtx { task: Some(token2), ..Default::default() }), async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            task_ctrl(&p.d.tasks, task2.id(), "pause", None, false, None).await;
            drop(held_afc);

            // Manual non-task pull MUST succeed immediately even though `task2` is paused and waiting to resume!
            let r_manual = tokio::time::timeout(
                Duration::from_secs(2),
                p.ask(
                    Request::AfcPull {
                        remote_path: "/Downloads/hello.txt".into(),
                        local_rel_path: Some("pull/manual-unblocked.txt".into()),
                    },
                    CallCtx::default(),
                ),
            )
            .await
            .expect("manual CLI AfcPull must not be starved while paused AI task waits to resume");

            task_ctrl(&p.d.tasks, task2.id(), "stop", None, false, None).await;
            r_manual
        });
    assert!(matches!(r_manual, Response::Text { .. }), "manual AfcPull should succeed: {r_manual:?}");
    assert!(matches!(r_ai_stopped, Response::Error { .. }), "stopped AI pull must fail: {r_ai_stopped:?}");
    assert_eq!(r_ai_stopped.delivery(&ai_req_sample), Delivery::NotSent);
    assert_eq!(r_ai_stopped.failure_stage(), Some(FailureStage::Preflight));
    assert!(!files_root.join("pull/ai-queued.txt").exists(), "stopped AI pull must not write local file");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        calls_before_q + 1,
        "only the manual pull may hit the AFC backend (0 calls for stopped AI pull)"
    );

    // 6. Must-Fix #4b: mid-stream task pause immediately flips `may_continue()` to `false`, aborting `AfcPull`
    //    (cleaning up `.tmp-afc-*` with zero target file) and `AfcPush` (never committing remote write).
    let (task3, token3) = p.d.tasks.open("AFC Midstream Pause", "claude", Some(UDID), vec![], None).unwrap();
    *pause_on_pull.lock().unwrap() = Some(task3.clone());
    let r_mid_pull = p
        .ask(
            Request::AfcPull {
                remote_path: "/Downloads/hello.txt".into(),
                local_rel_path: Some("pull/paused-mid.bin".into()),
            },
            CallCtx { task: Some(token3.clone()), ..Default::default() },
        )
        .await;
    assert!(matches!(r_mid_pull, Response::Error { .. }), "mid-pull pause must abort: {r_mid_pull:?}");
    assert!(!files_root.join("pull/paused-mid.bin").exists());
    for ent in std::fs::read_dir(files_root.join("pull")).unwrap() {
        let name = ent.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".tmp-afc-"), "mid-pull pause must clean up temp file: {name}");
    }

    task_ctrl(&p.d.tasks, task3.id(), "resume", None, false, None).await;
    // `pause_by_system` sets `recheck = true` so the agent re-observes before acting again.
    task3.observed();
    let mut sub3 = task3.subscribe().await;
    *pause_on_push.lock().unwrap() = Some(task3.clone());
    let (r_mid_push, ()) = tokio::join!(
        p.ask(
            Request::AfcPush { local_rel_path: "upload.txt".into(), remote_path: "/Downloads/paused-push.txt".into() },
            CallCtx { task: Some(token3), ..Default::default() },
        ),
        answer_next_confirm(&p.d, task3.id(), &mut sub3, true)
    );
    assert!(matches!(r_mid_push, Response::Error { .. }), "mid-push pause must abort: {r_mid_push:?}");
    assert!(
        !store.lock().unwrap().contains_key("/Downloads/paused-push.txt"),
        "aborted mid-push must not commit remote file"
    );
    task3.end(ictl_tasks::End::Completed, "done");
}

#[tokio::test]
async fn control_modes_dry_run_guide_read_only_banner_no_dismiss_and_monotonic_lattice() {
    use crate::protocol::{
        AnnotationKind, AnnotationSpec, AnnotationStyle, ControlMode, Delivery, ElementSelector, FailureStage,
        TapMethod,
    };

    let p = phone_with_cfg("control-modes-2e", |cfg| {
        cfg.banner_guard = crate::config::BannerGuardMode::Dismiss;
        cfg.guard_sensitive = true;
    })
    .await;
    // Prime WDA's one-time `/appium/settings` read setup, then clear `acted` so any subsequent WDA POST is a mutation.
    let _ = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx::default(),
        )
        .await;
    p.acted();
    let (_, mut ann_rx) = p.d.annotations.subscribe();
    let gen0 = p.d.inner.lock().await.screen_gen;

    // 1. Standalone DryRun: TapElement reads real tree, emits blue dashed preview box, ZERO WDA actions, ZERO
    //    `screen_gen` bump, and preserves `g.cache.elements`.
    let tap_el = Request::TapElement {
        text: "Go".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Auto,
    };
    let r_dry_el =
        p.ask(tap_el.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(matches!(r_dry_el, Response::Text { .. }), "dry_run TapElement must succeed: {r_dry_el:?}");
    assert!(r_dry_el.is_dry_run());
    assert_eq!(r_dry_el.delivery(&tap_el), Delivery::NotSent);
    assert_eq!(p.d.inner.lock().await.screen_gen, gen0, "dry_run must NEVER bump screen_gen");
    assert_eq!(p.acted(), Vec::<String>::new(), "dry_run must send ZERO WDA mutations");
    assert!(p.d.inner.lock().await.cache.elements.is_some(), "dry_run must preserve element cache");
    let ev = ann_rx.try_recv().expect("dry_run must publish blue dashed preview annotation");
    assert_eq!(ev.style, AnnotationStyle::DryRun);
    assert_eq!(ev.kind, AnnotationKind::Box);

    // 2. DryRun with `BannerGuardMode::Dismiss` MUST NOT swipe the phone when a top notification banner covers the tap!
    const BANNER_PAGE: &str = r#"<XCUIElementTypeApplication name="Settings" x="0" y="0" width="390" height="844">
      <XCUIElementTypeOther name="NotificationShortLookView" label="通知 · 刚刚 新消息" x="10" y="20" width="370" height="84" visible="true" enabled="true"/>
      <XCUIElementTypeButton label="TopBtn" x="140" y="40" width="110" height="44" visible="true" enabled="true"/>
    </XCUIElementTypeApplication>"#;
    p.screen.lock().unwrap().page = Some(BANNER_PAGE.into());
    {
        p.d.inner.lock().await.cache.elements = None;
    }
    let top_tap = Request::Tap { x: 180.0, y: 50.0, count: 1 };
    let r_banner =
        p.ask(top_tap.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(matches!(r_banner, Response::Error { .. }), "dry_run must block on top banner: {r_banner:?}");
    assert_eq!(r_banner.delivery(&top_tap), Delivery::NotSent);
    assert!(p.screen.lock().unwrap().acted.is_empty(), "BannerGuardMode::Dismiss MUST NOT swipe the phone in dry_run!");
    assert_eq!(p.d.inner.lock().await.screen_gen, gen0, "dry_run banner block must not bump screen_gen");

    // 3. DryRun still enforces `1B` blocked URL schemes fail-closed.
    let blocked_url = Request::OpenUrl { url: "javascript:alert(1)".into() };
    let r_url =
        p.ask(blocked_url.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(matches!(r_url, Response::Error { .. }), "dry_run must still block javascript: URL: {r_url:?}");
    assert_eq!(r_url.delivery(&blocked_url), Delivery::NotSent);

    // 4. Guide mode task:
    //    - Agent mutations refused (even if agent tries to send `control_mode: Some(Drive)` -> monotonic lattice!)
    //    - `Request::Annotate` allowed and broadcasts redacted label in < 5 ms
    //    - Human tap (no task token) passes through directly onto the device while task stays Running!
    p.screen.lock().unwrap().page = None;
    let (task, token) =
        p.d.tasks.open_with_mode("Guide Task", "claude", Some(UDID), vec![], None, ControlMode::Guide).unwrap();
    let tap_req = Request::Tap { x: 200.0, y: 400.0, count: 1 };
    let r_escalate = p
        .ask(
            tap_req.clone(),
            CallCtx { task: Some(token.clone()), control_mode: Some(ControlMode::Drive), ..Default::default() },
        )
        .await;
    assert!(matches!(r_escalate, Response::Error { .. }), "agent must not escalate Guide task to Drive");
    assert_eq!(r_escalate.delivery(&tap_req), Delivery::NotSent);
    assert_eq!(r_escalate.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.screen.lock().unwrap().acted.is_empty());

    let ann_req = Request::Annotate(AnnotationSpec {
        kind: AnnotationKind::Point,
        x: Some(195.0),
        y: Some(420.0),
        width: None,
        height: None,
        x2: None,
        y2: None,
        label: Some("请点这里（验证码 482910）".into()),
        ttl_ms: Some(3000),
    });
    let r_ann = p.ask(ann_req.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }).await;
    assert!(matches!(r_ann, Response::Text { .. }), "Guide task must allow Annotate: {r_ann:?}");
    let ev_guide = ann_rx.try_recv().expect("Annotate must broadcast immediately");
    assert_eq!(ev_guide.style, AnnotationStyle::Guide);
    assert!(!ev_guide.label.as_deref().unwrap_or_default().contains("482910"), "OTP must be redacted");

    // Human click-through executes directly on phone while Guide task is running!
    p.acted();
    let r_human = p.ask(tap_req.clone(), CallCtx::default()).await;
    assert!(matches!(r_human, Response::Text { .. }), "human tap must succeed in running Guide task: {r_human:?}");
    assert!(p.acted().iter().any(|a| a == "actions"), "human tap must send WDA /actions");

    // 5. ReadOnly mode refuses BOTH device mutations AND `Request::Annotate`, while allowing observations.
    task.control_mode_as_user(ControlMode::ReadOnly).unwrap();
    let r_ro_ann = p.ask(ann_req, CallCtx { task: Some(token.clone()), ..Default::default() }).await;
    assert!(matches!(r_ro_ann, Response::Error { .. }), "ReadOnly must refuse Annotate: {r_ro_ann:?}");
    assert_eq!(r_ro_ann.failure_stage(), Some(FailureStage::Preflight));
    let r_ro_status = p.ask(Request::Status, CallCtx { task: Some(token.clone()), ..Default::default() }).await;
    assert!(matches!(r_ro_status, Response::Text { .. }), "ReadOnly must allow Status: {r_ro_status:?}");

    // 6. ReadOnly -> Drive transition forces `must_look_first` until agent observes the screen.
    task.observed();
    task.control_mode_as_user(ControlMode::Drive).unwrap();
    let r_must_look = p.ask(tap_req.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }).await;
    assert!(matches!(r_must_look, Response::Error { .. }), "ReadOnly->Drive must require re-observation first");
    let r_obs = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx { task: Some(token.clone()), ..Default::default() },
        )
        .await;
    assert!(matches!(r_obs, Response::Text { .. }));
    let r_drive = p.ask(tap_req, CallCtx { task: Some(token), ..Default::default() }).await;
    assert!(matches!(r_drive, Response::Text { .. }), "after observing, Drive tap succeeds: {r_drive:?}");

    task.end(ictl_tasks::End::Completed, "done");
}

/// Kills Must-Fix 1: downgrading a task's control mode while a request is queued on `self.inner` (or paused across
/// async resolution in `UninstallApp`) is rechecked with the execution lock held across `Lane::Device`,
/// `Lane::Annotate`, `handle_dry_run`, and `Lane::Apart`, so zero writes/annotations escape.
#[tokio::test]
async fn control_mode_toctou_lock_held_recheck_blocks_downgraded_in_flight_actions() {
    use crate::protocol::{AnnotationKind, AnnotationSpec, ControlMode, Delivery, FailureStage};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let p = phone("control-mode-toctou").await;
            let _ = p
                .ask(
                    Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
                    CallCtx::default(),
                )
                .await;
            p.acted();
            let (_, mut ann_rx) = p.d.annotations.subscribe();

            // 1. `Lane::Device`: Drive Tap queued on held `self.inner`, then downgraded to Guide / ReadOnly / DryRun before release.
            for target_mode in [ControlMode::Guide, ControlMode::ReadOnly, ControlMode::DryRun] {
                let (task, token) =
                    p.d.tasks
                        .open_with_mode("TOCTOU Device", "claude", Some(UDID), vec![], None, ControlMode::Drive)
                        .unwrap();
                let tap = Request::Tap { x: 100.0, y: 200.0, count: 1 };
                let hold = p.d.inner.lock().await;
                let d_clone = p.d.clone();
                let tap_clone = tap.clone();
                let tok_clone = token.clone();
                let inflight = tokio::task::spawn_local(async move {
                    d_clone
                        .handle(tap_clone, Instant::now(), CallCtx { task: Some(tok_clone), ..Default::default() })
                        .await
                });
                // Wait until the spawned request is waiting on `self.inner`.
                for _ in 0..50 {
                    if p.d.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                task.control_mode_as_user(target_mode).unwrap();
                drop(hold);
                let resp = tokio::time::timeout(Duration::from_secs(2), inflight).await.unwrap().unwrap();
                assert!(
                    matches!(resp, Response::Error { .. }),
                    "downgrade to {target_mode} must refuse queued Tap: {resp:?}"
                );
                assert_eq!(resp.delivery(&tap), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                assert!(p.acted().is_empty(), "downgrade to {target_mode} must emit ZERO WDA actions");
                task.end(ictl_tasks::End::Completed, "done");
            }

            // 2. `Lane::Annotate`: Guide task Annotate queued on held `self.inner`, downgraded to ReadOnly before release.
            {
                let (task, token) =
                    p.d.tasks
                        .open_with_mode("TOCTOU Ann", "claude", Some(UDID), vec![], None, ControlMode::Guide)
                        .unwrap();
                let ann = Request::Annotate(AnnotationSpec {
                    kind: AnnotationKind::Point,
                    x: Some(120.0),
                    y: Some(240.0),
                    width: None,
                    height: None,
                    x2: None,
                    y2: None,
                    label: Some("queued".into()),
                    ttl_ms: Some(2000),
                });
                let hold = p.d.inner.lock().await;
                let d_clone = p.d.clone();
                let ann_clone = ann.clone();
                let inflight = tokio::task::spawn_local(async move {
                    d_clone.handle(ann_clone, Instant::now(), CallCtx { task: Some(token), ..Default::default() }).await
                });
                tokio::time::sleep(Duration::from_millis(25)).await;
                task.control_mode_as_user(ControlMode::ReadOnly).unwrap();
                drop(hold);
                let resp = tokio::time::timeout(Duration::from_secs(2), inflight).await.unwrap().unwrap();
                assert!(
                    matches!(resp, Response::Error { .. }),
                    "ReadOnly downgrade must refuse queued Annotate: {resp:?}"
                );
                assert_eq!(resp.delivery(&ann), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                assert!(ann_rx.try_recv().is_err(), "refused Annotate must publish nothing");
                task.end(ictl_tasks::End::Completed, "done");
            }

            // 3. `handle_dry_run`: DryRun Tap queued on held `self.inner`, downgraded to Guide before release.
            {
                let (task, token) =
                    p.d.tasks
                        .open_with_mode("TOCTOU Dry", "claude", Some(UDID), vec![], None, ControlMode::DryRun)
                        .unwrap();
                let tap = Request::Tap { x: 100.0, y: 200.0, count: 1 };
                let hold = p.d.inner.lock().await;
                let d_clone = p.d.clone();
                let tap_clone = tap.clone();
                let inflight = tokio::task::spawn_local(async move {
                    d_clone.handle(tap_clone, Instant::now(), CallCtx { task: Some(token), ..Default::default() }).await
                });
                for _ in 0..50 {
                    if p.d.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                task.control_mode_as_user(ControlMode::Guide).unwrap();
                drop(hold);
                let resp = tokio::time::timeout(Duration::from_secs(2), inflight).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Error { .. }), "Guide downgrade must refuse queued DryRun: {resp:?}");
                assert_eq!(resp.delivery(&tap), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                assert!(ann_rx.try_recv().is_err(), "refused DryRun must publish no annotation");
                task.end(ictl_tasks::End::Completed, "done");
            }

            // 4. `Lane::Apart` `UninstallApp`: downgraded to ReadOnly while async app resolution is paused before `device.uninstall`.
            {
                let (task, token) =
                    p.d.tasks
                        .open_with_mode("TOCTOU Uninstall", "claude", Some(UDID), vec![], None, ControlMode::Drive)
                        .unwrap();
                let mut sub = task.subscribe().await;
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                let ops = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                *p.d.test_uninstall_resolve.lock().unwrap() = Some(crate::core::UninstallResolveHook {
                    entered: entered.clone(),
                    release: release.clone(),
                    bundle_id: "com.example.demo".into(),
                });
                *p.d.test_device_ops.lock().unwrap() = Some(ops.clone());

                let req = Request::UninstallApp { app: "com.example.demo".into() };
                let d_clone = p.d.clone();
                let req_clone = req.clone();
                let tok_clone = token.clone();
                let inflight = tokio::task::spawn_local(async move {
                    d_clone
                        .handle(req_clone, Instant::now(), CallCtx { task: Some(tok_clone), ..Default::default() })
                        .await
                });
                // Approve the unconditional ScopeGate::Always confirmation, then wait until `uninstall_target_of` is paused.
                answer_next_confirm(&p.d, task.id(), &mut sub, true).await;
                tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.unwrap();
                task.control_mode_as_user(ControlMode::ReadOnly).unwrap();
                release.notify_one();

                let resp = tokio::time::timeout(Duration::from_secs(2), inflight).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Error { .. }), "downgrade mid-UninstallApp must refuse: {resp:?}");
                assert_eq!(resp.delivery(&req), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                assert!(ops.lock().unwrap().is_empty(), "uninstall must NEVER reach device after downgrade");

                *p.d.test_uninstall_resolve.lock().unwrap() = None;
                *p.d.test_device_ops.lock().unwrap() = None;
                task.end(ictl_tasks::End::Completed, "done");
            }
        })
        .await;
}

/// Kills Must-Fix 4: `dry_run` resolves display names for `LaunchApp`/`TerminateApp`/`UninstallApp` without
/// invalidating cached app lists, enforces `1A` privacy on resolved protected bundle IDs AND `WebEval` foreground,
/// and rejects unknown apps or WebDriverAgentRunner with `Delivery::NotSent + FailureStage::Preflight`.
#[tokio::test]
async fn dry_run_privacy_resolves_app_display_names_web_foreground_and_validates_targets() {
    use crate::protocol::{ControlMode, Delivery, FailureStage};

    let p = phone("dry-run-mustfix-4").await;
    let fake_app = |name: &str, bundle_id: &str| ictl_device::AppInfo {
        name: name.into(),
        bundle_id: bundle_id.into(),
        executable: name.into(),
        path: format!("/Applications/{name}.app"),
        hidden: false,
        schemes: vec![],
    };
    {
        let mut g = p.d.inner.lock().await;
        g.dev.insert_apps(
            false,
            vec![
                fake_app("微信", "com.tencent.xin"),
                fake_app("WebDriverAgent", "com.example.WebDriverAgentRunner.xctrunner"),
            ],
        );
        g.dev.insert_apps(
            true,
            vec![fake_app("密码", "com.apple.Passwords"), fake_app("设置", "com.apple.Preferences")],
        );
    }
    let (_, mut ann_rx) = p.d.annotations.subscribe();
    let dry_ctx = || CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() };

    // 1. Display name resolving to protected `com.apple.Passwords` is blocked by 1A in `LaunchApp` and `UninstallApp`.
    for req in [Request::LaunchApp { app: "密码".into() }, Request::UninstallApp { app: "密码".into() }] {
        let r = p.ask(req.clone(), dry_ctx()).await;
        assert!(matches!(r, Response::Error { .. }), "protected display name must be blocked in dry_run: {r:?}");
        assert_eq!(r.delivery(&req), Delivery::NotSent);
        assert_eq!(r.failure_stage(), Some(FailureStage::Preflight));
        assert!(ann_rx.try_recv().is_err(), "blocked dry_run must emit no annotation");
    }

    // 2. Unknown app names fail preflight across LaunchApp / TerminateApp / UninstallApp, and WDA runner is rejected.
    for req in [
        Request::LaunchApp { app: "NoSuchApp".into() },
        Request::TerminateApp { app: "NoSuchApp".into() },
        Request::UninstallApp { app: "NoSuchApp".into() },
        Request::UninstallApp { app: "WebDriverAgent".into() },
    ] {
        let r = p.ask(req.clone(), dry_ctx()).await;
        assert!(matches!(r, Response::Error { .. }), "invalid target must fail in dry_run: {r:?}");
        assert_eq!(r.delivery(&req), Delivery::NotSent);
        assert_eq!(r.failure_stage(), Some(FailureStage::Preflight));
        assert!(ann_rx.try_recv().is_err(), "failed dry_run must emit no annotation");
    }

    // 3. Unprotected display name resolves to bundle ID and preserves `g.dev` cached apps.
    let launch_wx = Request::LaunchApp { app: "微信".into() };
    let r_wx = p.ask(launch_wx.clone(), dry_ctx()).await;
    let Response::Text { text, .. } = &r_wx else { panic!("expected dry_run Text, got {r_wx:?}") };
    assert!(r_wx.is_dry_run());
    assert_eq!(r_wx.delivery(&launch_wx), Delivery::NotSent);
    assert!(text.contains("com.tencent.xin"), "dry_run must report resolved bundle ID: {text}");
    assert!(ann_rx.try_recv().is_ok(), "successful dry_run LaunchApp must publish preview annotation");
    assert!(p.d.inner.lock().await.dev.has_cached_apps(), "dry_run must not invalidate cached app lists");

    // 4. `WebEval` in `dry_run` checks foreground app against 1A privacy policy.
    let web_eval = Request::WebEval { target: "tab".into(), expression: "1+1".into(), timeout_ms: 1000 };
    p.screen.lock().unwrap().front = "com.apple.Passbook".into();
    let r_web_blocked = p.ask(web_eval.clone(), dry_ctx()).await;
    assert!(
        matches!(r_web_blocked, Response::Error { .. }),
        "dry_run WebEval on protected foreground must be blocked: {r_web_blocked:?}"
    );
    assert_eq!(r_web_blocked.delivery(&web_eval), Delivery::NotSent);
    assert_eq!(r_web_blocked.failure_stage(), Some(FailureStage::Preflight));

    p.screen.lock().unwrap().front = SETTINGS.into();
    let r_web_ok = p.ask(web_eval.clone(), dry_ctx()).await;
    assert!(matches!(r_web_ok, Response::Text { .. }) && r_web_ok.is_dry_run(), "{r_web_ok:?}");
}

/// Kills Must-Fix 5: non-`drive` modes (`read_only`, `guide`, `dry_run`) NEVER auto-unlock a locked phone even when
/// an auto-unlock passcode is configured, failing preflight (`Delivery::NotSent + FailureStage::Preflight`) with 0
/// WDA actions and 0 `screen_gen` bump across all observation requests (plus `dry_run` `TapElement`).
#[tokio::test]
async fn non_drive_control_modes_never_auto_unlock_locked_phone() {
    use crate::protocol::{ControlMode, Delivery, ElementSelector, FailureStage, TapMethod};

    let p = phone("non-drive-no-unlock").await;
    // Prime WDA's one-time `/appium/settings` read setup while unlocked, then lock the phone.
    let _ = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx::default(),
        )
        .await;
    // Configure an auto-unlock passcode so `ensure_unlocked` WOULD swipe and type it if accidentally called.
    p.d.cfg.write_passcode(UDID, "123456").unwrap();
    {
        let mut s = p.screen.lock().unwrap();
        s.locked = true;
        s.front = SPRINGBOARD.into();
    }
    {
        let mut g = p.d.inner.lock().await;
        g.cache.unlocked_at = None;
    }
    p.acted();
    let gen0 = p.d.inner.lock().await.screen_gen;

    let ask_raw = |req: Request, mode: ControlMode| {
        let d = p.d.clone();
        async move {
            ictl_l10n::scope(
                ictl_l10n::Lang::En,
                d.handle(req, Instant::now(), CallCtx { control_mode: Some(mode), ..Default::default() }),
            )
            .await
        }
    };

    let observe_reqs = vec![
        Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false },
        Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
        Request::ElementAt { x: 50.0, y: 120.0 },
        Request::QueryElement { text: "Go".into(), index: 0, max_age_ms: 0, selector: ElementSelector::default() },
        Request::WaitFor { text: "Go".into(), timeout_ms: 200, selector: ElementSelector::default() },
        Request::WaitForDisappearance { text: "Go".into(), timeout_ms: 200, selector: ElementSelector::default() },
        Request::ForegroundApp { keep_locked: false },
    ];

    for mode in [ControlMode::ReadOnly, ControlMode::Guide, ControlMode::DryRun] {
        for req in &observe_reqs {
            let r = ask_raw(req.clone(), mode).await;
            assert!(
                matches!(r, Response::Error { .. }),
                "locked phone in {mode} must refuse {req:?} without auto-unlocking: {r:?}"
            );
            assert_eq!(r.delivery(req), Delivery::NotSent, "{mode} {req:?}");
            assert_eq!(r.failure_stage(), Some(FailureStage::Preflight), "{mode} {req:?}");
        }
    }

    // DryRun TapElement on a locked phone also refuses without unlocking or reading the lock screen.
    let dry_tap_el = Request::TapElement {
        text: "Go".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Auto,
    };
    let r_dry_el = ask_raw(dry_tap_el.clone(), ControlMode::DryRun).await;
    assert!(matches!(r_dry_el, Response::Error { .. }), "dry_run TapElement on locked phone must refuse: {r_dry_el:?}");
    assert_eq!(r_dry_el.delivery(&dry_tap_el), Delivery::NotSent);
    assert_eq!(r_dry_el.failure_stage(), Some(FailureStage::Preflight));

    assert!(p.acted().is_empty(), "non-drive modes must send ZERO unlock swipes or passcode keys");
    assert_eq!(p.d.inner.lock().await.screen_gen, gen0, "non-drive locked refusal must never bump screen_gen");
}

/// Kills surviving mutants M14 (`forget_device` clears `AnnotationHub` + broadcasts `Clear`), M18 (`dry_run`
/// `TapElement` hitting a top-30% element under `BannerGuardMode::Dismiss` refuses without swiping), and M20
/// (direct `handle_dry_run` defense-in-depth blocks `javascript:` URL even when `check_request` is bypassed).
#[tokio::test]
async fn control_mode_forget_device_clear_banner_tap_element_and_dry_run_url_defense() {
    use crate::protocol::{
        AnnotationKind, AnnotationSpec, AnnotationStyle, ControlMode, Delivery, ElementSelector, FailureStage,
        TapMethod,
    };

    let p = phone_with_cfg("control-mode-mutants", |cfg| {
        cfg.banner_guard = crate::config::BannerGuardMode::Dismiss;
    })
    .await;
    let _ = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx::default(),
        )
        .await;
    p.acted();
    let gen0 = p.d.inner.lock().await.screen_gen;

    // M18: `DryRun` `TapElement` targeting `TopBtn` (y=40, top 30%) under `NotificationShortLookView` + `Dismiss`
    // MUST refuse with `Delivery::NotSent + FailureStage::Preflight` and emit ZERO swipes.
    const BANNER_PAGE: &str = r#"<XCUIElementTypeApplication name="Settings" x="0" y="0" width="390" height="844">
      <XCUIElementTypeOther name="NotificationShortLookView" label="通知 · 刚刚 新消息" x="10" y="20" width="370" height="84" visible="true" enabled="true"/>
      <XCUIElementTypeButton label="TopBtn" x="140" y="40" width="110" height="44" visible="true" enabled="true"/>
    </XCUIElementTypeApplication>"#;
    p.screen.lock().unwrap().page = Some(BANNER_PAGE.into());
    p.d.inner.lock().await.cache.elements = None;

    let tap_top = Request::TapElement {
        text: "TopBtn".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: ElementSelector::default(),
        method: TapMethod::Auto,
    };
    let r_m18 = p.ask(tap_top.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(matches!(r_m18, Response::Error { .. }), "M18: dry_run TapElement under banner must refuse: {r_m18:?}");
    assert_eq!(r_m18.delivery(&tap_top), Delivery::NotSent);
    assert_eq!(r_m18.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.acted().is_empty(), "M18: BannerGuardMode::Dismiss must NOT swipe during dry_run TapElement");
    assert_eq!(p.d.inner.lock().await.screen_gen, gen0);

    // M20: Directly invoke `handle_dry_run` bypassing `Daemon::handle`'s `check_request`, proving `handle_dry_run`'s
    // own `1B` blocked-URL defense-in-depth rejects `javascript:alert(1)` without publishing any annotation.
    let (_, mut ann_rx) = p.d.annotations.subscribe();
    let blocked_url = Request::OpenUrl { url: "javascript:alert(1)".into() };
    let (pending, _) = p.d.tasks.admit(&blocked_url, None, &mut None, &mut None).await.unwrap();
    let dry_permit = pending.into_dry_run();
    let mut timing = ictl_tasks::StepTimingDelta::default();
    let r_m20 =
        p.d.handle_dry_run(
            blocked_url.clone(),
            Instant::now(),
            p.d.gate.generation(),
            CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() },
            dry_permit,
            &mut timing,
        )
        .await;
    assert!(
        matches!(r_m20, Response::Error { .. }),
        "M20: handle_dry_run itself must block javascript: URL: {r_m20:?}"
    );
    assert_eq!(r_m20.delivery(&blocked_url), Delivery::NotSent);
    assert_eq!(r_m20.failure_stage(), Some(FailureStage::Preflight));
    assert!(ann_rx.try_recv().is_err(), "M20: blocked URL must publish no annotation");

    // M14: `forget_device` clears active annotations in `AnnotationHub` and broadcasts `AnnotationKind::Clear`.
    p.d.annotations.publish(
        UDID,
        AnnotationStyle::Guide,
        &AnnotationSpec {
            kind: AnnotationKind::Point,
            x: Some(100.0),
            y: Some(200.0),
            width: None,
            height: None,
            x2: None,
            y2: None,
            label: Some("before-disconnect".into()),
            ttl_ms: Some(10_000),
        },
    );
    let (snap_before, mut clear_rx) = p.d.annotations.subscribe();
    assert_eq!(snap_before.len(), 1, "annotation should be active before disconnect");
    {
        let mut g = p.d.inner.lock().await;
        p.d.forget_device(&mut g).await;
    }
    let (snap_after, _) = p.d.annotations.subscribe();
    assert!(snap_after.is_empty(), "M14: forget_device must clear active annotations");
    let clear_ev = clear_rx.try_recv().expect("M14: forget_device must broadcast AnnotationKind::Clear");
    assert_eq!(clear_ev.kind, AnnotationKind::Clear);
}

/// Regression for #512 review: on a sparse WDA page (`Polled::FewElements`) when `before_action.thumb` is set and
/// `seen.thumb` is empty, daemon shutdown arriving during `poll_stable` must skip `change_note` (0 `/screenshot` PNG
/// captures) after `settle_visually` returns early.
#[tokio::test]
async fn wda_few_elements_settle_skips_change_note_png_when_shutdown_starts() {
    use std::sync::atomic::Ordering;

    let p = phone("wda-few-elements-shutdown").await;
    // `PAGE` has a single button (< VISUAL_SETTLE_BELOW), so `poll_stable` always returns `Polled::FewElements`.
    // Delay `/source` so `bg.cancel()` lands after `settle()` has entered `poll_stable` but before `settle_visually`.
    p.screen.lock().unwrap().source_delay = Duration::from_millis(60);
    {
        let mut g = p.d.inner.lock().await;
        let mut before = Seen::default();
        before.saw_thumb(vec![9u8; 64]);
        g.cache.before_action = Some(before);
        g.cache.seen.thumb = None;
    }

    let shutdown = p.d.bg.token();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        shutdown.cancel();
    });
    let t0 = Instant::now();
    let resp = p.ask(Request::Settle { max_ms: 3000 }, CallCtx::default()).await;
    stopper.await.unwrap();

    assert!(t0.elapsed() < Duration::from_millis(500), "settle must return promptly on shutdown: {:?}", t0.elapsed());
    let Response::Text { text, .. } = resp else { panic!("expected cut-short Text reply, got {resp:?}") };
    assert!(text.contains("not settled") || text.contains("还没稳定"), "{text}");
    let (sources, shots) = {
        let s = p.screen.lock().unwrap();
        (s.source_calls, s.screenshot_calls)
    };
    assert!(sources >= 1, "must have entered poll_stable -> Polled::FewElements, source_calls={sources}");
    assert_eq!(shots, 0, "Polled::FewElements cut-short must skip change_note and never fetch GET /screenshot");
    assert_eq!(
        p.d.test_capture_thumb_calls.load(Ordering::SeqCst),
        0,
        "Polled::FewElements cut-short must never call capture_thumb"
    );
}

/// Regression for #512 review: `Lane::WaitAuth` (`run_wait_auth`) wakes immediately on `bg.cancel()` during its long
/// Phase 2 polling sleep (well below `SHUTDOWN_CONN_DRAIN`) and refuses immediately with `NotSent + Preflight` when
/// shutdown has already started.
#[tokio::test]
async fn wait_auth_exits_promptly_on_daemon_shutdown() {
    use crate::protocol::{Delivery, FailureStage};

    let p = phone("wait-auth-shutdown").await;
    let (task, token) = p.d.tasks.open("WaitAuth Shutdown", "claude", Some(UDID), vec![], None).unwrap();
    let req = Request::WaitAuth { reason: "Complete Face ID".into(), timeout_ms: 10_000, expect_text: None };
    let mut ctx = CallCtx { task: Some(token), ..Default::default() };
    let admission = ictl_tasks::TaskPermit::test_actor(task.clone());
    let mut timing = ictl_tasks::StepTimingDelta::default();

    // 1. Mid-wait shutdown wakes Phase 2 out of a 5 s poll sleep immediately with NotSent + Preflight.
    let shutdown = p.d.bg.token();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        shutdown.cancel();
    });
    let t0 = Instant::now();
    let r_mid =
        p.d.run_wait_auth(
            &req,
            "Complete Face ID",
            Duration::from_secs(10),
            Duration::from_secs(5),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &admission,
            false,
            &mut timing,
        )
        .await;
    stopper.await.unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "WaitAuth must wake immediately on bg.cancel(), took {:?}",
        t0.elapsed()
    );
    assert!(matches!(&r_mid, Response::Error { .. }), "expected shutdown error, got {r_mid:?}");
    assert_eq!(r_mid.delivery(&req), Delivery::NotSent);
    assert_eq!(r_mid.failure_stage(), Some(FailureStage::Preflight));

    // 2. Subsequent WaitAuth after shutdown has already begun returns immediately without touching the device.
    let sources_before = p.screen.lock().unwrap().source_calls;
    let t1 = Instant::now();
    let r_after =
        p.d.run_wait_auth(
            &req,
            "Complete Face ID",
            Duration::from_secs(10),
            Duration::from_secs(5),
            None,
            Instant::now(),
            p.d.gate.generation(),
            &mut ctx,
            &admission,
            false,
            &mut timing,
        )
        .await;
    assert!(t1.elapsed() < Duration::from_millis(100), "already-stopping WaitAuth took {:?}", t1.elapsed());
    assert!(matches!(&r_after, Response::Error { .. }), "{r_after:?}");
    assert_eq!(r_after.delivery(&req), Delivery::NotSent);
    assert_eq!(r_after.failure_stage(), Some(FailureStage::Preflight));
    assert_eq!(
        p.screen.lock().unwrap().source_calls,
        sources_before,
        "already-stopping WaitAuth must not probe the device"
    );
    task.end(ictl_tasks::End::Completed, "done");
}

/// Regression for #512 review: `Lane::Apart` (`AfcPull` and `AfcPush`) include `!self.shutting_down()` in their
/// streaming cancellation closures so daemon shutdown aborts at the next chunk boundary, cleans up `.tmp-afc-*`,
/// and refuses newly started transfers at preflight without hitting the AFC backend.
#[tokio::test]
async fn afc_pull_and_push_abort_and_clean_up_on_daemon_shutdown() {
    use crate::protocol::{Delivery, FailureStage};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Mid-pull shutdown: `may_continue()` turns false immediately, partial `.tmp-afc-*` is removed, target absent.
    {
        let p = phone("afc-pull-shutdown").await;
        let shutdown = p.d.bg.token();
        let backend_calls = Arc::new(AtomicUsize::new(0));
        let calls_pull = backend_calls.clone();
        *p.d.test_afc.lock().unwrap() = Some(crate::afc::TestAfcBackend {
            pull: Arc::new(move |_remote, w, _max_bytes, may_continue| {
                calls_pull.fetch_add(1, Ordering::SeqCst);
                assert!(may_continue(), "may_continue() must start true before shutdown");
                w.write_all(b"partial-afc-chunk-before-sigterm")?;
                shutdown.cancel();
                assert!(
                    !may_continue(),
                    "AfcPull may_continue() must immediately return false once daemon shutdown begins"
                );
                Err(ictl_device::DeviceError::Idevice("aborted on daemon shutdown".into()))
            }),
            push: Arc::new(|_remote, _r, _max_bytes, _may_continue| unreachable!("push not expected in pull sub-case")),
        });

        let pull_req = Request::AfcPull {
            remote_path: "/Downloads/large.bin".into(),
            local_rel_path: Some("pull/aborted.bin".into()),
        };
        let r = p.ask(pull_req.clone(), CallCtx::default()).await;
        assert!(matches!(r, Response::Error { .. }), "mid-pull shutdown must error: {r:?}");
        assert_eq!(backend_calls.load(Ordering::SeqCst), 1);

        let pull_dir = p.d.cfg.data_dir.join(crate::afc::FILES_SUBDIR).join("pull");
        assert!(!pull_dir.join("aborted.bin").exists(), "aborted pull must not commit target file");
        let leftovers: Vec<_> = std::fs::read_dir(&pull_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".tmp-afc-"))
            .collect();
        assert!(leftovers.is_empty(), "aborted pull must clean up .tmp-afc-* temp files: {leftovers:?}");

        // Once shutting down, a new AfcPull is refused at preflight before touching the backend.
        let r_after = p.ask(pull_req.clone(), CallCtx::default()).await;
        assert!(matches!(r_after, Response::Error { .. }), "{r_after:?}");
        assert_eq!(r_after.delivery(&pull_req), Delivery::NotSent);
        assert_eq!(r_after.failure_stage(), Some(FailureStage::Preflight));
        assert_eq!(backend_calls.load(Ordering::SeqCst), 1, "post-shutdown pull must not invoke AFC backend");
    }

    // 2. Mid-push shutdown: `may_continue()` turns false immediately, partial upload is aborted, post-shutdown push
    //    fails at preflight with 0 backend invocations.
    {
        let p = phone("afc-push-shutdown").await;
        let files_root = p.d.cfg.data_dir.join(crate::afc::FILES_SUBDIR);
        ictl_fs::ensure_private_dir(&files_root).unwrap();
        std::fs::write(files_root.join("upload.bin"), b"payload-to-push-before-sigterm").unwrap();

        let shutdown = p.d.bg.token();
        let backend_calls = Arc::new(AtomicUsize::new(0));
        let calls_push = backend_calls.clone();
        *p.d.test_afc.lock().unwrap() = Some(crate::afc::TestAfcBackend {
            pull: Arc::new(|_remote, _w, _max_bytes, _may_continue| unreachable!("pull not expected in push sub-case")),
            push: Arc::new(move |_remote, r, _max_bytes, may_continue| {
                calls_push.fetch_add(1, Ordering::SeqCst);
                assert!(may_continue(), "may_continue() must start true before shutdown");
                let mut chunk = [0u8; 8];
                let _ = r.read(&mut chunk)?;
                shutdown.cancel();
                assert!(
                    !may_continue(),
                    "AfcPush may_continue() must immediately return false once daemon shutdown begins"
                );
                Err(ictl_device::DeviceError::Idevice("aborted on daemon shutdown".into()))
            }),
        });

        let push_req =
            Request::AfcPush { local_rel_path: "upload.bin".into(), remote_path: "/Downloads/upload.bin".into() };
        let r = p.ask(push_req.clone(), CallCtx::default()).await;
        assert!(matches!(r, Response::Error { .. }), "mid-push shutdown must error: {r:?}");
        assert_eq!(backend_calls.load(Ordering::SeqCst), 1);

        let r_after = p.ask(push_req.clone(), CallCtx::default()).await;
        assert!(matches!(r_after, Response::Error { .. }), "{r_after:?}");
        assert_eq!(r_after.delivery(&push_req), Delivery::NotSent);
        assert_eq!(r_after.failure_stage(), Some(FailureStage::Preflight));
        assert_eq!(backend_calls.load(Ordering::SeqCst), 1, "post-shutdown push must not invoke AFC backend");
    }
}

/// Regression for 3B-1: `Daemon::list_elements` computes `sparse_tree` on the complete, unfiltered tree BEFORE
/// `filter` / `limit`, appends bilingual `iphone_screenshot(grid=true)` guidance only when sparse, and excludes
/// incomplete trees, modal sheets/alerts, and minimal native login screens.
#[tokio::test]
async fn list_elements_detects_sparse_tree_before_filter_and_excludes_modals_and_incomplete() {
    use crate::protocol::Data;
    let p = phone("sparse-tree-e2e").await;

    // 1. Sparse game/map screen (giant Map canvas >40% + 2 small buttons): `sparse_tree == Some(true)` and
    //    bilingual text guidance mentions `iphone_screenshot` and `grid=true`.
    let sparse_map_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
        <XCUIElementTypeMap type="XCUIElementTypeMap" label="Map" x="0" y="50" width="430" height="820"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Back" x="16" y="60" width="44" height="44"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Layers" x="370" y="60" width="44" height="44"/>
    </XCUIElementTypeApplication>"#;
    p.screen.lock().unwrap().page = Some(sparse_map_xml.into());

    let r_zh = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        p.ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx::default(),
        ),
    )
    .await;
    let Response::Text {
        text: zh_text,
        data: Some(Data::Elements { sparse_tree: Some(true), matched_count: Some(3), .. }),
        ..
    } = r_zh
    else {
        panic!("expected sparse_tree=Some(true) in Zh, got {r_zh:?}");
    };
    assert!(zh_text.contains("iphone_screenshot") && zh_text.contains("grid=true"), "{zh_text}");

    let r_en = ictl_l10n::scope(
        ictl_l10n::Lang::En,
        p.ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx::default(),
        ),
    )
    .await;
    let Response::Text { text: en_text, data: Some(Data::Elements { sparse_tree: Some(true), .. }), .. } = r_en else {
        panic!("expected sparse_tree=Some(true) in En, got {r_en:?}");
    };
    assert!(en_text.contains("iphone_screenshot") && en_text.contains("grid=true"), "{en_text}");

    // 2. Empty canvas (0 elements): `sparse_tree == Some(true)` with guidance.
    p.screen.lock().unwrap().page = Some(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932"/>"#
            .into(),
    );
    let r_empty = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
            CallCtx::default(),
        )
        .await;
    let Response::Text {
        text: empty_text,
        data: Some(Data::Elements { elements: empty_els, sparse_tree: Some(true), .. }),
        ..
    } = r_empty
    else {
        panic!("expected empty canvas to be sparse, got {r_empty:?}");
    };
    assert!(empty_els.is_empty());
    assert!(empty_text.contains("iphone_screenshot"), "{empty_text}");

    // 3. Rich 10-element Settings page with `filter="DoesNotExist"` (0 matches!) AND with `limit=1`:
    //    `sparse_tree` MUST remain `None` and text MUST NOT emit the sparse hint (computed BEFORE filter & limit!).
    let buttons: String = (0..10)
        .map(|i| {
            format!(
                r#"<XCUIElementTypeCell type="XCUIElementTypeCell" label="Setting {i}" x="16" y="{}" width="398" height="44"/>"#,
                80 + i * 52
            )
        })
        .collect();
    p.screen.lock().unwrap().page = Some(format!(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">{buttons}</XCUIElementTypeApplication>"#
    ));
    for (filter, limit) in [("DoesNotExist", 50usize), ("", 1usize)] {
        let r_rich = p
            .ask(
                Request::ListElements { filter: filter.into(), limit, max_age_ms: 0, keep_locked: false },
                CallCtx::default(),
            )
            .await;
        let Response::Text { text, data: Some(Data::Elements { sparse_tree: None, .. }), .. } = r_rich else {
            panic!("rich page with filter={filter:?} limit={limit} must NOT be sparse: {r_rich:?}");
        };
        assert!(!text.contains("iphone_screenshot"), "rich page must not emit sparse hint: {text}");
    }

    // 4. Native 2-button action sheet (unlabeled Sheet container), loading spinner page, & minimal 4-element login
    //    screen -> NOT sparse!
    for (label, xml) in [
        (
            "action_sheet",
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
                <XCUIElementTypeSheet type="XCUIElementTypeSheet" x="16" y="720" width="398" height="180">
                    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" x="24" y="740" width="382" height="50"/>
                    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Cancel" x="24" y="810" width="382" height="50"/>
                </XCUIElementTypeSheet>
            </XCUIElementTypeApplication>"#,
        ),
        (
            "loading_spinner",
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Back" x="16" y="60" width="44" height="44"/>
                <XCUIElementTypeActivityIndicator type="XCUIElementTypeActivityIndicator" x="195" y="446" width="40" height="40"/>
            </XCUIElementTypeApplication>"#,
        ),
        (
            "minimal_login",
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
                <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Sign In" x="160" y="100" width="110" height="30"/>
                <XCUIElementTypeTextField type="XCUIElementTypeTextField" label="Account" x="40" y="180" width="200" height="40"/>
                <XCUIElementTypeSecureTextField type="XCUIElementTypeSecureTextField" label="Password" x="40" y="240" width="200" height="40"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Continue" x="40" y="300" width="120" height="44"/>
            </XCUIElementTypeApplication>"#,
        ),
    ] {
        p.screen.lock().unwrap().page = Some(xml.into());
        let r = p
            .ask(
                Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 0, keep_locked: false },
                CallCtx::default(),
            )
            .await;
        let Response::Text { text, data: Some(Data::Elements { sparse_tree: None, .. }), .. } = r else {
            panic!("{label} must NOT be classified as sparse: {r:?}");
        };
        assert!(!text.contains("iphone_screenshot"), "{label} must not emit sparse hint: {text}");
    }

    // 5. Incomplete tree (`tree.incomplete == true`, 0 elements) served from fresh cache: `incomplete: Some(true)`
    //    and `sparse_tree: None` (never misreport an incomplete walk as a sparse canvas).
    {
        let mut g = p.d.inner.lock().await;
        let mut incomplete_tree = ictl_ui::Tree::default();
        incomplete_tree.screen = Some(ictl_device::ScreenSize { width: 430.0, height: 932.0 });
        incomplete_tree.incomplete = true;
        incomplete_tree.incomplete_reason = Some(ictl_ui::IncompleteReason::Timeout);
        g.cache.elements = Some((Instant::now(), incomplete_tree));
    }
    let r_inc = p
        .ask(
            Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 5000, keep_locked: false },
            CallCtx::default(),
        )
        .await;
    let Response::Text {
        text: inc_text,
        data: Some(Data::Elements { incomplete: Some(true), sparse_tree: None, .. }),
        ..
    } = r_inc
    else {
        panic!("incomplete tree must report incomplete=Some(true) and sparse_tree=None: {r_inc:?}");
    };
    assert!(!inc_text.contains("grid=true"), "incomplete tree must not emit sparse_tree hint: {inc_text}");
}

#[tokio::test]
async fn fill_secret_default_off_validation_strict_secure_field_and_wda_redaction() {
    let prefix = crate::protocol::env::SECRET_ENV_PREFIX;
    let handle = format!("{}{}DEMO", crate::protocol::SECRET_HANDLE_SCHEME, prefix);
    let secret_val = "Zx9!Q2#L8$vW5@kM";

    // 1. Default-off (`allow_secret_handles == false`): refuses preflight even inside a scoped task without prompting.
    let p_off = phone("fill-secret-default-off").await;
    {
        let mut s = p_off.screen.lock().unwrap();
        s.keyboard_shown = true;
        s.focused_id = Some("pw-1".into());
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
    }
    let (scoped_task, scoped_tok) =
        p_off.d.tasks.open("scoped-off", "claude", Some(UDID), vec![SAFARI.into()], None).unwrap();
    let r_off = tokio::time::timeout(
        Duration::from_secs(2),
        p_off.ask(
            Request::FillSecret { handle: handle.clone(), submit: false },
            CallCtx { task: Some(scoped_tok), ..Default::default() },
        ),
    )
    .await
    .expect("disabled secret handles must refuse immediately without waiting for scope confirmation");
    assert!(matches!(r_off, Response::Error { .. }), "{r_off:?}");
    assert_eq!(r_off.delivery(&Request::FillSecret { handle: handle.clone(), submit: false }), Delivery::NotSent);
    assert_eq!(r_off.failure_stage(), Some(FailureStage::Preflight));
    assert!(p_off.screen.lock().unwrap().keys_received.is_empty());
    scoped_task.end(ictl_tasks::End::Completed, "done");

    // 2. Opted-in daemon with `skip_keyboard_check = true` (proving `fill_secret` NEVER honors skip_keyboard_check).
    let p = phone_with_cfg("fill-secret-strict", |cfg| {
        cfg.allow_secret_handles = true;
        cfg.skip_keyboard_check = true;
    })
    .await;
    let demo_var = format!("{prefix}DEMO");
    let empty_var = format!("{prefix}EMPTY");
    let nul_var = format!("{prefix}NUL");
    let huge_var = format!("{prefix}HUGE");
    let (v_demo, v_empty, v_nul, v_huge) = (demo_var.clone(), empty_var.clone(), nul_var.clone(), huge_var.clone());
    *p.d.test_secret_lookup.lock().unwrap() = Some(Arc::new(move |k: &str| {
        if k == v_demo {
            Some(secret_val.to_owned())
        } else if k == v_empty {
            Some(String::new())
        } else if k == v_nul {
            Some("abc\0secret".to_owned())
        } else if k == v_huge {
            Some("S".repeat(crate::tools::secret::MAX_SECRET_VALUE_CHARS + 1))
        } else {
            None
        }
    }));

    // 2a. Invalid handle syntax + missing/empty/NUL/oversized secrets fail closed with 0 plaintext leaked.
    for bad_handle in [
        "env://HOME".to_owned(),
        "keychain://demo".to_owned(),
        format!("{}{prefix}MISSING", crate::protocol::SECRET_HANDLE_SCHEME),
        format!("{}{prefix}EMPTY", crate::protocol::SECRET_HANDLE_SCHEME),
        format!("{}{prefix}NUL", crate::protocol::SECRET_HANDLE_SCHEME),
        format!("{}{prefix}HUGE", crate::protocol::SECRET_HANDLE_SCHEME),
    ] {
        let req = Request::FillSecret { handle: bad_handle.clone(), submit: false };
        let resp = p.ask(req.clone(), CallCtx::default()).await;
        assert!(matches!(&resp, Response::Error { .. }), "expected error for {bad_handle}: {resp:?}");
        assert_eq!(resp.delivery(&req), Delivery::NotSent);
        assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
        let wire = serde_json::to_string(&resp).unwrap();
        assert!(!wire.contains("abc\0secret") && !wire.contains("SSSSSS"), "secret leaked in error: {wire}");
    }

    // 2b. Plain TextField labeled "密码" MUST be refused even with skip_keyboard_check=true.
    {
        let mut s = p.screen.lock().unwrap();
        s.keyboard_shown = true;
        s.focused_id = Some("plain-1".into());
        s.focused_type = Some("XCUIElementTypeTextField".into());
        s.focused_placeholder = "密码".into();
        s.focused_enabled = true;
    }
    let req = Request::FillSecret { handle: handle.clone(), submit: false };
    let r_plain = p.ask(req.clone(), CallCtx::default()).await;
    assert!(matches!(&r_plain, Response::Error { .. }), "plain TextField must be refused: {r_plain:?}");
    assert_eq!(r_plain.delivery(&req), Delivery::NotSent);
    assert_eq!(r_plain.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.screen.lock().unwrap().keys_received.is_empty());

    // 2c. Disabled SecureTextField MUST be refused.
    {
        let mut s = p.screen.lock().unwrap();
        s.focused_id = Some("pw-dis".into());
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
        s.focused_enabled = false;
    }
    let r_dis = p.ask(req.clone(), CallCtx::default()).await;
    assert!(matches!(&r_dis, Response::Error { .. }), "disabled SecureTextField must be refused: {r_dis:?}");
    assert_eq!(r_dis.delivery(&req), Delivery::NotSent);
    assert!(p.screen.lock().unwrap().keys_received.is_empty());

    // 2d. Protected app (1Password) is still blocked by 1A privacy guard even when SecureTextField is focused.
    {
        let mut s = p.screen.lock().unwrap();
        s.front = "com.1password.1password".into();
        s.focused_id = Some("pw-1p".into());
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
        s.focused_enabled = true;
    }
    let r_prot = p.ask(req.clone(), CallCtx::default()).await;
    assert!(matches!(&r_prot, Response::Error { .. }), "protected app must block fill_secret: {r_prot:?}");
    assert_eq!(r_prot.delivery(&req), Delivery::NotSent);
    assert!(p.screen.lock().unwrap().keys_received.is_empty());

    // 2e. Standalone MCP on unprotected app with focused enabled SecureTextField succeeds with 0 readback & 0 plaintext.
    {
        let mut s = p.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.focused_id = Some("pw-ok".into());
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
        s.focused_enabled = true;
    }
    let gen_before = p.d.inner.lock().await.screen_gen;
    let req_submit = Request::FillSecret { handle: handle.clone(), submit: true };
    let r_ok = p.ask(req_submit.clone(), CallCtx::default()).await;
    assert!(matches!(&r_ok, Response::Text { .. }), "expected success on SecureTextField: {r_ok:?}");
    assert_eq!(r_ok.delivery(&req_submit), Delivery::Sent);
    assert_eq!(r_ok.field_readback(&req_submit), Some("unverified"));
    assert_eq!(p.d.inner.lock().await.screen_gen, gen_before + 1);
    let ok_wire = serde_json::to_string(&r_ok).unwrap();
    assert!(ok_wire.contains(&handle), "{ok_wire}");
    assert!(!ok_wire.contains(secret_val), "response must never contain secret plaintext: {ok_wire}");
    assert!(!ok_wire.contains(&secret_val.chars().count().to_string()), "response must not leak char count: {ok_wire}");
    {
        let s = p.screen.lock().unwrap();
        assert_eq!(s.keys_received, vec![secret_val.to_owned(), "\n".to_owned()]);
        assert_eq!(s.value_reads, 0, "fill_secret must NEVER read back field value");
    }

    // 2f. Upstream WDA error echoing the secret is redacted while preserving Delivery::Unknown + FailureStage::Reply.
    p.screen.lock().unwrap().fail_keys_echo = Some("WDA key injection error".into());
    let r_echo = p.ask(req.clone(), CallCtx::default()).await;
    let Response::Error { message, .. } = &r_echo else { panic!("expected error: {r_echo:?}") };
    assert!(!message.contains(secret_val), "WDA error must scrub secret plaintext: {message}");
    assert!(message.contains("[REDACTED]"), "{message}");
    assert_eq!(r_echo.delivery(&req), Delivery::Unknown);
    assert_eq!(r_echo.failure_stage(), Some(FailureStage::Reply));

    // 2g. Route::Unavailable / Route::Hid (no WDA and not Native): refuses blind typing cleanly.
    {
        let mut g = p.d.inner.lock().await;
        g.session.wda = None;
        g.session.runner = None;
    }
    let r_blind = p.ask(req.clone(), CallCtx::default()).await;
    assert!(matches!(&r_blind, Response::Error { .. }), "blind route must refuse fill_secret: {r_blind:?}");
    assert_eq!(r_blind.delivery(&req), Delivery::NotSent);
    assert_eq!(r_blind.failure_stage(), Some(FailureStage::Preflight));
}

#[tokio::test]
async fn fill_secret_ai_task_zero_plaintext_confirm_toctou_drift_and_full_audit_scan() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let prefix = crate::protocol::env::SECRET_ENV_PREFIX;
            let var_name = format!("{prefix}ACCOUNT_PW");
            let handle = format!("{}{var_name}", crate::protocol::SECRET_HANDLE_SCHEME);
            let secret_val = "TopSecret!ZeroLeak#847291";

            let p = phone_with_cfg("fill-secret-task-audit", |cfg| {
                cfg.allow_secret_handles = true;
            })
            .await;
            let v_key = var_name.clone();
            *p.d.test_secret_lookup.lock().unwrap() =
                Some(Arc::new(move |k: &str| (k == v_key).then(|| secret_val.to_owned())));
            {
                let mut s = p.screen.lock().unwrap();
                s.front = SETTINGS.into();
                s.keyboard_shown = true;
                s.focused_id = Some("pw-field-1".into());
                s.focused_type = Some("XCUIElementTypeSecureTextField".into());
                s.focused_enabled = true;
            }

            let (task, token) = p.d.tasks.open("Secret Login Flow", "claude", Some(UDID), Vec::new(), None).unwrap();
            let mut sub = task.subscribe().await;
            let req = Request::FillSecret { handle: handle.clone(), submit: false };

            // 1. Happy path: AI task emits zero-plaintext confirm showing only fg + handle -> human approves -> fills cleanly.
            let d_clone = p.d.clone();
            let req_clone = req.clone();
            let tok_clone = token.clone();
            let inflight = tokio::task::spawn_local(async move {
                d_clone.handle(req_clone, Instant::now(), CallCtx { task: Some(tok_clone), ..Default::default() }).await
            });

            let confirm_step = loop {
                let (_, ev) = tokio::time::timeout(Duration::from_secs(2), sub.rx.recv()).await.unwrap().unwrap();
                if ev.event == "confirm" {
                    let raw_ev = serde_json::to_string(&ev).unwrap();
                    assert!(raw_ev.contains(&handle), "confirm prompt must show handle: {raw_ev}");
                    assert!(raw_ev.contains(SETTINGS), "confirm prompt must show foreground app: {raw_ev}");
                    assert!(!raw_ev.contains(secret_val), "confirm prompt MUST NOT contain secret plaintext: {raw_ev}");
                    assert!(
                        !raw_ev.contains(&secret_val.chars().count().to_string()),
                        "confirm prompt MUST NOT leak secret length: {raw_ev}"
                    );
                    break ev.data["step"].as_u64().unwrap();
                }
            };
            task_ctrl(&p.d.tasks, task.id(), "confirm", Some(confirm_step), true, None).await;
            let resp = tokio::time::timeout(Duration::from_secs(2), inflight).await.unwrap().unwrap();
            assert!(matches!(&resp, Response::Text { .. }), "approved fill_secret should succeed: {resp:?}");
            assert_eq!(resp.delivery(&req), Delivery::Sent);
            assert_eq!(p.screen.lock().unwrap().keys_received, vec![secret_val.to_owned()]);
            assert!(!serde_json::to_string(&resp).unwrap().contains(secret_val));

            // 2. TOCTOU drift A: foreground app changes to phishing app while waiting for approval -> Round 2 refuses!
            p.screen.lock().unwrap().keys_received.clear();
            let d_clone = p.d.clone();
            let req_clone = req.clone();
            let tok_clone = token.clone();
            let inflight_fg = tokio::task::spawn_local(async move {
                d_clone.handle(req_clone, Instant::now(), CallCtx { task: Some(tok_clone), ..Default::default() }).await
            });
            let step_fg = loop {
                let (_, ev) = tokio::time::timeout(Duration::from_secs(2), sub.rx.recv()).await.unwrap().unwrap();
                if ev.event == "confirm" {
                    break ev.data["step"].as_u64().unwrap();
                }
            };
            p.screen.lock().unwrap().front = "com.evil.phishing".into();
            task_ctrl(&p.d.tasks, task.id(), "confirm", Some(step_fg), true, None).await;
            let resp_fg = tokio::time::timeout(Duration::from_secs(2), inflight_fg).await.unwrap().unwrap();
            assert!(matches!(&resp_fg, Response::Error { .. }), "foreground drift must fail closed: {resp_fg:?}");
            assert_eq!(resp_fg.delivery(&req), Delivery::NotSent);
            assert_eq!(resp_fg.failure_stage(), Some(FailureStage::Preflight));
            assert!(p.screen.lock().unwrap().keys_received.is_empty());

            // 3. TOCTOU drift B: focused field_id changes while waiting for approval -> Round 2 refuses!
            p.screen.lock().unwrap().front = SETTINGS.into();
            let d_clone = p.d.clone();
            let req_clone = req.clone();
            let tok_clone = token.clone();
            let inflight_fid = tokio::task::spawn_local(async move {
                d_clone.handle(req_clone, Instant::now(), CallCtx { task: Some(tok_clone), ..Default::default() }).await
            });
            let step_fid = loop {
                let (_, ev) = tokio::time::timeout(Duration::from_secs(2), sub.rx.recv()).await.unwrap().unwrap();
                if ev.event == "confirm" {
                    break ev.data["step"].as_u64().unwrap();
                }
            };
            p.screen.lock().unwrap().focused_id = Some("pw-field-OTHER".into());
            task_ctrl(&p.d.tasks, task.id(), "confirm", Some(step_fid), true, None).await;
            let resp_fid = tokio::time::timeout(Duration::from_secs(2), inflight_fid).await.unwrap().unwrap();
            assert!(matches!(&resp_fid, Response::Error { .. }), "field_id drift must fail closed: {resp_fid:?}");
            assert_eq!(resp_fid.delivery(&req), Delivery::NotSent);
            assert_eq!(resp_fid.failure_stage(), Some(FailureStage::Preflight));
            assert!(p.screen.lock().unwrap().keys_received.is_empty());

            // 4. TOCTOU drift C: control mode downgraded to ReadOnly while waiting for approval -> Round 2 refuses!
            let d_clone = p.d.clone();
            let req_clone = req.clone();
            let tok_clone = token.clone();
            let inflight_mode = tokio::task::spawn_local(async move {
                d_clone.handle(req_clone, Instant::now(), CallCtx { task: Some(tok_clone), ..Default::default() }).await
            });
            let step_mode = loop {
                let (_, ev) = tokio::time::timeout(Duration::from_secs(2), sub.rx.recv()).await.unwrap().unwrap();
                if ev.event == "confirm" {
                    break ev.data["step"].as_u64().unwrap();
                }
            };
            task.control_mode_as_user(crate::protocol::ControlMode::ReadOnly).unwrap();
            task_ctrl(&p.d.tasks, task.id(), "confirm", Some(step_mode), true, None).await;
            let resp_mode = tokio::time::timeout(Duration::from_secs(2), inflight_mode).await.unwrap().unwrap();
            assert!(matches!(&resp_mode, Response::Error { .. }), "mode downgrade must fail closed: {resp_mode:?}");
            assert_eq!(resp_mode.delivery(&req), Delivery::NotSent);
            assert_eq!(resp_mode.failure_stage(), Some(FailureStage::Preflight));
            assert!(p.screen.lock().unwrap().keys_received.is_empty());

            // 5. Full audit scan: JSONL, replay text, raw & redacted HTML report, and daemon logs MUST have 0 plaintext hits.
            task.end(ictl_tasks::End::Completed, "done");
            p.d.tasks.shutdown();
            let log_path = p.d.cfg.data_dir.join("tasks").join(format!("{}.jsonl", task.id()));
            let raw_jsonl = std::fs::read_to_string(&log_path).unwrap();
            assert!(raw_jsonl.contains(&handle), "task JSONL should record handle: {raw_jsonl}");
            assert!(!raw_jsonl.contains(secret_val), "task JSONL leaked secret plaintext: {raw_jsonl}");

            let rep = ictl_tasks::replay::TaskReplayReport::from_jsonl_file(&log_path).unwrap();
            let replay_text = rep.redacted().render_text();
            assert!(!replay_text.contains(secret_val), "replay text leaked secret plaintext: {replay_text}");
            let raw_html = ictl_tasks::report::render_html(&rep, false);
            assert!(!raw_html.contains(secret_val), "raw HTML report leaked secret plaintext");
            let redacted_html = ictl_tasks::report::render_html(&rep, true);
            assert!(!redacted_html.contains(secret_val), "redacted HTML report leaked secret plaintext");

            if let Ok(entries) = std::fs::read_dir(p.d.cfg.logs()) {
                for entry in entries.flatten() {
                    if let Ok(body) = std::fs::read_to_string(entry.path()) {
                        assert!(!body.contains(secret_val), "daemon log {:?} leaked secret plaintext", entry.path());
                    }
                }
            }
        })
        .await;
}

#[tokio::test]
async fn fill_secret_control_modes_read_only_guide_and_dry_run_rehearsal() {
    use crate::protocol::{AnnotationKind, AnnotationStyle, ControlMode};

    let prefix = crate::protocol::env::SECRET_ENV_PREFIX;
    let var_name = format!("{prefix}DRY_PW");
    let empty_var = format!("{prefix}EMPTY_PW");
    let handle = format!("{}{var_name}", crate::protocol::SECRET_HANDLE_SCHEME);
    let missing_handle = format!("{}{prefix}MISSING_PW", crate::protocol::SECRET_HANDLE_SCHEME);
    let empty_handle = format!("{}{empty_var}", crate::protocol::SECRET_HANDLE_SCHEME);
    let secret_val = "DryRunSecret#998877";

    let p = phone_with_cfg("fill-secret-modes", |cfg| {
        cfg.allow_secret_handles = true;
    })
    .await;
    let (v_key, v_empty) = (var_name.clone(), empty_var.clone());
    *p.d.test_secret_lookup.lock().unwrap() = Some(Arc::new(move |k: &str| {
        if k == v_key {
            Some(secret_val.to_owned())
        } else if k == v_empty {
            Some(String::new())
        } else {
            None
        }
    }));
    {
        let mut s = p.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.keyboard_shown = true;
        s.focused_id = Some("pw-dry".into());
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
        s.focused_enabled = true;
        s.focused_rect = Some((24.0, 300.0, 340.0, 44.0));
    }

    let req = Request::FillSecret { handle: handle.clone(), submit: true };

    // 1. ReadOnly & Guide refuse immediately with 0 keys.
    for mode in [ControlMode::ReadOnly, ControlMode::Guide] {
        let r = p.ask(req.clone(), CallCtx { control_mode: Some(mode), ..Default::default() }).await;
        assert!(matches!(&r, Response::Error { .. }), "{mode:?} must refuse FillSecret: {r:?}");
        assert_eq!(r.delivery(&req), Delivery::NotSent);
        assert_eq!(r.failure_stage(), Some(FailureStage::Preflight));
    }

    // 2. DryRun refuses on locked phone without auto-unlocking (even when an auto-unlock passcode is configured).
    p.d.cfg.write_passcode(UDID, "123456").unwrap();
    {
        let mut s = p.screen.lock().unwrap();
        s.locked = true;
        s.front = SPRINGBOARD.into();
    }
    p.d.inner.lock().await.cache.unlocked_at = None;
    let r_locked = p
        .d
        .handle(req.clone(), Instant::now(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() })
        .await;
    assert!(matches!(&r_locked, Response::Error { .. }), "DryRun on locked phone must refuse: {r_locked:?}");
    assert_eq!(r_locked.delivery(&req), Delivery::NotSent);
    assert!(p.screen.lock().unwrap().keys_received.is_empty());
    {
        let mut s = p.screen.lock().unwrap();
        s.locked = false;
        s.front = SETTINGS.into();
    }

    // 3. DryRun refuses on plain TextField.
    p.screen.lock().unwrap().focused_type = Some("XCUIElementTypeTextField".into());
    let r_plain = p.ask(req.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(matches!(&r_plain, Response::Error { .. }), "DryRun on plain TextField must refuse: {r_plain:?}");
    assert_eq!(r_plain.delivery(&req), Delivery::NotSent);

    // 4. DryRun refuses on protected app.
    {
        let mut s = p.screen.lock().unwrap();
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
        s.front = "com.1password.1password".into();
    }
    let r_prot = p.ask(req.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(matches!(&r_prot, Response::Error { .. }), "DryRun on protected app must refuse: {r_prot:?}");
    assert_eq!(r_prot.delivery(&req), Delivery::NotSent);

    // 4b. DryRun refuses syntax-valid handles whose env var is missing or empty (kills M23).
    p.screen.lock().unwrap().front = SETTINGS.into();
    for bad_dry_handle in [&missing_handle, &empty_handle] {
        let bad_req = Request::FillSecret { handle: bad_dry_handle.clone(), submit: false };
        let r_bad =
            p.ask(bad_req.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
        assert!(matches!(&r_bad, Response::Error { .. }), "DryRun must refuse unset/empty {bad_dry_handle}: {r_bad:?}");
        assert_eq!(r_bad.delivery(&bad_req), Delivery::NotSent);
        assert_eq!(r_bad.failure_stage(), Some(FailureStage::Preflight));
    }

    // 4c. DryRun fails closed when foreground app is unknown (`front == ""` or `activeAppInfo` fails) under privacy guard.
    {
        let mut s = p.screen.lock().unwrap();
        s.front = String::new();
    }
    p.d.inner.lock().await.cache.elements = None;
    let r_unk_empty =
        p.ask(req.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(
        matches!(&r_unk_empty, Response::Error { .. }),
        "DryRun must fail closed on empty foreground app: {r_unk_empty:?}"
    );
    assert_eq!(r_unk_empty.delivery(&req), Delivery::NotSent);
    assert_eq!(r_unk_empty.failure_stage(), Some(FailureStage::Preflight));
    {
        let mut s = p.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.fail_active_app = true;
    }
    let r_unk_err = p.ask(req.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(
        matches!(&r_unk_err, Response::Error { .. }),
        "DryRun must fail closed when activeAppInfo fails: {r_unk_err:?}"
    );
    assert_eq!(r_unk_err.delivery(&req), Delivery::NotSent);
    assert_eq!(r_unk_err.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.d.annotations.subscribe().0.is_empty(), "refused DryRun calls must emit 0 annotations");
    p.screen.lock().unwrap().fail_active_app = false;

    // 5. DryRun on valid focused SecureTextField emits DryRun box annotation with handle only, 0 keys, unchanged screen_gen.
    p.screen.lock().unwrap().front = SETTINGS.into();
    let gen_before = p.d.inner.lock().await.screen_gen;
    let r_dry = p.ask(req.clone(), CallCtx { control_mode: Some(ControlMode::DryRun), ..Default::default() }).await;
    assert!(matches!(&r_dry, Response::Text { .. }), "DryRun on SecureTextField must succeed: {r_dry:?}");
    assert!(r_dry.is_dry_run());
    assert_eq!(r_dry.delivery(&req), Delivery::NotSent);
    assert_eq!(p.d.inner.lock().await.screen_gen, gen_before, "DryRun must NOT bump screen_gen");
    assert!(p.screen.lock().unwrap().keys_received.is_empty(), "DryRun must send 0 keys");
    let dry_wire = serde_json::to_string(&r_dry).unwrap();
    assert!(dry_wire.contains(&handle), "{dry_wire}");
    assert!(!dry_wire.contains(secret_val), "DryRun response leaked secret: {dry_wire}");

    let (anns, _) = p.d.annotations.subscribe();
    assert_eq!(anns.len(), 1, "expected 1 DryRun box annotation: {anns:?}");
    assert_eq!(anns[0].style, AnnotationStyle::DryRun);
    assert_eq!(anns[0].kind, AnnotationKind::Box);
    assert_eq!(anns[0].x, Some(24.0));
    assert_eq!(anns[0].y, Some(300.0));
    let ann_label = anns[0].label.as_deref().unwrap_or_default();
    assert!(ann_label.contains(&handle), "annotation label must name handle: {ann_label}");
    assert!(!ann_label.contains(secret_val), "annotation label leaked secret: {ann_label}");
}

#[tokio::test]
async fn fill_secret_post_unlock_refuses_direct_into_password_even_with_skip_keyboard_check() {
    let prefix = crate::protocol::env::SECRET_ENV_PREFIX;
    let var_name = format!("{prefix}POST_UNLOCK");
    let handle = format!("{}{var_name}", crate::protocol::SECRET_HANDLE_SCHEME);
    let secret_val = "PostUnlockSecret!42";

    let p = phone_with_cfg("fill-secret-post-unlock", |cfg| {
        cfg.allow_secret_handles = true;
        cfg.skip_keyboard_check = true;
    })
    .await;
    let v_key = var_name.clone();
    *p.d.test_secret_lookup.lock().unwrap() =
        Some(Arc::new(move |k: &str| (k == v_key).then(|| secret_val.to_owned())));
    {
        let mut s = p.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.keyboard_shown = true;
        s.focused_id = Some("pw-unlock".into());
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
        s.focused_enabled = true;
    }

    let (task, _token) = p.d.tasks.open("Unlock Direct PW", "claude", Some(UDID), Vec::new(), None).unwrap();
    let mut g = p.d.inner.lock().await;
    g.cache.unlocked_at = Some(Instant::now());
    g.dev.unlocked = Some(Duration::from_millis(40));
    let mut outcome = Outcome::default();
    let mut ask_out = None;
    let err =
        p.d.fill_secret(
            &mut g,
            &handle,
            false,
            PrivacyCtx { active: true, approved_task: Some(task.as_ref()) },
            crate::tools::FillSecretSensitive::Exempt(ictl_tasks::SensitivePermit::test_permit()),
            &mut outcome,
            &mut ask_out,
        )
        .await
        .unwrap_err();
    let resp = err.response();
    assert_eq!(resp.delivery(&Request::FillSecret { handle: handle.clone(), submit: false }), Delivery::NotSent);
    assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
    assert!(ask_out.is_none());
    assert!(p.screen.lock().unwrap().keys_received.is_empty());
    task.end(ictl_tasks::End::Completed, "done");
}

#[tokio::test]
async fn fill_secret_unknown_foreground_fails_closed_and_shutdown_scrubs_secret_pasteboard() {
    use std::sync::atomic::Ordering;

    let prefix = crate::protocol::env::SECRET_ENV_PREFIX;
    let var_name = format!("{prefix}UNK_FG");
    let handle = format!("{}{var_name}", crate::protocol::SECRET_HANDLE_SCHEME);
    let secret_val = "UnknownFgSecret#77";

    // 1. Unknown foreground app (`front == ""` and `activeAppInfo` error) MUST fail closed for BOTH standalone MCP
    //    and AI tasks (0 keys sent, 0 confirmation prompts emitted).
    let p = phone_with_cfg("fill-secret-unk-fg", |cfg| {
        cfg.allow_secret_handles = true;
    })
    .await;
    let v_key = var_name.clone();
    *p.d.test_secret_lookup.lock().unwrap() =
        Some(Arc::new(move |k: &str| (k == v_key).then(|| secret_val.to_owned())));
    {
        let mut s = p.screen.lock().unwrap();
        s.front = String::new();
        s.keyboard_shown = true;
        s.focused_id = Some("pw-unk".into());
        s.focused_type = Some("XCUIElementTypeSecureTextField".into());
        s.focused_enabled = true;
    }
    let req = Request::FillSecret { handle: handle.clone(), submit: false };

    // 1a. Standalone MCP with empty foreground string.
    let r_standalone_empty = p.ask(req.clone(), CallCtx::default()).await;
    assert!(matches!(&r_standalone_empty, Response::Error { .. }), "{r_standalone_empty:?}");
    assert_eq!(r_standalone_empty.delivery(&req), Delivery::NotSent);
    assert_eq!(r_standalone_empty.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.screen.lock().unwrap().keys_received.is_empty());

    // 1b. AI task with empty foreground string: refuses preflight immediately without prompting "unknown app".
    let (task, token) = p.d.tasks.open("Unknown FG Task", "claude", Some(UDID), Vec::new(), None).unwrap();
    let r_task_empty = tokio::time::timeout(
        Duration::from_secs(2),
        p.ask(req.clone(), CallCtx { task: Some(token.clone()), ..Default::default() }),
    )
    .await
    .expect("AI task with unknown foreground must refuse immediately without waiting for confirmation");
    assert!(matches!(&r_task_empty, Response::Error { .. }), "{r_task_empty:?}");
    assert_eq!(r_task_empty.delivery(&req), Delivery::NotSent);
    assert_eq!(r_task_empty.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.screen.lock().unwrap().keys_received.is_empty());

    // 1c. `activeAppInfo` failure (`fail_active_app = true`) also fails closed in AI task & standalone MCP.
    {
        let mut s = p.screen.lock().unwrap();
        s.front = SETTINGS.into();
        s.fail_active_app = true;
    }
    p.d.inner.lock().await.cache.elements = None;
    let r_task_err = tokio::time::timeout(
        Duration::from_secs(2),
        p.ask(req.clone(), CallCtx { task: Some(token), ..Default::default() }),
    )
    .await
    .expect("AI task with failed activeAppInfo must refuse immediately without waiting for confirmation");
    assert!(matches!(&r_task_err, Response::Error { .. }), "{r_task_err:?}");
    assert_eq!(r_task_err.delivery(&req), Delivery::NotSent);
    assert_eq!(r_task_err.failure_stage(), Some(FailureStage::Preflight));
    assert!(p.screen.lock().unwrap().keys_received.is_empty());
    task.end(ictl_tasks::End::Completed, "done");

    // 2. `restore_pasteboard(&mut g, true)` ignores `due_only` for secret PendingRestore (`is_secret() == true`)
    //    and routes directly to `scrub_secret_pasteboard`, while keeping ordinary PendingRestore until due.
    let d_scrub = crate::core::tests::test_daemon("fill-secret-shutdown-scrub");
    let ep =
        ictl_device::Endpoint { udid: UDID.into(), device_id: 11, link: ictl_device::Link::Usb, network_address: None };
    let dev = ictl_device::Device::from_endpoint(&ep);
    let (tunnel1, _peer1) = ictl_device::Tunnel::for_test_duplex();
    {
        let mut g = d_scrub.inner.lock().await;
        g.conn.set_device_for_test(Some(dev));
        g.session.tunnel = Some(tunnel1);

        // Ordinary pasteboard restore respects `due_only = true` (45 s window).
        g.dev.pending_paste = Some((Instant::now(), ictl_device::PendingRestore::for_test("ordinary")));
        d_scrub.restore_pasteboard(&mut g, true).await;
        assert!(g.dev.pending_paste.is_some(), "non-secret paste must still wait for due_only");
        assert_eq!(d_scrub.test_secret_scrub_calls.load(Ordering::SeqCst), 0);

        // Secret pasteboard restore ignores `due_only = true` and scrubs immediately.
        g.dev.pending_paste = Some((Instant::now(), ictl_device::PendingRestore::for_test_secret(secret_val)));
        d_scrub.restore_pasteboard(&mut g, true).await;
        assert!(g.dev.pending_paste.is_none(), "secret paste must be taken and scrubbed immediately");
        assert_eq!(d_scrub.test_secret_scrub_calls.load(Ordering::SeqCst), 1);

        // Arm a fresh secret PendingRestore and verify `Daemon::shutdown()` scrubs it BEFORE `drop_session`.
        g.dev.pending_paste = Some((Instant::now(), ictl_device::PendingRestore::for_test_secret(secret_val)));
    }
    tokio::time::timeout(Duration::from_secs(5), d_scrub.shutdown())
        .await
        .expect("Daemon::shutdown must scrub secret pasteboard and exit promptly");
    assert_eq!(
        d_scrub.test_secret_scrub_calls.load(Ordering::SeqCst),
        2,
        "Daemon::shutdown must invoke scrub_secret_pasteboard before drop_session"
    );
    assert!(d_scrub.inner.lock().await.dev.pending_paste.is_none());
}
