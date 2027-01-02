//! Single-task lifecycle: event emission, steps, thoughts, user confirmations, and control actions.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use ictl_protocol::{
    AnnotationSpec, AnnotationStyle, ControlMode, Request, Response, StepTimingsMs, TaskEvent, TaskInfo,
};

use super::store::{PendingLine, encode_line, read_events_prefix};
use super::{
    Asked, End, Status, StepTimingDelta, Subscription, Task, TaskState, cancelled, ended_message, now_ms, refuse,
};

/// A thought sent this soon after a step started belongs to that step (it comes from the agent's output, which
/// reaches its opener slightly after the tool call reached the daemon)
const LATE_THOUGHT: Duration = Duration::from_secs(2);
/// Lines of a step's result kept for the page
const RESULT_LINES: usize = 6;

impl Task {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn udid(&self) -> &str {
        &self.udid
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, TaskState> {
        self.st.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn info(&self) -> TaskInfo {
        let st = self.lock();
        TaskInfo {
            id: self.id.clone(),
            title: self.title.clone(),
            owner: self.owner.clone(),
            udid: self.udid.clone(),
            state: st.status.name().into(),
            started: self.started,
            ended: st.ended,
            steps: st.next_step - 1,
            apps: st.scope.clone(),
            mode: st.mode,
        }
    }

    /// Current progressive safety control mode of this task (`Drive` / `DryRun` / `Guide` / `ReadOnly`).
    pub fn mode(&self) -> ControlMode {
        self.lock().mode
    }

    /// Marks an in-flight step as having run in `dry_run` rehearsal mode so its closing `"step"` event records
    /// `"dry_run": true` and suppresses any misleading real-execution gesture marker.
    pub fn mark_step_dry_run(&self, step: u64) {
        let mut st = self.lock();
        if st.in_flight.contains(&step) {
            st.dry_run_steps.insert(step);
        }
    }

    /// Records a viewer overlay annotation (`iphone_annotate` or `dry_run` rehearsal) into this task's JSONL log,
    /// scrubbing any sensitive patterns (e.g. OTP codes, paths, emails) from `label` via `redact_diagnostics`.
    pub fn record_annotate(&self, spec: &AnnotationSpec, style: AnnotationStyle) {
        let mut st = self.lock();
        let mut d = json!({
            "style": style.as_str(),
            "kind": spec.kind.as_str(),
            "ttl_ms": spec.clamped_ttl_ms(),
        });
        if let Some(x) = spec.x {
            d["x"] = json!(x);
        }
        if let Some(y) = spec.y {
            d["y"] = json!(y);
        }
        if let Some(w) = spec.width {
            d["width"] = json!(w);
        }
        if let Some(h) = spec.height {
            d["height"] = json!(h);
        }
        if let Some(x2) = spec.x2 {
            d["x2"] = json!(x2);
        }
        if let Some(y2) = spec.y2 {
            d["y2"] = json!(y2);
        }
        if let Some(label) = spec.label.as_deref() {
            let redacted = ictl_ui::redact::redact_diagnostics(label).0;
            d["label"] = json!(redacted);
        }
        self.emit(&mut st, "annotate", d);
    }

    pub fn is_active(&self) -> bool {
        self.lock().status.active()
    }

    /// Accumulates sub-millisecond daemon stage timings for an in-flight step (`2A-1`).
    ///
    /// Ignores empty deltas and step IDs that are not currently in flight so stale or malformed `task_step` metadata
    /// can never cause unbounded memory growth.
    pub fn record_step_timing(&self, step: u64, delta: StepTimingDelta) {
        if delta.is_empty() {
            return;
        }
        let mut st = self.lock();
        if !st.in_flight.contains(&step) {
            return;
        }
        st.step_timings.entry(step).or_default().merge(delta);
    }

    fn persist_line(&self, st: &mut TaskState, seq: u64, e: TaskEvent, line: String) {
        let line_bytes = line.len() as u64;
        if let Some(f) = self.file.as_deref() {
            if !st.evicted {
                let generation = self.writer.as_deref().map_or(0, |w| w.current_generation());
                st.unflushed.push_back(PendingLine { seq, event: e, line, generation });
                st.stored_events += 1;
                st.stored_bytes = st.stored_bytes.saturating_add(line_bytes);
                if !st.writer_queued
                    && !st.writer_retry
                    && let Some(w) = self.writer.as_deref()
                {
                    let min_generation = st.unflushed.front().map_or(generation, |p| p.generation);
                    st.writer_queued = true;
                    if !w.schedule(std::sync::Arc::downgrade(&self.st), f.to_owned(), min_generation) {
                        st.writer_queued = false;
                    }
                }
            }
        } else {
            st.log.push((seq, e));
            st.stored_events += 1;
            st.stored_bytes = st.stored_bytes.saturating_add(line_bytes);
        }
    }

    pub(super) fn emit(&self, st: &mut TaskState, name: &str, data: Value) {
        // `done` is the last event: readers stop at it (the page, `task events`), and a log replayed later ends there
        if !st.status.active() && name != "done" {
            return;
        }
        let e = TaskEvent { event: name.into(), data };
        // `task` (header) and `done` (terminal outcome) are always persisted even after hitting the cap so restart
        // recovery never misclassifies a finished task as `interrupted` and lagged followers always receive `done`.
        let essential = matches!(name, "task" | "done");
        if !essential && st.capped {
            st.next_seq += 1;
            let _ = self.tx.send((st.next_seq, e));
            return;
        }
        let seq = st.next_seq + 1;
        let line = encode_line(seq, &e);
        let line_bytes = line.len() as u64;
        let over_events = st.stored_events >= st.max_events;
        let over_bytes = st.stored_bytes.saturating_add(line_bytes) > st.max_bytes;
        if !essential && (over_events || over_bytes) {
            st.capped = true;
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "任务 {} 日志达到上限（{} 条 / {} 字节），后续普通事件不再落盘（保留终态 done）",
                    "Task {} log reached its limit ({} events / {} bytes); skipping further ordinary events on disk (done is still kept)",
                    self.id,
                    st.max_events,
                    st.max_bytes
                )
            );
            // Persist a single mandatory marker on the transition so crash recovery and replay never lose the
            // capped state even when the byte cap tripped with `stored_bytes < max_bytes`.
            st.next_seq += 1;
            let cap_seq = st.next_seq;
            let reason = if over_events { "events" } else { "bytes" };
            let cap_ev = TaskEvent { event: "capped".into(), data: json!({"reason": reason}) };
            let cap_line = encode_line(cap_seq, &cap_ev);
            self.persist_line(st, cap_seq, cap_ev.clone(), cap_line);
            let _ = self.tx.send((cap_seq, cap_ev));
            st.next_seq += 1;
            let _ = self.tx.send((st.next_seq, e));
            return;
        }
        st.next_seq = seq;
        self.persist_line(st, seq, e.clone(), line);
        let _ = self.tx.send((seq, e));
    }

    /// Marks this task evicted past [`super::KEEP`] so no late write can recreate its deleted log file.
    pub(super) fn evict(&self) {
        let mut st = self.lock();
        st.evicted = true;
        st.unflushed.clear();
        st.writer_retry = false;
    }

    fn set_status(&self, st: &mut TaskState, s: Status) {
        if st.status != s && st.status.active() {
            st.status = s;
            if s.active() {
                self.emit(st, "state", json!({"state": s.name()}));
            }
            self.changed.notify_waiters();
            #[cfg(test)]
            self.test_sync.notify.notify_waiters();
        }
    }

    /// Takes a consistent snapshot of the task's stored history and its live broadcast receiver without holding the
    /// task mutex during disk reads: waits briefly for queued background writes to flush (without blocking the runtime),
    /// then subscribes to `tx` under the lock and stitches any flushed disk prefix with un-flushed / in-memory events.
    pub async fn subscribe(&self) -> Subscription {
        if let Some(w) = self.writer.as_deref() {
            let needs_flush = !self.lock().unflushed.is_empty();
            if needs_flush {
                w.flush_async(Duration::from_secs(2)).await;
            }
        }
        enum Source {
            File { path: PathBuf, len: u64 },
            Hybrid { path: Option<PathBuf>, prefix_len: u64, tail: Vec<(u64, TaskEvent)> },
        }
        let (source, snap_seq, rx, ended, snapshot) = {
            let mut st = self.lock();
            let rx = self.tx.subscribe();
            let ended = !st.status.active();
            let source = match self.file.as_deref() {
                Some(f) if st.unflushed.is_empty() => Source::File { path: f.to_owned(), len: st.flushed_bytes },
                Some(f) => Source::Hybrid {
                    path: Some(f.to_owned()),
                    prefix_len: st.flushed_bytes,
                    tail: st.unflushed.iter().map(|p| (p.seq, p.event.clone())).collect(),
                },
                None => Source::Hybrid { path: None, prefix_len: 0, tail: st.log.clone() },
            };
            let snapshot = st.live_snapshot();
            let snap_seq = st.next_seq;
            (source, snap_seq, rx, ended, snapshot)
        };
        let mut events = match source {
            Source::Hybrid { prefix_len: 0, tail, .. } | Source::Hybrid { path: None, tail, .. } => tail,
            Source::Hybrid { path: Some(path), prefix_len, tail } => {
                let mut prefix = tokio::task::spawn_blocking(move || read_events_prefix(&path, prefix_len))
                    .await
                    .unwrap_or_default();
                prefix.extend(tail);
                prefix
            }
            Source::File { len: 0, .. } => Vec::new(),
            Source::File { path, len } => {
                tokio::task::spawn_blocking(move || read_events_prefix(&path, len)).await.unwrap_or_default()
            }
        };
        // what the log no longer holds (past the cap) goes on top of it, with the highest sequence numbers
        events.extend(snapshot);
        Subscription { events, snap_seq, rx, ended }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_log_limits(&self, max_events: usize, max_bytes: u64) {
        let mut st = self.lock();
        st.max_events = max_events;
        st.max_bytes = max_bytes;
    }

    /// Ends the task unless it already ended. Returns whether it did
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn end(&self, end: End, summary: &str) -> bool {
        self.end_inner(end, summary)
    }

    pub(crate) fn end_inner(&self, end: End, summary: &str) -> bool {
        let mut st = self.lock();
        if !st.status.active() {
            return false;
        }
        // the steps under way end with the task, said before `done` (nothing is written after it)
        st.last = None;
        // the question a standalone `iphone_confirm` waits on: the user's wait, as it is when they answer it
        let waiting_confirm = st.confirm.as_ref().map(|(waiting, _)| *waiting);
        for id in std::mem::take(&mut st.in_flight) {
            let elapsed =
                st.step_started.remove(&id).map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX));
            let delta = st.step_timings.remove(&id);
            let nested = st.nested_steps.remove(&id);
            let mut d = json!({"id": id, "status": "stopped"});
            if let Some(ms) = elapsed {
                d["ms"] = json!(ms);
            }
            if !nested && (delta.is_some() || elapsed.is_some()) {
                let mut delta = delta.unwrap_or_default();
                if waiting_confirm == Some(id) {
                    let waited = Duration::from_millis(elapsed.unwrap_or(0));
                    delta.admit = delta.admit.max(waited);
                    delta.human_wait = delta.human_wait.max(waited);
                }
                let timings = delta.to_ms(elapsed.unwrap_or(0));
                d["timings_ms"] = serde_json::to_value(timings).expect("StepTimingsMs serializes");
            }
            self.emit(&mut st, "step", d);
        }
        st.step_timings.clear();
        st.step_started.clear();
        st.nested_steps.clear();
        st.dry_run_steps.clear();
        // and what the user said that the agent never got
        for (id, _) in std::mem::take(&mut st.said) {
            self.emit(&mut st, "note", json!({"id": id, "status": "undelivered"}));
        }
        let ended = now_ms();
        st.status = Status::Ended(end);
        st.ended = Some(ended);
        if let Some((_, tx)) = st.confirm.take() {
            let _ = tx.send(false);
        }
        st.question = None;
        let ok = end == End::Completed;
        let stopped = matches!(end, End::Cancelled | End::Rejected);
        let mut done = json!({"ok": ok, "stopped": stopped, "outcome": end.name(), "summary": summary, "ended": ended});
        if st.capped {
            // ordinary events were dropped from the log: whoever reads it must know it is incomplete
            done["capped"] = json!(true);
        }
        self.emit(&mut st, "done", done);
        self.changed.notify_waiters();
        true
    }

    /// The opener's lease went away
    pub fn abandon(&self) {
        self.end_inner(
            End::Abandoned,
            ictl_l10n::tr!(
                "开这个任务的程序断开了，任务中断。已经做完的操作不会撤销。",
                "The program that opened this task went away, so the task was interrupted. What was already done isn't undone."
            ),
        );
    }

    /// The task's display title (safe to carry in system notifications without action details or PII).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The agent saw the screen (an observation that succeeded): it may act again (`TaskState::recheck`)
    pub fn observed(&self) {
        self.lock().recheck = false;
    }

    /// System-initiated pause (for example `call_guard` detecting an incoming or active phone call).
    /// Atomically transitions `Running -> Paused` (strictly idempotent no-op returning `false` in any other state),
    /// marks `recheck = true` so the agent re-observes the screen after resuming, and emits both `"state"` (updating
    /// the live Web Viewer UI and waking waiters) and `"control"` (`{"action": "pause", "by": by}`) for JSONL replay
    /// and HTML audit reports.
    pub fn pause_by_system(&self, by: &str) -> bool {
        let mut st = self.lock();
        if st.status != Status::Running {
            return false;
        }
        st.recheck = true;
        self.set_status(&mut st, Status::Paused);
        self.emit(&mut st, "control", json!({"action": "pause", "by": by}));
        true
    }

    /// Current control state for off-lock wait loops ([`ictl_protocol::Request::WaitAuth`]), read under a single lock.
    pub fn wait_state(&self) -> super::TaskWaitState {
        let st = self.lock();
        match st.status {
            Status::Running if !st.said.is_empty() => super::TaskWaitState::Said,
            Status::Running => super::TaskWaitState::Running,
            Status::Paused | Status::Takeover | Status::Waiting => super::TaskWaitState::Held,
            Status::Ended(_) => super::TaskWaitState::Ended,
        }
    }

    /// Returns a future woken whenever task status changes or a user `say` note arrives.
    /// Pin and call `.enable()` before inspecting [`Self::wait_state`] to guarantee no lost wakeups.
    pub fn change_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// Holds until the task runs; `Err` when it ended or the caller went away
    pub async fn wait_running(&self, gone: &mut Option<oneshot::Receiver<()>>) -> Result<bool, Response> {
        let mut waited = false;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.lock().status {
                Status::Running => return Ok(waited),
                Status::Ended(_) => return Err(refuse(ended_message())),
                _ => {}
            }
            waited = true;
            #[cfg(test)]
            let _parked = self.test_sync.enter_park();
            match gone {
                Some(g) => tokio::select! {
                    () = &mut notified => {}
                    _ = g => return Err(cancelled()),
                },
                None => notified.await,
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_parked(&self, min_waiters: usize, after_seq: u64) -> u64 {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.test_sync.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(seq) = self.test_sync.parked_since(min_waiters, after_seq) {
                    return seq;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for task waiter to park")
    }

    #[cfg(test)]
    pub(crate) async fn wait_waiting(&self, after_step: u64) -> u64 {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.test_sync.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let st = self.lock();
                    if st.status == Status::Waiting
                        && let Some((step, _)) = st.confirm
                        && step > after_step
                    {
                        return step;
                    }
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for task confirmation step")
    }

    pub(super) fn thought(&self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let mut st = self.lock();
        match st.last {
            // arrived just after its step reached the daemon
            Some((id, at, true, false)) if at.elapsed() < LATE_THOUGHT => {
                st.last = Some((id, at, true, true));
                self.emit(&mut st, "step", json!({"id": id, "thought": text}));
            }
            _ => st.thought = Some(text.to_owned()),
        }
    }

    pub(super) fn begin_step(
        &self,
        st: &mut TaskState,
        tool: &str,
        args: &Value,
        gesture: Option<Value>,
        status: &str,
        parent_step: Option<u64>,
    ) -> u64 {
        let id = st.next_step;
        st.next_step += 1;
        let thought = st.thought.take();
        let now = Instant::now();
        st.last = Some((id, now, true, thought.is_some()));
        st.in_flight.push(id);
        st.step_started.insert(id, now);
        if parent_step.is_some() {
            st.nested_steps.insert(id);
        }
        let args = scrub_step_args(tool, args);
        let mut d = json!({"id": id, "tool": tool, "args": args, "status": status});
        if let Some(t) = thought {
            d["thought"] = t.into();
        }
        if let Some(g) = gesture {
            d["gesture"] = g;
        }
        if let Some(parent) = parent_step {
            d["parent_step"] = json!(parent);
        }
        self.emit(st, "step", d);
        id
    }

    /// A tool call starts: waits while the task isn't running, then records it. What the user said meanwhile (`say`)
    /// refuses a tool that acts, in the refusal; a tool that only looks goes ahead with it when the client shows it
    /// (`steer`), else it waits for the next one that acts
    pub(super) async fn step(
        &self,
        tool: &str,
        args: &Value,
        steer: bool,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Response {
        let mut wait_dur = Duration::ZERO;
        let mut st = loop {
            let t_wait = Instant::now();
            let waited = match self.wait_running(gone).await {
                Ok(w) => w,
                Err(r) => return r,
            };
            if waited {
                wait_dur = wait_dur.saturating_add(t_wait.elapsed());
            }
            let st = self.lock();
            match st.status {
                Status::Running => break st,
                Status::Ended(_) => return refuse(ended_message()),
                // paused or taken over between the wake-up and the lock: wait again
                _ => continue,
            }
        };
        let looks = super::tool_looks(tool);
        // the answer goes to a caller still there: the user's messages are taken only for it
        if !st.said.is_empty() && left(gone) {
            return cancelled();
        }
        if !looks && let Some(r) = self.refuse_with_said(&mut st) {
            return r;
        }
        let initial_gesture = st.mode.is_drive().then(|| gesture(tool, args, "")).flatten();
        let id = self.begin_step(&mut st, tool, args, initial_gesture, "running", None);
        if !wait_dur.is_zero() {
            st.step_timings.entry(id).or_default().merge(StepTimingDelta {
                admit: wait_dur,
                human_wait: wait_dur,
                ..Default::default()
            });
        }
        if tool == "iphone_tap_element" {
            st.taps_by_text.push(id);
        }
        let said = if looks && steer { self.take_said(&mut st, Some(id), "attached") } else { Vec::new() };
        Response::text(ictl_protocol::TaskStepGo { step: id, said }.text())
    }

    /// [`super::Still::Said`]: the refusal with the user's messages, taken now for the answer the caller returns.
    /// `None` when there is nothing to take any more (taken by another request, or the task was paused meanwhile):
    /// the caller checks again
    pub fn said_refusal(&self, gone: &mut Option<oneshot::Receiver<()>>) -> Option<Response> {
        let mut st = self.lock();
        if st.status != Status::Running || st.said.is_empty() {
            return None;
        }
        if left(gone) {
            return Some(cancelled());
        }
        self.refuse_with_said(&mut st)
    }

    /// [`ictl_protocol::Request::TaskStepDone`] with `steer`: the user's messages that came while step `step`'s tool
    /// ran, taken to go back with its result (logged as attached to it). Only while the task runs (paused or taken
    /// over meanwhile, they wait for the next step) and for a caller still there
    pub(super) fn said_with_result(&self, step: u64, gone: &mut Option<oneshot::Receiver<()>>) -> Vec<String> {
        let mut st = self.lock();
        if st.status != Status::Running || st.said.is_empty() || left(gone) {
            return Vec::new();
        }
        self.take_said(&mut st, Some(step), "attached")
    }

    /// The user's messages waiting for the agent, now given to it: logged as delivered (`how`: `attached` to a step's
    /// result, or `refused` with an action)
    fn take_said(&self, st: &mut TaskState, step: Option<u64>, how: &str) -> Vec<String> {
        let said = std::mem::take(&mut st.said);
        for (id, _) in &said {
            let mut d = json!({"id": id, "status": "delivered", "how": how});
            if let Some(s) = step {
                d["step"] = json!(s);
            }
            self.emit(st, "note", d);
        }
        said.into_iter().map(|(_, t)| t).collect()
    }

    /// An action of the task while the user's messages wait: refused, with them, before it does anything, so that a
    /// correction ("not this account") comes before the action it is about. `None` when there are none
    pub(super) fn refuse_with_said(&self, st: &mut TaskState) -> Option<Response> {
        if st.said.is_empty() {
            return None;
        }
        let said = self.take_said(st, None, "refused");
        // what the agent said about the action it won't do now doesn't go with its next step
        st.thought = None;
        let head = ictl_l10n::tr!(
            "这一步没有执行：用户在任务进行中补充了指令。先按用户的话调整计划，需要时重新看一下屏幕，再决定下一步：",
            "This step wasn't done: the user added instructions while the task was running. Adjust your plan to them first, look at the screen again if needed, then decide the next step:"
        );
        Some(refuse(&format!("{head}\n{}", numbered(&said))))
    }

    /// A step's result
    pub(super) fn step_done(&self, id: u64, ok: bool, ms: u64, text: &str, gesture_now: Option<Value>) {
        let mut st = self.lock();
        if let Some((last, at, _, th)) = st.last
            && last == id
        {
            st.last = Some((last, at, false, th));
        }
        st.in_flight.retain(|&s| s != id);
        st.step_started.remove(&id);
        st.nested_steps.remove(&id);
        let dry_run = st.dry_run_steps.remove(&id);
        let timings_ms = st.step_timings.remove(&id).unwrap_or_default().to_ms(ms);
        // the user said no to going outside the scope: that's a choice, not something that went wrong
        let declined = st.declined.iter().position(|&s| s == id).map(|i| st.declined.swap_remove(i)).is_some();
        let status = match (ok, declined) {
            (true, _) => "ok",
            (false, true) => "rejected",
            (false, false) => "error",
        };
        let mut d = json!({
            "id": id,
            "status": status,
            "ms": ms,
            "result": first_lines(text),
            "timings_ms": timings_ms,
        });
        if dry_run {
            d["dry_run"] = json!(true);
        }
        // where iphone_tap_element tapped is only known now, from its result (never for dry-run rehearsals)
        let by_text = st.taps_by_text.iter().position(|&s| s == id).map(|i| st.taps_by_text.swap_remove(i));
        let g = if dry_run || !st.mode.is_drive() {
            None
        } else {
            gesture_now.or_else(|| {
                (ok && by_text.is_some()).then(|| gesture("iphone_tap_element", &Value::Null, text)).flatten()
            })
        };
        if let Some(g) = g {
            d["gesture"] = g;
        }
        self.emit(&mut st, "step", d);
    }

    /// Shows a confirmation on the page and holds until the user answers, the task ends or the caller goes away.
    /// Asks only while the task runs, like a step: a pause or takeover holds the question (it doesn't replace the
    /// user's pause), and so does another question (one at a time, each answered on its own)
    pub(super) async fn ask_user(
        &self,
        action: &str,
        detail: &str,
        parent_step: Option<u64>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Asked {
        let ask_started = Instant::now();
        let (mut rx, id) = loop {
            if self.wait_running(gone).await.is_err() {
                return if self.lock().status.active() { Asked::Gone } else { Asked::Ended };
            }
            let mut st = self.lock();
            match st.status {
                Status::Running => {}
                Status::Ended(_) => return Asked::Ended,
                // paused, taken over or asked again between the wake-up and the lock: wait again
                _ => continue,
            }
            // the user said something since the agent decided to ask: the question may be out of date ("not that
            // item"), so it isn't asked; the agent gets the messages and adjusts first. Not a rejection
            if !st.said.is_empty() {
                if left(gone) {
                    return Asked::Gone;
                }
                if let Some(r) = self.refuse_with_said(&mut st) {
                    return Asked::Said(r);
                }
            }
            let args = json!({"action": action, "detail": detail});
            let id = self.begin_step(&mut st, "iphone_confirm", &args, None, "waiting", parent_step);
            let mut confirm_ev = json!({"step": id, "action": action, "detail": detail});
            if let Some(t) = self.confirm_timeout {
                confirm_ev["timeout_secs"] = json!(t.as_secs());
            }
            self.emit(&mut st, "confirm", confirm_ev.clone());
            let (tx, rx) = oneshot::channel();
            st.confirm = Some((id, tx));
            st.question = Some(confirm_ev);
            self.set_status(&mut st, Status::Waiting);
            break (rx, id);
        };
        let confirm_total_secs = self.confirm_timeout.map(|d| d.as_secs());
        let mut confirm_left = self.confirm_timeout;
        let mut notify_left = self.unanswered.as_ref().map(|_| super::UNANSWERED_AFTER);

        let outcome = loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let status = self.lock().status;
            if !status.active() {
                break WaitOutcome::Ended;
            }
            if status != Status::Waiting {
                // Takeover (or another active non-Waiting state): freeze countdowns and skip unanswered notifications.
                tokio::select! {
                    biased;
                    a = &mut rx => break WaitOutcome::Answered(a.ok()),
                    () = wait_gone(gone) => break WaitOutcome::Gone,
                    () = &mut notified => continue,
                }
            }
            let next_wake = min_opt(notify_left, confirm_left);
            let start = tokio::time::Instant::now();
            tokio::select! {
                biased;
                a = &mut rx => break WaitOutcome::Answered(a.ok()),
                () = wait_gone(gone) => break WaitOutcome::Gone,
                () = &mut notified => {
                    let elapsed = start.elapsed();
                    if let Some(left) = confirm_left.as_mut() {
                        *left = left.saturating_sub(elapsed);
                    }
                    if let Some(left) = notify_left.as_mut() {
                        *left = left.saturating_sub(elapsed);
                    }
                }
                () = sleep_opt(next_wake) => {
                    let elapsed = start.elapsed();
                    if let Some(left) = confirm_left.as_mut() {
                        *left = left.saturating_sub(elapsed);
                    }
                    if let Some(left) = notify_left.as_mut() {
                        *left = left.saturating_sub(elapsed);
                    }
                    // When confirm_timeout == UNANSWERED_AFTER (30 s), check timeout first so we never emit a
                    // stale "waiting for confirmation" push at the exact instant the prompt auto-denies.
                    if confirm_left == Some(Duration::ZERO) {
                        // Re-verify state, confirm slot, and `rx.try_recv()` inside one critical section to close
                        // races with human confirm, takeover, or task stop at the timeout boundary.
                        let mut st = self.lock();
                        if !st.status.active() {
                            return self.finish_ask(&mut st, id, parent_step, ask_started, WaitOutcome::Ended);
                        }
                        if let Ok(approved) = rx.try_recv() {
                            return self.finish_ask(
                                &mut st,
                                id,
                                parent_step,
                                ask_started,
                                WaitOutcome::Answered(Some(approved)),
                            );
                        }
                        if st.status != Status::Waiting {
                            // User took over just as the timer fired: do not time out; loop back to freeze.
                            continue;
                        }
                        if st.confirm.as_ref().is_some_and(|(w, _)| *w == id) {
                            st.confirm = None;
                            return self.finish_ask(
                                &mut st,
                                id,
                                parent_step,
                                ask_started,
                                WaitOutcome::TimedOut(confirm_total_secs.unwrap_or(0)),
                            );
                        }
                        return self.finish_ask(&mut st, id, parent_step, ask_started, WaitOutcome::Ended);
                    }
                    if notify_left == Some(Duration::ZERO) {
                        notify_left = None;
                        if let Some(tx) = &self.unanswered {
                            self.tell_unanswered(tx, id, action);
                        }
                    }
                }
            }
        };
        let mut st = self.lock();
        self.finish_ask(&mut st, id, parent_step, ask_started, outcome)
    }

    fn finish_ask(
        &self,
        st: &mut TaskState,
        id: u64,
        parent_step: Option<u64>,
        ask_started: Instant,
        outcome: WaitOutcome,
    ) -> Asked {
        st.last = None;
        st.in_flight.retain(|&s| s != id);
        st.step_started.remove(&id);
        st.step_timings.remove(&id);
        st.nested_steps.remove(&id);
        st.dry_run_steps.remove(&id);
        if st.question.as_ref().is_some_and(|q| q["step"].as_u64() == Some(id)) {
            st.question = None;
        }
        let ended = !st.status.active();
        let (asked, status, result) = match (outcome, ended) {
            (_, true) => (Asked::Ended, "stopped", ictl_l10n::tr!("任务已停止。", "The task was stopped.").to_owned()),
            (WaitOutcome::Gone | WaitOutcome::Answered(None), false) => {
                // nobody waits for the answer any more: take the question off the page
                if st.confirm.as_ref().is_some_and(|(waiting, _)| *waiting == id) {
                    st.confirm = None;
                }
                (
                    Asked::Gone,
                    "stopped",
                    ictl_l10n::tr!("调用方已取消，没有执行。", "The caller cancelled; not done.").to_owned(),
                )
            }
            (WaitOutcome::Answered(Some(true)), false) => {
                (Asked::Approved, "ok", ictl_l10n::tr!("你同意了，继续执行。", "You approved; carrying on.").to_owned())
            }
            (WaitOutcome::Answered(Some(false)), false) => (
                Asked::Rejected,
                "rejected",
                ictl_l10n::tr!("你拒绝了这一步，没有执行。", "You rejected this step; it wasn't done.").to_owned(),
            ),
            (WaitOutcome::TimedOut(secs), false) => {
                self.emit(st, "confirm_timeout", json!({"step": id, "after_secs": secs}));
                (
                    Asked::TimedOut(secs),
                    "rejected",
                    ictl_l10n::trf!(
                        "确认超时（{secs} 秒无人回复），已自动拒绝，没有执行。",
                        "Confirmation timed out after {secs} s with no answer; denied automatically and not executed."
                    ),
                )
            }
            (WaitOutcome::Ended, false) => {
                (Asked::Ended, "stopped", ictl_l10n::tr!("任务已停止。", "The task was stopped.").to_owned())
            }
        };
        let ms = u64::try_from(ask_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut d = json!({"id": id, "status": status, "ms": ms, "result": result});
        if let Some(parent) = parent_step {
            d["parent_step"] = json!(parent);
        } else {
            let timings = StepTimingsMs { admit: ms, human_wait: ms, total: ms, ..Default::default() };
            d["timings_ms"] = serde_json::to_value(timings).expect("StepTimingsMs serializes");
        }
        self.emit(st, "step", d);
        // only when no other waiter has put up its own question meanwhile
        if !ended && st.status == Status::Waiting && st.confirm.is_none() {
            self.set_status(st, Status::Running);
        }
        asked
    }

    /// Step `id`'s question is still up after [`super::UNANSWERED_AFTER`]: told unless the user is at it meanwhile
    /// (paused or took over: they are there, and the question waits for them on the page)
    fn tell_unanswered(&self, tx: &tokio::sync::mpsc::UnboundedSender<super::Unanswered>, id: u64, action: &str) {
        let st = self.lock();
        let asking = st.status == Status::Waiting && st.confirm.as_ref().is_some_and(|(step, _)| *step == id);
        drop(st);
        if asking {
            let _ = tx.send(super::Unanswered {
                task: self.id.clone(),
                title: self.title.clone(),
                step: id,
                action: action.to_owned(),
            });
        }
    }

    /// The agent asks before a sensitive action ([`ictl_protocol::Request::TaskConfirm`])
    pub(super) async fn confirm(
        &self,
        action: &str,
        detail: &str,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Response {
        let action = action.trim();
        if action.is_empty() {
            return refuse(ictl_l10n::tr!("action 不能为空", "action can't be empty"));
        }
        match self.ask_user(action, detail, None, gone).await {
            Asked::Approved => Response::text(ictl_l10n::tr!(
                "用户同意了，继续执行这一步。",
                "The user approved; go ahead with this step."
            )),
            Asked::Ended => refuse(ended_message()),
            Asked::Gone => cancelled(),
            Asked::Said(r) => r,
            Asked::Rejected => {
                self.lock().rejected = true;
                refuse(ictl_l10n::tr!(
                    "用户拒绝了这一步：不要执行，也不要换别的方式去做。停下来，说明没做这一步",
                    "The user rejected this step: don't do it, and don't do it another way. Stop and say it wasn't done"
                ))
            }
            // Fail-closed without setting `st.rejected`: the step is denied, while the task stays Running.
            Asked::TimedOut(secs) => refuse(&ictl_l10n::trf!(
                "确认超时（{secs} 秒无人回复），已自动拒绝这一步：不要执行该敏感操作，也不要自动重试。向用户说明或改用其他办法继续",
                "Confirmation timed out after {secs} s with no answer; this step was automatically denied: don't perform the sensitive action and don't retry automatically. Explain to the user or continue another way"
            )),
        }
    }

    pub(super) fn finish(&self, ok: bool, summary: &str) {
        let rejected = self.lock().rejected;
        let summary = summary.trim();
        let end = match (rejected, ok) {
            (true, _) => End::Rejected,
            (false, true) => End::Completed,
            (false, false) => End::Failed,
        };
        let fallback = match end {
            End::Rejected => {
                ictl_l10n::tr!(
                    "你拒绝了一步操作，任务在那里停下了。",
                    "You rejected a step, so the task stopped there."
                )
            }
            End::Completed => {
                ictl_l10n::tr!("任务结束了，agent 没有给出总结。", "The task ended without a summary from the agent.")
            }
            _ => ictl_l10n::tr!("任务没有完成。", "The task didn't finish."),
        };
        self.end_inner(end, if summary.is_empty() { fallback } else { summary });
    }

    /// The user's pause, resume and the like, for the daemon's own tests
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn control_as_user(&self, action: &str) -> Result<(), String> {
        self.control(action, None, false, None, None)
    }

    /// The user's dynamic control-mode switch, for tests.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn control_mode_as_user(&self, mode: ControlMode) -> Result<(), String> {
        self.control("mode", None, false, Some("test"), Some(mode.as_str()))
    }

    /// `by`: who asked, for the log (a `control` event after the change); `text`: `say`'s message or `mode`'s target
    pub(super) fn control(
        &self,
        action: &str,
        step: Option<u64>,
        approve: bool,
        by: Option<&str>,
        text: Option<&str>,
    ) -> Result<(), String> {
        let mut st = self.lock();
        if !st.status.active() {
            return Err(ictl_l10n::tr!("任务已经结束", "The task has ended").into());
        }
        let mut what = json!({"action": action});
        if let Some(by) = by.map(|b| b.trim().chars().take(80).collect::<String>()).filter(|b| !b.is_empty()) {
            what["by"] = json!(by);
        }
        if action == "say" {
            // whatever the task is doing: given with its next step, once it runs again
            return self.say(&mut st, text, what.get("by").cloned());
        }
        if action == "mode" {
            let Some(next) = text.and_then(ControlMode::parse) else {
                return Err(ictl_l10n::tr!(
                    "无效的控制模式：只支持 drive / dry_run / guide / read_only",
                    "Invalid control mode: expected one of drive, dry_run, guide, read_only"
                )
                .into());
            };
            let prev = st.mode;
            st.mode = next;
            // Closing the human-control safety loop (`2E`): whenever transitioning from a non-Drive mode (where the
            // human could directly touch the phone) back to Drive, force the agent to re-observe the screen first.
            if !prev.is_drive() && next.is_drive() {
                st.recheck = true;
            }
            what["mode"] = json!(next.as_str());
            if prev != next {
                what["from"] = json!(prev.as_str());
            }
            self.emit(&mut st, "mode", json!({"mode": next.as_str(), "from": prev.as_str()}));
            self.emit(&mut st, "control", what);
            self.changed.notify_waiters();
            return Ok(());
        }
        match (action, st.status) {
            ("pause", Status::Running) => self.set_status(&mut st, Status::Paused),
            ("resume", Status::Paused) => self.set_status(&mut st, Status::Running),
            // also while a step waits for the user: they may want to look or change something before answering; the
            // question stays, to be answered under takeover or after handing back
            ("takeover", Status::Running | Status::Paused | Status::Waiting) => {
                self.set_status(&mut st, Status::Takeover)
            }
            ("handback", Status::Takeover) => {
                st.recheck = true;
                let back = if st.confirm.is_some() { Status::Waiting } else { Status::Running };
                self.set_status(&mut st, back);
            }
            ("confirm", Status::Waiting | Status::Takeover) => match st.confirm.take() {
                Some((waiting, tx)) if step.is_none_or(|s| s == waiting) => {
                    what["step"] = json!(waiting);
                    what["approve"] = json!(approve);
                    st.question = None;
                    let _ = tx.send(approve);
                }
                other => {
                    st.confirm = other;
                    return Err(ictl_l10n::tr!(
                        "这一步已经不在等确认了",
                        "That step is no longer waiting for confirmation"
                    )
                    .into());
                }
            },
            ("stop", _) => {
                let n = st.next_step - 1;
                self.emit(&mut st, "control", what);
                drop(st);
                self.end_inner(
                    End::Cancelled,
                    &ictl_l10n::trf!(
                        "在第 {n} 步停下了。已经做完的操作不会撤销。",
                        "Stopped at step {n}. What was already done isn't undone."
                    ),
                );
                return Ok(());
            }
            (a, s) => return Err(ictl_l10n::trf!("现在（{}）不能{a}", "Can't {a} now ({})", s.name())),
        }
        self.emit(&mut st, "control", what);
        Ok(())
    }
}

impl Task {
    /// The user's message for the agent ([`Self::control`]'s `say`): kept until a step takes it, logged as a `note`
    fn say(&self, st: &mut TaskState, text: Option<&str>, by: Option<Value>) -> Result<(), String> {
        let text = text.map(str::trim).unwrap_or_default();
        if text.is_empty() {
            return Err(ictl_l10n::tr!("要说的话是空的", "The message is empty").into());
        }
        let max = ictl_protocol::MAX_SAY_CHARS;
        if text.chars().count() > max {
            return Err(ictl_l10n::trf!("一条最多 {max} 个字", "A message is at most {max} characters"));
        }
        if st.said.len() >= ictl_protocol::MAX_SAY_PENDING {
            return Err(ictl_l10n::trf!(
                "已经有 {} 条还没送到 AI：等它下一步拿走再发",
                "{} messages are already waiting for the AI: send more once it has taken them",
                st.said.len()
            ));
        }
        st.last_note += 1;
        let id = st.last_note;
        st.said.push((id, text.to_owned()));
        let mut d = json!({"id": id, "text": text, "status": "pending"});
        if let Some(by) = by {
            d["by"] = by;
        }
        self.emit(st, "note", d);
        self.changed.notify_waiters();
        Ok(())
    }
}

/// The caller of a request went away (`CallCtx::gone`)
pub(super) fn left(gone: &mut Option<oneshot::Receiver<()>>) -> bool {
    gone.as_mut().is_some_and(|g| g.try_recv().is_ok())
}

enum WaitOutcome {
    Answered(Option<bool>),
    Gone,
    Ended,
    TimedOut(u64),
}

async fn wait_gone(gone: &mut Option<oneshot::Receiver<()>>) {
    match gone {
        Some(g) => {
            let _ = g.await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn sleep_opt(d: Option<Duration>) {
    match d {
        Some(dur) => tokio::time::sleep(dur).await,
        None => std::future::pending::<()>().await,
    }
}

fn min_opt(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// The user's messages, one numbered line each (a message's own line breaks kept, indented)
fn numbered(said: &[String]) -> String {
    said.iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {}", i + 1, s.replace('\n', "\n   ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Where a step touches the screen, for the mark on the page: `{ kind, x, y, x2?, y2? }`.
/// For `iphone_tap_element` it comes from the result text (`… @(x,y) WxH`)
pub(super) fn gesture(tool: &str, args: &Value, result: &str) -> Option<Value> {
    let f = |k: &str| args.get(k).and_then(Value::as_f64);
    match tool {
        "iphone_tap" => Some(json!({"kind": "tap", "x": f("x")?, "y": f("y")?})),
        "iphone_long_press" => Some(json!({"kind": "long_press", "x": f("x")?, "y": f("y")?})),
        "iphone_swipe" => {
            Some(json!({"kind": "swipe", "x": f("from_x")?, "y": f("from_y")?, "x2": f("to_x")?, "y2": f("to_y")?}))
        }
        "iphone_pinch" => Some(json!({"kind": "pinch", "x": f("x")?, "y": f("y")?})),
        "iphone_tap_element" if !result.is_empty() => {
            let first = result.lines().next()?;
            let at = &first[first.find(" @(")? + 3..];
            let (x, rest) = at.split_once(',')?;
            let y = rest.split(')').next()?;
            Some(json!({"kind": "tap", "x": x.trim().parse::<f64>().ok()?, "y": y.trim().parse::<f64>().ok()?}))
        }
        _ => None,
    }
}

/// [`gesture`] for a request that no tool call announced
pub(super) fn request_gesture(req: &Request) -> Option<Value> {
    match req {
        Request::Tap { x, y, .. } => Some(json!({"kind": "tap", "x": x, "y": y})),
        Request::LongPress { x, y, .. } => Some(json!({"kind": "long_press", "x": x, "y": y})),
        Request::Swipe { from, to, .. } => {
            Some(json!({"kind": "swipe", "x": from.0, "y": from.1, "x2": to.0, "y2": to.1}))
        }
        Request::Pinch { x, y, .. } => Some(json!({"kind": "pinch", "x": x, "y": y})),
        _ => None,
    }
}

fn first_lines(text: &str) -> String {
    let mut out: Vec<&str> = text.lines().take(RESULT_LINES).collect();
    if text.lines().count() > RESULT_LINES {
        out.push("…");
    }
    out.join("\n")
}

fn scrub_annotate_obj(obj: &mut serde_json::Map<String, Value>) {
    if let Some(label) = obj.get("label").and_then(Value::as_str) {
        let redacted = ictl_ui::redact::redact_diagnostics(label).0;
        obj.insert("label".into(), Value::String(redacted));
    }
}

fn scrub_batch_steps(steps: &mut [Value], depth: usize) {
    if depth > 16 {
        return;
    }
    for step in steps {
        let Some(obj) = step.as_object_mut() else { continue };
        match obj.get("tool").and_then(Value::as_str) {
            Some("iphone_annotate" | "annotate") => scrub_annotate_obj(obj),
            Some("iphone_fill_secret" | "fill_secret") => ictl_protocol::scrub_fill_secret_args(obj, "••••••"),
            Some("when") => {
                for branch in ["then_steps", "else_steps"] {
                    if let Some(arr) = obj.get_mut(branch).and_then(Value::as_array_mut) {
                        scrub_batch_steps(arr, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Defense-in-depth scrubbing of sensitive text (e.g. OTP codes, paths, emails) inside annotation step arguments
/// and invalid/unknown arguments passed to `iphone_fill_secret` before persisting `"step"` events to disk or
/// broadcasting to viewers.
fn scrub_step_args(tool: &str, args: &Value) -> Value {
    let mut out = args.clone();
    match tool {
        "iphone_annotate" | "annotate" => {
            if let Some(obj) = out.as_object_mut() {
                scrub_annotate_obj(obj);
            }
        }
        "iphone_fill_secret" | "fill_secret" => {
            if let Some(obj) = out.as_object_mut() {
                ictl_protocol::scrub_fill_secret_args(obj, "••••••");
            }
        }
        "iphone_batch" => {
            if let Some(steps) = out.get_mut("steps").and_then(Value::as_array_mut) {
                scrub_batch_steps(steps, 1);
            }
        }
        _ => {}
    }
    out
}
