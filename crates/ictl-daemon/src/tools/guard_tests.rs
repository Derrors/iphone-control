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
    /// `/rotation`'s z
    rotation: f64,
    /// Ending an app: how many more reads still name it (`None`: it never leaves the front)
    quit_lag: Option<usize>,
    /// Reads left until the home screen shows
    leaving: Option<usize>,
    /// Paths that act on the phone, in order
    acted: Vec<String>,
    /// Optional artificial delay for `GET /source` (observe stage testing).
    source_delay: Duration,
    /// Optional artificial delay for `POST .../actions` (tap dispatch stage testing).
    actions_delay: Duration,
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

fn answer(screen: &std::sync::Mutex<Screen>, png: &str, method: &str, path: &str) -> (u16, serde_json::Value) {
    use serde_json::json;
    let mut s = screen.lock().unwrap();
    let ends = |p: &str| path.ends_with(p);
    if method == "POST" && path != "/session" {
        s.acted.push(path.rsplit('/').next().unwrap_or_default().to_owned());
    }
    let value = if path == "/status" {
        return (200, json!({"value": {"ready": true}, "sessionId": "s"}));
    } else if path == "/session" {
        json!({"sessionId": "s"})
    } else if ends("/wda/locked") {
        json!(false)
    } else if ends("/wda/screen") {
        json!({"screenSize": {"width": 430, "height": 932}})
    } else if ends("/rotation") {
        json!({"z": s.rotation})
    } else if ends("/screenshot") {
        json!(png)
    } else if path.starts_with("/source") {
        json!(PAGE)
    } else if ends("/wda/activeAppInfo") {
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
    let png =
        base64::engine::general_purpose::STANDARD.encode(imaging::solid_png_for_test(430, 932, [40, 80, 120, 255]));
    let screen = Arc::new(std::sync::Mutex::new(Screen {
        front: SETTINGS.into(),
        rotation: 0.0,
        quit_lag: Some(0),
        leaving: None,
        acted: Vec::new(),
        source_delay: Duration::ZERO,
        actions_delay: Duration::ZERO,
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
                    let (status, value) = answer(&screen, &png, method, path);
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
    let d = crate::core::tests::test_daemon(name);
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
    let not_sent = crate::protocol::ActionFailure { delivery: Delivery::NotSent, stage: FailureStage::Preflight };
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

    // nobody asked: nothing is looked up
    assert_eq!(p.done(quit(SETTINGS)).await, Outcome::default());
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
