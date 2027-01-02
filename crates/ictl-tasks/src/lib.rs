//! Tasks: who may act on the phone while an AI task runs, enforced where the actions are carried out
//! (docs/task-control.md, D17).
//!
//! A task is opened on a connection that stays open ([`ictl_protocol::Request::TaskOpen`]); that connection is its
//! lease, and when it closes before the task ended the task is abandoned. The opener gets a token and hands it to
//! the agent (`IPHONE_CONTROL_TASK_TOKEN` for `iphone-control mcp`); every request with the token belongs to the task.
//!
//! While a task is active ([`Tasks::admit`]):
//! - its requests wait while it is paused, taken over or waiting for a confirmation, and only go to the device it was
//!   opened on; after the user handed control back, or someone else acted on the phone, an action is refused until
//!   the agent has looked at the screen again;
//! - requests without the token may look (screenshots, elements, status) but not act, unless the user has taken
//!   over; lifting a finger is always allowed, switching the device never is;
//! - a token of a task that ended, or that the daemon doesn't know, is refused for everything: the agent stops.
//!
//! Controlling a task (pause, resume, take over, hand back, answer a confirmation) is the user's
//! ([`Tasks::handle`]): refused with a task's token, and from the processes the opener starts as its agent
//! (`procs`). Stopping is always allowed: an agent may give up. Who controlled it goes into the log.
//!
//! Steps: a tool call announces itself (`Task::step`); the requests it makes carry the step number. An action
//! with the token but no step (a client that doesn't announce) becomes a step of its own, so nothing the task does
//! is missing from it. Every event goes to `tasks/<id>.jsonl` too; tasks that hadn't ended when the daemon stopped
//! are marked interrupted when it starts again.

mod privacy;
mod procs;
pub mod replay;
pub mod report;
mod scope;
mod sensitive;
mod store;
mod task;
#[cfg(test)]
mod tests;
mod url;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

use ictl_protocol::{Request, Response, StepTimingsMs, TaskEvent, TaskInfo, TouchPhase};

pub use privacy::{
    ApprovedPrivacy, CORE_PROTECTED_ALIASES, CORE_PROTECTED_PROCESSES, DEFAULT_PROTECTED_APPS, PendingPrivacy,
    PrivacyCheck, PrivacyDecision, PrivacyGate, PrivacyPermit, PrivacyPolicy, ProtectedCategory, ProtectedMatch,
    privacy_check,
};
pub use scope::{
    AlwaysGate, ApprovedPageEval, ApprovedSensitive, Check, DryRunPermit, ForegroundGate, GateStep, LaunchGate,
    PageEvalPermit, PendingAdmission, PendingPageEvalGate, PendingSecretFill, PendingSensitive, ScopeGate,
    SensitiveCheck, SensitiveGate, SensitivePermit, StandaloneTextInputGuard, Target, TaskQueueCheck, UrlGate,
    scope_check, sensitive_check,
};
pub use sensitive::{
    SecretFieldKind, SensitiveKind, SensitiveMatch, classify_secret_input_field, classify_sensitive_text,
    is_ignored_element_kind, is_keyboard_or_input_kind,
};
use store::{
    HeaderRead, MAX_LOG_BYTES, MAX_LOG_EVENTS, PendingLine, RestoreResult, TaskWriter, first_started,
    quarantine_corrupt, restore,
};
use task::request_gesture;
pub use url::{UrlSchemeClass, blocked_url_message, classify_url_scheme};

/// How long a task's question (`iphone_confirm`, going outside its scope) goes unanswered before the user is told
/// where they may not be watching the viewer ([`Tasks::unanswered`]): a user in front of the page answers sooner
pub const UNANSWERED_AFTER: Duration = Duration::from_secs(30);

/// Default fail-closed timeout for a task confirmation prompt (`IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS`): after 120 s
/// in `Status::Waiting` (countdown pauses during `Status::Takeover`), the step is automatically denied without
/// terminating the task.
pub const DEFAULT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(120);

/// Sub-millisecond stage accumulator for a single AI task step (`2A-1`).
///
/// Accumulated in `TaskState` across all daemon IPC requests sharing one `task_step` (for example `TapElement` +
/// `Settle` + `Screenshot`, or `iphone_batch`) and converted once to [`StepTimingsMs`] when the step closes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StepTimingDelta {
    /// Task admission, scope/privacy/sensitive gates, and pause/takeover/confirmation waits (includes `human_wait`).
    pub admit: Duration,
    /// Interactive human wait time (pause, takeover, or confirmation prompts).
    pub human_wait: Duration,
    /// Queue wait time acquiring daemon mutexes (`self.inner`, `self.web`, `self.install`).
    pub lock_wait: Duration,
    /// Device observation time (AX tree reads, screenshots, pre-dispatch security reads, alert checks, app lists).
    pub observe: Duration,
    /// Action execution time (HID/WDA actions, app lifecycle, install/uninstall, WebEval, logs).
    pub dispatch: Duration,
    /// UI settle wait time (`Request::Settle`).
    pub settle: Duration,
}

impl StepTimingDelta {
    /// Whether every stage duration is zero.
    pub fn is_empty(&self) -> bool {
        self.admit.is_zero()
            && self.human_wait.is_zero()
            && self.lock_wait.is_zero()
            && self.observe.is_zero()
            && self.dispatch.is_zero()
            && self.settle.is_zero()
    }

    /// Saturating in-place accumulation from `other`.
    pub fn merge(&mut self, other: Self) {
        self.admit = self.admit.saturating_add(other.admit);
        self.human_wait = self.human_wait.saturating_add(other.human_wait);
        self.lock_wait = self.lock_wait.saturating_add(other.lock_wait);
        self.observe = self.observe.saturating_add(other.observe);
        self.dispatch = self.dispatch.saturating_add(other.dispatch);
        self.settle = self.settle.saturating_add(other.settle);
    }

    /// Converts accumulated durations to [`StepTimingsMs`] once at step close, clamping `total` to
    /// `ms.max(stage_sum).max(human_wait)` so older MCP clients (which measure `ms` after `Task::step` pause waits)
    /// still produce consistent totals.
    pub fn to_ms(self, ms: u64) -> StepTimingsMs {
        let dur_ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let admit = dur_ms(self.admit);
        let human_wait = dur_ms(self.human_wait).min(admit);
        let lock_wait = dur_ms(self.lock_wait);
        let observe = dur_ms(self.observe);
        let dispatch = dur_ms(self.dispatch);
        let settle = dur_ms(self.settle);
        let mut out = StepTimingsMs { admit, human_wait, lock_wait, observe, dispatch, settle, total: ms };
        out.total = ms.max(out.stage_sum()).max(out.human_wait);
        out
    }
}

/// A question the user hasn't answered after [`UNANSWERED_AFTER`], while the task still waits for it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unanswered {
    pub task: String,
    pub title: String,
    pub step: u64,
    /// What the agent asks to do (`iphone_confirm`'s `action`, or going outside the task's scope); not its detail,
    /// which may quote what is about to be sent
    pub action: String,
}

/// Why opening a new task was refused ([`Tasks::open`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskError {
    #[error("{}", ictl_l10n::tr!("任务要有标题", "A task needs a title"))]
    EmptyTitle,
    #[error(
        "{}",
        ictl_l10n::tr!(
            "现在没有在控制的设备，开不了任务",
            "No device is being controlled, so a task can't be opened"
        )
    )]
    NoControlledDevice,
    #[error(
        "{}",
        ictl_l10n::trf!(
            "已经有一个任务在执行（{id}，{title}）：等它结束或先停止它",
            "A task is already running ({id}, {title}): wait for it to end or stop it first"
        )
    )]
    AlreadyRunning { id: String, title: String },
}

/// Task logs kept on disk, and the tasks listed (their events are read from the logs, see `TaskState::on_disk`)
const KEEP: usize = 50;

#[cfg(any(test, feature = "test-hooks"))]
pub use end_kind::End;
#[cfg(not(any(test, feature = "test-hooks")))]
use end_kind::End;

mod end_kind {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum End {
        Completed,
        Failed,
        Cancelled,
        Rejected,
        Abandoned,
        Interrupted,
    }
}

impl End {
    fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Rejected => "rejected",
            Self::Abandoned => "abandoned",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Paused,
    Takeover,
    Waiting,
    Ended(End),
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Takeover => "takeover",
            Self::Waiting => "waiting",
            Self::Ended(e) => e.name(),
        }
    }
    fn active(self) -> bool {
        !matches!(self, Self::Ended(_))
    }
}

struct TaskState {
    status: Status,
    /// Progressive safety control mode (`Drive` / `DryRun` / `Guide` / `ReadOnly`), modifiable only by a human caller.
    mode: ictl_protocol::ControlMode,
    /// The events so far (each paired with its monotonic sequence number), used only when [`Task::file`] is `None`
    /// (in-memory tasks with no disk directory). Bounded by `max_events` / `max_bytes`, with `task` and `done` always
    /// allowed through.
    log: Vec<(u64, TaskEvent)>,
    /// Strictly ordered queue of accepted events not yet confirmed written to [`Task::file`]. Always pushed at the back
    /// by [`Task::emit`] and popped strictly from the front by [`Task::writer`] only after `write_all` confirms the
    /// exact contiguous prefix on disk. On transient OS I/O errors (e.g. `PermissionDenied`, `ENOSPC`), unwritten lines
    /// remain here in order and are retried on subsequent emits, flushes, or shutdown so history and terminal `done`
    /// recover once the disk is writable again.
    unflushed: VecDeque<PendingLine>,
    /// Exact byte length already confirmed written to [`Task::file`] for the contiguous prefix `1..=flushed_seq`.
    flushed_bytes: u64,
    /// When startup recovery observed an unterminated trailing half-line that could not be truncated immediately (e.g.
    /// the file was temporarily read-only), stores the last valid line-end byte offset so [`Task::writer`] truncates
    /// the partial tail before appending any recovery events once the file becomes writable again.
    truncate_to: Option<u64>,
    /// Highest contiguous sequence number confirmed on disk in [`Task::file`].
    flushed_seq: u64,
    /// True while this task is actively queued (or currently being drained) by [`Task::writer`].
    writer_queued: bool,
    /// True after a transient OS I/O error left entries in [`Self::unflushed`]; cleared when re-scheduled.
    writer_retry: bool,
    /// Set when this task is evicted past [`KEEP`] and its log file is scheduled for removal, preventing any late write
    /// from recreating the deleted file.
    evicted: bool,
    /// Highest monotonic sequence number emitted for this task (1-based; 0 before the first event).
    next_seq: u64,
    /// Number of events accepted for persistence (in [`Task::file`] + [`Self::unflushed`], or [`Self::log`]).
    stored_events: usize,
    /// Cumulative serialized bytes accepted for persistence.
    stored_bytes: u64,
    /// Whether this task has already logged a one-time warning after hitting the log cap.
    capped: bool,
    max_events: usize,
    max_bytes: u64,
    next_step: u64,
    /// What the agent said it is about to do, for the next step
    thought: Option<String>,
    /// The latest step: id, when it started, still running, has a thought
    last: Option<(u64, Instant, bool, bool)>,
    /// Steps started and not yet finished, oldest first: a tool call and the question it asks are both under way,
    /// and so are calls an agent makes at once. The task's end stops them all
    in_flight: Vec<u64>,
    /// Steps whose tool taps by text: where it tapped comes with the result
    taps_by_text: Vec<u64>,
    /// The screen may have changed under the agent (the user acted, or handed back): look before acting
    recheck: bool,
    confirm: Option<(u64, oneshot::Sender<bool>)>,
    /// The user turned down a step: the task ends as rejected
    rejected: bool,
    ended: Option<u64>,
    /// Bundle IDs the task may act in ([`Target`]); empty: anywhere. Grows when the user lets it go further
    scope: Vec<String>,
    /// Protected bundle IDs explicitly approved for this task's lifetime only (in-memory only; never persisted).
    protected_approved: Vec<String>,
    /// Steps whose action the user kept out of the task's scope: shown as rejected, not as failed
    declined: Vec<u64>,
    /// The processes the opener starts are the agent ([`Request::TaskAgent`]): they may not control the task
    agent_below_opener: bool,
    /// What the user said to the agent (`say`) and it hasn't been given yet, oldest first, by note id
    said: Vec<(u64, String)>,
    /// The last note id given out
    last_note: u64,
    /// Sub-millisecond stage timings accumulated per active step (`2A-1`); cleaned up on step close and task end.
    step_timings: HashMap<u64, StepTimingDelta>,
    /// Start instant of each in-flight step so stopped/aborted steps can still report elapsed duration.
    step_started: HashMap<u64, Instant>,
    /// In-flight child `iphone_confirm` steps nested inside a parent tool step (excluded from nested `timings_ms`).
    nested_steps: HashSet<u64>,
    /// In-flight tool steps that executed in `dry_run` mode (tagged `"dry_run": true` when the step closes).
    dry_run_steps: HashSet<u64>,
    /// The question the task is waiting on, as it was emitted (`confirm`'s data); cleared when it is resolved.
    question: Option<serde_json::Value>,
}

impl TaskState {
    /// The open question, current state, and mode as events, for a subscriber that missed them: past the log cap
    /// ordinary events are broadcast only, so a new or lagged follower gets them from here instead of the log.
    /// `confirm` is emitted before `state` so the viewer's `confirm` handler (which sets `status = 'waiting'`)
    /// never overwrites a `takeover` (or other active) state on reconnect.
    fn live_snapshot(&mut self) -> Vec<(u64, TaskEvent)> {
        if !self.capped || !self.status.active() {
            return Vec::new();
        }
        let mut items = Vec::with_capacity(3);
        if let Some(q) = self.question.clone()
            && self.confirm.as_ref().is_some_and(|(step, _)| q["step"].as_u64() == Some(*step))
        {
            items.push(("confirm", q));
        }
        items.push(("state", json!({"state": self.status.name()})));
        items.push(("mode", json!({"mode": self.mode.as_str()})));
        items
            .into_iter()
            .map(|(name, data)| {
                self.next_seq += 1;
                (self.next_seq, TaskEvent { event: name.to_owned(), data })
            })
            .collect()
    }
}

/// Consistent snapshot of a task's stored history paired with its live event receiver, captured without holding the
/// task mutex while reading the on-disk log.
pub struct Subscription {
    /// Stored events up to [`Self::snap_seq`], in order, each with its monotonic sequence number.
    pub events: Vec<(u64, TaskEvent)>,
    /// Highest sequence number emitted when this subscription was taken (including any ordinary events skipped after
    /// the log cap was hit); live items with `seq <= snap_seq` are already covered.
    pub snap_seq: u64,
    pub rx: broadcast::Receiver<(u64, TaskEvent)>,
    pub ended: bool,
}

pub struct Task {
    id: String,
    token: String,
    title: String,
    owner: String,
    udid: String,
    started: u64,
    /// The process that opened it (holds the lease); only it may name the agent
    opener: Option<u32>,
    file: Option<PathBuf>,
    /// Declared before `st` so dropping the last `Task` drains queued appends while `st` is still alive.
    writer: Option<Arc<TaskWriter>>,
    st: Arc<Mutex<TaskState>>,
    tx: broadcast::Sender<(u64, TaskEvent)>,
    /// Wakes requests held for the task when its status changes
    changed: Notify,
    /// Where a question left unanswered is told ([`Tasks::unanswered`]); none for tasks from before this daemon
    unanswered: Option<mpsc::UnboundedSender<Unanswered>>,
    /// Fail-closed confirmation timeout (`None`: wait indefinitely)
    confirm_timeout: Option<Duration>,
    /// Privacy guard policy inherited from [`Tasks`] when this task was opened
    privacy_policy: PrivacyPolicy,
    #[cfg(test)]
    test_sync: TestSync,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestSync {
    parked: std::sync::atomic::AtomicUsize,
    park_seq: std::sync::atomic::AtomicU64,
    notify: Notify,
}

#[cfg(test)]
pub(crate) struct ParkGuard<'a>(&'a TestSync);

#[cfg(test)]
impl Drop for ParkGuard<'_> {
    fn drop(&mut self) {
        self.0.parked.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }
}

#[cfg(test)]
impl TestSync {
    pub(crate) fn enter_park(&self) -> ParkGuard<'_> {
        self.parked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.park_seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_waiters();
        ParkGuard(self)
    }

    pub(crate) fn parked_since(&self, min_waiters: usize, after_seq: u64) -> Option<u64> {
        let parked = self.parked.load(std::sync::atomic::Ordering::SeqCst);
        let seq = self.park_seq.load(std::sync::atomic::Ordering::SeqCst);
        (parked >= min_waiters && seq > after_seq).then_some(seq)
    }
}

/// [`Tasks::still`]: whether an admitted request may go on once it holds its lock
pub enum Still {
    Admitted,
    /// The task's request waits for it to run again (then is checked again)
    Wait(Arc<Task>),
    /// An action of the task while the user's messages wait for it: not carried out. Only a caller that answers its
    /// client with it takes them ([`Task::said_refusal`]); one that only asks whether to go on (a tap searching, a
    /// scroll) stops and leaves them for the next step
    Said(Arc<Task>),
    Refused(Response),
}

fn look_first() -> Response {
    refuse(ictl_l10n::tr!(
        "手机界面可能已经变了：先用 iphone_screenshot 或 iphone_list_elements 重新看一遍，再决定下一步",
        "The screen may have changed: look again with iphone_screenshot or iphone_list_elements before the next step"
    ))
}

#[derive(Clone)]
pub(crate) enum AdmissionKind {
    /// No task is involved
    Free,
    /// Part of this task
    Actor(Arc<Task>),
    /// Someone other than the task acts while the user has taken over
    Supervisor,
}

/// Verified admission witness required to execute a regular request against the device (`A6-a`).
///
/// External crates cannot construct a `TaskPermit` directly: it can only be obtained from [`Tasks::admit`] via
/// [`PendingAdmission::next_gate`] after completing any required [`GateStep`] confirmation inside `ictl-tasks`.
/// AI-task `Request::WebEval` requests never mint a `TaskPermit` (they stay in [`PendingPageEvalGate`]).
///
/// ```compile_fail,E0451
/// use ictl_tasks::TaskPermit;
/// let _ = TaskPermit { kind: panic!(), unknown_foreground_approved: false, one_shot_protected_bundle: None };
/// ```
///
/// ```compile_fail,E0308
/// use ictl_tasks::{PendingAdmission, Tasks};
/// fn bypass(tasks: &Tasks, pending: PendingAdmission, req: &ictl_protocol::Request) {
///     let _ = tasks.still(pending, req);
/// }
/// ```
#[derive(Clone)]
pub struct TaskPermit {
    kind: AdmissionKind,
    unknown_foreground_approved: bool,
    one_shot_protected_bundle: Option<String>,
}

impl TaskPermit {
    pub(crate) fn new(kind: AdmissionKind, unknown_foreground_approved: bool) -> Self {
        Self { kind, unknown_foreground_approved, one_shot_protected_bundle: None }
    }

    pub(crate) fn new_with_one_shot(
        kind: AdmissionKind,
        unknown_foreground_approved: bool,
        one_shot_protected_bundle: Option<String>,
    ) -> Self {
        Self { kind, unknown_foreground_approved, one_shot_protected_bundle }
    }

    /// The active task executing this request, or `None` for non-task / supervisor requests.
    pub fn actor(&self) -> Option<&Arc<Task>> {
        match &self.kind {
            AdmissionKind::Actor(t) => Some(t),
            AdmissionKind::Free | AdmissionKind::Supervisor => None,
        }
    }

    /// Control mode of the active task executing this request, or `ControlMode::Drive` for non-task / supervisor calls.
    pub fn actor_mode(&self) -> ictl_protocol::ControlMode {
        self.actor().map_or(ictl_protocol::ControlMode::Drive, |t| t.mode())
    }

    /// Whether no task restricts this request (`Free`).
    pub fn is_free(&self) -> bool {
        matches!(self.kind, AdmissionKind::Free)
    }

    /// Whether this request belongs to the active AI task (`Actor`).
    pub fn is_actor(&self) -> bool {
        matches!(self.kind, AdmissionKind::Actor(_))
    }

    /// Whether the user is acting during task takeover (`Supervisor`).
    pub fn is_supervisor(&self) -> bool {
        matches!(self.kind, AdmissionKind::Supervisor)
    }

    /// Whether the user just allowed this one-shot action on a screen whose foreground app was unidentified.
    pub fn unknown_foreground_approved(&self) -> bool {
        self.unknown_foreground_approved
    }

    /// Borrows a [`TaskQueueCheck`] for [`Tasks::still`] / `lock_admitted` / `preflight_task_check`.
    pub fn queue_check(&self) -> TaskQueueCheck<'_> {
        TaskQueueCheck::new(&self.kind)
    }

    /// Mints a direct [`PageEvalPermit`] for non-task (`Free`) and human-takeover (`Supervisor`) requests.
    /// Always returns `None` for an AI task (`Actor`), whose `Request::WebEval` requests stay in
    /// [`PendingPageEvalGate`] and must confirm + re-verify identity before obtaining a [`PageEvalPermit`].
    pub fn direct_page_eval(&self) -> Option<PageEvalPermit> {
        match &self.kind {
            AdmissionKind::Free | AdmissionKind::Supervisor => Some(PageEvalPermit::mint()),
            AdmissionKind::Actor(_) => None,
        }
    }

    /// Returns the execution-time [`PrivacyGate`] required before touching sensitive apps or protected device data (`1A`).
    ///
    /// Exemption invariant: `AdmissionKind::Actor` (AI task) NEVER honors `exempt_caller` (`watched`/`background`);
    /// only `AdmissionKind::Supervisor` (human takeover), `AdmissionKind::Free` with `exempt_caller == true` (viewer
    /// UI or validated read-only background poll), disabled policy, or exempt escape-hatch requests receive
    /// [`PrivacyGate::Exempt`] directly.
    pub fn privacy_gate<'a>(
        &'a self,
        req: &Request,
        policy: &'a PrivacyPolicy,
        exempt_caller: bool,
    ) -> PrivacyGate<'a> {
        if !policy.enabled {
            return PrivacyGate::Exempt(PrivacyPermit::mint());
        }
        let task = match &self.kind {
            AdmissionKind::Supervisor => return PrivacyGate::Exempt(PrivacyPermit::mint()),
            AdmissionKind::Free if exempt_caller => return PrivacyGate::Exempt(PrivacyPermit::mint()),
            AdmissionKind::Free => None,
            AdmissionKind::Actor(task) => Some(task.as_ref()),
        };
        match privacy_check(req) {
            None => PrivacyGate::Exempt(PrivacyPermit::mint()),
            Some(check) => PrivacyGate::Check {
                check,
                pending: PendingPrivacy::new(policy, task, self.one_shot_protected_bundle.as_deref()),
            },
        }
    }

    /// Returns the execution-time [`SensitiveGate`] required by `Lane::Device` (`A6-a`, `1A`):
    /// - `Coordinates` / `NamedElement` are gated by `guard_sensitive` for AI tasks (`Actor`).
    /// - `TextInput` (`TypeText` / `ReplaceText`) is gated by `privacy_guard` for AI tasks (`CheckTextInput`,
    ///   never exempted by `privacy_exempt`) and non-exempt standalone MCP callers (`BlockTextInput`).
    pub fn sensitive_gate(
        &self,
        req: &Request,
        guard_sensitive: bool,
        privacy_guard: bool,
        privacy_exempt: bool,
    ) -> SensitiveGate<'_> {
        match sensitive_check(req) {
            None => SensitiveGate::Exempt(SensitivePermit::mint()),
            Some(SensitiveCheck::Coordinates) => {
                if !guard_sensitive {
                    return SensitiveGate::Exempt(SensitivePermit::mint());
                }
                match &self.kind {
                    AdmissionKind::Actor(task) => SensitiveGate::CheckCoordinates(PendingSensitive::new(task)),
                    AdmissionKind::Free | AdmissionKind::Supervisor => SensitiveGate::Exempt(SensitivePermit::mint()),
                }
            }
            Some(SensitiveCheck::NamedElement) => {
                if !guard_sensitive {
                    return SensitiveGate::Exempt(SensitivePermit::mint());
                }
                match &self.kind {
                    AdmissionKind::Actor(task) => SensitiveGate::CheckNamedElement(PendingSensitive::new(task)),
                    AdmissionKind::Free | AdmissionKind::Supervisor => SensitiveGate::Exempt(SensitivePermit::mint()),
                }
            }
            Some(SensitiveCheck::TextInput) => {
                if !privacy_guard {
                    return SensitiveGate::Exempt(SensitivePermit::mint());
                }
                match &self.kind {
                    AdmissionKind::Supervisor => SensitiveGate::Exempt(SensitivePermit::mint()),
                    AdmissionKind::Free if privacy_exempt => SensitiveGate::Exempt(SensitivePermit::mint()),
                    AdmissionKind::Free => SensitiveGate::BlockTextInput(StandaloneTextInputGuard::new()),
                    AdmissionKind::Actor(task) => SensitiveGate::CheckTextInput(PendingSensitive::new(task)),
                }
            }
            Some(SensitiveCheck::SecretFill) => {
                if !privacy_guard {
                    return SensitiveGate::Exempt(SensitivePermit::mint());
                }
                match &self.kind {
                    AdmissionKind::Actor(task) => SensitiveGate::CheckSecretFill(PendingSecretFill::new(task)),
                    AdmissionKind::Free | AdmissionKind::Supervisor => SensitiveGate::Exempt(SensitivePermit::mint()),
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn test_free() -> Self {
        Self::new(AdmissionKind::Free, false)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn test_actor(task: Arc<Task>) -> Self {
        Self::new(AdmissionKind::Actor(task), false)
    }
}

pub struct Tasks {
    dir: Option<PathBuf>,
    writer: Option<Arc<TaskWriter>>,
    list: Mutex<Vec<Arc<Task>>>,
    /// Given to the tasks opened from now on, once someone listens ([`Self::unanswered`])
    unanswered: Mutex<Option<mpsc::UnboundedSender<Unanswered>>>,
    /// Fail-closed confirmation timeout applied to newly opened tasks (`None`: wait indefinitely)
    confirm_timeout: Option<Duration>,
    /// Privacy guard policy applied to newly opened tasks and `auto_step` text redaction
    privacy_policy: PrivacyPolicy,
}

impl Drop for Tasks {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub(crate) fn refuse(msg: &str) -> Response {
    Response::error(msg)
}

fn ended_message() -> &'static str {
    ictl_l10n::tr!(
        "这个任务已经结束（被停止、中断或不存在）：不要再调用任何工具，直接结束",
        "This task has ended (stopped, interrupted or unknown): don't call any more tools, just finish"
    )
}

/// Requests that show the agent the screen: after one, it may act again (`TaskState::recheck`).
/// Local single-target probes (`Request::ElementAt` and `Request::QueryElement`) are intentionally excluded:
/// probing one coordinate or one batch selector (which may miss) does not show the current screen after a human
/// takeover, and must not silently clear `TaskState::recheck` before a subsequent action in `iphone_batch`.
pub fn observes(req: &Request) -> bool {
    matches!(
        req,
        Request::Screenshot { .. }
            | Request::ListElements { .. }
            | Request::WaitFor { .. }
            | Request::WaitForDisappearance { .. }
            | Request::WaitAuth { .. }
    )
}

/// Snapshot of a task's control state for off-lock wait loops (such as [`Request::WaitAuth`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWaitState {
    /// Active and running with no pending user `say` messages.
    Running,
    /// Active and running, with at least one pending user `say` message waiting to be delivered.
    Said,
    /// Paused, taken over by a human, or waiting on another confirmation: keep waiting patiently.
    Held,
    /// Finished, stopped, cancelled, or abandoned: stop waiting immediately.
    Ended,
}

/// Standard refusal response returned when a task has ended while an off-lock wait loop was polling.
pub fn ended_refusal() -> Response {
    refuse(ended_message())
}

/// Tools that only look at the phone, at once: the user's messages go along with them ([`Request::TaskStep`]'s `steer`),
/// while any other tool (one this doesn't know too) is refused with them, before it acts. Not `iphone_wait_for`: it
/// may wait 30 s before its answer brings them, or never answer at all (stopped meanwhile)
pub(crate) fn tool_looks(tool: &str) -> bool {
    matches!(
        tool,
        "iphone_screenshot"
            | "iphone_list_elements"
            | "iphone_status"
            | "iphone_list_apps"
            | "iphone_list_devices"
            | "iphone_app_logs"
            | "iphone_crash_reports"
            | "iphone_web_targets"
    )
}

/// How the user answered [`Task::ask_user`]
#[derive(Debug, PartialEq)]
enum Asked {
    Approved,
    Rejected,
    /// No answer arrived within the configured confirmation timeout (seconds)
    TimedOut(u64),
    /// The task ended meanwhile
    Ended,
    /// The caller went away before the answer
    Gone,
    /// Not asked: the user's messages came first ([`Task::refuse_with_said`]), this is the refusal with them
    Said(Response),
}

fn cancelled() -> Response {
    Response::error(ictl_l10n::tr!(
        "调用方已取消,请求没有执行",
        "The caller cancelled; the request was not carried out"
    ))
}

/// Requests that change something on or about the phone, beyond [`Request::is_device_action`]
fn acts(req: &Request) -> bool {
    req.is_device_action()
        || matches!(
            req,
            Request::Resign { .. }
                | Request::UnlockReset
                | Request::UnlockResetDevice { .. }
                | Request::SetupStep { .. }
                | Request::WdaForward { .. }
                | Request::PinCurrent { .. }
        )
}

impl Tasks {
    /// Loads the task logs in `dir` (None: nothing on disk, for tests); tasks that hadn't ended are interrupted.
    ///
    /// Distinguishes OS I/O errors (such as transient permission or descriptor failures) from confirmed corrupt files:
    /// unreadable files caused by I/O errors are preserved intact on disk, while confirmed corrupt `.jsonl` files are
    /// quarantined under `<dir>/corrupt/`.
    pub fn load(dir: Option<PathBuf>) -> Self {
        let mut list = Vec::new();
        let writer = dir.as_ref().map(|_| Arc::new(TaskWriter::new()));
        if let Some(dir) = &dir {
            let _ = std::fs::create_dir_all(dir);
            let mut files: Vec<(u64, PathBuf)> = Vec::new();
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = entry.path();
                if !p.extension().is_some_and(|x| x == "jsonl") || entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                match first_started(&p) {
                    HeaderRead::Started(t) => files.push((t, p)),
                    // Confirmed empty, truncated, or malformed header: quarantine out of the active directory.
                    HeaderRead::Corrupt => quarantine_corrupt(&p),
                    // OS I/O failure (e.g. EACCES, EMFILE): keep the file intact so restoring permissions or
                    // resources lets the next load recover its full history and terminal state.
                    HeaderRead::Io(err) => {
                        tracing::warn!(
                            "{}",
                            ictl_l10n::log_trf!(
                                "读取任务日志失败，保留原文件（{}）：{err}",
                                "Reading a task log failed; keeping the file intact ({}): {err}",
                                p.display()
                            )
                        );
                    }
                }
            }
            files.sort();
            // Newest first, counting only logs that really restore: a corrupt one must not push a valid one past KEEP
            let mut kept: Vec<Arc<Task>> = Vec::new();
            for (_, p) in files.into_iter().rev() {
                if kept.len() >= KEEP {
                    let _ = std::fs::remove_file(p);
                    continue;
                }
                match restore(&p, writer.clone()) {
                    RestoreResult::Restored(t) => kept.push(Arc::from(t)),
                    RestoreResult::Corrupt => quarantine_corrupt(&p),
                    RestoreResult::Io(err) => {
                        tracing::warn!(
                            "{}",
                            ictl_l10n::log_trf!(
                                "恢复任务日志失败，保留原文件（{}）：{err}",
                                "Restoring a task log failed; keeping the file intact ({}): {err}",
                                p.display()
                            )
                        );
                    }
                }
            }
            kept.reverse();
            list = kept;
            if let Some(w) = &writer {
                // Ensure any `interrupted` terminal records appended during recovery are durable before returning.
                w.flush(Duration::from_secs(5));
            }
        }
        Self {
            dir,
            writer,
            list: Mutex::new(list),
            unanswered: Mutex::new(None),
            confirm_timeout: Some(DEFAULT_CONFIRM_TIMEOUT),
            privacy_policy: PrivacyPolicy::default(),
        }
    }

    /// Configures the fail-closed confirmation timeout for newly opened tasks (`None` or `Some(Duration::ZERO)`
    /// disables timeout and waits indefinitely).
    pub fn with_confirm_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.confirm_timeout = timeout.filter(|d| !d.is_zero());
        self
    }

    /// Configures the privacy guard policy applied to newly opened tasks and `auto_step` redaction (`1A`).
    pub fn with_privacy_policy(mut self, policy: PrivacyPolicy) -> Self {
        self.privacy_policy = policy;
        self
    }

    /// The configured privacy guard policy.
    pub fn privacy_policy(&self) -> &PrivacyPolicy {
        &self.privacy_policy
    }

    /// Questions left unanswered for [`UNANSWERED_AFTER`] in the tasks opened from now on, for the daemon to notify
    /// the user (Bark, Telegram). Taking it again replaces the previous receiver
    pub fn unanswered(&self) -> mpsc::UnboundedReceiver<Unanswered> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.unanswered.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
        rx
    }

    /// Waits (up to 5 s) for all queued background task-log writes and deletions to finish without closing the writer.
    #[cfg(test)]
    pub(crate) fn flush(&self) {
        if let Some(w) = &self.writer {
            w.flush(Duration::from_secs(5));
        }
    }

    /// Closes the background task-log writer and waits for queued/deferred writes to drain within a single shared
    /// shutdown deadline so a wedged filesystem cannot stall daemon exit or wait twice across `shutdown()` + `Drop`.
    pub fn shutdown(&self) {
        if let Some(w) = &self.writer {
            w.shutdown();
        }
    }

    /// Whether the background task-log writer has closed and exited, for daemon tests verifying RAII teardown.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn is_shutdown(&self) -> bool {
        self.writer.as_ref().is_none_or(|w| w.is_shutdown())
    }

    fn list(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Task>>> {
        self.list.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn active(&self) -> Option<Arc<Task>> {
        self.list().iter().find(|t| t.is_active()).cloned()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Task>> {
        self.list().iter().find(|t| t.id == id).cloned()
    }

    fn by_token(&self, token: &str) -> Option<Arc<Task>> {
        if token.is_empty() {
            return None;
        }
        // Constant-time comparison across all stored tasks so neither prefix bytes nor task position leak via timing.
        self.list().iter().fold(None, |found, t| {
            if !t.token.is_empty() && ictl_protocol::constant_time_eq(&t.token, token) {
                Some(t.clone())
            } else {
                found
            }
        })
    }

    fn infos_inner(&self) -> Vec<TaskInfo> {
        self.list().iter().map(|t| t.info()).collect()
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn infos(&self) -> Vec<TaskInfo> {
        self.infos_inner()
    }

    /// Opens a task on `udid` (the controlled device) in the default [`ictl_protocol::ControlMode::Drive`] mode,
    /// returning the task handle and its bearer token.
    /// `apps`: bundle IDs it may act in, empty for no limit (enforced via [`PendingAdmission::next_gate`] / [`ScopeGate`])
    /// `opener`: the process opening it, which may then name its agent ([`Request::TaskAgent`])
    pub fn open(
        &self,
        title: &str,
        owner: &str,
        udid: Option<&str>,
        apps: Vec<String>,
        opener: Option<u32>,
    ) -> Result<(Arc<Task>, String), TaskError> {
        self.open_with_mode(title, owner, udid, apps, opener, ictl_protocol::ControlMode::Drive)
    }

    /// Like [`Self::open`], starting the task in an explicit progressive safety [`ictl_protocol::ControlMode`].
    pub fn open_with_mode(
        &self,
        title: &str,
        owner: &str,
        udid: Option<&str>,
        apps: Vec<String>,
        opener: Option<u32>,
        mode: ictl_protocol::ControlMode,
    ) -> Result<(Arc<Task>, String), TaskError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(TaskError::EmptyTitle);
        }
        let Some(udid) = udid.filter(|u| !u.is_empty()) else {
            return Err(TaskError::NoControlledDevice);
        };
        let mut list = self.list();
        if let Some(t) = list.iter().find(|t| t.is_active()) {
            return Err(TaskError::AlreadyRunning { id: t.id.clone(), title: t.title.clone() });
        }
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let file = self.dir.as_ref().map(|d| d.join(format!("{id}.jsonl")));
        let mut protected_approved = Vec::new();
        for app in &apps {
            if let Some(m) = self.privacy_policy.match_bundle(app) {
                let lower = m.bundle_id.to_ascii_lowercase();
                if !protected_approved.contains(&lower) {
                    protected_approved.push(lower);
                }
            }
        }
        let task = Arc::new(Task {
            file,
            writer: self.writer.clone(),
            id,
            token: token.clone(),
            title: title.chars().take(4000).collect(),
            owner: owner.trim().chars().take(80).collect(),
            udid: udid.to_owned(),
            opener,
            // after every task before it, even within the same millisecond: logs are ordered by it on the next start
            started: now_ms().max(list.iter().map(|t| t.started + 1).max().unwrap_or(0)),
            st: Arc::new(Mutex::new(TaskState {
                status: Status::Running,
                mode,
                log: Vec::new(),
                unflushed: VecDeque::new(),
                flushed_bytes: 0,
                truncate_to: None,
                flushed_seq: 0,
                writer_queued: false,
                writer_retry: false,
                evicted: false,
                next_seq: 0,
                stored_events: 0,
                stored_bytes: 0,
                capped: false,
                max_events: MAX_LOG_EVENTS,
                max_bytes: MAX_LOG_BYTES,
                next_step: 1,
                thought: None,
                last: None,
                in_flight: Vec::new(),
                taps_by_text: Vec::new(),
                recheck: false,
                confirm: None,
                rejected: false,
                ended: None,
                scope: apps,
                protected_approved,
                declined: Vec::new(),
                agent_below_opener: false,
                said: Vec::new(),
                last_note: 0,
                step_timings: HashMap::new(),
                step_started: HashMap::new(),
                nested_steps: HashSet::new(),
                dry_run_steps: HashSet::new(),
                question: None,
            })),
            tx: broadcast::channel(4096).0,
            changed: Notify::new(),
            unanswered: self.unanswered.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            confirm_timeout: self.confirm_timeout,
            privacy_policy: self.privacy_policy.clone(),
            #[cfg(test)]
            test_sync: TestSync::default(),
        });
        {
            let mut st = task.lock();
            let mut info = json!({"id": task.id, "title": task.title, "owner": task.owner, "udid": task.udid, "started": task.started, "apps": st.scope});
            if !st.mode.is_drive() {
                info["mode"] = json!(st.mode.as_str());
            }
            task.emit(&mut st, "task", info);
        }
        if list.len() >= KEEP {
            let old = list.remove(0);
            old.evict();
            if let Some(f) = &old.file {
                if let Some(w) = &self.writer {
                    w.enqueue_remove(f.clone());
                } else {
                    let _ = std::fs::remove_file(f);
                }
            }
        }
        list.push(task.clone());
        Ok((task, token))
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn token_of(task: &Task) -> &str {
        &task.token
    }

    /// The task with this token, active: for the task's own requests (steps, notes, confirmations)
    fn actor(&self, token: Option<&str>) -> Result<Arc<Task>, Response> {
        let Some(token) = token else {
            return Err(refuse(ictl_l10n::tr!("这个请求要带任务口令", "This request needs a task token")));
        };
        match self.by_token(token) {
            Some(t) if t.is_active() => Ok(t),
            _ => Err(refuse(ended_message())),
        }
    }

    /// Decides whether a request may go on while tasks exist; holds a task's own requests while it isn't running.
    /// `expect_udid` is set to the task's device for its requests. Returns an unresolved [`PendingAdmission`] (which
    /// must be advanced through [`PendingAdmission::next_gate`] to obtain a verified [`TaskPermit`] witness) and
    /// whether it waited (the request's time in the queue starts again).
    pub async fn admit(
        &self,
        req: &Request,
        token: Option<&str>,
        expect_udid: &mut Option<String>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Result<(PendingAdmission, bool), Response> {
        if let Some(token) = token {
            let task = self.by_token(token).filter(|t| t.is_active()).ok_or_else(|| refuse(ended_message()))?;
            if matches!(req, Request::SelectDevice { .. }) {
                return Err(refuse(ictl_l10n::tr!(
                    "任务进行中不能切换设备，继续操作当前这台",
                    "A task can't switch devices; keep using the current one"
                )));
            }
            if matches!(req, Request::Wifi { .. }) {
                return Err(refuse(ictl_l10n::tr!(
                    "Wi-Fi 授权由用户在主机上管理",
                    "The user manages Wi-Fi access on the host"
                )));
            }
            // a batch with Cmd-H or Return in it could leave the task's apps or confirm something halfway, unchecked
            if matches!(req, Request::Keys { .. }) {
                return Err(refuse(ictl_l10n::tr!(
                    "实时按键只用于用户自己的键盘，任务里请用输入文字的工具",
                    "Live key presses are for the user's own keyboard; a task types text with the typing tool"
                )));
            }
            let mut waited = false;
            loop {
                waited |= task.wait_running(gone).await?;
                let mut st = task.lock();
                match st.status {
                    Status::Running => {}
                    Status::Ended(_) => return Err(refuse(ended_message())),
                    // paused or taken over between the wake-up and the lock: wait again
                    _ => continue,
                }
                if acts(req) {
                    // the answer goes to a caller still there: the user's messages are taken only for it
                    if !st.said.is_empty() && task::left(gone) {
                        return Err(cancelled());
                    }
                    if let Some(r) = task.refuse_with_said(&mut st) {
                        return Err(r);
                    }
                    if st.recheck {
                        return Err(look_first());
                    }
                }
                break;
            }
            *expect_udid = Some(task.udid.clone());
            return Ok((PendingAdmission::new(AdmissionKind::Actor(task), req), waited));
        }
        self.admit_other(req).map(|kind| (PendingAdmission::new(kind, req), false))
    }

    /// [`Self::admit`] again once the request holds its lock (it may have queued for it a while): the task may have
    /// been paused or taken over, or handed back, meanwhile. A request of the task waits for it to run again.
    /// Requires a [`TaskQueueCheck`] borrowed from a verified [`TaskPermit`] or [`PendingPageEvalGate`] (cannot be
    /// called with an unresolved [`PendingAdmission`]).
    pub fn still(&self, check: TaskQueueCheck<'_>, req: &Request) -> Still {
        match check.kind() {
            AdmissionKind::Actor(task) => {
                let st = task.lock();
                match st.status {
                    // nothing taken here: see `Still::Said`
                    Status::Running if acts(req) && !st.said.is_empty() => Still::Said(task.clone()),
                    Status::Running if acts(req) && st.recheck => Still::Refused(look_first()),
                    Status::Running => Still::Admitted,
                    Status::Ended(_) => Still::Refused(refuse(ended_message())),
                    _ => Still::Wait(task.clone()),
                }
            }
            AdmissionKind::Free | AdmissionKind::Supervisor => match self.admit_other(req) {
                Ok(_) => Still::Admitted,
                Err(r) => Still::Refused(r),
            },
        }
    }

    /// Why the device can't be switched now: a task is active (#106)
    pub fn switch_refused(&self) -> Option<String> {
        self.active().map(|task| {
            ictl_l10n::trf!(
                "任务「{}」进行中，不能切换设备；先停止它",
                "Task “{}” is running, so the device can't be switched; stop it first",
                task.title
            )
        })
    }

    /// [`Self::admit`] for a request without a task's token
    fn admit_other(&self, req: &Request) -> Result<AdmissionKind, Response> {
        if matches!(req, Request::SelectDevice { .. })
            && let Some(why) = self.switch_refused()
        {
            return Err(refuse(&why));
        }
        let Some(task) = self.active() else { return Ok(AdmissionKind::Free) };
        if !acts(req) || matches!(req, Request::Wifi { on: false, .. } | Request::Touch { phase: TouchPhase::Up, .. }) {
            return Ok(AdmissionKind::Free);
        }
        let mut st = task.lock();
        if st.status == Status::Takeover || (st.status == Status::Running && !st.mode.is_drive()) {
            // Human acted directly (either during Takeover or while the task is running in non-Drive DryRun/Guide/
            // ReadOnly mode): mark `recheck = true` so if the task switches to Drive, the agent must look first.
            st.recheck = true;
            drop(st);
            return Ok(AdmissionKind::Supervisor);
        }
        Err(refuse(&ictl_l10n::trf!(
            "AI 任务「{}」正在操作这台设备（{}）。要自己操作，先接管或停止这个任务",
            "AI task “{}” is operating this device ({}). To act yourself, take it over or stop it first",
            task.title,
            task.id
        )))
    }

    /// An action of the task that no announced step covers: it becomes a step of its own. Returns the step
    pub fn auto_step(&self, task: &Task, req: &Request) -> u64 {
        let mut st = task.lock();
        let mut args = serde_json::to_value(req).unwrap_or_default();
        let op = args.as_object_mut().and_then(|o| o.remove("op")).and_then(|v| v.as_str().map(str::to_owned));
        if self.privacy_policy.enabled
            && matches!(req, Request::TypeText { .. } | Request::ReplaceText { .. })
            && let Some(obj) = args.as_object_mut()
            && let Some(text) = obj.get("text").and_then(|v| v.as_str())
            && !text.is_empty()
        {
            obj.insert("text".into(), serde_json::Value::String("••••••".into()));
        }
        let gesture = st.mode.is_drive().then(|| request_gesture(req)).flatten();
        task.begin_step(&mut st, &op.unwrap_or_default(), &args, gesture, "running", None)
    }

    pub fn auto_step_done(&self, task: &Task, step: u64, resp: &Response, ms: u64) {
        let (ok, text) = match resp {
            Response::Text { text, .. } => (true, text.as_str()),
            Response::Image { caption, .. } => (true, caption.as_str()),
            Response::Error { message, .. } => (false, message.as_str()),
        };
        if resp.is_dry_run() {
            task.mark_step_dry_run(step);
        }
        task.step_done(step, ok, ms, text, None);
    }

    /// Accumulates [`StepTimingDelta`] for `step` on the task identified by `token`, without exposing the task handle.
    /// Used on early pre-verification refusal paths (for example cancelled/rejected `admit` or `complete_gate`).
    pub fn record_step_timing_by_token(&self, token: &str, step: u64, delta: StepTimingDelta) {
        if delta.is_empty() {
            return;
        }
        if let Some(task) = self.by_token(token) {
            task.record_step_timing(step, delta);
        }
    }

    /// The task requests that aren't about the device; `None` for any other request
    /// `peer`: the process that sent it
    pub async fn handle(
        &self,
        req: &Request,
        token: Option<&str>,
        peer: Option<u32>,
        gone: &mut Option<oneshot::Receiver<()>>,
    ) -> Option<Response> {
        Some(match req {
            Request::TaskList => Response::text(serde_json::to_string(&self.infos_inner()).unwrap_or_default()),
            Request::TaskControl { id, action, step, approve, by, for_pid, text } => match self.get(id) {
                Some(t) => {
                    if action != "stop" && from_agent(&t, token, [peer, *for_pid]) {
                        return Some(refuse(ictl_l10n::tr!(
                            "AI 任务不能自己暂停、继续、接管、交还、切换控制模式、确认或给自己发补充指令：这些要由人在控制台或命令行（另开一个终端）里操作。要放弃任务，可以停止它",
                            "An AI task can't pause, resume, take over, hand back, change control mode, confirm or send itself messages: the user does that on the control page or from the command line (in a terminal of their own). To give up, stop the task"
                        )));
                    }
                    match t.control(action, *step, *approve, by.as_deref(), text.as_deref()) {
                        Ok(()) => Response::text("ok"),
                        Err(m) => Response::error(m),
                    }
                }
                None => Response::error(ictl_l10n::tr!("没有这个任务", "No such task")),
            },
            Request::TaskAgent => match self.actor(token) {
                Ok(t) if peer.is_some() && peer == t.opener => {
                    t.lock().agent_below_opener = true;
                    Response::text("ok")
                }
                Ok(_) => refuse(ictl_l10n::tr!(
                    "只有开任务的进程能说明 Agent 是谁",
                    "Only the process that opened the task can say which processes are its agent"
                )),
                Err(r) => r,
            },
            Request::TaskCheck => match self.actor(token) {
                Ok(t) => Response::text(t.id.clone()),
                Err(r) => r,
            },
            Request::TaskStep { tool, args, steer } => match self.actor(token) {
                Ok(t) => t.step(tool, args, *steer, gone).await,
                Err(r) => r,
            },
            Request::TaskStepDone { step, ok, ms, text, steer } => match self.actor(token) {
                Ok(t) => {
                    t.step_done(*step, *ok, *ms, text, None);
                    // what the user said while the tool ran goes back with its result, a round sooner
                    let said = if *steer { t.said_with_result(*step, gone) } else { Vec::new() };
                    if said.is_empty() {
                        Response::text("ok")
                    } else {
                        Response::text(ictl_protocol::TaskStepGo { step: *step, said }.text())
                    }
                }
                Err(r) => r,
            },
            Request::TaskConfirm { action, detail } => match self.actor(token) {
                Ok(t) => t.confirm(action, detail, gone).await,
                Err(r) => r,
            },
            Request::TaskNote { text } => match self.actor(token) {
                Ok(t) => {
                    t.thought(text);
                    Response::text("ok")
                }
                Err(r) => r,
            },
            Request::TaskFinish { ok, summary } => match self.actor(token) {
                Ok(t) => {
                    t.finish(*ok, summary);
                    Response::text("ok")
                }
                Err(r) => r,
            },
            _ => return None,
        })
    }

    /// On the same phone, the agent needs a fresh observation after changing connections.
    pub fn connection_changed(&self, udid: &str) {
        if let Some(task) = self.active().filter(|t| t.udid.eq_ignore_ascii_case(udid)) {
            task.lock().recheck = true;
        }
    }

    /// The daemon now controls `udid`: a task on another device can't go on
    pub fn device_is(&self, udid: Option<&str>) {
        if let (Some(t), Some(u)) = (self.active(), udid)
            && !t.udid.eq_ignore_ascii_case(u)
        {
            t.end_inner(
                End::Interrupted,
                &ictl_l10n::log_trf!(
                    "正在控制的设备变成了 {u}，任务中断（它是在 {} 上开的）",
                    "The controlled device changed to {u}, so the task was interrupted (it was opened on {})",
                    t.udid
                ),
            );
        }
    }
}

/// A control request that comes from inside the task: it carries a task's token, or one of `pids` (the
/// connection's process, the one the request was passed on for) was started by the opener after it said its children
/// are the agent ([`Request::TaskAgent`]). The opener itself is the user's side (the page, `task run`)
fn from_agent(task: &Task, token: Option<&str>, pids: [Option<u32>; 2]) -> bool {
    if token.is_some() {
        return true;
    }
    let Some(opener) = task.opener.filter(|_| task.lock().agent_below_opener) else { return false };
    pids.into_iter().flatten().any(|p| p != opener && procs::descends_from(p, opener))
}
