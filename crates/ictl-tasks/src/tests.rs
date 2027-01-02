use std::time::Duration;

use serde_json::Value;

use super::scope::{SAFARI, SPRINGBOARD, out_of_scope};
use super::store::read_events_prefix;
use super::task::gesture;
use super::*;

const PHONE: &str = "00008150-000A";

async fn log_of(t: &Task) -> (Vec<TaskEvent>, bool) {
    let sub = t.subscribe().await;
    (sub.events.into_iter().map(|(_, e)| e).collect(), sub.ended)
}

fn tasks() -> Tasks {
    Tasks::load(None)
}

fn open(ts: &Tasks) -> Arc<Task> {
    ts.open("看看设置", "test", Some(PHONE), Vec::new(), None).unwrap().0
}

fn tap() -> Request {
    Request::Tap { x: 1.0, y: 2.0, count: 1 }
}

async fn admit(ts: &Tasks, req: &Request, token: Option<&str>) -> Result<(PendingAdmission, bool), Response> {
    ts.admit(req, token, &mut None, &mut None).await
}

fn admit_permit(pending: PendingAdmission) -> TaskPermit {
    match pending.next_gate() {
        GateStep::Admitted(permit) => permit,
        GateStep::Refused(r) => panic!("expected GateStep::Admitted, got Refused({r:?})"),
        GateStep::Confirm(_) => panic!("expected GateStep::Admitted, got Confirm"),
        GateStep::DeferPageEval(_) => panic!("expected GateStep::Admitted, got DeferPageEval"),
    }
}

fn message(r: Result<(PendingAdmission, bool), Response>) -> String {
    match r {
        Err(Response::Error { message, .. }) => message,
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("admitted"),
    }
}

#[tokio::test]
async fn without_a_task_everything_goes_as_before() {
    let ts = tasks();
    let (p, waited) = admit(&ts, &tap(), None).await.unwrap();
    assert!(matches!(p.kind(), AdmissionKind::Free) && !waited);
    let select = Request::SelectDevice { device: "auto".into(), source: None };
    let (p, _) = admit(&ts, &select, None).await.unwrap();
    assert!(matches!(p.kind(), AdmissionKind::Free));
}

#[tokio::test]
async fn only_one_task_and_only_on_a_device() {
    let ts = tasks();
    assert_eq!(ts.open("x", "", None, Vec::new(), None).err(), Some(TaskError::NoControlledDevice));
    assert_eq!(ts.open(" ", "", Some(PHONE), Vec::new(), None).err(), Some(TaskError::EmptyTitle));
    let (t, token) = ts.open("看看设置", "test", Some(PHONE), Vec::new(), None).unwrap();
    assert_eq!(token, Tasks::token_of(&t));
    let err = ts.open("another", "", Some(PHONE), Vec::new(), None).err().unwrap();
    assert_eq!(err, TaskError::AlreadyRunning { id: t.id.clone(), title: t.title.clone() });
    assert!(err.to_string().contains(&t.id));
    t.end(End::Completed, "");
    assert!(ts.open("another", "", Some(PHONE), Vec::new(), None).is_ok());
}

/// The point of D17: while a task runs, a caller without its token can look but not act
#[tokio::test]
async fn others_may_look_but_not_act_until_the_user_takes_over() {
    let ts = tasks();
    let t = open(&ts);
    assert!(message(admit(&ts, &tap(), None).await).contains(&t.id));
    assert!(admit(&ts, &Request::Resign { force: true }, None).await.is_err());
    let shot = Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false };
    assert!(matches!(admit(&ts, &shot, None).await.unwrap().0.kind(), AdmissionKind::Free));
    let up = Request::Touch { phase: TouchPhase::Up, x: 0.0, y: 0.0 };
    assert!(admit(&ts, &up, None).await.is_ok(), "a finger that was down can always be lifted");
    let prepare = Request::Touch { phase: TouchPhase::Prepare, x: 0.0, y: 0.0 };
    assert!(
        matches!(admit(&ts, &prepare, None).await.unwrap().0.kind(), AdmissionKind::Free),
        "getting ready touches nothing"
    );
    let select = Request::SelectDevice { device: "auto".into(), source: None };
    assert!(admit(&ts, &select, None).await.is_err());

    t.control("takeover", None, false, None, None).unwrap();
    assert!(matches!(admit(&ts, &tap(), None).await.unwrap().0.kind(), AdmissionKind::Supervisor));
    assert!(admit(&ts, &select, None).await.is_err(), "not even while taken over");
}

#[tokio::test]
async fn the_task_goes_to_its_own_device() {
    let ts = tasks();
    let t = open(&ts);
    let mut udid = Some("someone-else".to_owned());
    let (p, waited) = ts.admit(&tap(), Some(&t.token), &mut udid, &mut None).await.unwrap();
    assert!(matches!(p.kind(), AdmissionKind::Actor(_)) && !waited);
    assert_eq!(udid.as_deref(), Some(PHONE));
    let select = Request::SelectDevice { device: "auto".into(), source: None };
    assert!(admit(&ts, &select, Some(&t.token)).await.is_err());
}

/// Raw keys aren't checked against the task's apps or for sensitive buttons key by key: only the user's keyboard sends
/// them
#[tokio::test]
async fn a_task_cannot_send_live_keys() {
    let ts = tasks();
    let keys = Request::Keys { keys: vec![ictl_protocol::KeyChord { key: 0x0B, modifiers: vec![0xE3] }] };
    assert!(matches!(admit(&ts, &keys, None).await.unwrap().0.kind(), AdmissionKind::Free));
    let t = open(&ts);
    assert!(admit(&ts, &keys, Some(&t.token)).await.is_err());
    assert!(message(admit(&ts, &keys, None).await).contains(&t.id), "nor anyone else while it runs");
    t.control("takeover", None, false, None, None).unwrap();
    assert!(matches!(admit(&ts, &keys, None).await.unwrap().0.kind(), AdmissionKind::Supervisor), "the user took over");
}

#[tokio::test]
async fn only_the_user_can_revoke_wifi_while_a_task_runs() {
    let ts = tasks();
    let task = open(&ts);
    let wifi = |on| Request::Wifi { udid: Some(PHONE.into()), on };
    for on in [true, false] {
        assert!(admit(&ts, &wifi(on), Some(&task.token)).await.is_err());
    }
    assert!(admit(&ts, &wifi(true), None).await.is_err());
    assert!(matches!(admit(&ts, &wifi(false), None).await.unwrap().0.kind(), AdmissionKind::Free));
}

#[tokio::test]
async fn a_paused_task_holds_its_requests_until_resumed() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    t.control("pause", None, false, None, None).unwrap();
    let (ts2, token) = (ts.clone(), t.token.clone());
    let held = tokio::spawn(async move { admit(&ts2, &tap(), Some(&token)).await.map(|(_, w)| w) });
    t.wait_parked(1, 0).await;
    assert!(!held.is_finished());
    t.control("resume", None, false, None, None).unwrap();
    assert!(matches!(held.await.unwrap(), Ok(true)), "let through, and it says it waited");
}

#[tokio::test]
async fn a_held_request_whose_caller_left_is_dropped() {
    let ts = tasks();
    let t = open(&ts);
    t.control("pause", None, false, None, None).unwrap();
    let (tx, rx) = oneshot::channel();
    tx.send(()).unwrap();
    let r = ictl_l10n::scope(ictl_l10n::Lang::Zh, ts.admit(&tap(), Some(&t.token), &mut None, &mut Some(rx))).await;
    assert!(message(r).contains("取消"));
}

/// The page getting ready for a touch isn't an action: let through while the task runs, and while the user has
/// taken over it doesn't count as the user acting (a [`TaskPermit::is_supervisor`])
#[tokio::test]
async fn getting_ready_for_a_touch_is_not_acting() {
    let ts = tasks();
    let t = open(&ts);
    let prepare = Request::Touch { phase: TouchPhase::Prepare, x: 0.0, y: 0.0 };
    t.control("takeover", None, false, None, None).unwrap();
    assert!(matches!(admit(&ts, &prepare, None).await.unwrap().0.kind(), AdmissionKind::Free));
    assert!(matches!(admit(&ts, &tap(), None).await.unwrap().0.kind(), AdmissionKind::Supervisor), "a tap is acting");
    assert!(!prepare.is_device_action());
    assert!(Request::Touch { phase: TouchPhase::Down, x: 0.0, y: 0.0 }.is_device_action());
}

#[tokio::test]
async fn after_someone_else_acted_the_agent_looks_before_acting() {
    let ts = tasks();
    let t = open(&ts);
    t.control("takeover", None, false, None, None).unwrap();
    assert!(admit(&ts, &tap(), None).await.is_ok());
    t.control("handback", None, false, None, None).unwrap();
    assert!(
        message(ictl_l10n::scope(ictl_l10n::Lang::Zh, admit(&ts, &tap(), Some(&t.token))).await).contains("重新看")
    );
    assert!(admit(&ts, &tap(), Some(&t.token)).await.is_err(), "until it has looked, not just once");
    assert!(admit(&ts, &Request::Status, Some(&t.token)).await.is_ok(), "status isn't acting");
    let look = Request::ListElements { filter: String::new(), limit: 10, max_age_ms: 0, keep_locked: false };
    assert!(admit(&ts, &look, Some(&t.token)).await.is_ok());
    assert!(admit(&ts, &tap(), Some(&t.token)).await.is_err(), "a look let through isn't a look that worked");
    t.observed();
    assert!(admit(&ts, &tap(), Some(&t.token)).await.is_ok());
}

/// A request let through before the user paused, took over or handed back is checked again once it holds its lock
#[tokio::test]
async fn an_admitted_request_is_checked_again_once_it_has_its_lock() {
    let ts = tasks();
    let t = open(&ts);
    let (agent, _) = admit(&ts, &tap(), Some(&t.token)).await.unwrap();
    let agent = admit_permit(agent);
    assert!(matches!(ts.still(agent.queue_check(), &tap()), Still::Admitted));
    t.control("pause", None, false, None, None).unwrap();
    assert!(matches!(ts.still(agent.queue_check(), &tap()), Still::Wait(_)), "waits for the task to run again");
    t.control("takeover", None, false, None, None).unwrap();
    assert!(matches!(ts.still(agent.queue_check(), &tap()), Still::Wait(_)));
    let (user, _) = admit(&ts, &tap(), None).await.unwrap();
    let user = admit_permit(user);
    assert!(user.is_supervisor());
    t.control("handback", None, false, None, None).unwrap();
    assert!(matches!(ts.still(user.queue_check(), &tap()), Still::Refused(_)), "the user's tap after handing back");
    assert!(matches!(ts.still(agent.queue_check(), &tap()), Still::Refused(_)), "the agent looks first");
    let shot = Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false };
    assert!(matches!(ts.still(agent.queue_check(), &shot), Still::Admitted));
    t.end(End::Cancelled, "");
    assert!(matches!(ts.still(agent.queue_check(), &shot), Still::Refused(_)));
    assert!(matches!(ts.still(user.queue_check(), &tap()), Still::Admitted), "no task any more");
}

/// The agent may not answer its own questions or resume itself; it may give up
#[tokio::test]
async fn the_agent_cant_control_its_own_task() {
    let ts = tasks();
    let me = std::process::id();
    // this test process stands in for the agent: its parent opened the task
    let opener = crate::procs::parent(me).expect("the test has a parent");
    let t = ts.open("看看设置", "test", Some(PHONE), Vec::new(), Some(opener)).unwrap().0;
    let control = |action: &str, for_pid: Option<u32>| Request::TaskControl {
        id: t.id.clone(),
        action: action.into(),
        step: None,
        approve: false,
        by: Some("cli".into()),
        for_pid,
        text: None,
    };
    let refused = |r: Option<Response>| matches!(r, Some(Response::Error { .. }));
    let pause = |token: Option<&'static str>, peer: Option<u32>, for_pid: Option<u32>| {
        let (ts, req) = (&ts, control("pause", for_pid));
        let token = token.map(|_| t.token.clone());
        async move { ts.handle(&req, token.as_deref(), peer, &mut None).await }
    };
    let agent = |from: Option<u32>| {
        let (ts, token) = (&ts, t.token.clone());
        async move { ts.handle(&Request::TaskAgent, Some(&token), from, &mut None).await }
    };

    // with the task's token (the CLI in the agent's environment sends it)
    assert!(refused(pause(Some("token"), None, None).await));
    // before the opener says its children are the agent, they are anyone
    assert!(!refused(pause(None, Some(me), None).await));
    assert!(!refused(ts.handle(&control("resume", None), None, Some(me), &mut None).await));
    // only the opener says so
    assert!(refused(agent(Some(me)).await));
    assert!(refused(agent(None).await));
    assert!(!refused(agent(Some(opener)).await));
    assert!(refused(pause(None, Some(me), None).await), "the opener's child");
    assert!(refused(pause(None, None, Some(me)).await), "passed on for it");
    assert_eq!(t.info().state, "running");
    // the opener itself (the page passing on the user's click), or someone else (the user's own terminal)
    assert!(!refused(pause(None, Some(opener), None).await));
    assert!(!refused(ts.handle(&control("resume", None), None, Some(1), &mut None).await));
    let by: Vec<_> = log_of(&t).await.0.into_iter().filter(|e| e.event == "control").map(|e| e.data).collect();
    assert_eq!(by.len(), 4);
    assert_eq!((by[0]["action"].as_str(), by[0]["by"].as_str()), (Some("pause"), Some("cli")));
    // giving up is allowed from anywhere
    assert!(!refused(ts.handle(&control("stop", None), Some(&t.token), Some(me), &mut None).await));
    assert_eq!(t.info().state, "cancelled");
}

/// What lets an agent on another machine use the viewer's `/mcp` by its task's token alone
#[tokio::test]
async fn a_task_s_token_is_checked_while_it_is_active() {
    let ts = tasks();
    let t = open(&ts);
    let check = |token: Option<String>| {
        let ts = &ts;
        async move { ts.handle(&Request::TaskCheck, token.as_deref(), None, &mut None).await.unwrap() }
    };
    assert!(matches!(check(Some(t.token.clone())).await, Response::Text { text, .. } if text == t.id));
    assert!(matches!(check(Some("nobody's".into())).await, Response::Error { .. }));
    assert!(matches!(check(None).await, Response::Error { .. }));
    t.control("stop", None, false, None, None).unwrap();
    assert!(matches!(check(Some(t.token.clone())).await, Response::Error { .. }), "ended");
}

#[tokio::test]
async fn an_ended_or_unknown_token_is_refused_for_everything() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    t.control("pause", None, false, None, None).unwrap();
    let (ts2, token) = (ts.clone(), t.token.clone());
    let held = tokio::spawn(async move { admit(&ts2, &Request::Status, Some(&token)).await.map(|_| ()) });
    t.wait_parked(1, 0).await;
    t.control("stop", None, false, None, None).unwrap();
    assert!(held.await.unwrap().is_err(), "a held request is released with a refusal");
    assert!(
        message(ictl_l10n::scope(ictl_l10n::Lang::Zh, admit(&ts, &Request::Status, Some(&t.token))).await)
            .contains("结束")
    );
    assert!(
        message(ictl_l10n::scope(ictl_l10n::Lang::Zh, admit(&ts, &Request::Status, Some("nobody"))).await)
            .contains("结束")
    );
    assert!(
        ts.handle(&Request::TaskNote { text: "x".into() }, Some(&t.token), None, &mut None)
            .await
            .is_some_and(|r| matches!(r, Response::Error { .. }))
    );
    assert!(matches!(admit(&ts, &tap(), None).await.unwrap().0.kind(), AdmissionKind::Free), "the phone is free again");
}

#[tokio::test]
async fn a_rejected_confirmation_ends_the_task_as_rejected() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    let (ts2, token) = (ts.clone(), t.token.clone());
    let waiting = tokio::spawn(ictl_l10n::scope(ictl_l10n::Lang::Zh, async move {
        let req = Request::TaskConfirm { action: "发送消息".into(), detail: "给妈妈".into() };
        ts2.handle(&req, Some(&token), None, &mut None).await.unwrap()
    }));
    t.wait_waiting(0).await;
    assert_eq!(t.info().state, "waiting");
    assert!(t.control("confirm", Some(99), false, None, None).is_err(), "another step");
    t.control("confirm", Some(1), false, None, None).unwrap();
    assert!(matches!(waiting.await.unwrap(), Response::Error { message, .. } if message.contains("拒绝")));
    assert_eq!(t.info().state, "running");
    t.finish(true, "done");
    assert_eq!(t.info().state, "rejected");
}

fn ask(ts: &Arc<Tasks>, t: &Task) -> tokio::task::JoinHandle<Response> {
    let (ts, token) = (ts.clone(), t.token.clone());
    tokio::spawn(async move {
        let req = Request::TaskConfirm { action: "发送消息".into(), detail: "给妈妈".into() };
        ts.handle(&req, Some(&token), None, &mut None).await.unwrap()
    })
}

/// A question nobody answers for [`UNANSWERED_AFTER`] is told once (for a notification), with the action but not
/// its detail; when confirmation timeout is disabled (`None` / `0`), the task keeps waiting for the answer
#[tokio::test(start_paused = true)]
async fn a_question_left_unanswered_is_told_once() {
    let ts = Arc::new(Tasks::load(None).with_confirm_timeout(None));
    let mut told = ts.unanswered();
    let t = open(&ts);
    let asked = ask(&ts, &t);
    let step = t.wait_waiting(0).await;
    let u = told.recv().await.unwrap();
    assert_eq!(u, Unanswered { task: t.id.clone(), title: "看看设置".into(), step, action: "发送消息".into() });
    let (log, _) = log_of(&t).await;
    let confirm_ev = log.iter().find(|e| e.event == "confirm").expect("confirm event emitted");
    assert!(
        confirm_ev.data.get("timeout_secs").is_none(),
        "timeout_secs must be omitted when disabled: {confirm_ev:?}"
    );
    tokio::time::sleep(UNANSWERED_AFTER * 4).await;
    assert!(told.try_recv().is_err(), "once per question");
    assert_eq!(t.info().state, "waiting");
    t.control("confirm", Some(step), true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));

    // `Some(Duration::ZERO)` normalizes to `None` (wait indefinitely, no `timeout_secs: 0`, no immediate self-deny).
    let ts_zero = Arc::new(Tasks::load(None).with_confirm_timeout(Some(Duration::ZERO)));
    let t_zero = open(&ts_zero);
    let asked_zero = ask(&ts_zero, &t_zero);
    let step_zero = t_zero.wait_waiting(0).await;
    tokio::time::sleep(UNANSWERED_AFTER * 2).await;
    assert_eq!(t_zero.info().state, "waiting", "Duration::ZERO must normalize to infinite wait");
    let (log_zero, _) = log_of(&t_zero).await;
    let confirm_zero = log_zero.iter().find(|e| e.event == "confirm").expect("confirm event emitted");
    assert!(
        confirm_zero.data.get("timeout_secs").is_none(),
        "timeout_secs must be omitted for Duration::ZERO: {confirm_zero:?}"
    );
    t_zero.control("confirm", Some(step_zero), true, None, None).unwrap();
    assert!(matches!(asked_zero.await.unwrap(), Response::Text { .. }));
}

/// Nothing is told for a question answered in time, or while the user is at the task (took over or paused)
#[tokio::test(start_paused = true)]
async fn a_question_answered_or_attended_is_not_told() {
    let ts = Arc::new(tasks());
    let mut told = ts.unanswered();
    let t = open(&ts);
    let asked = ask(&ts, &t);
    let step = t.wait_waiting(0).await;
    tokio::time::sleep(UNANSWERED_AFTER / 2).await;
    t.control("confirm", Some(step), true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));
    tokio::time::sleep(UNANSWERED_AFTER * 2).await;
    assert!(told.try_recv().is_err(), "answered in time");

    let asked = ask(&ts, &t);
    let step = t.wait_waiting(step).await;
    t.control("takeover", None, false, None, None).unwrap();
    tokio::time::sleep(UNANSWERED_AFTER * 2).await;
    assert!(told.try_recv().is_err(), "the user took over: they are there");
    t.control("handback", None, false, None, None).unwrap();
    t.control("confirm", Some(step), false, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Error { .. }));
}

/// Without anyone listening ([`Tasks::unanswered`] never taken) a question just waits, as before
#[tokio::test(start_paused = true)]
async fn without_a_listener_nothing_is_kept_for_unanswered_questions() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    assert!(t.unanswered.is_none());
    let asked = ask(&ts, &t);
    let step = t.wait_waiting(0).await;
    tokio::time::sleep(UNANSWERED_AFTER * 2).await;
    t.control("confirm", Some(step), true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));
}

/// A question doesn't replace the user's pause or takeover: it waits until the task runs again
#[tokio::test]
async fn a_question_waits_while_the_user_paused_or_took_over() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    t.control("pause", None, false, None, None).unwrap();
    let asked = ask(&ts, &t);
    let seq = t.wait_parked(1, 0).await;
    assert_eq!(t.info().state, "paused");
    t.control("takeover", None, false, None, None).unwrap();
    t.wait_parked(1, seq).await;
    assert_eq!(t.info().state, "takeover");
    assert!(admit(&ts, &tap(), None).await.is_ok(), "the user still acts while taken over");
    t.control("handback", None, false, None, None).unwrap();
    t.wait_waiting(0).await;
    assert_eq!(t.info().state, "waiting");
    t.control("confirm", None, true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));
    assert_eq!(t.info().state, "running");
}

/// `done` is the last event: a step under way is stopped before it, and nothing that comes after is written
#[tokio::test]
async fn nothing_follows_done() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    let asked = ask(&ts, &t);
    t.wait_waiting(0).await;
    t.end(End::Cancelled, "stopped");
    let _ = asked.await.unwrap();
    t.observed();
    let (log, ended) = log_of(&t).await;
    assert!(ended);
    let names: Vec<&str> = log.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(names.last(), Some(&"done"), "{names:?}");
    let stopped = &log[log.len() - 2];
    assert_eq!((stopped.event.as_str(), stopped.data["status"].as_str()), ("step", Some("stopped")));
}

/// A tool call asking to leave the task's scope is two steps under way (the call, and the question); one the
/// agent made alongside is a third. Stopping the task ends them all before `done`, and the call's result coming in
/// after it is not written
#[tokio::test]
async fn every_step_under_way_is_stopped_before_done() {
    let ts = Arc::new(tasks());
    let t = ts.open("改设置", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    let req = |tool: &str| Request::TaskStep { tool: tool.into(), args: json!({}), steer: false };
    let r = ts.handle(&req("iphone_screenshot"), Some(&t.token), None, &mut None).await;
    assert_eq!(r, Some(Response::text("1")));
    let r = ts.handle(&req("iphone_launch_app"), Some(&t.token), None, &mut None).await;
    assert_eq!(r, Some(Response::text("2")));
    let asking = {
        let t = t.clone();
        tokio::spawn(
            async move { t.check_scope(&Target::Launch("com.apple.MobileSMS".into()), Some(2), &mut None).await },
        )
    };
    t.wait_waiting(0).await;
    t.end(End::Cancelled, "stopped");
    assert!(asking.await.unwrap().is_err());
    t.step_done(2, false, 5, "refused", None);
    t.step_done(1, true, 5, "late", None);
    let (log, _) = log_of(&t).await;
    assert_eq!(log.last().map(|e| e.event.as_str()), Some("done"));
    let last_status =
        |id: u64| log.iter().rev().find(|e| e.event == "step" && e.data["id"] == id).map(|e| e.data["status"].clone());
    for id in 1..=3 {
        assert_eq!(last_status(id), Some(json!("stopped")), "step {id}: {log:?}");
    }
}

/// While a step waits for the user, they can take over (to look or change something first): the question stays,
/// answered under takeover (the task stays with the user) or after handing back (it waits again)
#[tokio::test]
async fn the_user_can_take_over_while_a_step_waits_for_them() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    let asked = ask(&ts, &t);
    let step1 = t.wait_waiting(0).await;
    assert_eq!(t.info().state, "waiting");
    t.control("takeover", None, false, None, None).unwrap();
    assert_eq!(t.info().state, "takeover");
    assert!(matches!(admit(&ts, &tap(), None).await.unwrap().0.kind(), AdmissionKind::Supervisor));
    t.control("confirm", None, true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));
    assert_eq!(t.info().state, "takeover", "answered, but still the user's until handed back");
    t.control("handback", None, false, None, None).unwrap();
    assert_eq!(t.info().state, "running");

    // handed back before answering: the question is still there
    let asked = ask(&ts, &t);
    t.wait_waiting(step1).await;
    t.control("takeover", None, false, None, None).unwrap();
    t.control("handback", None, false, None, None).unwrap();
    assert_eq!(t.info().state, "waiting");
    t.control("confirm", None, false, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Error { .. }), "rejected");
}

/// Two questions at once are asked one after the other, each answered on its own
#[tokio::test]
async fn two_questions_at_once_are_asked_in_turn() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    let (a, b) = (ask(&ts, &t), ask(&ts, &t));
    let step1 = t.wait_waiting(0).await;
    t.wait_parked(1, 0).await;
    assert_eq!(t.info().state, "waiting");
    t.control("confirm", None, true, None, None).unwrap();
    t.wait_waiting(step1).await;
    assert_eq!(t.info().state, "waiting", "the second question, now");
    t.control("confirm", None, true, None, None).unwrap();
    assert!(matches!(a.await.unwrap(), Response::Text { .. }));
    assert!(matches!(b.await.unwrap(), Response::Text { .. }));
    assert_eq!(t.info().state, "running");
    t.finish(true, "done");
    assert_eq!(t.info().state, "completed", "nobody said no");
}

/// A waiter finishing its question must not turn `Waiting` back to `Running` while another waiter's question
/// is up (the user answered the first one and handed back before its waiter ran)
#[tokio::test]
async fn a_finishing_question_leaves_another_waiters_question_waiting() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    let asked = ask(&ts, &t);
    let a_step = t.wait_waiting(0).await;
    // the user answered A, which took its slot; B got as far as putting up its own question before A's waiter ran
    let (waiting, a_tx) = t.lock().confirm.take().expect("A is waiting");
    assert_eq!(waiting, a_step);
    let (b_tx, _b_rx) = oneshot::channel();
    let b_step;
    {
        let mut st = t.lock();
        let args = json!({"action": "再问一次", "detail": "B"});
        b_step = t.begin_step(&mut st, "iphone_confirm", &args, None, "waiting", None);
        t.emit(&mut st, "confirm", json!({"step": b_step, "action": "再问一次", "detail": "B"}));
        st.confirm = Some((b_step, b_tx));
        st.status = Status::Waiting;
    }
    a_tx.send(true).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));
    assert_eq!(t.info().state, "waiting", "B's question is still open");
    assert!(t.lock().confirm.is_some(), "B's slot is still there");
    // and it can still be answered
    t.control("confirm", Some(b_step), true, None, None).unwrap();
}

/// Stopping while a standalone question waits counts that wait as the user's, not as automation time
#[tokio::test]
async fn stopping_while_a_confirm_waits_counts_it_as_human_wait() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    let asked = ask(&ts, &t);
    t.wait_waiting(0).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    t.end(End::Cancelled, "stopped");
    assert!(matches!(asked.await.unwrap(), Response::Error { .. }));
    let (log, _) = log_of(&t).await;
    let stopped = log
        .iter()
        .rev()
        .find(|e| e.event == "step" && e.data["status"] == "stopped")
        .expect("the waiting question is stopped");
    let ms = stopped.data["ms"].as_u64().expect("elapsed");
    assert!(ms >= 10, "{stopped:?}");
    let tm = &stopped.data["timings_ms"];
    assert_eq!((tm["admit"].as_u64(), tm["human_wait"].as_u64(), tm["total"].as_u64()), (Some(ms), Some(ms), Some(ms)));
    let rep = crate::replay::TaskReplayReport::from_events(&log, None).unwrap();
    assert_eq!(rep.stats.human_wait_ms, ms);
    assert_eq!(rep.stats.auto_ms, 0, "waiting for the user is not automation time");
}

#[tokio::test]
async fn steps_get_thoughts_results_and_marks() {
    let ts = tasks();
    let t = open(&ts);
    let req = |tool: &str, args: Value| Request::TaskStep { tool: tool.into(), args, steer: false };
    t.thought("先点「通用」");
    let r = ts.handle(&req("iphone_tap_element", json!({"text": "通用"})), Some(&t.token), None, &mut None).await;
    assert_eq!(r, Some(Response::text("1")));
    t.step_done(1, true, 120, "已点击「通用」 @(200,300) 100x40", None);
    // a thought arriving just after its step started joins it
    let r = ts.handle(&req("iphone_tap", json!({"x": 5, "y": 6})), Some(&t.token), None, &mut None).await;
    assert_eq!(r, Some(Response::text("2")));
    t.thought("点一下");
    let n = ts.auto_step(&t, &Request::Swipe { from: (1.0, 2.0), to: (3.0, 4.0), seconds: 0.3, hold: 0.0 });
    assert_eq!(n, 3);
    let (log, _) = log_of(&t).await;
    let steps: Vec<&Value> = log.iter().filter(|e| e.event == "step").map(|e| &e.data).collect();
    assert_eq!(steps[0]["thought"], "先点「通用」");
    assert_eq!(steps[1]["gesture"], json!({"kind": "tap", "x": 200.0, "y": 300.0}));
    assert_eq!(steps[2]["gesture"]["kind"], "tap");
    assert_eq!(steps[3]["thought"], "点一下");
    assert_eq!(steps[4]["tool"], "swipe");
    assert_eq!(steps[4]["gesture"]["x2"], 3.0);
}

/// A result that lists elements is full of `@(x,y)`: only a tap by text is marked from what its result says
#[tokio::test]
async fn only_a_tap_by_text_gets_a_mark_from_its_result() {
    let listed = "Button \"通用\" @(200,300) 100x40\nButton \"蓝牙\" @(200,350) 100x40";
    assert_eq!(gesture("iphone_list_elements", &json!({}), listed), None);
    assert_eq!(gesture("iphone_wait_for", &json!({"text": "通用"}), "已出现 Button \"通用\" @(200,300) 100x40"), None);
    assert_eq!(gesture("iphone_tap_element", &json!({"text": "x"}), "没找到包含 \"x\" 的元素"), None);
    let ts = tasks();
    let t = open(&ts);
    let req = |tool: &str, args: Value| Request::TaskStep { tool: tool.into(), args, steer: false };
    ts.handle(&req("iphone_list_elements", json!({})), Some(&t.token), None, &mut None).await;
    t.step_done(1, true, 80, listed, None);
    ts.handle(&req("iphone_tap_element", json!({"text": "蓝牙"})), Some(&t.token), None, &mut None).await;
    t.step_done(2, true, 90, "已点击 Button \"蓝牙\" @(200,350) 100x40", None);
    let (log, _) = log_of(&t).await;
    let done: Vec<&Value> =
        log.iter().filter(|e| e.event == "step" && e.data.get("ms").is_some()).map(|e| &e.data).collect();
    assert!(done[0].get("gesture").is_none(), "{}", done[0]);
    assert_eq!(done[1]["gesture"], json!({"kind": "tap", "x": 200.0, "y": 350.0}));
}

#[tokio::test]
async fn the_same_phone_on_a_new_connection_needs_a_fresh_observation() {
    let ts = tasks();
    let t = open(&ts);
    let (prior, _) = admit(&ts, &tap(), Some(&t.token)).await.unwrap();
    let prior = admit_permit(prior);
    ts.connection_changed(PHONE);
    assert!(t.is_active());
    assert!(matches!(ts.still(prior.queue_check(), &tap()), Still::Refused(_)));
    assert!(admit(&ts, &tap(), Some(&t.token)).await.is_err());
    t.observed();
    assert!(admit(&ts, &tap(), Some(&t.token)).await.is_ok());
}

#[tokio::test]
async fn another_device_interrupts_the_task() {
    let ts = tasks();
    let t = open(&ts);
    ts.device_is(None);
    ts.device_is(Some(&PHONE.to_lowercase()));
    assert!(t.is_active(), "unplugged, or the same phone: the task waits");
    ts.device_is(Some("00008150-000B"));
    assert_eq!(t.info().state, "interrupted");
}

/// A task with a file holds none of its events in memory (the daemon keeps 50 tasks, each log of any size): they
/// are read from the file, the same and in the same order as they were sent. Once writing the file fails, the
/// events are kept in memory from then on, those before included
#[cfg(unix)]
#[tokio::test]
async fn a_task_s_events_are_kept_on_disk_not_in_memory() {
    use std::os::unix::fs::PermissionsExt;
    // root writes a read-only file all the same
    if ictl_protocol::running_as_root() {
        return;
    }
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    let mut rx = t.subscribe().await.rx;
    t.thought("看一下");
    t.step_done(1, true, 5, "ok", None);
    ts.flush();
    assert!(t.lock().log.is_empty() && t.lock().unflushed.is_empty());
    let mut sent = Vec::new();
    while let Ok((_, e)) = rx.try_recv() {
        sent.push(e);
    }
    let (log, _) = log_of(&t).await;
    assert_eq!(log.first().map(|e| e.event.as_str()), Some("task"));
    assert_eq!(log[1..], sent[..], "what was sent, from the file");

    // the file can't be written any more: unwritten events stay queued in memory alongside the flushed disk prefix
    let file = t.file.clone().unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    t.end(End::Completed, "好了");
    let (after, ended) = log_of(&t).await;
    assert!(ended && t.lock().writer_retry && !t.lock().unflushed.is_empty());
    assert_eq!(after[..log.len()], log[..]);
    assert_eq!(after.last().map(|e| e.event.as_str()), Some("done"));
    drop(t);
    ts.shutdown();
    drop(ts);
    let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644));
}

/// A log cut short in the middle of its last line (a power cut) loses that half line when it is loaded: the task,
/// interrupted then, ends with its `done`, read back like every other event, instead of glued to the half line
#[tokio::test]
async fn a_log_cut_short_still_ends_with_its_end() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    t.step_done(1, true, 5, "ok", None);
    let file = t.file.clone().unwrap();
    drop(ts);
    let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
    std::io::Write::write_all(&mut f, br#"{"t":1,"event":"step","data":{"id":2,"sta"#).unwrap();
    drop(f);
    let ts = Tasks::load(Some(dir.clone()));
    let (log, ended) = log_of(&ts.get(&t.id).unwrap()).await;
    assert!(ended);
    let names: Vec<&str> = log.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(names, ["task", "step", "done"], "{log:?}");
    assert_eq!(log[2].data["outcome"], "interrupted");
    assert!(std::fs::read_to_string(&file).unwrap().ends_with('\n'));
    ts.shutdown();
    drop(ts);
}

#[tokio::test]
async fn logs_survive_a_restart_and_unfinished_tasks_are_interrupted() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let done = open(&ts);
    done.thought("看一下");
    done.step_done(1, true, 5, "ok", None);
    done.end(End::Completed, "好了");
    let running = open(&ts);
    drop(ts);

    let ts = Tasks::load(Some(dir.clone()));
    let infos = ts.infos();
    assert_eq!(infos.len(), 2);
    assert_eq!((infos[0].id.as_str(), infos[0].state.as_str()), (done.id.as_str(), "completed"));
    assert_eq!((infos[1].id.as_str(), infos[1].state.as_str()), (running.id.as_str(), "interrupted"));
    assert!(ts.active().is_none());
    assert!(ts.by_token(&running.token).is_none(), "the old token means nothing now");
    let (log, ended) = log_of(&ts.get(&running.id).unwrap()).await;
    assert!(ended && log.last().unwrap().data["outcome"] == "interrupted");
    // and it stays that way on the next start
    let ts = Tasks::load(Some(dir.clone()));
    let (log, _) = log_of(&ts.get(&running.id).unwrap()).await;
    assert_eq!(log.iter().filter(|e| e.event == "done").count(), 1);
    ts.shutdown();
    drop(ts);
}

/// A log that left steps open (the daemon exited while a tool ran and a confirmation waited) has them stopped
/// before the `interrupted` `done`, so replay and reports show no step still running or waiting
#[tokio::test]
async fn restart_stops_the_steps_a_log_left_open() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let file = dir.join("opensteps0001.jsonl");
    let raw = concat!(
        r#"{"t":1000,"seq":1,"event":"task","data":{"id":"opensteps0001","title":"改设置","owner":"test","udid":"u1","started":1000,"apps":["com.apple.Preferences"]}}"#,
        "\n",
        r#"{"t":1001,"seq":2,"event":"step","data":{"id":1,"tool":"iphone_screenshot","args":{},"status":"running"}}"#,
        "\n",
        r#"{"t":1002,"seq":3,"event":"step","data":{"id":2,"tool":"iphone_tap_element","args":{"text":"通用"},"status":"running"}}"#,
        "\n",
        // a late thought is no closing event
        r#"{"t":1003,"seq":4,"event":"step","data":{"id":1,"thought":"看一眼"}}"#,
        "\n",
        r#"{"t":1004,"seq":5,"event":"step","data":{"id":3,"tool":"iphone_confirm","args":{"action":"发送消息","detail":"给妈妈"},"status":"waiting","parent_step":2}}"#,
        "\n",
        r#"{"t":1005,"seq":6,"event":"confirm","data":{"step":3,"action":"发送消息","detail":"给妈妈"}}"#,
        "\n",
    );
    std::fs::write(&file, raw).unwrap();
    let ts = Tasks::load(Some(dir.clone()));
    let t = ts.get("opensteps0001").expect("restored");
    let (log, ended) = log_of(&t).await;
    assert!(ended);
    let last_status =
        |id: u64| log.iter().rev().find(|e| e.event == "step" && e.data["id"] == id).map(|e| e.data["status"].clone());
    for id in 1..=3 {
        assert_eq!(last_status(id), Some(json!("stopped")), "step {id}: {log:?}");
    }
    assert_eq!(log.last().unwrap().event, "done");
    assert_eq!(log.last().unwrap().data["outcome"], "interrupted");
    let last_stopped = log.iter().rposition(|e| e.event == "step" && e.data["status"] == "stopped").unwrap();
    assert_eq!(last_stopped, log.len() - 2, "stopped steps come right before done: {log:?}");
    drop(t);
    ts.shutdown();
    drop(ts);

    // a second start keeps them stopped and adds nothing
    let ts = Tasks::load(Some(dir.clone()));
    let (log, _) = log_of(&ts.get("opensteps0001").unwrap()).await;
    assert_eq!(log.iter().filter(|e| e.event == "done").count(), 1);
    assert_eq!(log.iter().filter(|e| e.event == "step" && e.data["status"] == "stopped").count(), 3);
    ts.shutdown();
    drop(ts);
}

/// Tasks opened within the same millisecond (a fast machine, a test) still come back in the order they were opened
#[test]
fn tasks_keep_their_order_across_a_restart_even_within_a_millisecond() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let ids: Vec<String> = (0..8)
        .map(|_| {
            let t = open(&ts);
            t.end(End::Completed, "");
            t.id.clone()
        })
        .collect();
    let started: Vec<u64> = ts.infos().iter().map(|t| t.started).collect();
    assert!(started.windows(2).all(|w| w[0] < w[1]), "{started:?}");
    drop(ts);
    let again: Vec<String> = Tasks::load(Some(dir.clone())).infos().into_iter().map(|t| t.id).collect();
    assert_eq!(again, ids);
}

fn scope(apps: &[&str]) -> Vec<String> {
    apps.iter().map(|a| a.to_string()).collect()
}

#[test]
fn what_each_request_checks_against_the_scope() {
    assert_eq!(scope_check(&tap()), Some(Check::Foreground));
    assert_eq!(scope_check(&Request::LaunchApp { app: "设置".into() }), Some(Check::Launch("设置".into())));
    assert_eq!(scope_check(&Request::OpenUrl { url: "tel:10086".into() }), Some(Check::Url("tel:10086".into())));
    assert!(matches!(scope_check(&Request::UninstallApp { app: "x".into() }), Some(Check::Always { .. })));
    assert!(matches!(
        scope_check(&Request::InstallApp { path: "/tmp/a.ipa".into() }),
        Some(Check::AlwaysWhenScoped { .. })
    ));
    let eval = Request::WebEval { target: "1".into(), expression: "1".into(), timeout_ms: 1000 };
    assert_eq!(scope_check(&eval), Some(Check::Page), "the page's app, not the one in front");
    // the ways back after a refusal, and looking, are never held
    assert_eq!(scope_check(&Request::PressButton { button: "home".into() }), None);
    assert_eq!(scope_check(&Request::TerminateApp { app: "x".into() }), None);
    assert_eq!(
        scope_check(&Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false }),
        None
    );
    assert_eq!(scope_check(&Request::ForegroundApp { keep_locked: true }), None);
    assert_eq!(sensitive_check(&Request::ForegroundApp { keep_locked: true }), None);
    assert_eq!(scope_check(&Request::Touch { phase: TouchPhase::Up, x: 0.0, y: 0.0 }), None);
}

#[test]
fn what_is_outside_the_scope() {
    let prefs = scope(&["com.apple.Preferences"]);
    let fg = |b: &str| Target::Foreground(b.into());
    assert_eq!(out_of_scope(&[], &fg("com.tencent.xin")), None, "no scope: no limit");
    assert_eq!(out_of_scope(&prefs, &fg("com.apple.preferences")), None, "bundle IDs ignore case");
    assert_eq!(out_of_scope(&prefs, &fg(SPRINGBOARD)), None, "the home screen is always fine");
    let (_, _, adds) = out_of_scope(&prefs, &fg("com.tencent.xin")).unwrap();
    assert_eq!(adds.as_deref(), Some("com.tencent.xin"));
    let (_, _, adds) = out_of_scope(&prefs, &fg("")).unwrap();
    assert_eq!(adds, None, "an unknown app is asked about, never let in");
    assert_eq!(out_of_scope(&prefs, &Target::Launch("com.apple.Preferences".into())), None);
    assert!(out_of_scope(&prefs, &Target::Launch("com.apple.MobileSMS".into())).is_some());
    // links: http(s) is Safari; other schemes open who knows what
    let web = Target::Url("https://example.com".into());
    assert_eq!(out_of_scope(&prefs, &web).unwrap().2.as_deref(), Some(SAFARI));
    assert_eq!(out_of_scope(&scope(&["com.apple.Preferences", SAFARI]), &web), None);
    let tel = Target::Url("tel:10086".into());
    assert_eq!(out_of_scope(&scope(&[SAFARI]), &tel).unwrap().2, None);
    let always = Target::Always { action: "卸载".into(), detail: "x".into() };
    assert!(out_of_scope(&prefs, &always).is_some());
    assert!(out_of_scope(&[], &always).is_some(), "Target::Always (UninstallApp) must ask even without scope");
    let scoped_always = Target::AlwaysWhenScoped { action: "安装".into(), detail: "/tmp/a.ipa".into() };
    assert!(out_of_scope(&prefs, &scoped_always).is_some(), "InstallApp still asks inside a scoped task");
    assert_eq!(out_of_scope(&[], &scoped_always), None, "InstallApp stays unprompted in an unscoped task");
}

async fn answer_soon(t: &Arc<Task>, approve: bool) {
    let t = t.clone();
    let after = t.info().steps;
    tokio::spawn(async move {
        t.wait_waiting(after).await;
        t.control("confirm", None, approve, None, None).unwrap();
    });
}

#[tokio::test]
async fn an_approved_app_joins_the_scope_for_the_rest_of_the_task() {
    let ts = tasks();
    let t = ts.open("改设置", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    assert!(t.scoped());
    let wechat = Target::Foreground("com.tencent.xin".into());
    assert!(!t.within_scope(&wechat), "outside, and nobody is asked");
    assert_eq!(t.info().state, "running");
    answer_soon(&t, true).await;
    assert_eq!(t.check_scope(&wechat, None, &mut None).await.ok(), Some(true), "asked, then let through");
    assert!(t.within_scope(&wechat));
    assert_eq!(t.check_scope(&wechat, None, &mut None).await.ok(), Some(false), "not asked again");
    assert_eq!(t.info().apps, scope(&["com.apple.Preferences", "com.tencent.xin"]));
    assert_eq!(t.info().state, "running");
}

#[tokio::test]
async fn a_rejected_app_refuses_that_step_but_the_task_can_go_back() {
    let ts = tasks();
    let t = ts.open("改设置", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    answer_soon(&t, false).await;
    // the tool call that tried it (step 7) shows as rejected, not failed; another failing call stays an error
    let r = t.check_scope(&Target::Launch("com.apple.MobileSMS".into()), Some(7), &mut None).await;
    assert!(matches!(r, Err(Response::Error { message, .. }) if message.contains("com.apple.Preferences")));
    t.step_done(7, false, 5, "refused", None);
    t.step_done(8, false, 5, "WDA unavailable", None);
    let (log, _) = log_of(&t).await;
    let status = |id: u64| {
        log.iter()
            .rev()
            .find(|e| e.event == "step" && e.data["id"] == id && e.data.get("ms").is_some())
            .map(|e| e.data["status"].clone())
    };
    assert_eq!((status(7), status(8)), (Some(json!("rejected")), Some(json!("error"))));
    assert_eq!(t.info().state, "running");
    assert_eq!(t.info().apps, scope(&["com.apple.Preferences"]));
    t.finish(true, "改好了");
    assert_eq!(t.info().state, "completed", "a scope refusal isn't a rejected task");
}

#[tokio::test]
async fn unscoped_task_always_asks_for_always_target_with_clean_rejection_wording() {
    let ts = tasks();
    let t = ts.open("清理测试", "test", Some(PHONE), Vec::new(), None).unwrap().0;
    assert!(!t.scoped());

    // AlwaysWhenScoped (InstallApp) does NOT ask on an unscoped task.
    let install = Target::AlwaysWhenScoped { action: "安装 App".into(), detail: "/tmp/a.ipa".into() };
    assert!(t.within_scope(&install));
    assert_eq!(t.check_scope(&install, None, &mut None).await.ok(), Some(false));

    // Always (UninstallApp) ALWAYS asks even on an unscoped task; approving leaves scope empty.
    let uninstall =
        Target::Always { action: "卸载 App（连同它的数据）".into(), detail: "com.example.demo".into() };
    assert!(!t.within_scope(&uninstall));
    answer_soon(&t, true).await;
    assert_eq!(t.check_scope(&uninstall, None, &mut None).await.ok(), Some(true));
    assert!(t.info().apps.is_empty(), "approving UninstallApp must not mutate empty scope");

    // Rejecting Always on an unscoped task refuses that step cleanly without mentioning an empty scope "（）".
    answer_soon(&t, false).await;
    let err = t.check_scope(&uninstall, Some(4), &mut None).await.unwrap_err();
    let Response::Error { message, .. } = err else { panic!("expected error, got {err:?}") };
    assert!(!message.contains("（）") && !message.contains("()"), "empty scope parens leaked: {message}");
    assert!(message.contains("卸载 App"), "{message}");
    assert_eq!(t.info().state, "running");

    // Rejecting Always or AlwaysWhenScoped inside a scoped task ALSO uses action-refusal wording (not "outside scope").
    t.finish(true, "done");
    let scoped = ts.open("范围清理测试", "test", Some(PHONE), scope(&["com.example.demo"]), None).unwrap().0;
    for target in [&uninstall, &install] {
        answer_soon(&scoped, false).await;
        let err = scoped.check_scope(target, None, &mut None).await.unwrap_err();
        let Response::Error { message, .. } = err else { panic!("expected error, got {err:?}") };
        assert!(
            !message.contains("超出任务范围") && !message.contains("outside the task's scope"),
            "always-confirm action refusal should not say out-of-scope: {message}"
        );
    }
}

#[tokio::test]
async fn a_question_nobody_waits_for_leaves_the_page() {
    let ts = tasks();
    let t = ts.open("改设置", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    let (tx, rx) = oneshot::channel();
    let t2 = t.clone();
    let asking = tokio::spawn(ictl_l10n::scope(ictl_l10n::Lang::Zh, async move {
        t2.check_scope(&Target::Foreground("com.tencent.xin".into()), None, &mut Some(rx)).await
    }));
    t.wait_waiting(0).await;
    tx.send(()).unwrap();
    assert!(matches!(asking.await.unwrap(), Err(Response::Error { message, .. }) if message.contains("取消")));
    assert_eq!(t.info().state, "running");
    assert!(t.control("confirm", None, true, None, None).is_err(), "nothing waits for an answer any more");
}

#[test]
fn the_scope_survives_a_restart() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = ts.open("改设置", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    t.end(End::Completed, "");
    drop(ts);
    let ts = Tasks::load(Some(dir.clone()));
    assert_eq!(ts.get(&t.id).unwrap().info().apps, scope(&["com.apple.Preferences"]));
    drop(t);
    ts.shutdown();
    drop(ts);
}

/// An app the user lets the task into after it was opened is recorded in the log, so replay, the report and
/// the next start all keep the scope the task really had
#[tokio::test]
async fn an_approved_app_is_recorded_for_replay_and_restart() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = ts.open("改设置", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    answer_soon(&t, true).await;
    let wechat = Target::Foreground("com.tencent.xin".into());
    assert_eq!(t.check_scope(&wechat, None, &mut None).await.ok(), Some(true), "asked, then let through");
    assert_eq!(t.info().apps, scope(&["com.apple.Preferences", "com.tencent.xin"]));
    t.end(End::Completed, "");
    ts.flush();
    let id = t.id.clone();
    drop(t);
    ts.shutdown();
    drop(ts);

    let ts = Tasks::load(Some(dir.clone()));
    let t = ts.get(&id).expect("restored");
    let (log, _) = log_of(&t).await;
    let scope_ev = log.iter().find(|e| e.event == "scope").expect("the approved addition is in the log");
    assert_eq!(scope_ev.data["added"], "com.tencent.xin");
    assert_eq!(scope_ev.data["apps"], json!(["com.apple.Preferences", "com.tencent.xin"]));
    // the replay and its report keep the whole scope, and say which app was let in during the task
    let rep = crate::replay::TaskReplayReport::from_events(&log, None).unwrap();
    assert_eq!(rep.task.apps, scope(&["com.apple.Preferences", "com.tencent.xin"]));
    assert_eq!(rep.scope_added, scope(&["com.tencent.xin"]));
    let html = crate::report::render_html(&rep, true);
    assert!(html.contains("com.apple.Preferences") && html.contains("com.tencent.xin"), "{html}");
    // and the next start shows the whole scope too
    assert_eq!(t.info().apps, scope(&["com.apple.Preferences", "com.tencent.xin"]));
    ts.shutdown();
    drop(ts);
}

#[test]
fn only_the_newest_logs_are_kept() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    for _ in 0..KEEP + 3 {
        open(&ts).end(End::Completed, "");
    }
    ts.flush();
    assert_eq!(ts.infos().len(), KEEP);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), KEEP);
    ts.shutdown();
    drop(ts);
}

/// Confirmed corrupt logs (empty or truncated first line) are quarantined out of the active directory instead of lying
/// there forever, while non-log files are untouched.
#[test]
fn unreadable_logs_are_removed() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    std::fs::write(dir.join("cut.jsonl"), "{\"t\": 1, \"event\": \"ta").unwrap();
    std::fs::write(dir.join("empty.jsonl"), "").unwrap();
    std::fs::write(dir.join("notes.txt"), "not a log").unwrap();
    let ts = Tasks::load(Some(dir.clone()));
    open(&ts).end(End::Completed, "");
    drop(ts);
    let ts = Tasks::load(Some(dir.clone()));
    assert_eq!(ts.infos().len(), 1);
    let top_jsonl: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    assert_eq!(top_jsonl.len(), 1, "{top_jsonl:?}");
    assert!(dir.join("notes.txt").is_file(), "only task logs are touched");
    assert!(dir.join("corrupt/cut.jsonl").is_file(), "corrupt log quarantined");
    assert!(dir.join("corrupt/empty.jsonl").is_file(), "empty log quarantined");
    ts.shutdown();
    drop(ts);
}

/// A newer log whose header reads but can't be restored (no id) must not count towards KEEP and cost a valid one
#[test]
fn a_newer_log_that_cannot_be_restored_does_not_cost_a_valid_one() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    for _ in 0..KEEP {
        open(&ts).end(End::Completed, "");
    }
    ts.flush();
    ts.shutdown();
    drop(ts);
    std::fs::write(dir.join("noid.jsonl"), "{\"seq\":1,\"event\":\"task\",\"data\":{\"started\":2000000000000}}\n")
        .unwrap();
    let ts = Tasks::load(Some(dir.clone()));
    assert_eq!(ts.infos().len(), KEEP, "every valid log survives the bad header");
    assert!(dir.join("corrupt/noid.jsonl").is_file(), "the bad header is quarantined");
    let jsonl = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .count();
    assert_eq!(jsonl, KEEP);
    ts.shutdown();
    drop(ts);
}

/// Ordinary events stop being persisted once the per-task event count limit is reached, while `task` and terminal
/// `done` are always written so restart recovery sees the real outcome instead of `interrupted`.
#[tokio::test]
async fn task_log_caps_ordinary_events_but_keeps_task_and_done_by_count() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    t.set_log_limits(5, 16 * 1024 * 1024);
    for i in 1..=20 {
        t.step_done(i, true, 1, "ok", None);
    }
    assert!(t.lock().capped);
    assert_eq!(t.lock().stored_events, 6, "1 task header + 4 ordinary events + 1 capped marker");
    t.end(End::Completed, "done");

    let sub = t.subscribe().await;
    assert!(sub.ended);
    assert_eq!(sub.events.len(), 7, "5 stored before cap + 1 capped marker + mandatory done");
    assert_eq!(sub.events.first().unwrap().1.event, "task");
    assert_eq!(sub.events[5].1.event, "capped");
    assert_eq!(sub.events.last().unwrap().1.event, "done");
    assert_eq!(sub.events.last().unwrap().0, sub.snap_seq, "done carries its real monotonic seq past skipped events");
    assert!(sub.snap_seq > 20);

    // Reloading from disk must see `completed`, not `interrupted`.
    drop(ts);
    let reloaded = Tasks::load(Some(dir.clone()));
    let info = reloaded.infos().into_iter().find(|i| i.id == t.id).unwrap();
    assert_eq!(info.state, "completed");
    let (log, ended) = log_of(&reloaded.get(&t.id).unwrap()).await;
    assert!(ended);
    assert_eq!(log.last().unwrap().event, "done");
    assert_eq!(log.last().unwrap().data["outcome"], "completed");
    drop(t);
    reloaded.shutdown();
    drop(reloaded);
}

/// Ordinary events stop being persisted once the byte limit would be exceeded, while terminal `done` is still written.
#[tokio::test]
async fn task_log_caps_ordinary_events_by_bytes_and_still_writes_done() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    let initial_bytes = t.lock().stored_bytes;
    // Allow room for only a couple of ordinary events beyond the header.
    let cap_bytes = initial_bytes + 300;
    t.set_log_limits(10_000, cap_bytes);
    let payload = "x".repeat(120);
    for i in 1..=20 {
        t.step_done(i, true, 1, &payload, None);
    }
    assert!(t.lock().capped);
    let before_done_bytes = t.lock().stored_bytes;
    let before_done_count = t.lock().stored_events;
    // The single mandatory `capped` marker is written once on the transition; ordinary events stay within cap_bytes.
    assert!(before_done_bytes <= cap_bytes + 128, "{before_done_bytes} <= {cap_bytes} + marker");
    // Once capped, even a tiny ordinary event must not slip in behind skipped events.
    t.step_done(21, true, 1, "tiny", None);
    assert_eq!(t.lock().stored_bytes, before_done_bytes);
    assert_eq!(t.lock().stored_events, before_done_count);
    t.end(End::Completed, "finished");
    ts.flush();

    let file = t.file.clone().unwrap();
    let on_disk_len = std::fs::metadata(&file).unwrap().len();
    assert_eq!(on_disk_len, t.lock().stored_bytes);
    assert!(on_disk_len > before_done_bytes, "done was still appended past the byte cap");
    let (log, ended) = log_of(&t).await;
    assert!(ended);
    assert_eq!(log.last().unwrap().event, "done");

    drop(ts);
    let reloaded = Tasks::load(Some(dir.clone()));
    let info = reloaded.infos().into_iter().find(|i| i.id == t.id).unwrap();
    assert_eq!(info.state, "completed");
    drop(t);
    reloaded.shutdown();
    drop(reloaded);
}

/// Past the log cap the question the task waits on is not on disk, so a viewer connecting later gets it (and the
/// current state) in its subscription instead
#[tokio::test]
async fn a_subscriber_past_the_log_cap_still_gets_the_open_question() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    t.set_log_limits(3, 16 * 1024 * 1024);
    for i in 1..=5 {
        t.step_done(i, true, 1, "ok", None);
    }
    assert!(t.lock().capped);
    assert_eq!(t.lock().log.len(), 4, "task header + 2 ordinary events + 1 capped marker");
    let asked = ask(&ts, &t);
    t.wait_waiting(0).await;
    assert_eq!(t.lock().log.len(), 4, "the question was not written past the cap");
    let sub = t.subscribe().await;
    assert!(!sub.ended);
    let confirm_pos =
        sub.events.iter().position(|(_, e)| e.event == "confirm").expect("the question is in the snapshot");
    let confirm = &sub.events[confirm_pos];
    assert_eq!(confirm.1.data["action"], "发送消息");
    assert_eq!(confirm.1.data["detail"], "给妈妈");
    assert!(confirm.1.data["step"].as_u64().is_some());
    let state_pos = sub.events.iter().rposition(|(_, e)| e.event == "state").expect("the state is in the snapshot");
    assert!(confirm_pos < state_pos, "confirm must precede state in live_snapshot: {:?}", sub.events);
    assert_eq!(sub.events[state_pos].1.data["state"], "waiting");
    assert!(sub.events.windows(2).all(|w| w[0].0 < w[1].0), "sequence numbers stay in order: {:?}", sub.events);
    assert_eq!(sub.events.last().unwrap().0, sub.snap_seq);
    // answered: the question is gone for the next one connecting
    t.control("confirm", None, true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));
    let after = t.subscribe().await;
    assert!(
        !after.events.iter().any(|(_, e)| e.event == "confirm"),
        "an answered question is not shown again: {:?}",
        after.events
    );
}

/// Reconnecting past the log cap while the user is in `takeover` with an open confirmation must emit `confirm`
/// BEFORE `state: takeover` so the viewer does not overwrite `takeover` back to `waiting`.
#[tokio::test]
async fn a_subscriber_past_the_log_cap_in_takeover_keeps_takeover_over_confirm() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    t.set_log_limits(3, 16 * 1024 * 1024);
    for i in 1..=5 {
        t.step_done(i, true, 1, "ok", None);
    }
    assert!(t.lock().capped);
    let asked = ask(&ts, &t);
    t.wait_waiting(0).await;
    t.control("takeover", None, false, None, None).unwrap();
    assert_eq!(t.info().state, "takeover");

    let sub = t.subscribe().await;
    let confirm_pos = sub.events.iter().rposition(|(_, e)| e.event == "confirm").expect("confirm present");
    let state_pos = sub.events.iter().rposition(|(_, e)| e.event == "state").expect("state present");
    assert!(
        confirm_pos < state_pos,
        "confirm must come before state so takeover is not overwritten by waiting: {:?}",
        sub.events
    );
    assert_eq!(sub.events[state_pos].1.data["state"], "takeover");
    assert!(sub.events.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(sub.events.last().unwrap().0, sub.snap_seq);

    t.control("confirm", None, true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }));
}

/// A task whose log hit its cap says so in `done`, and its report is marked incomplete instead of looking
/// complete
#[tokio::test]
async fn a_capped_task_log_replays_and_reports_as_incomplete() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    t.set_log_limits(3, 16 * 1024 * 1024);
    for i in 1..=5 {
        t.step_done(i, true, 1, "ok", None);
    }
    assert!(t.lock().capped);
    t.end(End::Completed, "done");
    ts.flush();
    let file = t.file.clone().unwrap();
    let (log, ended) = log_of(&t).await;
    assert!(ended);
    assert_eq!(log.last().unwrap().event, "done");
    assert_eq!(log.last().unwrap().data["capped"], json!(true), "done says ordinary events were skipped");
    let rep = crate::replay::TaskReplayReport::from_jsonl_file(&file).unwrap();
    assert!(rep.truncated, "the report must not look complete");
    assert_eq!(rep.stats.total_steps, 2, "only what the log kept can be counted");
    let html = crate::report::render_html(&rep, true);
    assert!(html.contains("note-trunc"), "the report carries its incomplete-log notice");
    let online = crate::replay::TaskReplayReport::from_events(&log, None).unwrap();
    assert!(online.truncated, "the online replay path says so too");
    drop(t);
    ts.shutdown();
    drop(ts);
}

/// If the daemon crashes after a task hits its byte cap (leaving `valid_bytes < MAX_LOG_BYTES` and no `done` yet),
/// the persisted `capped` marker ensures restart recovery still stamps `capped: true` on the `interrupted` `done`
/// event and replay reports the log as incomplete.
#[tokio::test]
async fn crash_after_hitting_byte_cap_still_marks_interrupted_done_capped() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    let initial_bytes = t.lock().stored_bytes;
    let cap_bytes = initial_bytes + 300;
    t.set_log_limits(10_000, cap_bytes);
    let payload = "x".repeat(120);
    for i in 1..=10 {
        t.step_done(i, true, 1, &payload, None);
    }
    assert!(t.lock().capped);
    ts.flush();
    let id = t.id.clone();
    let file = t.file.clone().unwrap();
    // Simulate a crash before `done` is written: raw log alone already replays as truncated.
    assert!(std::fs::metadata(&file).unwrap().len() < crate::MAX_LOG_BYTES);
    let raw_rep = crate::replay::TaskReplayReport::from_jsonl_file(&file).unwrap();
    assert!(raw_rep.truncated, "raw crashed log with capped marker must replay as truncated");
    drop(t);
    ts.shutdown();
    drop(ts);

    // Daemon restarts and recovers the interrupted task: `done` must carry `capped: true`.
    let reloaded = Tasks::load(Some(dir.clone()));
    let recovered = reloaded.get(&id).expect("recovered task");
    assert!(recovered.lock().capped, "restored task must remember capped state");
    let (log, ended) = log_of(&recovered).await;
    assert!(ended);
    let done = log.last().unwrap();
    assert_eq!(done.event, "done");
    assert_eq!(done.data["outcome"], "interrupted");
    assert_eq!(done.data["capped"], json!(true), "interrupted done must carry capped: true");
    let rep = crate::replay::TaskReplayReport::from_jsonl_file(&file).unwrap();
    assert!(rep.truncated, "recovered report must remain marked incomplete");
    drop(recovered);
    reloaded.shutdown();
    drop(reloaded);
}

/// Reading the exact file prefix captured under the lock ignores events appended concurrently after the lock is
/// released; those newer events arrive through the broadcast receiver with strictly higher sequence numbers.
#[tokio::test]
async fn async_subscribe_reads_exact_prefix_without_duplicates_under_concurrent_writes() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    t.step_done(1, true, 1, "first", None);

    // Simulate capturing (file_len, snap_seq, rx) under lock, releasing lock, then writing more before disk read.
    let (path, snap_len, snap_seq, mut rx) = {
        let st = t.lock();
        (t.file.clone().unwrap(), st.stored_bytes, st.next_seq, t.tx.subscribe())
    };
    t.step_done(2, true, 1, "second", None);
    t.end(End::Completed, "all done");
    ts.flush();

    let prefix = read_events_prefix(&path, snap_len);
    assert_eq!(prefix.last().unwrap().0, snap_seq, "prefix stops exactly at snap_len");
    let mut combined: Vec<(u64, String)> = prefix.into_iter().map(|(s, e)| (s, e.event)).collect();
    let mut last_seq = snap_seq;
    while let Ok((seq, e)) = rx.try_recv() {
        if seq > last_seq {
            last_seq = seq;
            combined.push((seq, e.event));
        }
    }
    let seqs: Vec<u64> = combined.iter().map(|(s, _)| *s).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4], "every event seen once with strictly increasing seq");
    assert_eq!(combined.last().unwrap().1, "done");
    drop(t);
    ts.shutdown();
    drop(ts);
}

/// Pre-existing `.jsonl` task logs written without `"seq"` fields still restore and replay with monotonic numbers.
#[tokio::test]
async fn legacy_log_without_seq_fields_replays_and_restores() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let file = dir.join("legacy123456.jsonl");
    let raw = concat!(
        r#"{"t":1000,"event":"task","data":{"id":"legacy123456","title":"old","owner":"test","udid":"u1","started":1000,"apps":[]}}"#,
        "\n",
        r#"{"t":1001,"event":"step","data":{"id":1,"status":"ok","ms":5}}"#,
        "\n",
        r#"{"t":1002,"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"ok"}}"#,
        "\n",
    );
    std::fs::write(&file, raw).unwrap();

    let ts = Tasks::load(Some(dir.clone()));
    let t = ts.get("legacy123456").unwrap();
    let sub = t.subscribe().await;
    assert!(sub.ended);
    let pairs: Vec<(u64, &str)> = sub.events.iter().map(|(s, e)| (*s, e.event.as_str())).collect();
    assert_eq!(pairs, vec![(1, "task"), (2, "step"), (3, "done")]);
    assert_eq!(sub.snap_seq, 3);
    drop(t);
    ts.shutdown();
    drop(ts);
}

fn step_req(tool: &str, steer: bool) -> Request {
    Request::TaskStep { tool: tool.into(), args: json!({}), steer }
}

fn say(t: &Task, text: &str) -> Result<(), String> {
    t.control("say", None, false, Some("viewer:owner"), Some(text))
}

fn notes(log: &[TaskEvent]) -> Vec<Value> {
    log.iter().filter(|e| e.event == "note").map(|e| e.data.clone()).collect()
}

/// What the user says to a running task (`say`, #146) waits for the agent's next step: a tool that only looks takes it
/// along when the client shows it (`steer`; an older client's look leaves it waiting), a tool that acts is refused
/// with it before anything is done or recorded, and so is an action without an announced step. Several go together
#[tokio::test]
async fn a_message_goes_with_a_look_and_refuses_an_action() {
    let ts = tasks();
    let t = open(&ts);
    say(&t, "  不用这个账号，用第二个 ").unwrap();
    say(&t, "跳过领券页").unwrap();
    let r = ts.handle(&step_req("iphone_screenshot", false), Some(&t.token), None, &mut None).await;
    assert_eq!(r, Some(Response::text("1")), "an older client: plain step number, the messages wait");
    let Some(Response::Text { text, .. }) =
        ts.handle(&step_req("iphone_list_elements", true), Some(&t.token), None, &mut None).await
    else {
        panic!()
    };
    let go = ictl_protocol::TaskStepGo::parse(&text);
    assert_eq!(go.step, 2);
    assert_eq!(go.said, ["不用这个账号，用第二个", "跳过领券页"]);
    let r = ts.handle(&step_req("iphone_tap", true), Some(&t.token), None, &mut None).await;
    assert_eq!(r, Some(Response::text("3")), "nothing waits any more");

    say(&t, "别点账号 A").unwrap();
    let r = ts.handle(&step_req("iphone_tap_element", true), Some(&t.token), None, &mut None).await.unwrap();
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("1. 别点账号 A")), "{r:?}");
    let r = ts.handle(&step_req("iphone_tap_element", true), Some(&t.token), None, &mut None).await;
    assert_eq!(r, Some(Response::text("4")), "refused once, then it goes; no step was recorded for the refusal");

    // an action of the task without an announced step: refused at admission, and once it holds its lock
    say(&t, "先回主屏幕").unwrap();
    assert!(message(admit(&ts, &tap(), Some(&t.token)).await).contains("先回主屏幕"));
    let (agent, _) = admit(&ts, &tap(), Some(&t.token)).await.unwrap();
    let agent = admit_permit(agent);
    say(&t, "等一下").unwrap();
    assert!(
        matches!(
            ts.still(
                agent.queue_check(),
                &Request::Screenshot { region: None, max_age_ms: 0, grid: false, mark_last_tap: false }
            ),
            Still::Admitted
        ),
        "a look isn't held"
    );
    // asking whether to go on (a tap searching, a scroll: `may_continue`) stops the action and takes nothing
    for _ in 0..2 {
        assert!(matches!(ts.still(agent.queue_check(), &tap()), Still::Said(_)));
    }
    assert!(!notes(&log_of(&t).await.0).iter().any(|d| d["id"] == 5 && d["status"] != "pending"), "not delivered");
    // the caller answering its client takes them
    let Still::Said(held) = ts.still(agent.queue_check(), &tap()) else { panic!() };
    let r = held.said_refusal(&mut None).unwrap();
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("等一下")), "{r:?}");
    assert!(held.said_refusal(&mut None).is_none(), "taken once");
    assert!(matches!(ts.still(agent.queue_check(), &tap()), Still::Admitted));

    let n = notes(&log_of(&t).await.0);
    assert_eq!(n[0], json!({"id": 1, "text": "不用这个账号，用第二个", "status": "pending", "by": "viewer:owner"}));
    let delivered: Vec<(u64, &str, Option<u64>)> = n
        .iter()
        .filter(|d| d["status"] == "delivered")
        .map(|d| (d["id"].as_u64().unwrap(), d["how"].as_str().unwrap(), d["step"].as_u64()))
        .collect();
    assert_eq!(
        delivered,
        [
            (1, "attached", Some(2)),
            (2, "attached", Some(2)),
            (3, "refused", None),
            (4, "refused", None),
            (5, "refused", None)
        ]
    );
}

/// A message sent while the task is paused (taken over, waiting for a confirmation) goes with the step that waited
/// for it to run again; one the agent never got is logged as not delivered when the task ends, also after the
/// daemon restarted
#[tokio::test]
async fn a_message_waits_through_a_pause_and_one_never_given_is_logged_undelivered() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    t.control("pause", None, false, None, None).unwrap();
    say(&t, "用第二个账号").unwrap();
    let (ts2, token) = (ts.clone(), t.token.clone());
    let held =
        tokio::spawn(
            async move { ts2.handle(&step_req("iphone_screenshot", true), Some(&token), None, &mut None).await },
        );
    t.wait_parked(1, 0).await;
    assert!(!held.is_finished());
    t.control("resume", None, false, None, None).unwrap();
    let Some(Response::Text { text, .. }) = held.await.unwrap() else { panic!() };
    assert_eq!(ictl_protocol::TaskStepGo::parse(&text).said, ["用第二个账号"]);
    say(&t, "这条没人收").unwrap();
    t.end(End::Cancelled, "");
    let (log, _) = log_of(&t).await;
    let at = |ev: &str, status: &str| log.iter().position(|e| e.event == ev && e.data["status"] == status);
    assert!(at("note", "undelivered").unwrap() < log.iter().position(|e| e.event == "done").unwrap());
    assert!(say(&t, "太晚了").is_err(), "the task has ended");

    // the daemon stopped with a message waiting: interrupted, and the message logged as not delivered
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    say(&t, "第一条").unwrap();
    ts.handle(&step_req("iphone_screenshot", true), Some(&t.token), None, &mut None).await;
    say(&t, "第二条").unwrap();
    drop(ts);
    let ts = Tasks::load(Some(dir.clone()));
    let t = ts.get(&t.id).unwrap();
    assert_eq!(t.info().state, "interrupted");
    let n = notes(&log_of(&t).await.0);
    let last = |id: u64| n.iter().rev().find(|d| d["id"] == id).map(|d| d["status"].clone());
    assert_eq!((last(1), last(2)), (Some(json!("delivered")), Some(json!("undelivered"))));
    drop(t);
    ts.shutdown();
    drop(ts);
}

/// Messages are bounded (not blank, a length, how many wait at once), and only the user's: the agent can't send its
/// own task one
#[tokio::test]
async fn messages_are_bounded_and_only_the_users() {
    use ictl_protocol::{MAX_SAY_CHARS, MAX_SAY_PENDING};
    let ts = tasks();
    let t = open(&ts);
    assert!(say(&t, " \n ").is_err());
    assert!(t.control("say", None, false, None, None).is_err());
    assert!(say(&t, &"字".repeat(MAX_SAY_CHARS + 1)).is_err());
    say(&t, &"字".repeat(MAX_SAY_CHARS)).unwrap();
    for _ in 1..MAX_SAY_PENDING {
        say(&t, "x").unwrap();
    }
    assert!(say(&t, "one too many").is_err());
    let req = Request::TaskControl {
        id: t.id.clone(),
        action: "say".into(),
        step: None,
        approve: false,
        by: None,
        for_pid: None,
        text: Some("我自己批准".into()),
    };
    assert!(matches!(ts.handle(&req, Some(&t.token), None, &mut None).await, Some(Response::Error { .. })));
    assert_eq!(notes(&log_of(&t).await.0).len(), MAX_SAY_PENDING);
}

/// A question the agent asks after the user said something is out of date ("not that item"): it isn't asked, the
/// agent gets the messages, and it isn't a rejection. Said while the question is up, they wait for the answer and go
/// with the next action. `iphone_wait_for` may take 30 s to answer: it doesn't carry them, it is refused with them
#[tokio::test]
async fn a_question_after_a_message_is_not_asked() {
    let ts = Arc::new(tasks());
    let t = open(&ts);
    say(&t, "别买商品 A，改买商品 B").unwrap();
    let r = t.confirm("下单", "商品 A", &mut None).await;
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("改买商品 B")), "{r:?}");
    let (log, _) = log_of(&t).await;
    assert!(!log.iter().any(|e| e.event == "confirm"), "not asked");
    assert_eq!(t.info().state, "running");

    let asked = ask(&ts, &t);
    t.wait_waiting(0).await;
    assert_eq!(t.info().state, "waiting");
    say(&t, "数量改成 2").unwrap();
    t.control("confirm", None, true, None, None).unwrap();
    assert!(matches!(asked.await.unwrap(), Response::Text { .. }), "the question up is answered as it was");
    let r = ts.handle(&step_req("iphone_wait_for", true), Some(&t.token), None, &mut None).await.unwrap();
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("数量改成 2")), "{r:?}");
    t.finish(true, "done");
    assert_eq!(t.info().state, "completed", "the out-of-date question wasn't a rejection");
}

/// Revoking read permission on an intact task log (while keeping parent dir writable) must NOT delete or quarantine
/// the log on startup recovery; once read permissions are restored, the full history and terminal state reload intact.
#[cfg(unix)]
#[tokio::test]
async fn io_error_preserves_intact_task_log_until_permissions_are_restored() {
    use std::os::unix::fs::PermissionsExt;
    if ictl_protocol::running_as_root() {
        return;
    }
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    t.thought("核对历史");
    t.step_done(1, true, 12, "ok", None);
    t.end(End::Completed, "做完了");
    let expected = log_of(&t).await.0;
    let file = t.file.clone().unwrap();
    let id = t.id.clone();
    drop(ts);

    // Readable log reloads normally.
    let ok_load = Tasks::load(Some(dir.clone()));
    assert_eq!(ok_load.infos().len(), 1);
    assert_eq!(ok_load.get(&id).unwrap().info().state, "completed");
    drop(ok_load);

    // Strip read permission while keeping parent directory writable (reproduces P1 deletion bug).
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let blocked = Tasks::load(Some(dir.clone()));
    assert_eq!(blocked.infos().len(), 0);
    assert!(file.exists(), "intact log must not be deleted or moved on an OS I/O error");
    assert!(!dir.join("corrupt").exists(), "I/O failure must not trigger quarantine");
    drop(blocked);

    // Restore read permission: full history and terminal outcome reload cleanly.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let recovered = Tasks::load(Some(dir.clone()));
    assert_eq!(recovered.infos().len(), 1);
    let rec = recovered.get(&id).unwrap();
    assert_eq!(rec.info().state, "completed");
    let (reloaded_log, ended) = log_of(&rec).await;
    assert!(ended);
    assert_eq!(reloaded_log, expected);
    drop(rec);
    recovered.shutdown();
    drop(recovered);
}

/// Burst writes under slow-disk backpressure must keep foreground emits non-blocking, preserve every single event
/// (including steps emitted during saturation AND new steps emitted after the queue drains) in strict sequence order,
/// and recover the exact same sequence numbers across a restart.
#[tokio::test]
async fn async_writer_preserves_full_history_across_transient_saturation_and_post_drain_steps() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    ts.writer.as_ref().unwrap().set_test_delay(Duration::from_millis(20));

    let t = open(&ts);
    let start = Instant::now();
    for i in 1..=1100 {
        t.step_done(i, true, 1, &format!("step-{i}"), None);
    }
    let emit_elapsed = start.elapsed();
    // 1100 emits must never block on synchronous per-event disk I/O.
    assert!(emit_elapsed < Duration::from_millis(250), "foreground emits blocked for {emit_elapsed:?}");

    // Wait for the burst to drain completely, then emit another step after recovery.
    ts.flush();
    t.step_done(1101, true, 1, "post-drain-step", None);
    t.end(End::Completed, "finished after transient saturation");

    // Live subscription sees all 1103 events (task + 1101 steps + done) in strict sequence order.
    let sub = t.subscribe().await;
    assert!(sub.ended);
    let live_seqs: Vec<u64> = sub.events.iter().map(|(s, _)| *s).collect();
    assert_eq!(live_seqs.len(), 1103, "task + 1101 steps + done");
    assert_eq!(live_seqs, (1..=1103).collect::<Vec<u64>>());
    assert_eq!(sub.events.first().unwrap().1.event, "task");
    assert_eq!(sub.events.last().unwrap().1.event, "done");

    // Restart recovery must replay every single event and sequence number — including the post-drain step — intact.
    let id = t.id.clone();
    drop(t);
    drop(ts);
    let reloaded = Tasks::load(Some(dir.clone()));
    let rec = reloaded.get(&id).unwrap();
    assert_eq!(rec.info().state, "completed");
    let rec_sub = rec.subscribe().await;
    assert!(rec_sub.ended);
    let disk_seqs: Vec<u64> = rec_sub.events.iter().map(|(s, _)| *s).collect();
    assert_eq!(disk_seqs, live_seqs, "restarted history must match every live event sequence number");
    assert_eq!(rec_sub.events.len(), 1103);
    assert_eq!(rec_sub.events[1101].1.data["result"], "post-drain-step");
    assert_eq!(rec_sub.events.last().unwrap().1.event, "done");
    assert_eq!(rec_sub.events.last().unwrap().1.data["outcome"], "completed");
    drop(rec);
    drop(reloaded);
}

/// P1 regression: subscribing to an older task's history (which submits a flush barrier) while a new task bursts >1024
/// events under slow-disk backpressure must never write the new task's later steps or `done` ahead of its `task`
/// header, nor trigger quarantine on restart.
#[tokio::test]
async fn subscribing_old_task_never_reorders_or_quarantines_new_task_burst() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    ts.writer.as_ref().unwrap().set_test_delay(Duration::from_millis(25));

    let old = open(&ts);
    old.step_done(1, true, 1, "old-step", None);
    old.end(End::Completed, "old done");

    let new_id;
    let new_file;
    {
        // Concurrently subscribe to the older task (enqueuing a flush barrier) right before a new task bursts 1102 events.
        let old_sub_fut = old.subscribe();
        tokio::pin!(old_sub_fut);
        // Poll once so `flush_async` is registered on the writer queue ahead of the new task.
        let mut sub_done = false;
        tokio::select! {
            biased;
            _ = &mut old_sub_fut => { sub_done = true; }
            _ = tokio::task::yield_now() => {}
        }

        let new_task = open(&ts);
        new_id = new_task.id.clone();
        new_file = new_task.file.clone().unwrap();
        for i in 1..=1100 {
            new_task.step_done(i, true, 1, &format!("new-step-{i}"), None);
        }
        new_task.end(End::Completed, "new done");
        if !sub_done {
            let old_sub = old_sub_fut.await;
            assert!(old_sub.ended);
        }
    }

    drop(old);
    drop(ts);

    // Inspect raw JSONL on disk: line 1 must be seq 1 (`task`), last line must be seq 1102 (`done`), strictly ordered.
    let raw = std::fs::read_to_string(&new_file).unwrap();
    let lines: Vec<serde_json::Value> = raw.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 1102, "expected task + 1100 steps + done on disk");
    assert_eq!(lines[0]["event"], "task");
    assert_eq!(lines[0]["seq"], 1);
    assert_eq!(lines.last().unwrap()["event"], "done");
    assert_eq!(lines.last().unwrap()["seq"], 1102);
    let raw_seqs: Vec<u64> = lines.iter().map(|v| v["seq"].as_u64().unwrap()).collect();
    assert_eq!(raw_seqs, (1..=1102).collect::<Vec<u64>>(), "on-disk JSONL lines must be strictly in sequence order");

    // Restart recovery must load both tasks intact with zero files quarantined.
    let reloaded = Tasks::load(Some(dir.clone()));
    assert!(!dir.join("corrupt").exists(), "valid task log must not be quarantined");
    let rec = reloaded.get(&new_id).expect("new task must survive restart intact");
    assert_eq!(rec.info().state, "completed");
    let rec_sub = rec.subscribe().await;
    assert_eq!(rec_sub.events.len(), 1102);
    assert_eq!(rec_sub.events.first().unwrap().1.event, "task");
    assert_eq!(rec_sub.events.last().unwrap().1.event, "done");
    drop(rec);
    drop(reloaded);
}

/// P1 regression: a transient write permission error (`PermissionDenied`) mid-task must keep unwritten events in order
/// and flush them — including terminal `done` — once write permissions are restored, so restart recovery sees
/// `completed` instead of `interrupted`.
#[tokio::test]
async fn write_permission_recovery_persists_pending_steps_and_completed_done() {
    use ictl_fs::unixfs::PermissionsExt;
    if ictl_protocol::running_as_root() {
        return;
    }
    for restore_before_end in [true, false] {
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let ts = Tasks::load(Some(dir.clone()));
        let t = open(&ts);
        let id = t.id.clone();
        let file = t.file.clone().unwrap();
        // Flush `task` header to disk first.
        ts.flush();
        assert!(file.is_file());

        // Temporarily revoke write permission while keeping file readable.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        t.step_done(1, true, 5, "step-during-readonly", None);
        ts.flush();

        if restore_before_end {
            // Restore write permission, then emit another step and complete the task.
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            t.step_done(2, true, 6, "step-after-restore", None);
            t.end(End::Completed, "all done");
        } else {
            // Keep write permission revoked through `end(Completed)`, then restore right before shutdown.
            t.step_done(2, true, 6, "step-still-readonly", None);
            t.end(End::Completed, "all done");
            ts.flush();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let live_sub = t.subscribe().await;
        assert!(live_sub.ended);
        let live_seqs: Vec<u64> = live_sub.events.iter().map(|(s, _)| *s).collect();
        assert_eq!(live_seqs, vec![1, 2, 3, 4], "restore_before_end={restore_before_end}");

        drop(t);
        ts.shutdown();
        drop(ts);

        let reloaded = Tasks::load(Some(dir.clone()));
        let rec = reloaded.get(&id).expect("task reloaded");
        assert_eq!(
            rec.info().state,
            "completed",
            "restore_before_end={restore_before_end}: completed task must not become interrupted on restart"
        );
        let rec_sub = rec.subscribe().await;
        assert!(rec_sub.ended);
        let disk_seqs: Vec<u64> = rec_sub.events.iter().map(|(s, _)| *s).collect();
        assert_eq!(disk_seqs, live_seqs, "restore_before_end={restore_before_end}: full history must recover");
        assert_eq!(rec_sub.events.last().unwrap().1.event, "done");
        assert_eq!(rec_sub.events.last().unwrap().1.data["outcome"], "completed");
        drop(rec);
        drop(reloaded);
    }
}

/// P1 regression: once write permission is restored, an already-completed idle task must automatically flush its
/// pending events and terminal `done` record on background backoff retry — without requiring any new event, explicit
/// `flush()`, or clean `shutdown()` — so a subsequent crash/SIGKILL recovery still sees `completed`.
#[cfg(unix)]
#[tokio::test]
async fn write_permission_recovery_flushes_idle_completed_task_without_shutdown() {
    use std::os::unix::fs::PermissionsExt;
    if ictl_protocol::running_as_root() {
        return;
    }
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    let id = t.id.clone();
    let file = t.file.clone().unwrap();
    ts.flush();
    assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 1);

    // Revoke write permission, emit a step, and finish the task while disk is unwritable.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    t.step_done(1, true, 5, "step-while-readonly", None);
    t.end(End::Completed, "finished while readonly");
    ts.flush();
    assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 1, "still only header while readonly");

    // Restore write permission and stay completely idle (no new events, no flush, no shutdown).
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if std::fs::read_to_string(&file).unwrap().lines().count() == 3 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "idle completed task failed to auto-flush after write permission recovered: {}",
            std::fs::read_to_string(&file).unwrap()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Simulate abrupt restart (reload from disk BEFORE shutting down `ts`).
    let reloaded = Tasks::load(Some(dir.clone()));
    let rec = reloaded.get(&id).expect("task reloaded");
    assert_eq!(rec.info().state, "completed", "auto-flushed idle task must recover as completed");
    let rec_sub = rec.subscribe().await;
    assert!(rec_sub.ended);
    let disk_seqs: Vec<u64> = rec_sub.events.iter().map(|(s, _)| *s).collect();
    assert_eq!(disk_seqs, vec![1, 2, 3]);
    assert_eq!(rec_sub.events.last().unwrap().1.event, "done");
    assert_eq!(rec_sub.events.last().unwrap().1.data["outcome"], "completed");

    drop(rec);
    drop(reloaded);
    drop(t);
    ts.shutdown();
    drop(ts);
}

/// P1 regression: when disk writes fail with > `MAX_COALESCE` (64) queued events, the writer thread must enter capped
/// exponential backoff instead of busy-spinning CPU or stalling `flush()` until timeout, and still flush all queued
/// events in strict order once disk writes recover.
#[tokio::test]
async fn unwritable_log_with_large_backlog_backs_off_without_spinning_cpu_or_stalling_flush() {
    use ictl_fs::unixfs::PermissionsExt;
    if ictl_protocol::running_as_root() {
        return;
    }
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let writer = ts.writer.as_ref().unwrap().clone();
    let t = open(&ts);
    let id = t.id.clone();
    let file = t.file.clone().unwrap();
    ts.flush();

    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    for i in 1..=130u64 {
        t.step_done(i, true, 1, &format!("step-{i}"), None);
    }

    // Explicit flush must complete promptly (one retry attempt) rather than spinning until its 200ms timeout.
    let flush_start = Instant::now();
    writer.flush_async(Duration::from_millis(200)).await;
    let flush_elapsed = flush_start.elapsed();
    assert!(
        flush_elapsed < Duration::from_millis(120),
        "flush stalled on unwritable >64-event backlog: {flush_elapsed:?}"
    );

    // Over 350ms of idle time while unwritable, exponential backoff must keep attempts tiny (no CPU spin).
    let before = writer.write_attempts();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let delta = writer.write_attempts().saturating_sub(before);
    assert!(delta <= 4, "writer thread spun on unwritable backlog ({delta} attempts in 350ms)");

    // Restoring write permissions automatically flushes header + all 130 steps in exact sequence order.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if std::fs::read_to_string(&file).unwrap().lines().count() == 131 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "backlog did not drain after write permission restored (got {} lines)",
            std::fs::read_to_string(&file).unwrap().lines().count()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    drop(t);
    ts.shutdown();
    drop(ts);

    let reloaded = Tasks::load(Some(dir.clone()));
    let rec = reloaded.get(&id).expect("task reloaded");
    let rec_sub = rec.subscribe().await;
    let seqs: Vec<u64> = rec_sub.events.iter().map(|(s, _)| *s).collect();
    assert_eq!(seqs, (1..=132).collect::<Vec<u64>>(), "header + 130 steps + restart interrupted done");
    drop(rec);
    drop(reloaded);
}

#[test]
fn by_token_uses_constant_time_full_scan_and_rejects_mismatches() {
    let ts = tasks();
    let t1 = open(&ts);
    let tok1 = t1.token.clone();
    t1.end(End::Completed, "done");
    let t2 = open(&ts);
    let tok2 = t2.token.clone();

    assert!(ts.by_token("").is_none());
    assert!(ts.by_token(&tok1[..tok1.len() - 1]).is_none(), "prefix must not match");
    assert!(ts.by_token(&format!("{tok2}0")).is_none(), "longer token must not match");
    let mut wrong_last = tok2.clone();
    let flipped = if wrong_last.ends_with('a') { 'b' } else { 'a' };
    wrong_last.pop();
    wrong_last.push(flipped);
    assert!(ts.by_token(&wrong_last).is_none(), "single-byte mismatch must not match");
    assert_eq!(ts.by_token(&tok1).unwrap().id, t1.id);
    assert_eq!(ts.by_token(&tok2).unwrap().id, t2.id);
    assert!(ictl_protocol::constant_time_eq("abc", "abc"));
    assert!(!ictl_protocol::constant_time_eq("abc", "abd"));
    assert!(!ictl_protocol::constant_time_eq("abc", "abcd"));
}

/// P2 regression: `Tasks::shutdown()` and `Tasks` / `TaskWriter` `Drop` share a single bounded shutdown deadline so a
/// wedged or extremely slow filesystem never stalls daemon exit until systemd SIGKILLs the process.
#[tokio::test]
async fn writer_shutdown_and_drop_share_single_bounded_deadline_under_wedged_disk() {
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    // Single-batch disk write stalls for 2.0 s, far exceeding the 250 ms shutdown budget.
    ts.writer.as_ref().unwrap().set_test_delay(Duration::from_secs(2));
    ts.writer.as_ref().unwrap().set_test_shutdown_budget(Duration::from_millis(250));

    let t = open(&ts);
    t.thought("writing on wedged disk");
    drop(t);
    // Give the writer thread a moment to enter the simulated slow disk write.
    tokio::time::sleep(Duration::from_millis(30)).await;

    let start = Instant::now();
    ts.shutdown();
    drop(ts);
    let elapsed = start.elapsed();
    // Shutdown + Drop must share the single 250 ms deadline (neither waiting twice nor waiting 2.0 s for join).
    assert!(
        elapsed < Duration::from_millis(700),
        "shutdown + drop stalled for {elapsed:?} instead of respecting shared 250ms budget"
    );
}

/// P1 regression: during clean `shutdown()`, if task 1's initial shutdown retry fails while task 2 is being flushed
/// and task 1's file recovers write permissions well before the 5 s shutdown deadline, the writer thread must continue
/// processing backoff retries within the same shutdown deadline so BOTH completed tasks recover as `completed`.
#[cfg(unix)]
#[tokio::test]
async fn clean_shutdown_continues_backoff_retries_and_flushes_recovered_completed_task() {
    use std::os::unix::fs::PermissionsExt;
    if ictl_protocol::running_as_root() {
        return;
    }
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let writer = ts.writer.as_ref().unwrap().clone();

    let t1 = open(&ts);
    let id1 = t1.id.clone();
    let file1 = t1.file.clone().unwrap();
    ts.flush();
    // Revoke write permission on task 1, record a step, and finish it while unwritable so it enters retry.
    std::fs::set_permissions(&file1, std::fs::Permissions::from_mode(0o444)).unwrap();
    t1.step_done(1, true, 5, "t1-step", None);
    t1.end(End::Completed, "t1 completed");
    ts.flush();

    let t2 = open(&ts);
    let id2 = t2.id.clone();
    let file2 = t2.file.clone().unwrap();
    ts.flush();
    // Revoke write permission on task 2 as well, then finish it so BOTH completed tasks sit in `retry_tasks`.
    std::fs::set_permissions(&file2, std::fs::Permissions::from_mode(0o444)).unwrap();
    t2.step_done(1, true, 5, "t2-step", None);
    t2.end(End::Completed, "t2 completed");
    ts.flush();
    assert_eq!(std::fs::read_to_string(&file1).unwrap().lines().count(), 1);
    assert_eq!(std::fs::read_to_string(&file2).unwrap().lines().count(), 1);

    // Restore task 2 immediately, then wait deterministically until BOTH initial shutdown attempts have completed
    // (task 2 flushed, task 1 failed back into `retry_tasks`) before restoring task 1's write permission — avoiding
    // wall-clock sleep races on slow CI runners while strictly proving task 1 flushes via shutdown backoff retry.
    let attempts_before = writer.write_attempts();
    std::fs::set_permissions(&file2, std::fs::Permissions::from_mode(0o644)).unwrap();
    let writer_bg = writer.clone();
    let t1_bg = t1.clone();
    let t2_bg = t2.clone();
    let file1_bg = file1.clone();
    let restorer = std::thread::spawn(move || {
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let t2_flushed = t2_bg.lock().unflushed.is_empty();
            let t1_retrying = {
                let st = t1_bg.lock();
                !st.writer_queued && st.writer_retry && !st.unflushed.is_empty()
            };
            if writer_bg.write_attempts() >= attempts_before + 2 && t2_flushed && t1_retrying {
                break;
            }
            if Instant::now() >= wait_deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let attempts_at_restore = writer_bg.write_attempts();
        std::fs::set_permissions(&file1_bg, std::fs::Permissions::from_mode(0o644)).unwrap();
        attempts_at_restore
    });

    let start = Instant::now();
    drop(t1);
    drop(t2);
    ts.shutdown();
    drop(ts);
    let attempts_at_restore = restorer.join().unwrap();
    let elapsed = start.elapsed();
    assert!(
        writer.write_attempts() > attempts_at_restore,
        "expected task 1 to flush on a subsequent shutdown backoff retry after write permission recovered \
         (attempts_before={attempts_before}, at_restore={attempts_at_restore}, final={})",
        writer.write_attempts()
    );
    assert!(elapsed < Duration::from_secs(3), "clean shutdown should exit promptly once retries drain: {elapsed:?}");

    let reloaded = Tasks::load(Some(dir.clone()));
    for (label, id) in [("task1", &id1), ("task2", &id2)] {
        let rec = reloaded.get(id).unwrap_or_else(|| panic!("{label} reloaded"));
        assert_eq!(rec.info().state, "completed", "{label} must recover as completed after shutdown retry");
        let sub = rec.subscribe().await;
        assert!(sub.ended);
        let seqs: Vec<u64> = sub.events.iter().map(|(s, _)| *s).collect();
        assert_eq!(seqs, vec![1, 2, 3], "{label} must keep all events in order");
        assert_eq!(sub.events.last().unwrap().1.event, "done");
        assert_eq!(sub.events.last().unwrap().1.data["outcome"], "completed");
    }
    drop(reloaded);
}

/// P2 regression: when startup recovery opens a read-only task log containing an undelivered user note (`pending`) and
/// a trailing unterminated half-line of JSON, initial truncation fails with `PermissionDenied`. Once write permission
/// is later restored and recovery events (`note(undelivered)` + `done(interrupted)`) flush on retry/shutdown, the
/// writer MUST first truncate the trailing half-line at the last complete newline offset instead of gluing
/// `note(undelivered)` onto the corrupt half-line.
#[tokio::test]
async fn readonly_startup_with_trailing_partial_line_truncates_before_appending_recovery_events() {
    use ictl_fs::unixfs::PermissionsExt;
    if ictl_protocol::running_as_root() {
        return;
    }
    let _tmp = tempfile::tempdir().unwrap();
    let dir = _tmp.path().to_path_buf();
    let ts = Tasks::load(Some(dir.clone()));
    let t = open(&ts);
    let id = t.id.clone();
    let file = t.file.clone().unwrap();
    say(&t, "请先别点提交").unwrap();
    ts.flush();
    drop(t);
    ts.shutdown();
    drop(ts);

    // Append an unterminated partial JSON line (crash mid-write) and make the log read-only before recovery.
    let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
    std::io::Write::write_all(&mut f, br#"{"t":1,"seq":3,"event":"step","data":{"id":1,"sta"#).unwrap();
    drop(f);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();

    // First startup while read-only: truncation fails, recovery queues `note(undelivered)` + `done(interrupted)`.
    let ro = Tasks::load(Some(dir.clone()));
    let ro_task = ro.get(&id).expect("restored while read-only");
    let live_sub = ro_task.subscribe().await;
    assert!(live_sub.ended);
    let live_notes: Vec<&str> = live_sub
        .events
        .iter()
        .filter(|(_, e)| e.event == "note")
        .filter_map(|(_, e)| e.data["status"].as_str())
        .collect();
    assert_eq!(live_notes, vec!["pending", "undelivered"], "live view must show pending + undelivered");
    drop(ro_task);

    // Restore write permission and cleanly shut down so the writer truncates the half-line and flushes recovery events.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    ro.shutdown();
    drop(ro);

    // Every persisted line on disk must parse cleanly as valid JSON (no glued half-line).
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(raw.ends_with('\n'), "log must end with newline: {raw:?}");
    for (idx, line) in raw.lines().enumerate() {
        let parsed: serde_json::Result<serde_json::Value> = serde_json::from_str(line);
        assert!(parsed.is_ok(), "line {idx} is unparseable (glued onto half-line?): {line:?}");
    }

    // Reload from disk: task is `interrupted` and the note history preserves BOTH `pending` and `undelivered`.
    let reloaded = Tasks::load(Some(dir.clone()));
    let rec = reloaded.get(&id).expect("reloaded after recovery");
    assert_eq!(rec.info().state, "interrupted");
    let rec_sub = rec.subscribe().await;
    assert!(rec_sub.ended);
    let note_statuses: Vec<&str> = rec_sub
        .events
        .iter()
        .filter(|(_, e)| e.event == "note")
        .filter_map(|(_, e)| e.data["status"].as_str())
        .collect();
    assert_eq!(note_statuses, vec!["pending", "undelivered"], "undelivered note must not be swallowed");
    assert_eq!(rec_sub.events.last().unwrap().1.event, "done");
    assert_eq!(rec_sub.events.last().unwrap().1.data["outcome"], "interrupted");
    drop(rec);
    reloaded.shutdown();
    drop(reloaded);
}

/// A caller gone by the time its step would take the user's messages (the answer would never reach it): they stay
#[tokio::test]
async fn a_caller_gone_leaves_the_messages() {
    let ts = tasks();
    let t = open(&ts);
    say(&t, "用第二个账号").unwrap();
    let (tx, rx) = oneshot::channel();
    tx.send(()).unwrap();
    let r = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        ts.handle(&step_req("iphone_screenshot", true), Some(&t.token), None, &mut Some(rx)),
    )
    .await
    .unwrap();
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("取消")), "{r:?}");
    let (tx, rx) = oneshot::channel();
    tx.send(()).unwrap();
    assert!(
        message(
            ictl_l10n::scope(ictl_l10n::Lang::Zh, ts.admit(&tap(), Some(&t.token), &mut None, &mut Some(rx))).await
        )
        .contains("取消")
    );
    let Some(Response::Text { text, .. }) =
        ts.handle(&step_req("iphone_screenshot", true), Some(&t.token), None, &mut None).await
    else {
        panic!()
    };
    assert_eq!(ictl_protocol::TaskStepGo::parse(&text).said, ["用第二个账号"]);
}

/// What the user says while a tool runs goes back with its result (`steer` on task_step_done), a round sooner than
/// the next step; an older client is answered `ok` and the messages wait; paused meanwhile, they wait too; taken once
#[tokio::test]
async fn a_message_said_while_a_tool_runs_goes_back_with_its_result() {
    let ts = tasks();
    let t = open(&ts);
    let done = |step: u64, steer: bool| Request::TaskStepDone { step, ok: true, ms: 5, text: "ok".into(), steer };
    let tok = Some(t.token.as_str());
    ts.handle(&step_req("iphone_press_button", true), tok, None, &mut None).await;
    say(&t, "接下来打开设置").unwrap();
    assert_eq!(ts.handle(&done(1, false), tok, None, &mut None).await, Some(Response::text("ok")), "older client");
    ts.handle(&step_req("iphone_screenshot", false), tok, None, &mut None).await;
    t.control("pause", None, false, None, None).unwrap();
    assert_eq!(ts.handle(&done(2, true), tok, None, &mut None).await, Some(Response::text("ok")), "paused: waits");
    t.control("resume", None, false, None, None).unwrap();
    let Some(Response::Text { text, .. }) = ts.handle(&done(2, true), tok, None, &mut None).await else { panic!() };
    let go = ictl_protocol::TaskStepGo::parse(&text);
    assert_eq!((go.step, go.said), (2, vec!["接下来打开设置".to_owned()]));
    assert_eq!(ts.handle(&done(2, true), tok, None, &mut None).await, Some(Response::text("ok")), "taken once");
    let n = notes(&log_of(&t).await.0);
    assert_eq!(n.last().unwrap(), &json!({"id": 1, "status": "delivered", "how": "attached", "step": 2}));
}

/// Every `TaskError` variant formats its exact localized Chinese and English messages and is returned by `Tasks::open`.
#[test]
fn task_error_messages_are_localized_in_zh_and_en() {
    let ts = tasks();
    let empty = ts.open("   ", "test", Some(PHONE), Vec::new(), None).err().expect("empty title must fail");
    assert_eq!(empty, TaskError::EmptyTitle);

    let no_dev = ts.open("do work", "test", None, Vec::new(), None).err().expect("missing device must fail");
    assert_eq!(no_dev, TaskError::NoControlledDevice);

    let active = open(&ts);
    let busy = ts.open("second task", "test", Some(PHONE), Vec::new(), None).err().expect("concurrent open must fail");
    assert_eq!(busy, TaskError::AlreadyRunning { id: active.id.clone(), title: "看看设置".into() });

    let zh_expected_busy = format!("已经有一个任务在执行（{}，看看设置）：等它结束或先停止它", active.id);
    let en_expected_busy =
        format!("A task is already running ({}, 看看设置): wait for it to end or stop it first", active.id);

    ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
        assert_eq!(empty.to_string(), "任务要有标题");
        assert_eq!(no_dev.to_string(), "现在没有在控制的设备，开不了任务");
        assert_eq!(busy.to_string(), zh_expected_busy);
    });
    ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
        assert_eq!(empty.to_string(), "A task needs a title");
        assert_eq!(no_dev.to_string(), "No device is being controlled, so a task can't be opened");
        assert_eq!(busy.to_string(), en_expected_busy);
    });
}

/// A6-a: verifies the full compile-time witness state machine across `PendingAdmission -> GateStep -> TaskPermit`,
/// `PageEvalGate -> PendingPageEval -> ApprovedPageEval<Id> -> PageEvalPermit`, and
/// `SensitiveGate -> PendingSensitive -> ApprovedSensitive<Id> -> SensitivePermit`.
#[tokio::test]
async fn witness_gate_state_machine_enforces_task_page_eval_and_sensitive_permits() {
    let ts = Arc::new(tasks());
    let uninstall = Request::UninstallApp { app: "com.example.target".into() };
    let install = Request::InstallApp { path: "/tmp/app.ipa".into() };
    let web_eval = Request::WebEval { target: "1".into(), expression: "document.title".into(), timeout_ms: 1000 };
    let tap_el = Request::TapElement {
        text: "支付".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: Default::default(),
        method: Default::default(),
    };
    let status = Request::Status;

    // 1. Non-task (`Free`): immediately admitted as `TaskPermit`, direct `PageEvalPermit`, exempt `SensitivePermit`.
    let free = admit_permit(admit(&ts, &uninstall, None).await.unwrap().0);
    assert!(free.is_free() && !free.is_actor() && !free.is_supervisor() && !free.unknown_foreground_approved());
    assert!(free.direct_page_eval().is_some());
    assert!(matches!(free.sensitive_gate(&tap(), true, true, false), SensitiveGate::Exempt(_)));
    assert!(matches!(free.sensitive_gate(&tap_el, true, true, false), SensitiveGate::Exempt(_)));

    // 2. Unscoped task:
    //    - `InstallApp` & `Tap` are admitted directly as `TaskPermit` (which NEVER grants `direct_page_eval`);
    //    - `UninstallApp` MUST go through `ScopeGate::Always` (reject -> no permit, approve -> permit + asked=true);
    //    - `WebEval` MUST stay in `GateStep::DeferPageEval(PendingPageEvalGate)` (never mints `TaskPermit`),
    //      supporting `queue_check()` for lock re-checks and `confirm` -> `ApprovedPageEval<Id>::verify` -> `PageEvalPermit`.
    let unscoped = open(&ts);
    let u_tap = admit_permit(admit(&ts, &tap(), Some(&unscoped.token)).await.unwrap().0);
    assert!(u_tap.is_actor());
    assert!(u_tap.direct_page_eval().is_none(), "AI actor TaskPermit must NEVER mint direct PageEvalPermit");
    let _u_install = admit_permit(admit(&ts, &install, Some(&unscoped.token)).await.unwrap().0);

    // Unscoped `UninstallApp`: rejection yields Err without minting TaskPermit; approval mints TaskPermit.
    let (pending_un, _) = admit(&ts, &uninstall, Some(&unscoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Always(always)) = pending_un.next_gate() else {
        panic!("UninstallApp in unscoped task must yield ScopeGate::Always");
    };
    answer_soon(&unscoped, false).await;
    assert!(always.confirm(Some(1), &mut None).await.is_err(), "rejected UninstallApp must not mint TaskPermit");

    let (pending_un2, _) = admit(&ts, &uninstall, Some(&unscoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Always(always2)) = pending_un2.next_gate() else {
        panic!("UninstallApp must yield ScopeGate::Always");
    };
    answer_soon(&unscoped, true).await;
    let (un_permit, asked) = always2.confirm(Some(2), &mut None).await.expect("approved UninstallApp mints TaskPermit");
    assert!(un_permit.is_actor() && asked && !un_permit.unknown_foreground_approved());

    // Unscoped `WebEval`: stays in PendingPageEvalGate (never mints TaskPermit); supports queue_check + confirm + verify.
    let (pending_web, _) = admit(&ts, &web_eval, Some(&unscoped.token)).await.unwrap();
    let GateStep::DeferPageEval(page_gate) = pending_web.next_gate() else {
        panic!("WebEval in task must yield GateStep::DeferPageEval");
    };
    assert!(matches!(ts.still(page_gate.queue_check(), &web_eval), Still::Admitted));
    assert_eq!(page_gate.actor().id, unscoped.id);
    answer_soon(&unscoped, false).await;
    assert!(
        page_gate.confirm("page-1", "eval".into(), "detail".into(), Some(3), &mut None).await.is_err(),
        "rejected WebEval must not mint ApprovedPageEval"
    );

    answer_soon(&unscoped, true).await;
    let approved_drift = page_gate.confirm("page-1", "eval".into(), "detail".into(), Some(4), &mut None).await.unwrap();
    assert_eq!(approved_drift.verify(&"page-2").err(), Some("page-1"), "drifted identity must not mint PageEvalPermit");

    answer_soon(&unscoped, true).await;
    let approved_ok = page_gate.confirm("page-1", "eval".into(), "detail".into(), Some(5), &mut None).await.unwrap();
    let _page_eval_permit: PageEvalPermit = approved_ok.verify(&"page-1").expect("matching identity mints permit");

    // SensitiveGate classification & witness verification for Actor:
    assert!(matches!(u_tap.sensitive_gate(&tap(), false, true, false), SensitiveGate::Exempt(_)));
    assert!(matches!(u_tap.sensitive_gate(&status, true, true, false), SensitiveGate::Exempt(_)));
    assert!(matches!(
        u_tap.sensitive_gate(&Request::Touch { phase: TouchPhase::Up, x: 0.0, y: 0.0 }, true, true, false),
        SensitiveGate::Exempt(_)
    ));
    for coord_req in [
        tap(),
        Request::LongPress { x: 1.0, y: 2.0, seconds: 1.0 },
        Request::Touch { phase: TouchPhase::Down, x: 1.0, y: 2.0 },
        Request::Swipe { from: (0.0, 0.0), to: (10.0, 10.0), seconds: 0.2, hold: 0.0 },
        Request::TapSequence { points: vec![(1.0, 2.0)] },
    ] {
        let SensitiveGate::CheckCoordinates(pending) = u_tap.sensitive_gate(&coord_req, true, true, false) else {
            panic!("expected CheckCoordinates for {coord_req:?}");
        };
        let _clean_permit: SensitivePermit = pending.allow_clean();
    }
    let SensitiveGate::CheckNamedElement(pending_el) = u_tap.sensitive_gate(&tap_el, true, true, false) else {
        panic!("TapElement must yield CheckNamedElement");
    };
    answer_soon(&unscoped, false).await;
    assert!(
        pending_el.confirm("fp-pay", "tap pay".into(), "detail".into(), Some(6), &mut None).await.is_err(),
        "rejected sensitive button must not mint ApprovedSensitive"
    );
    let SensitiveGate::CheckNamedElement(pending_el2) = u_tap.sensitive_gate(&tap_el, true, true, false) else {
        panic!()
    };
    answer_soon(&unscoped, true).await;
    let approved_sens =
        pending_el2.confirm("fp-pay", "tap pay".into(), "detail".into(), Some(7), &mut None).await.unwrap();
    let approved_sens = approved_sens.verify(&"fp-other").expect_err("mismatched fingerprint must not mint permit");
    let _sens_permit: SensitivePermit = approved_sens.verify(&"fp-pay").expect("matching fingerprint mints permit");

    // Takeover supervisor gets direct PageEvalPermit and exempt SensitivePermit.
    unscoped.control("takeover", None, false, None, None).unwrap();
    let sup = admit_permit(admit(&ts, &tap(), None).await.unwrap().0);
    assert!(sup.is_supervisor());
    assert!(sup.direct_page_eval().is_some());
    assert!(matches!(sup.sensitive_gate(&tap(), true, true, false), SensitiveGate::Exempt(_)));
    unscoped.end(End::Completed, "");

    // 3. Scoped task: InstallApp -> AlwaysWhenScoped, OpenUrl -> Url, LaunchApp -> Launch, Tap -> Foreground (including
    //    `unknown_foreground_approved` stamped inside sealed `TaskPermit`).
    let scoped = ts.open("限定设置", "test", Some(PHONE), vec!["com.apple.Preferences".into()], None).unwrap().0;

    let (p_inst, _) = admit(&ts, &install, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::AlwaysWhenScoped(inst_gate)) = p_inst.next_gate() else {
        panic!("InstallApp in scoped task must yield AlwaysWhenScoped");
    };
    answer_soon(&scoped, true).await;
    let (inst_permit, asked) = inst_gate.confirm(None, &mut None).await.unwrap();
    assert!(inst_permit.is_actor() && asked);

    let (p_url, _) =
        admit(&ts, &Request::OpenUrl { url: "https://example.com".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Url(url_gate)) = p_url.next_gate() else {
        panic!("OpenUrl in scoped task must yield ScopeGate::Url");
    };
    answer_soon(&scoped, true).await;
    let (url_permit, asked) = url_gate.confirm(None, None, &mut None).await.unwrap();
    assert!(url_permit.is_actor() && asked);

    let (p_launch, _) = admit(&ts, &Request::LaunchApp { app: "Settings".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Launch(launch_gate)) = p_launch.next_gate() else {
        panic!("LaunchApp in scoped task must yield ScopeGate::Launch");
    };
    assert_eq!(launch_gate.app(), "Settings");
    let (launch_permit, asked) = launch_gate.confirm("com.apple.Preferences".into(), None, &mut None).await.unwrap();
    assert!(launch_permit.is_actor() && !asked, "in-scope launch mints permit without asking");

    // Unknown foreground (`""`) stamps `unknown_foreground_approved() == true` inside the sealed `TaskPermit`.
    let (p_fg, _) = admit(&ts, &tap(), Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Foreground(fg_gate)) = p_fg.next_gate() else {
        panic!("Tap in scoped task must yield ScopeGate::Foreground");
    };
    answer_soon(&scoped, true).await;
    let (fg_unknown_permit, asked) = fg_gate.confirm(String::new(), None, &mut None).await.unwrap();
    assert!(asked && fg_unknown_permit.unknown_foreground_approved());

    // Normal in-scope foreground stamps `unknown_foreground_approved() == false`.
    let (p_fg2, _) = admit(&ts, &tap(), Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Foreground(fg_gate2)) = p_fg2.next_gate() else { panic!() };
    let (fg_known_permit, asked) = fg_gate2.confirm("com.apple.Preferences".into(), None, &mut None).await.unwrap();
    assert!(!asked && !fg_known_permit.unknown_foreground_approved());
}

#[test]
fn url_scheme_classifier_blocks_dangerous_and_obfuscated_and_preserves_safe() {
    // 1. Hard-denied schemes (case-insensitive, allowing leading/trailing ASCII spaces).
    for (url, expected_scheme) in [
        ("javascript:alert(1)", "javascript"),
        ("JaVaScRiPt:1", "javascript"),
        ("  javascript:alert(1)  ", "javascript"),
        ("data:text/html,<script>alert(1)</script>", "data"),
        ("file:///etc/passwd", "file"),
        ("blob:https://example.com/uuid", "blob"),
        ("vbscript:msgbox(1)", "vbscript"),
        ("shortcuts://run-shortcut?name=x", "shortcuts"),
        ("workflow://run-workflow?name=x", "workflow"),
        ("itms-services://?action=download-manifest&url=https://example.com/app.plist", "itms-services"),
    ] {
        assert_eq!(
            classify_url_scheme(url),
            UrlSchemeClass::Blocked { scheme: expected_scheme.into(), malformed: false },
            "expected blocked scheme for {url:?}"
        );
        let msg = blocked_url_message(expected_scheme, false);
        assert!(msg.contains(expected_scheme), "{msg}");
    }

    // 2. Obfuscated / malformed schemes (control chars, whitespace, non-RFC-3986) -> Blocked { malformed: true }.
    for url in [
        "java\tscript:1",
        "java\nscript:1",
        "java\rscript:1",
        "java script:1",
        "\tjavascript:1",
        "\nhttps://example.com",
        "\rhttps://example.com",
        "\x01javascript:1",
        "\x00javascript:1",
        "javascript\x7f:1",
        "\u{00A0}https://example.com",
        "\u{200B}javascript:1",
        ":no-scheme",
        "123:leading-digit",
        "bad_scheme://x",
    ] {
        match classify_url_scheme(url) {
            UrlSchemeClass::Blocked { scheme, malformed: true } => {
                assert!(
                    scheme.chars().all(|c| c.is_ascii_graphic()),
                    "sanitized scheme must be printable ASCII only for {url:?}, got {scheme:?}"
                );
                let msg = blocked_url_message(&scheme, true);
                assert!(!msg.is_empty());
                assert!(!msg.contains('\n') && !msg.contains('\r') && !msg.contains('\x1b'), "{msg:?}");
            }
            other => panic!("expected Blocked {{ malformed: true }} for {url:?}, got {other:?}"),
        }
    }

    // Long malformed scheme prefix is safely truncated and sanitized.
    let long_malformed = format!("\x1b[31m{}:x", "a".repeat(200));
    match classify_url_scheme(&long_malformed) {
        UrlSchemeClass::Blocked { scheme, malformed: true } => {
            assert!(scheme.ends_with("..."), "{scheme:?}");
            assert!(scheme.chars().count() <= 67, "len={}", scheme.chars().count());
            assert!(scheme.chars().all(|c| c.is_ascii_graphic()), "{scheme:?}");
        }
        other => panic!("expected truncated Blocked {{ malformed: true }}, got {other:?}"),
    }

    // 3. Unconditional AI-task confirmation schemes.
    for (url, expected_scheme) in [
        ("tel:10086", "tel"),
        ("TEL:10086", "tel"),
        ("telprompt:10086", "telprompt"),
        ("sms:10086", "sms"),
        ("facetime://user@example.com", "facetime"),
        ("facetime-audio://user@example.com", "facetime-audio"),
        ("mailto:a@b.com", "mailto"),
        ("prefs:root=WIFI", "prefs"),
        ("app-prefs:root=General", "app-prefs"),
    ] {
        assert_eq!(
            classify_url_scheme(url),
            UrlSchemeClass::ConfirmInTask(expected_scheme.into()),
            "expected ConfirmInTask for {url:?}"
        );
    }

    // 4. Safe web, App Store (`itms-apps*`), ordinary app schemes, and empty / scheme-less strings stay intact.
    for url in ["https://example.com", "HTTP://127.0.0.1", "  https://example.com/a?b=1  "] {
        assert_eq!(classify_url_scheme(url), UrlSchemeClass::Web, "{url:?}");
    }
    assert_eq!(
        classify_url_scheme("itms-apps://apps.apple.com/cn/app/id414478124?action=write-review"),
        UrlSchemeClass::Other("itms-apps".into())
    );
    assert_eq!(classify_url_scheme("itms-appss://apps.apple.com/app/id1"), UrlSchemeClass::Other("itms-appss".into()));
    assert_eq!(classify_url_scheme("weixin://dl/scan"), UrlSchemeClass::Other("weixin".into()));
    assert_eq!(classify_url_scheme(""), UrlSchemeClass::Other(String::new()));
    assert_eq!(classify_url_scheme("   "), UrlSchemeClass::Other(String::new()));
    assert_eq!(classify_url_scheme("not-a-url"), UrlSchemeClass::Other(String::new()));
}

#[tokio::test]
async fn url_gates_block_dangerous_and_confirm_sensitive_without_widening_scope() {
    let ts = Arc::new(tasks());

    // 1. Unscoped AI task:
    let unscoped = open(&ts);
    for blocked in [
        "javascript:alert(1)",
        "java\tscript:1",
        "\tjavascript:1",
        "shortcuts://run-shortcut?name=x",
        "itms-services://?action=download-manifest&url=https://x",
    ] {
        assert!(
            !unscoped.within_scope(&Target::Url(blocked.into())),
            "within_scope must always be false for blocked URL in unscoped task: {blocked}"
        );
        let (p, _) = admit(&ts, &Request::OpenUrl { url: blocked.into() }, Some(&unscoped.token)).await.unwrap();
        assert!(matches!(p.next_gate(), GateStep::Refused(_)), "blocked URL must refuse without prompt: {blocked}");
        // Defense-in-depth inside check_scope too.
        assert!(
            unscoped.check_scope(&Target::Url(blocked.into()), None, &mut None).await.is_err(),
            "check_scope must refuse blocked URL without prompt: {blocked}"
        );
    }
    assert_eq!(unscoped.info().state, "running");
    let (log, _) = log_of(&unscoped).await;
    assert!(!log.iter().any(|e| e.event == "confirm"), "blocked URLs must never emit confirm events: {log:?}");

    // Web and ordinary schemes (including itms-apps) are admitted directly in unscoped tasks.
    for allowed in
        ["https://example.com", "itms-apps://apps.apple.com/cn/app/id414478124?action=write-review", "weixin://"]
    {
        assert!(
            unscoped.within_scope(&Target::Url(allowed.into())),
            "unscoped task within_scope should allow {allowed}"
        );
        let (p, _) = admit(&ts, &Request::OpenUrl { url: allowed.into() }, Some(&unscoped.token)).await.unwrap();
        assert!(matches!(p.next_gate(), GateStep::Admitted(_)), "unscoped task should admit {allowed}");
    }

    // ConfirmInTask schemes ask once in unscoped tasks; approval never populates task.scope().
    for sensitive in [
        "tel:10086",
        "telprompt:10086",
        "sms:10086",
        "facetime://user@example.com",
        "facetime-audio://user@example.com",
        "mailto:a@b.com",
        "prefs:root=WIFI",
        "app-prefs:root=General",
    ] {
        assert!(
            !unscoped.within_scope(&Target::Url(sensitive.into())),
            "within_scope must be false for sensitive URL in unscoped task: {sensitive}"
        );
        let (p, _) = admit(&ts, &Request::OpenUrl { url: sensitive.into() }, Some(&unscoped.token)).await.unwrap();
        let GateStep::Confirm(ScopeGate::Url(gate)) = p.next_gate() else {
            panic!("unscoped task must confirm sensitive URL {sensitive}");
        };
        answer_soon(&unscoped, true).await;
        let (permit, asked) = gate.confirm(None, None, &mut None).await.unwrap();
        assert!(permit.is_actor() && asked);
        assert!(unscoped.scope().is_empty(), "approving {sensitive} must not add to scope");
    }

    // Rejection in unscoped task refuses the step without ending the task.
    let (p, _) = admit(&ts, &Request::OpenUrl { url: "tel:10086".into() }, Some(&unscoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Url(gate)) = p.next_gate() else { panic!() };
    answer_soon(&unscoped, false).await;
    let err = gate.confirm(None, None, &mut None).await.err().expect("rejection must fail");
    assert_eq!(unscoped.info().state, "running");
    assert!(matches!(err, Response::Error { ref message, .. } if !message.contains("超出任务范围")), "{err:?}");
    unscoped.end(End::Completed, "");

    // 2. Scoped AI task:
    let scoped = ts.open("限定设置", "test", Some(PHONE), scope(&["com.apple.Preferences", SAFARI]), None).unwrap().0;
    assert!(!scoped.within_scope(&Target::Url("javascript:alert(1)".into())));
    assert!(!scoped.within_scope(&Target::Url("java\tscript:1".into())));
    assert!(!scoped.within_scope(&Target::Url("shortcuts://run".into())));
    assert!(!scoped.within_scope(&Target::Url("tel:10086".into())));
    assert!(scoped.within_scope(&Target::Url("https://example.com".into())));
    let (p_blk, _) =
        admit(&ts, &Request::OpenUrl { url: "shortcuts://run".into() }, Some(&scoped.token)).await.unwrap();
    assert!(matches!(p_blk.next_gate(), GateStep::Refused(_)));

    // Sensitive URL inside scoped task triggers a single prompt that folds in task scope, never widens scope.
    let (p_tel, _) = admit(&ts, &Request::OpenUrl { url: "tel:10086".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Url(gate)) = p_tel.next_gate() else { panic!() };
    answer_soon(&scoped, true).await;
    let (permit, asked) = gate.confirm(None, None, &mut None).await.unwrap();
    assert!(permit.is_actor() && asked);
    assert_eq!(scoped.scope(), scope(&["com.apple.Preferences", SAFARI]), "sensitive URL must never widen task scope");
    let (log, _) = log_of(&scoped).await;
    let confirms: Vec<_> = log.iter().filter(|e| e.event == "confirm").collect();
    assert_eq!(confirms.len(), 1, "scoped sensitive URL must emit exactly one confirm prompt: {confirms:?}");
    assert!(confirms[0].data["detail"].as_str().unwrap_or_default().contains("com.apple.Preferences"));

    // Rejecting a sensitive URL in a scoped task uses the action-denial wording rather than out-of-scope wording.
    let (p_prefs, _) =
        admit(&ts, &Request::OpenUrl { url: "prefs:root=WIFI".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Url(gate)) = p_prefs.next_gate() else { panic!() };
    answer_soon(&scoped, false).await;
    let err = gate.confirm(None, None, &mut None).await.err().expect("rejection must fail");
    assert!(
        matches!(err, Response::Error { ref message, .. } if !message.contains("超出任务范围") && !message.contains("outside the task's scope")),
        "{err:?}"
    );
    assert_eq!(scoped.info().state, "running");
}

#[tokio::test(start_paused = true)]
async fn confirm_timeout_default_120s_notifies_at_30s_and_denies_without_killing_task() {
    let ts = Arc::new(Tasks::load(None));
    let mut told = ts.unanswered();
    let t = open(&ts);

    // 1. `iphone_confirm` times out at 120 s after firing `Unanswered` once at 30 s, and does NOT set `st.rejected`.
    let asked = ask(&ts, &t);
    let step = t.wait_waiting(0).await;
    let (log, _) = log_of(&t).await;
    let confirm_ev = log.iter().find(|e| e.event == "confirm").expect("confirm event");
    assert_eq!(confirm_ev.data["timeout_secs"].as_u64(), Some(120));

    let u = told.recv().await.unwrap();
    assert_eq!(u.step, step);
    tokio::time::sleep(Duration::from_secs(89)).await;
    assert_eq!(t.info().state, "waiting", "must still be waiting at t=119s");
    assert!(told.try_recv().is_err(), "Unanswered fires at most once");

    tokio::time::sleep(Duration::from_secs(1)).await;
    let resp = asked.await.unwrap();
    assert!(matches!(resp, Response::Error { .. }), "timeout must deny fail-closed: {resp:?}");
    assert_eq!(t.info().state, "running", "task must recover to Running after timeout");

    let (log, _) = log_of(&t).await;
    let timeout_evs: Vec<_> = log.iter().filter(|e| e.event == "confirm_timeout").collect();
    assert_eq!(timeout_evs.len(), 1, "{log:?}");
    assert_eq!(timeout_evs[0].data["step"].as_u64(), Some(step));
    assert_eq!(timeout_evs[0].data["after_secs"].as_u64(), Some(120));
    let closed_step = log
        .iter()
        .rev()
        .find(|e| e.event == "step" && e.data["id"].as_u64() == Some(step))
        .expect("closing step event");
    assert_eq!(closed_step.data["status"].as_str(), Some("rejected"));

    // 2. `check_scope` timeout records `step` in `st.declined` and leaves the task Running.
    let scope_task = {
        let t = t.clone();
        tokio::spawn(async move { t.check_scope(&Target::Url("prefs:root=General".into()), Some(42), &mut None).await })
    };
    let _step2 = t.wait_waiting(step).await;
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(scope_task.await.unwrap().is_err());
    assert_eq!(t.info().state, "running");
    t.step_done(42, false, 10, "timed out", None);
    let (log, _) = log_of(&t).await;
    let declined_step =
        log.iter().rev().find(|e| e.event == "step" && e.data["id"].as_u64() == Some(42)).expect("step 42");
    assert_eq!(declined_step.data["status"].as_str(), Some("rejected"), "timed-out step must be marked rejected");

    // Because `iphone_confirm` timeout did NOT set `st.rejected = true`, `finish(true)` ends as `completed`.
    t.finish(true, "done");
    assert_eq!(t.info().state, "completed");
}

#[tokio::test(start_paused = true)]
async fn confirm_timeout_shorter_or_equal_to_unanswered_after_skips_stale_notification() {
    // Case 1: timeout = 15 s (< UNANSWERED_AFTER = 30 s) -> times out cleanly at 15 s, no Unanswered push.
    let ts15 = Arc::new(Tasks::load(None).with_confirm_timeout(Some(Duration::from_secs(15))));
    let mut told15 = ts15.unanswered();
    let t15 = open(&ts15);
    let asked = ask(&ts15, &t15);
    let step = t15.wait_waiting(0).await;
    tokio::time::sleep(Duration::from_secs(14)).await;
    assert_eq!(t15.info().state, "waiting");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(matches!(asked.await.unwrap(), Response::Error { .. }));
    assert_eq!(t15.info().state, "running");
    assert!(told15.try_recv().is_err(), "15s timeout must not emit Unanswered");
    let (log, _) = log_of(&t15).await;
    assert!(log.iter().any(|e| e.event == "confirm_timeout"
        && e.data["step"].as_u64() == Some(step)
        && e.data["after_secs"].as_u64() == Some(15)));

    // Case 2: timeout = 30 s (== UNANSWERED_AFTER) -> prioritizes timeout over emitting a stale Unanswered push.
    let ts30 = Arc::new(Tasks::load(None).with_confirm_timeout(Some(UNANSWERED_AFTER)));
    let mut told30 = ts30.unanswered();
    let t30 = open(&ts30);
    let asked30 = ask(&ts30, &t30);
    let _step30 = t30.wait_waiting(0).await;
    tokio::time::sleep(UNANSWERED_AFTER).await;
    assert!(matches!(asked30.await.unwrap(), Response::Error { .. }));
    assert_eq!(t30.info().state, "running");
    assert!(told30.try_recv().is_err(), "30s timeout must not emit a stale Unanswered notification");
}

#[tokio::test(start_paused = true)]
async fn confirm_timeout_pauses_during_takeover_and_resumes_on_handback() {
    let ts = Arc::new(Tasks::load(None).with_confirm_timeout(Some(Duration::from_secs(120))));
    let mut told = ts.unanswered();
    let t = open(&ts);

    let asked = ask(&ts, &t);
    let step = t.wait_waiting(0).await;
    // Wait 20 s in Waiting (100 s confirm left, 10 s unanswered left), then take over.
    tokio::time::sleep(Duration::from_secs(20)).await;
    t.control("takeover", None, false, None, None).unwrap();
    assert_eq!(t.info().state, "takeover");

    // 300 s under Takeover: countdown and Unanswered must stay completely frozen.
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(t.info().state, "takeover");
    assert!(told.try_recv().is_err(), "no Unanswered push during takeover");

    // Hand back -> returns to Waiting with 10 s left for Unanswered and 100 s left for timeout.
    let handback_at = tokio::time::Instant::now();
    t.control("handback", None, false, None, None).unwrap();
    assert_eq!(t.info().state, "waiting");

    let u = told.recv().await.expect("Unanswered fires 10 s after handback (total 30 s waiting)");
    assert_eq!(u.step, step);
    assert_eq!(handback_at.elapsed(), Duration::from_secs(10));

    tokio::time::sleep(Duration::from_secs(89)).await;
    assert_eq!(t.info().state, "waiting", "must still be waiting with 1 s remaining (99 s after handback)");

    let resp = asked.await.unwrap();
    assert!(matches!(resp, Response::Error { .. }));
    assert_eq!(handback_at.elapsed(), Duration::from_secs(100), "must time out exactly 100 s after handback");
    assert_eq!(t.info().state, "running");

    // Answering confirm while in Takeover succeeds without timing out and keeps Takeover state.
    let asked2 = ask(&ts, &t);
    let step2 = t.wait_waiting(step).await;
    t.control("takeover", None, false, None, None).unwrap();
    tokio::time::sleep(Duration::from_secs(300)).await;
    t.control("confirm", Some(step2), true, None, None).unwrap();
    assert!(matches!(asked2.await.unwrap(), Response::Text { .. }));
    assert_eq!(t.info().state, "takeover");
    let (log, _) = log_of(&t).await;
    assert!(
        !log.iter().any(|e| e.event == "confirm_timeout" && e.data["step"].as_u64() == Some(step2)),
        "confirm during takeover must not emit confirm_timeout"
    );
}

#[tokio::test(start_paused = true)]
async fn confirm_timeout_boundary_races_never_double_write_or_misdeny() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let ts = Arc::new(Tasks::load(None).with_confirm_timeout(Some(Duration::from_secs(15))));
    let t = open(&ts);

    // 1. Human approves at the exact timeout instant (both sleep and rx ready simultaneously): approval wins,
    //    no `confirm_timeout` is emitted, and only one terminal `step` event is written.
    let req = Request::TaskConfirm { action: "转账".into(), detail: "100".into() };
    let mut fut = Box::pin(async { ts.handle(&req, Some(&t.token), None, &mut None).await.unwrap() });
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(t.info().state, "waiting");
    let step1 = t.info().steps;

    // Advance paused clock to exact 15 s deadline WITHOUT polling `fut`, then send human approval.
    tokio::time::advance(Duration::from_secs(15)).await;
    t.control("confirm", Some(step1), true, None, None).unwrap();
    let resp = fut.await;
    assert!(matches!(resp, Response::Text { .. }), "human approval at exact deadline must win: {resp:?}");
    assert_eq!(t.info().state, "running");
    let (log, _) = log_of(&t).await;
    assert!(!log.iter().any(|e| e.event == "confirm_timeout"), "must not emit confirm_timeout when approved: {log:?}");
    let step1_closed: Vec<_> = log
        .iter()
        .filter(|e| {
            e.event == "step" && e.data["id"].as_u64() == Some(step1) && e.data["status"].as_str() != Some("waiting")
        })
        .collect();
    assert_eq!(step1_closed.len(), 1, "must not double-write closing step event: {step1_closed:?}");
    assert_eq!(step1_closed[0].data["status"].as_str(), Some("ok"));

    // 2. Human takes over at the exact timeout instant: does not time out; subsequent confirm under takeover succeeds.
    let mut fut2 = Box::pin(async { ts.handle(&req, Some(&t.token), None, &mut None).await.unwrap() });
    assert!(matches!(fut2.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(t.info().state, "waiting");
    let step2 = t.info().steps;

    tokio::time::advance(Duration::from_secs(15)).await;
    t.control("takeover", None, false, None, None).unwrap();
    assert!(
        matches!(fut2.as_mut().poll(&mut cx), Poll::Pending),
        "takeover at exact deadline must freeze instead of timing out"
    );
    assert_eq!(t.info().state, "takeover");
    t.control("confirm", Some(step2), true, None, None).unwrap();
    assert!(matches!(fut2.await, Response::Text { .. }));
    t.control("handback", None, false, None, None).unwrap();
    assert_eq!(t.info().state, "running");

    // 3. After timeout completes, a late `control("confirm", ...)` returns Err and does not double-write.
    let asked3 = ask(&ts, &t);
    let step3 = t.wait_waiting(step2).await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert!(matches!(asked3.await.unwrap(), Response::Error { .. }));
    assert!(t.control("confirm", Some(step3), true, None, None).is_err(), "late confirm after timeout must fail");
    let (log, _) = log_of(&t).await;
    let timeouts: Vec<_> =
        log.iter().filter(|e| e.event == "confirm_timeout" && e.data["step"].as_u64() == Some(step3)).collect();
    assert_eq!(timeouts.len(), 1);
}

/// 1A: verifies `PrivacyGate` subject exemptions (Actor NEVER honors `exempt_caller`, Supervisor & watched Free are
/// exempt, standalone Free is restricted), escape-hatch exemptions, `ApprovedPrivacy::verify` drift rejection, and
/// `SensitiveGate` text-input routing.
#[tokio::test]
async fn privacy_gate_and_text_input_sensitive_gate_enforce_subject_boundaries() {
    let ts = Arc::new(tasks());
    let policy = PrivacyPolicy::default();
    let disabled = PrivacyPolicy::disabled();
    let shot = Request::Screenshot { max_age_ms: 0, region: None, grid: false, mark_last_tap: false };
    let type_req = Request::TypeText { text: "s3cr3t".into(), submit: false };
    let home = Request::PressButton { button: "home".into() };
    let term = Request::TerminateApp { app: "com.apple.Passbook".into() };
    let touch_up = Request::Touch { phase: TouchPhase::Up, x: 0.0, y: 0.0 };

    // 1. Standalone non-exempt MCP (`Free`, `exempt_caller = false`): restricted for protected apps & text inputs.
    let free = admit_permit(admit(&ts, &shot, None).await.unwrap().0);
    let PrivacyGate::Check { check: PrivacyCheck::Foreground, pending } = free.privacy_gate(&shot, &policy, false)
    else {
        panic!("standalone Free Screenshot must require Foreground privacy check");
    };
    assert!(!pending.is_actor());
    assert!(matches!(pending.check_bundle("com.apple.Passbook"), PrivacyDecision::Deny(_)));
    assert_eq!(pending.check_bundle("com.apple.Preferences"), PrivacyDecision::Allow);
    let _p: PrivacyPermit = pending.allow_clean();

    // Standalone watched/effective_background Free is exempt; policy disabled is exempt; escape hatches are exempt.
    assert!(matches!(free.privacy_gate(&shot, &policy, true), PrivacyGate::Exempt(_)));
    assert!(matches!(free.privacy_gate(&shot, &disabled, false), PrivacyGate::Exempt(_)));
    assert!(matches!(free.privacy_gate(&home, &policy, false), PrivacyGate::Exempt(_)));
    assert!(matches!(free.privacy_gate(&term, &policy, false), PrivacyGate::Exempt(_)));
    assert!(matches!(free.privacy_gate(&touch_up, &policy, false), PrivacyGate::Exempt(_)));
    assert!(matches!(free.privacy_gate(&Request::Status, &policy, false), PrivacyGate::Exempt(_)));

    // TextInput SensitiveGate for Free: non-exempt -> BlockTextInput; exempt / disabled -> Exempt.
    let SensitiveGate::BlockTextInput(guard) = free.sensitive_gate(&type_req, false, true, false) else {
        panic!("standalone non-exempt TypeText must yield BlockTextInput even when guard_sensitive=false");
    };
    let denied = guard.deny(SecretFieldKind::Password, "com.example.login");
    assert!(matches!(denied, Response::Error { .. }));
    assert!(matches!(free.sensitive_gate(&type_req, true, true, true), SensitiveGate::Exempt(_)));
    assert!(matches!(free.sensitive_gate(&type_req, true, false, false), SensitiveGate::Exempt(_)));

    // 2. AI Task (`Actor`): NEVER honors `exempt_caller = true`, confirms protected apps, verifies drift.
    let actor_task = open(&ts);
    let actor = admit_permit(admit(&ts, &shot, Some(&actor_task.token)).await.unwrap().0);
    let PrivacyGate::Check { check: PrivacyCheck::Foreground, pending } = actor.privacy_gate(&shot, &policy, true)
    else {
        panic!("AI actor must NEVER be exempted by exempt_caller=true");
    };
    assert!(pending.is_actor());
    let PrivacyDecision::Confirm(matched) = pending.check_bundle("com.apple.Passbook") else {
        panic!("unapproved Passbook in AI task must require confirmation");
    };
    answer_soon(&actor_task, true).await;
    let approved = pending
        .confirm_in_task(
            &matched,
            "com.apple.passbook".to_owned(),
            "查看屏幕",
            "Inspect screen",
            true,
            Some(1),
            &mut None,
        )
        .await
        .unwrap();
    let approved = approved.verify(&"com.1password.1password".to_owned()).expect_err("drift must reject");
    let _permit: PrivacyPermit = approved.verify(&"com.apple.passbook".to_owned()).expect("match mints permit");
    assert!(actor_task.is_protected_approved("com.apple.Passbook"));

    // TextInput SensitiveGate for Actor: NEVER honors `privacy_exempt = true`, controlled by `privacy_guard`.
    assert!(matches!(actor.sensitive_gate(&type_req, false, true, true), SensitiveGate::CheckTextInput(_)));
    assert!(matches!(actor.sensitive_gate(&type_req, true, false, false), SensitiveGate::Exempt(_)));

    // 3. Supervisor (human takeover) is exempt for both privacy_gate and TextInput sensitive_gate.
    actor_task.control("takeover", None, false, None, None).unwrap();
    let sup = admit_permit(admit(&ts, &tap(), None).await.unwrap().0);
    assert!(matches!(sup.privacy_gate(&shot, &policy, false), PrivacyGate::Exempt(_)));
    assert!(matches!(sup.sensitive_gate(&type_req, true, true, false), SensitiveGate::Exempt(_)));
    actor_task.end(End::Completed, "");
}

/// 1A: scoped (`--app`) tasks merge out-of-scope + protected-app notices into ONE prompt, read-only confirmations
/// never widen `task.scope()`, `UninstallApp` never writes `protected_approved`, and approvals never leak to a new
/// task or persist on disk.
#[tokio::test]
async fn scoped_task_merges_privacy_prompt_and_keeps_approvals_in_memory_per_task() {
    let dir = tempfile::tempdir().unwrap();
    let ts = Arc::new(Tasks::load(Some(dir.path().to_path_buf())));
    let scoped = ts.open("限定设置", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;

    // 1. Out-of-scope + protected LaunchApp -> single merged prompt; rejection changes neither scope nor protected_approved.
    let (p_launch, _) = admit(&ts, &Request::LaunchApp { app: "Wallet".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Launch(gate)) = p_launch.next_gate() else { panic!() };
    answer_soon(&scoped, false).await;
    assert!(gate.confirm("com.apple.Passbook".into(), Some(1), &mut None).await.is_err());
    assert_eq!(scoped.scope(), scope(&["com.apple.Preferences"]));
    assert!(!scoped.is_protected_approved("com.apple.Passbook"));

    // Approval atomically adds to both scope and protected_approved with ONLY ONE confirm event.
    let (p_launch2, _) = admit(&ts, &Request::LaunchApp { app: "Wallet".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Launch(gate2)) = p_launch2.next_gate() else { panic!() };
    answer_soon(&scoped, true).await;
    let (permit, asked) = gate2.confirm("com.apple.Passbook".into(), Some(2), &mut None).await.unwrap();
    assert!(asked && permit.is_actor());
    assert!(scoped.scope().iter().any(|b| b.eq_ignore_ascii_case("com.apple.Passbook")));
    assert!(scoped.is_protected_approved("com.apple.Passbook"));
    // PrivacyGate now allows Passbook without a second prompt.
    let PrivacyGate::Check { pending, .. } =
        permit.privacy_gate(&Request::LaunchApp { app: "Wallet".into() }, ts.privacy_policy(), false)
    else {
        panic!()
    };
    assert_eq!(pending.check_bundle("com.apple.Passbook"), PrivacyDecision::Allow);

    // 2. Read-only Screenshot on another protected app (`com.1password.1password`) updates ONLY `protected_approved`,
    //    NEVER widens `task.scope()`.
    let shot = Request::Screenshot { max_age_ms: 0, region: None, grid: false, mark_last_tap: false };
    let shot_permit = admit_permit(admit(&ts, &shot, Some(&scoped.token)).await.unwrap().0);
    let PrivacyGate::Check { pending, .. } = shot_permit.privacy_gate(&shot, ts.privacy_policy(), false) else {
        panic!()
    };
    let PrivacyDecision::Confirm(m) = pending.check_bundle("com.1password.1password") else { panic!() };
    answer_soon(&scoped, true).await;
    let ap = pending
        .confirm_in_task(&m, "com.1password.1password".to_owned(), "截图", "Screenshot", true, Some(3), &mut None)
        .await
        .unwrap();
    let _pp = ap.verify(&"com.1password.1password".to_owned()).unwrap();
    assert!(scoped.is_protected_approved("com.1password.1password"));
    assert!(
        !scoped.scope().iter().any(|b| b.eq_ignore_ascii_case("com.1password.1password")),
        "read-only privacy approval must NEVER widen task.scope"
    );

    // 3. OpenUrl targeting a protected app (`com.alipay.iphoneclient`) merges scope + privacy into one prompt.
    let (p_url, _) = admit(&ts, &Request::OpenUrl { url: "alipay://pay".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Url(url_gate)) = p_url.next_gate() else { panic!() };
    assert_eq!(url_gate.url(), "alipay://pay");
    answer_soon(&scoped, true).await;
    let (_, asked) = url_gate.confirm(Some("com.alipay.iphoneclient".into()), Some(4), &mut None).await.unwrap();
    assert!(asked);
    assert!(scoped.is_protected_approved("com.alipay.iphoneclient"));
    assert!(
        !scoped.scope().iter().any(|b| b.eq_ignore_ascii_case("com.alipay.iphoneclient")),
        "non-web OpenUrl must keep existing non-widening scope behavior"
    );

    // 4. UninstallApp on a protected bundle ID annotates category in single Always prompt and NEVER writes protected_approved.
    let (p_un, _) =
        admit(&ts, &Request::UninstallApp { app: "com.8bit.bitwarden".into() }, Some(&scoped.token)).await.unwrap();
    let GateStep::Confirm(ScopeGate::Always(un_gate)) = p_un.next_gate() else { panic!() };
    answer_soon(&scoped, true).await;
    let (_, asked) = un_gate.confirm(Some(5), &mut None).await.unwrap();
    assert!(asked);
    assert!(!scoped.is_protected_approved("com.8bit.bitwarden"));

    scoped.end(End::Completed, "done");
    ts.flush();

    // 5. New task does NOT inherit previous task's `protected_approved`; explicit `--app` seeds it.
    let next = ts.open("新任务", "test", Some(PHONE), Vec::new(), None).unwrap().0;
    assert!(!next.is_protected_approved("com.apple.Passbook"));
    assert!(!next.is_protected_approved("com.1password.1password"));
    next.end(End::Completed, "done");

    let explicit = ts.open("钱包任务", "test", Some(PHONE), scope(&["com.apple.Passbook"]), None).unwrap().0;
    assert!(explicit.is_protected_approved("com.apple.Passbook"));
    explicit.end(End::Completed, "done");
    ts.flush();

    // Reload from disk: restored tasks have empty `protected_approved`.
    let reloaded = Tasks::load(Some(dir.path().to_path_buf()));
    for info in reloaded.infos() {
        let task = reloaded.get(&info.id).unwrap();
        assert!(!task.is_protected_approved("com.apple.Passbook"));
    }
}

#[tokio::test]
async fn auto_step_redacts_text_input_when_privacy_guard_enabled() {
    let ts_on = Arc::new(Tasks::load(None));
    let t_on = open(&ts_on);
    let s1 = ts_on.auto_step(&t_on, &Request::TypeText { text: "my-secret-pw".into(), submit: false });
    let s2 = ts_on.auto_step(&t_on, &Request::ReplaceText { text: "482910".into(), submit: true });
    let (log, _) = log_of(&t_on).await;
    for step_id in [s1, s2] {
        let ev = log.iter().find(|e| e.event == "step" && e.data["id"].as_u64() == Some(step_id)).unwrap();
        assert_eq!(ev.data["args"]["text"].as_str(), Some("••••••"));
    }
    t_on.end(End::Completed, "");

    let ts_off = Arc::new(Tasks::load(None).with_privacy_policy(PrivacyPolicy::disabled()));
    let t_off = open(&ts_off);
    let s3 = ts_off.auto_step(&t_off, &Request::TypeText { text: "hello".into(), submit: false });
    let (log_off, _) = log_of(&t_off).await;
    let ev = log_off.iter().find(|e| e.event == "step" && e.data["id"].as_u64() == Some(s3)).unwrap();
    assert_eq!(ev.data["args"]["text"].as_str(), Some("hello"));
}

/// Kills mutation M4: `PendingPrivacy::confirm_in_task(..., remember_for_task = false, ...)` authorizes the single
/// operation via `ApprovedPrivacy::verify` while leaving `task.is_protected_approved(...) == false` and `task.scope()`
/// untouched (used for `AppLogs` and `CrashReports`).
#[tokio::test]
async fn one_shot_privacy_confirm_does_not_add_to_protected_approved() {
    let ts = Arc::new(tasks());
    let policy = PrivacyPolicy::default();
    let task = ts.open("读日志任务", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    let req = Request::AppLogs {
        process: "1Password".into(),
        grep: String::new(),
        since_secs: 60,
        limit: 50,
        errors_only: false,
        after_seq: None,
    };
    let permit = admit_permit(admit(&ts, &req, Some(&task.token)).await.unwrap().0);
    let PrivacyGate::Check { check: PrivacyCheck::Logs, pending } = permit.privacy_gate(&req, &policy, false) else {
        panic!("AppLogs in AI task must require Logs privacy check");
    };
    let PrivacyDecision::Confirm(matched) = pending.check_bundle("com.1password.1password") else {
        panic!("expected Confirm for unapproved 1Password");
    };
    answer_soon(&task, true).await;
    let approved = pending
        .confirm_in_task(
            &matched,
            "com.1password.1password".to_owned(),
            "读取应用日志",
            "Read app logs",
            false,
            Some(9),
            &mut None,
        )
        .await
        .expect("approval mints one-shot ApprovedPrivacy");
    let approved = approved.verify(&"com.apple.Passbook".to_owned()).expect_err("drift must be rejected");
    let _p: PrivacyPermit = approved.verify(&"com.1password.1password".to_owned()).expect("matching target verifies");
    assert!(
        !task.is_protected_approved("com.1password.1password"),
        "remember_for_task=false MUST NOT write into task.protected_approved"
    );
    assert_eq!(task.scope(), scope(&["com.apple.Preferences"]), "one-shot privacy approval MUST NOT widen task.scope");
}

/// 2A-1: `StepTimingDelta` accumulates across multiple IPC calls for one step, ignores stale/bogus step IDs, clamps
/// `total >= max(stage_sum, human_wait)`, emits `timings_ms` on standalone `TaskConfirm` and `auto_step`, omits
/// `timings_ms` (with `parent_step`) on nested gate confirmations to prevent double-counting, emits `done.ended`, and
/// clears `step_timings` on step close and task end.
#[tokio::test]
async fn step_timings_accumulate_clamp_deduplicate_nested_confirm_and_clean_up() {
    let ts = tasks();
    let t = open(&ts);

    // 1. Stale/unknown step IDs must never grow `step_timings`.
    t.record_step_timing(999, StepTimingDelta { observe: Duration::from_millis(50), ..Default::default() });
    assert!(t.lock().step_timings.is_empty());

    // 2. Step 1 starts while paused -> `wait_running` wait flows into `admit` + `human_wait`; legacy small `ms` clamps.
    t.control("pause", None, false, None, None).unwrap();
    let t_resume = t.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        t_resume.control("resume", None, false, None, None).unwrap();
    });
    let Some(Response::Text { text, .. }) =
        ts.handle(&step_req("iphone_tap_element", true), Some(&t.token), None, &mut None).await
    else {
        panic!("expected TaskStepGo");
    };
    let step1 = ictl_protocol::TaskStepGo::parse(&text).step;
    // Simulate TapElement (observe + dispatch) + Settle + Screenshot sharing step1.
    t.record_step_timing(
        step1,
        StepTimingDelta {
            lock_wait: Duration::from_millis(4),
            observe: Duration::from_millis(60),
            dispatch: Duration::from_millis(20),
            ..Default::default()
        },
    );
    t.record_step_timing(step1, StepTimingDelta { settle: Duration::from_millis(80), ..Default::default() });
    t.record_step_timing(step1, StepTimingDelta { observe: Duration::from_millis(30), ..Default::default() });

    // Trigger a nested gate confirmation for step1: child `iphone_confirm` must carry `parent_step` and NO `timings_ms`.
    let permit = admit_permit(admit(&ts, &tap(), Some(&t.token)).await.unwrap().0);
    let policy = PrivacyPolicy::default();
    let PrivacyGate::Check { pending, .. } = permit.privacy_gate(&tap(), &policy, false) else {
        panic!("expected privacy gate");
    };
    let PrivacyDecision::Confirm(matched) = pending.check_bundle("com.apple.Passbook") else {
        panic!("expected Passbook confirm");
    };
    answer_soon(&t, true).await;
    let _approved = pending
        .confirm_in_task(&matched, "com.apple.passbook".to_owned(), "点击", "Tap", true, Some(step1), &mut None)
        .await
        .unwrap();

    // Close step1 with a deliberately tiny `ms = 10` (simulating an older MCP client): `total` must clamp cleanly.
    let _ = ts
        .handle(
            &Request::TaskStepDone { step: step1, ok: true, ms: 10, text: "tapped".into(), steer: true },
            Some(&t.token),
            None,
            &mut None,
        )
        .await
        .unwrap();
    assert!(!t.lock().step_timings.contains_key(&step1), "closed step timing must be removed");

    // 3. Standalone explicit `Request::TaskConfirm` emits `ms` and `timings_ms` with `admit == human_wait == total`.
    answer_soon(&t, true).await;
    let r = ts
        .handle(
            &Request::TaskConfirm { action: "Send".into(), detail: "Send payment".into() },
            Some(&t.token),
            None,
            &mut None,
        )
        .await
        .unwrap();
    assert!(matches!(r, Response::Text { .. }), "{r:?}");

    // 4. An in-flight step stopped by `end_inner` emits partial `timings_ms`, cleans up maps, and `done` carries `ended`.
    let step_open = ts.auto_step(&t, &tap());
    t.record_step_timing(step_open, StepTimingDelta { lock_wait: Duration::from_millis(12), ..Default::default() });
    t.end(End::Cancelled, "stopped by user");
    assert!(t.lock().step_timings.is_empty());
    assert!(t.lock().step_started.is_empty());
    assert!(t.lock().nested_steps.is_empty());

    let events: Vec<TaskEvent> = t.subscribe().await.events.into_iter().map(|(_, e)| e).collect();
    let report = replay::TaskReplayReport::from_events(&events, None).unwrap();
    assert!(report.has_timings);
    assert!(report.task.ended.is_some(), "done event must carry ended timestamp");
    assert!(report.wall_ms.is_some());

    // Step 1: accumulated observe (60+30=90), dispatch (20), settle (80), lock_wait (4), admit >= human_wait >= 15.
    let s1 = report.steps.iter().find(|s| s.id == step1).unwrap();
    let tm1 = s1.timings_ms.expect("step1 timings_ms");
    assert_eq!(tm1.lock_wait, 4);
    assert_eq!(tm1.observe, 90);
    assert_eq!(tm1.dispatch, 20);
    assert_eq!(tm1.settle, 80);
    assert!(tm1.human_wait >= 15, "pre-step pause wait must be recorded: {tm1:?}");
    assert!(tm1.admit >= tm1.human_wait, "{tm1:?}");
    assert!(tm1.total >= tm1.stage_sum() && tm1.total >= tm1.human_wait, "total must clamp: {tm1:?}");

    // Nested child confirm (id == step1 + 1): has parent_step == Some(step1), nested_confirm == true, timings_ms == None.
    let nested = report.steps.iter().find(|s| s.parent_step == Some(step1)).expect("nested confirm step");
    assert_eq!(nested.tool, "iphone_confirm");
    assert!(nested.nested_confirm);
    assert!(nested.ms.is_some());
    assert!(nested.timings_ms.is_none(), "nested confirm must omit timings_ms to avoid double counting");

    // Standalone explicit confirm: has timings_ms with admit == human_wait == total.
    let explicit = report
        .steps
        .iter()
        .find(|s| s.tool == "iphone_confirm" && s.parent_step.is_none())
        .expect("explicit confirm step");
    assert!(!explicit.nested_confirm);
    let tm_exp = explicit.timings_ms.expect("explicit confirm timings_ms");
    assert_eq!(tm_exp.admit, tm_exp.human_wait);
    assert_eq!(tm_exp.total, tm_exp.human_wait);

    // Stopped auto_step retains partial lock_wait=12ms.
    let stopped = report.steps.iter().find(|s| s.id == step_open).unwrap();
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.timings_ms.expect("stopped step timings_ms").lock_wait, 12);
}

#[tokio::test]
async fn pause_by_system_emits_state_and_control_and_is_idempotent() {
    let tasks = Tasks::load(None);
    let (task, _) = tasks.open("t-call", "claude", Some("UDID-1"), vec![], None).unwrap();
    let mut sub = task.subscribe().await;

    // Running -> Paused emits BOTH `state` and `control` (with `by: "call_guard"`) and sets recheck.
    assert!(task.pause_by_system("call_guard"));
    assert_eq!(task.wait_state(), TaskWaitState::Held);

    let mut saw_state = false;
    let mut saw_control = false;
    while let Ok((_, ev)) = sub.rx.try_recv() {
        if ev.event == "state" && ev.data["state"] == "paused" {
            saw_state = true;
        }
        if ev.event == "control" && ev.data["action"] == "pause" && ev.data["by"] == "call_guard" {
            saw_control = true;
        }
    }
    assert!(saw_state, "pause_by_system must emit state=paused for Web Viewer");
    assert!(saw_control, "pause_by_system must emit control(action=pause, by=call_guard) for replay/report");

    // Idempotent no-op when already Paused, Takeover, or Ended.
    assert!(!task.pause_by_system("call_guard"));
    assert!(sub.rx.try_recv().is_err(), "idempotent pause_by_system must not emit duplicate events");

    task.control("takeover", None, false, Some("viewer"), None).unwrap();
    assert!(!task.pause_by_system("call_guard"));

    // After resuming, recheck must still be required until an observation succeeds.
    task.control("handback", None, false, Some("viewer"), None).unwrap();
    assert_eq!(task.wait_state(), TaskWaitState::Running);
    task.observed();
    // Pause again after resume works once more.
    assert!(task.pause_by_system("call_guard"));
    task.end(End::Completed, "done");
    assert!(!task.pause_by_system("call_guard"));
    assert_eq!(task.wait_state(), TaskWaitState::Ended);
}

#[tokio::test]
async fn task_say_wakes_change_notified_and_wait_auth_classification() {
    let tasks = Tasks::load(None);
    let (task, _) = tasks.open("t-auth", "claude", Some("UDID-1"), vec![], None).unwrap();
    assert_eq!(task.wait_state(), TaskWaitState::Running);

    let waiter = {
        let t = task.clone();
        tokio::spawn(async move {
            let notified = t.change_notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if t.wait_state() == TaskWaitState::Running {
                notified.await;
            }
            t.wait_state()
        })
    };
    tokio::task::yield_now().await;
    task.control("say", None, false, Some("viewer"), Some("use another account")).unwrap();
    let st = tokio::time::timeout(Duration::from_secs(2), waiter).await.expect("say must wake waiter").unwrap();
    assert_eq!(st, TaskWaitState::Said);

    let mut gone = None;
    let refusal = task.said_refusal(&mut gone).expect("said_refusal should drain note");
    assert!(matches!(refusal, Response::Error { .. }));
    assert_eq!(task.wait_state(), TaskWaitState::Running);

    let wait_auth = Request::WaitAuth { reason: "Face ID".into(), timeout_ms: 120_000, expect_text: None };
    assert!(observes(&wait_auth));
    assert!(!tool_looks("iphone_wait_auth"));
    assert!(scope_check(&wait_auth).is_none());
    assert!(sensitive_check(&wait_auth).is_none());
    assert!(privacy_check(&wait_auth).is_none());
}

#[test]
fn query_element_task_classification_excludes_observes_and_enforces_privacy() {
    let req = Request::QueryElement {
        text: "Done".into(),
        index: 0,
        max_age_ms: 0,
        selector: ictl_protocol::ElementSelector::default(),
    };
    assert!(!req.is_device_action());
    assert!(!observes(&req), "QueryElement must not clear must_look_first after human takeover");
    assert!(scope_check(&req).is_none());
    assert!(sensitive_check(&req).is_none());
    assert_eq!(privacy_check(&req), Some(PrivacyCheck::Foreground));
}

#[tokio::test]
async fn pinch_and_afc_task_classifications_and_scope_gates() {
    let pinch = Request::Pinch { x: 215.0, y: 466.0, scale: 2.0, rotation_deg: 30.0, duration_ms: 350 };
    assert!(pinch.is_device_action());
    assert!(!observes(&pinch));
    assert_eq!(scope_check(&pinch), Some(Check::Foreground));
    assert_eq!(sensitive_check(&pinch), Some(SensitiveCheck::Coordinates));
    assert_eq!(privacy_check(&pinch), Some(PrivacyCheck::Foreground));
    assert_eq!(task::request_gesture(&pinch), Some(serde_json::json!({"kind": "pinch", "x": 215.0, "y": 466.0})));
    assert_eq!(
        task::gesture("iphone_pinch", &serde_json::json!({"x": 215.0, "y": 466.0, "scale": 2.0}), ""),
        Some(serde_json::json!({"kind": "pinch", "x": 215.0, "y": 466.0}))
    );

    let push = Request::AfcPush { local_rel_path: "a.bin".into(), remote_path: "/Downloads/a.bin".into() };
    assert!(push.is_device_action());
    assert!(!observes(&push));
    assert!(matches!(scope_check(&push), Some(Check::Always { .. })));
    assert!(sensitive_check(&push).is_none());
    assert!(privacy_check(&push).is_none());

    for sensitive_pull in [
        "/DCIM/100APPLE/IMG_0001.JPG",
        "dcim/100APPLE/IMG_0001.JPG",
        "/PhotoData/Photos.sqlite",
        "/Downloads/../DCIM/1.jpg",
    ] {
        let req = Request::AfcPull { remote_path: sensitive_pull.into(), local_rel_path: None };
        assert!(!req.is_device_action());
        assert!(!observes(&req));
        assert!(
            matches!(scope_check(&req), Some(Check::Always { .. })),
            "sensitive pull {sensitive_pull} must require Always confirmation"
        );
        assert!(sensitive_check(&req).is_none());
        assert!(privacy_check(&req).is_none());
    }

    let normal_pull = Request::AfcPull { remote_path: "/Downloads/report.json".into(), local_rel_path: None };
    assert!(matches!(scope_check(&normal_pull), Some(Check::AlwaysWhenScoped { .. })));

    // Verify runtime admission state machine for unscoped vs scoped tasks:
    let ts = Arc::new(tasks());
    let unscoped = open(&ts);
    // Unscoped task: normal pull is directly admitted; /DCIM pull and any push MUST require Always confirmation!
    let _p = admit_permit(admit(&ts, &normal_pull, Some(&unscoped.token)).await.unwrap().0);
    let (p_dcim, _) = admit(
        &ts,
        &Request::AfcPull { remote_path: "/DCIM/100APPLE/IMG_0001.JPG".into(), local_rel_path: None },
        Some(&unscoped.token),
    )
    .await
    .unwrap();
    assert!(matches!(p_dcim.next_gate(), GateStep::Confirm(ScopeGate::Always(_))));
    let (p_push, _) = admit(&ts, &push, Some(&unscoped.token)).await.unwrap();
    assert!(matches!(p_push.next_gate(), GateStep::Confirm(ScopeGate::Always(_))));
    unscoped.end(End::Completed, "done");

    // Scoped task: even non-DCIM pull requires confirmation (`AlwaysWhenScoped`).
    let scoped = ts.open("限定", "test", Some(PHONE), scope(&["com.apple.Preferences"]), None).unwrap().0;
    let (p_scoped_pull, _) = admit(&ts, &normal_pull, Some(&scoped.token)).await.unwrap();
    assert!(matches!(p_scoped_pull.next_gate(), GateStep::Confirm(ScopeGate::AlwaysWhenScoped(_))));
    scoped.end(End::Completed, "done");
}

#[tokio::test]
async fn control_mode_lifecycle_anti_escalation_human_passthrough_and_replay_report() {
    use ictl_protocol::{AnnotationKind, AnnotationSpec, AnnotationStyle, ControlMode};

    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let ts = Arc::new(Tasks::load(Some(dir.path().to_path_buf())));
    let (task, token) =
        ts.open_with_mode("引导任务", "claude", Some(PHONE), Vec::new(), Some(100), ControlMode::Guide).unwrap();
    assert_eq!(task.mode(), ControlMode::Guide);
    assert_eq!(ts.infos()[0].mode, ControlMode::Guide);

    // 1. In running non-Drive mode (Guide), human actions without a task token pass through as Supervisor (marking
    //    `recheck = true`), while device switching (`SelectDevice`) remains blocked.
    let tap = Request::Tap { x: 100.0, y: 200.0, count: 1 };
    let (human_p, _) = admit(&ts, &tap, None).await.expect("human tap allowed in Guide mode");
    let human_permit = admit_permit(human_p);
    assert!(human_permit.is_supervisor());
    assert!(
        admit(&ts, &Request::SelectDevice { device: "OTHER".into(), source: None }, None).await.is_err(),
        "device switch must stay blocked while any task is active"
    );

    // 2. Anti-escalation: task token cannot switch mode via `TaskControl(action = "mode")`.
    let make_mode_req = |m: &str| Request::TaskControl {
        id: task.id().to_owned(),
        action: "mode".into(),
        step: None,
        approve: false,
        by: Some("user".into()),
        for_pid: None,
        text: Some(m.into()),
    };
    let mut gone = None;
    let resp = ts.handle(&make_mode_req("drive"), Some(&token), None, &mut gone).await.unwrap();
    assert!(matches!(resp, Response::Error { .. }), "agent token must not change mode: {resp:?}");
    assert_eq!(task.mode(), ControlMode::Guide);

    // 3. Invalid mode value rejected even from human.
    let resp = ts.handle(&make_mode_req("god_mode"), None, None, &mut gone).await.unwrap();
    assert!(matches!(resp, Response::Error { .. }), "invalid mode must be rejected");
    assert_eq!(task.mode(), ControlMode::Guide);

    // 4. Record an annotation (with an OTP code + XSS tag in label), announced `iphone_annotate` + nested
    //    `iphone_batch` `iphone_annotate` steps (Must-Fix 6 / M11), and a dry_run step.
    let ann_step_req = Request::TaskStep {
        tool: "iphone_annotate".into(),
        args: serde_json::json!({"kind": "box", "x": 10, "y": 20, "width": 120, "height": 44, "label": "点这里 验证码 482910"}),
        steer: true,
    };
    assert!(matches!(ts.handle(&ann_step_req, Some(&token), None, &mut gone).await.unwrap(), Response::Text { .. }));
    let batch_ann_step_req = Request::TaskStep {
        tool: "iphone_batch".into(),
        args: serde_json::json!({
            "steps": [{
                "tool": "when",
                "text": "Login",
                "then_steps": [
                    {"tool": "iphone_annotate", "kind": "point", "x": 50, "y": 60, "label": "输入验证码 482910"}
                ]
            }]
        }),
        steer: true,
    };
    assert!(matches!(
        ts.handle(&batch_ann_step_req, Some(&token), None, &mut gone).await.unwrap(),
        Response::Text { .. }
    ));
    task.record_annotate(
        &AnnotationSpec {
            kind: AnnotationKind::Box,
            x: Some(10.0),
            y: Some(20.0),
            width: Some(120.0),
            height: Some(44.0),
            x2: None,
            y2: None,
            label: Some("点这里 <b>验证码 482910</b>".into()),
            ttl_ms: Some(3000),
        },
        AnnotationStyle::Guide,
    );
    let dry_step = ts.auto_step(&task, &tap);
    let dry_resp =
        Response::text_with("[DRY-RUN] tap (100, 200)", ictl_protocol::Outcome { dry_run: true, ..Default::default() });
    ts.auto_step_done(&task, dry_step, &dry_resp, 15);

    // 5. Human switches Guide -> DryRun -> Drive: non-Drive -> Drive forces `recheck = true` (`look_first`).
    task.observed(); // clear earlier human-tap recheck first so we specifically test the Guide->Drive transition
    assert!(matches!(
        ts.handle(&make_mode_req("dry_run"), None, None, &mut gone).await.unwrap(),
        Response::Text { .. }
    ));
    assert_eq!(task.mode(), ControlMode::DryRun);

    assert!(matches!(ts.handle(&make_mode_req("drive"), None, None, &mut gone).await.unwrap(), Response::Text { .. }));
    assert_eq!(task.mode(), ControlMode::Drive);

    // Agent's next action is refused with `look_first` until it observes the screen again!
    let err = admit(&ts, &tap, Some(&token)).await.err().expect("DryRun->Drive must enforce must_look_first");
    assert!(matches!(err, Response::Error { .. }));
    // And human tap is now blocked again in Drive mode (must take over first).
    assert!(admit(&ts, &tap, None).await.is_err(), "human tap must be blocked again in Drive mode");

    // Once agent observes, action is admitted again.
    task.observed();
    let _p = admit_permit(admit(&ts, &tap, Some(&token)).await.unwrap().0);

    // 6. Finish, flush, reload from disk, and verify replay + offline HTML report.
    task.end(End::Completed, "done");
    ts.flush();

    let reloaded = Tasks::load(Some(dir.path().to_path_buf()));
    assert_eq!(reloaded.infos()[0].mode, ControlMode::Drive);

    let log_path = dir.path().join(format!("{}.jsonl", task.id()));
    // M11 + Must-Fix 6: raw on-disk JSONL (before any replay-time secondary redaction) MUST ALREADY scrub OTP codes
    // from BOTH `annotate` events and `step` events (`iphone_annotate` and nested `iphone_batch` `when` branches)!
    let raw_jsonl = std::fs::read_to_string(&log_path).unwrap();
    assert!(raw_jsonl.contains("\"event\":\"annotate\""), "{raw_jsonl}");
    assert!(raw_jsonl.contains("\"tool\":\"iphone_annotate\""), "{raw_jsonl}");
    assert!(
        !raw_jsonl.contains("482910"),
        "raw on-disk JSONL must never retain plaintext OTP in annotate or step events: {raw_jsonl}"
    );

    let rep = crate::replay::TaskReplayReport::from_jsonl_file(&log_path).unwrap();
    assert_eq!(rep.task.mode, ControlMode::Drive);
    assert_eq!(rep.stats.dry_run_steps, 1);
    assert_eq!(rep.stats.annotations_count, 1);
    assert!(rep.steps.iter().any(|s| s.id == dry_step && s.dry_run && s.gesture.is_none()));
    assert!(
        rep.timeline.iter().any(|i| matches!(i, crate::replay::TimelineItem::Mode { mode: ControlMode::Drive, .. }))
    );

    // Even unredacted `--raw` HTML export must not contain the OTP because it was scrubbed at ingestion time!
    let raw_html = crate::report::render_html(&rep, false);
    assert!(!raw_html.contains("482910"), "raw HTML must not contain OTP scrubbed at write time");

    let text = rep.redacted().render_text();
    assert!(text.contains("[DRY-RUN]"), "{text}");
    assert!(!text.contains("482910"), "OTP must be redacted in annotation replay: {text}");

    let html = crate::report::render_html(&rep, true);
    assert!(!html.contains("<script"), "HTML report must contain zero <script>");
    assert!(!html.contains("<b>验证码"), "HTML report must escape raw tags");
    assert!(!html.contains("482910"), "HTML report must redact OTP from annotations");
    assert!(html.contains("pill-dryrun"), "HTML report must render dry-run badge");
    assert!(html.contains("ev-ann"), "HTML report must render annotation event");
    assert!(html.contains("ev-mode"), "HTML report must render mode switch event");
}

#[tokio::test]
async fn fill_secret_task_classifications_and_witness_gate() {
    let req = Request::FillSecret {
        handle: format!("{}{}DEMO", ictl_protocol::SECRET_HANDLE_SCHEME, ictl_protocol::env::SECRET_ENV_PREFIX),
        submit: false,
    };
    assert!(!observes(&req), "FillSecret must NOT clear must_look_first");
    assert_eq!(scope_check(&req), Some(Check::Foreground));
    assert_eq!(privacy_check(&req), Some(PrivacyCheck::Foreground));
    assert_eq!(sensitive_check(&req), Some(SensitiveCheck::SecretFill));

    let ts = Arc::new(Tasks::load(None));
    let (task, token) = ts.open("secret-gate", "claude", Some(PHONE), Vec::new(), None).unwrap();

    // AI task with privacy_guard=true MUST enter CheckSecretFill even when privacy_exempt=true.
    let actor_permit = admit_permit(admit(&ts, &req, Some(&token)).await.unwrap().0);
    assert!(matches!(actor_permit.sensitive_gate(&req, false, true, true), SensitiveGate::CheckSecretFill(_)));
    assert!(matches!(actor_permit.sensitive_gate(&req, true, false, false), SensitiveGate::Exempt(_)));

    // Non-task standalone MCP (`Free`) and human takeover (`Supervisor`) are exempt from task confirmation
    // (protected apps are still blocked via PrivacyCheck::Foreground).
    let free = TaskPermit::test_free();
    assert!(matches!(free.sensitive_gate(&req, true, true, false), SensitiveGate::Exempt(_)));
    assert!(matches!(
        free.privacy_gate(&req, &PrivacyPolicy::default(), false),
        PrivacyGate::Check { check: PrivacyCheck::Foreground, .. }
    ));

    task.end(End::Completed, "done");
}

#[tokio::test]
async fn fill_secret_invalid_handle_and_unknown_args_never_leak_to_sse_jsonl_replay_or_raw_html() {
    let dir = tempfile::tempdir_in(ictl_fs::tmp_root()).unwrap();
    let ts = Arc::new(Tasks::load(Some(dir.path().to_path_buf())));
    let (task, token) = ts.open("secret-scrub-audit", "claude", Some(PHONE), Vec::new(), None).unwrap();
    let mut sub = task.subscribe().await;
    let valid_handle =
        format!("{}{}VALID_PW", ictl_protocol::SECRET_HANDLE_SCHEME, ictl_protocol::env::SECRET_ENV_PREFIX);
    let mut gone = None;

    // 1. Direct `TaskStep` with raw password in `handle` and unknown `password` key (single step).
    let step1 = Request::TaskStep {
        tool: "iphone_fill_secret".into(),
        args: serde_json::json!({
            "handle": "RawSingleHandlePw!111",
            "password": "RawSingleExtraPw!222",
            "submit": false
        }),
        steer: true,
    };
    assert!(matches!(ts.handle(&step1, Some(&token), None, &mut gone).await.unwrap(), Response::Text { .. }));

    // 2. Direct `TaskStep` with `env://RawPrefixedPw!333` + valid handle with unknown `text` key inside nested
    //    `iphone_batch` `when` (`then_steps` and `else_steps`).
    let step2 = Request::TaskStep {
        tool: "iphone_batch".into(),
        args: serde_json::json!({
            "steps": [
                {
                    "tool": "when",
                    "text": "Sign In",
                    "then_steps": [
                        {
                            "tool": "iphone_fill_secret",
                            "handle": "env://RawBatchThenPw!333",
                            "password": "RawBatchThenExtra!444"
                        }
                    ],
                    "else_steps": [
                        {
                            "tool": "when",
                            "text": "Fallback",
                            "then_steps": [
                                {
                                    "tool": "iphone_fill_secret",
                                    "handle": valid_handle,
                                    "text": "RawBatchElseExtra!555"
                                }
                            ]
                        }
                    ]
                }
            ]
        }),
        steer: true,
    };
    assert!(matches!(ts.handle(&step2, Some(&token), None, &mut gone).await.unwrap(), Response::Text { .. }));

    // 3. `auto_step` with an invalid `Request::FillSecret` handle (defense-in-depth even if a raw client skipped preflight).
    let bad_req = Request::FillSecret { handle: "RawAutoStepPw!666".into(), submit: true };
    let auto_id = ts.auto_step(&task, &bad_req);
    ts.auto_step_done(&task, auto_id, &Response::error("invalid handle"), 5);

    // 4. Verify live SSE `step` events never broadcast any hallucinated plaintext.
    let mut sse_events = Vec::new();
    while let Ok((_, ev)) = sub.rx.try_recv() {
        sse_events.push(serde_json::to_string(&ev).unwrap());
    }
    let sse_joined = sse_events.join("\n");
    assert!(sse_joined.contains(ictl_protocol::INVALID_SECRET_HANDLE_PLACEHOLDER), "{sse_joined}");
    assert!(sse_joined.contains(&valid_handle), "{sse_joined}");

    task.end(End::Completed, "done");
    ts.flush();

    let log_path = dir.path().join(format!("{}.jsonl", task.id()));
    let raw_jsonl = std::fs::read_to_string(&log_path).unwrap();
    let rep = crate::replay::TaskReplayReport::from_jsonl_file(&log_path).unwrap();
    let replay_text = rep.redacted().render_text();
    let raw_html = crate::report::render_html(&rep, false);
    let redacted_html = crate::report::render_html(&rep, true);

    let forbidden = [
        "RawSingleHandlePw!111",
        "RawSingleExtraPw!222",
        "RawBatchThenPw!333",
        "RawBatchThenExtra!444",
        "RawBatchElseExtra!555",
        "RawAutoStepPw!666",
    ];
    for leak in forbidden {
        assert!(!sse_joined.contains(leak), "SSE step event leaked {leak}: {sse_joined}");
        assert!(!raw_jsonl.contains(leak), "on-disk JSONL leaked {leak}: {raw_jsonl}");
        assert!(!replay_text.contains(leak), "replay text leaked {leak}: {replay_text}");
        assert!(!raw_html.contains(leak), "export --raw HTML leaked {leak}");
        assert!(!redacted_html.contains(leak), "redacted HTML leaked {leak}");
    }
    assert!(raw_jsonl.contains(ictl_protocol::INVALID_SECRET_HANDLE_PLACEHOLDER), "{raw_jsonl}");
    assert!(raw_jsonl.contains(&valid_handle), "{raw_jsonl}");
}
