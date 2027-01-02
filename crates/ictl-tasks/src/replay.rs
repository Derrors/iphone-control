//! Offline & online task trajectory replay and 6-stage latency statistics (`2A-2`).
//!
//! Pure parser and aggregator over [`TaskEvent`] slices or on-disk `tasks/<id>.jsonl` files (accepting both
//! persisted `DiskLine` wrappers with optional `t`/`seq` and bare SSE `TaskEvent` lines). Tolerates pre-PR-2
//! historical logs without `timings_ms` or `done.ended`, tolerates a truncated trailing half-line, and enforces hard
//! event/byte caps to prevent unbounded memory use.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use ictl_protocol::{ControlMode, StepTimingsMs, TaskEvent, TaskInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Current JSON schema version for [`TaskReplayReport`].
pub const REPLAY_SCHEMA_VERSION: u32 = 1;
/// Hard ceiling on events parsed from a single task log/stream (slightly above `MAX_LOG_EVENTS = 16_384` for terminal
/// `done`/cleanup events).
pub const MAX_REPLAY_EVENTS: usize = 17_000;
/// Hard ceiling on raw bytes read when parsing a JSONL task log (slightly above `MAX_LOG_BYTES = 16 MiB`).
pub const MAX_REPLAY_BYTES: usize = 20 * 1024 * 1024;

/// Strict validation for a task ID used in local paths (`<data_dir>/tasks/<id>.jsonl`), HTTP routes, and default
/// report filenames (`task-<id>-report.html`): 1..=128 ASCII `[A-Za-z0-9_-]` characters only (blocks `/`, `\`, `..`,
/// NUL, whitespace, and header-injection characters).
pub fn is_valid_task_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Errors returned while loading or parsing a task log for replay.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{}", ictl_l10n::tr!("任务日志缺少首条 task 事件或为空", "Task log is empty or missing its initial task header"))]
    MissingTaskHeader,
    #[error(
        "{}",
        ictl_l10n::trf!(
            "任务日志超出安全解析上限（已读 {events} 条事件 / {bytes} 字节）",
            "Task log exceeded safe replay limit ({events} events / {bytes} bytes)"
        )
    )]
    TooLarge { events: usize, bytes: usize },
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Persisted JSONL line wrapper (also accepts bare `TaskEvent` lines with omitted `t` / `seq`).
#[derive(Deserialize)]
struct RawEventLine {
    #[serde(default)]
    t: Option<u64>,
    #[serde(default)]
    seq: Option<u64>,
    event: String,
    #[serde(default)]
    data: Value,
}

/// Structured task replay report (`2A-2`), shared by `iphone-control task replay --json`, terminal rendering, and
/// offline HTML audit reports ([`crate::report::render_html`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskReplayReport {
    pub schema_version: u32,
    pub task: TaskInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub has_timings: bool,
    /// Apps the user let the task into after it was opened (`task.apps` holds the whole scope it ended up with).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_added: Vec<String>,
    pub steps: Vec<ReplayedStep>,
    pub timeline: Vec<TimelineItem>,
    pub stats: ReplayStats,
}

/// Aggregated view of one step (`id`), merging its open, late `thought` patch, confirmation, and close events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayedStep {
    pub id: u64,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub args: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings_ms: Option<StepTimingsMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gesture: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nested_confirm: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ReplayedConfirm>,
}

/// Confirmation prompt details attached to an `iphone_confirm` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayedConfirm {
    pub action: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_after_secs: Option<u64>,
}

/// Chronological event entry preserved in [`TaskReplayReport::timeline`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimelineItem {
    Step {
        id: u64,
        tool: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timings_ms: Option<StepTimingsMs>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        nested_confirm: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dry_run: bool,
    },
    Confirm {
        step: u64,
        action: String,
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    ConfirmTimeout {
        step: u64,
        after_secs: u64,
    },
    Note {
        id: u64,
        text: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        how: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    State {
        state: String,
    },
    Mode {
        mode: ControlMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<ControlMode>,
    },
    Annotate {
        style: String,
        annotation_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x2: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y2: Option<f64>,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        ttl_ms: u64,
    },
    Control {
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approve: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    Done {
        ok: bool,
        stopped: bool,
        outcome: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended: Option<u64>,
    },
}

/// Deterministic integer nearest-rank latency summary (milliseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencySummary {
    pub count: usize,
    pub sum_ms: u64,
    pub p50_ms: u64,
    pub p90_ms: u64,
    pub max_ms: u64,
}

/// Per-stage latency percentiles across completed tool steps (excluding standalone/nested `iphone_confirm`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagePercentiles {
    pub total: LatencySummary,
    pub auto: LatencySummary,
    pub admit: LatencySummary,
    pub lock_wait: LatencySummary,
    pub observe: LatencySummary,
    pub dispatch: LatencySummary,
    pub settle: LatencySummary,
}

/// Summary of one of the slowest automation steps (ranked by `auto_ms` descending).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowStepSummary {
    pub id: u64,
    pub tool: String,
    pub status: String,
    pub total_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub human_wait_ms: u64,
    pub auto_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

/// Aggregate step outcome counts, wait split, stage percentiles, and top-3 slowest steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayStats {
    pub total_steps: usize,
    pub ok_steps: usize,
    pub error_steps: usize,
    pub rejected_steps: usize,
    pub stopped_steps: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub dry_run_steps: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub annotations_count: usize,
    pub confirm_count: usize,
    pub confirm_timeouts: usize,
    pub notes_count: usize,
    pub step_total_ms: u64,
    pub human_wait_ms: u64,
    pub auto_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings_totals: Option<StepTimingsMs>,
    pub percentiles: StagePercentiles,
    pub slowest_steps: Vec<SlowStepSummary>,
}

impl TaskReplayReport {
    /// Builds a [`TaskReplayReport`] from an in-memory [`TaskEvent`] slice (for example fetched via
    /// `protocol::task_events`).
    ///
    /// `ended_hint` provides a fallback end timestamp (e.g. `TaskInfo.ended`) for pre-PR-2 tasks whose `"done"` event
    /// does not yet include `"ended"`.
    pub fn from_events(events: &[TaskEvent], ended_hint: Option<u64>) -> Result<Self, ReplayError> {
        if events.len() > MAX_REPLAY_EVENTS {
            return Err(ReplayError::TooLarge { events: events.len(), bytes: 0 });
        }
        let mut builder = ReplayBuilder::new(ended_hint);
        for ev in events {
            builder.push(ev.event.as_str(), &ev.data, None);
        }
        builder.finish(false)
    }

    /// Streams and parses a JSONL task log (`DiskLine` or bare `TaskEvent` per line) up to [`MAX_REPLAY_EVENTS`] /
    /// [`MAX_REPLAY_BYTES`]. Tolerates an unterminated trailing half-line after an unclean shutdown (setting
    /// `truncated = true`).
    pub fn from_jsonl_reader<R: BufRead>(mut reader: R) -> Result<Self, ReplayError> {
        let mut builder = ReplayBuilder::new(None);
        let mut buf = Vec::new();
        let mut total_bytes = 0usize;
        let mut total_events = 0usize;
        let mut truncated = false;
        let mut last_seq: Option<u64> = None;

        loop {
            buf.clear();
            let remaining = MAX_REPLAY_BYTES.saturating_sub(total_bytes);
            let budget = (remaining as u64).saturating_add(1);
            let n = (&mut reader).take(budget).read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(n);
            if total_bytes > MAX_REPLAY_BYTES {
                return Err(ReplayError::TooLarge { events: total_events, bytes: total_bytes });
            }
            let has_newline = buf.ends_with(b"\n");
            let trimmed = trim_ascii_whitespace(&buf);
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_slice::<RawEventLine>(trimmed) {
                Ok(line) => {
                    total_events += 1;
                    if total_events > MAX_REPLAY_EVENTS {
                        return Err(ReplayError::TooLarge { events: total_events, bytes: total_bytes });
                    }
                    // a jump in `seq` means events were skipped between these two (the log cap omits them)
                    if let Some(seq) = line.seq.filter(|s| *s > 0) {
                        if last_seq.is_some_and(|prev| seq > prev + 1) {
                            truncated = true;
                        }
                        last_seq = Some(last_seq.map_or(seq, |prev| prev.max(seq)));
                    }
                    builder.push(line.event.as_str(), &line.data, line.t);
                }
                Err(_) if !has_newline => {
                    // Unterminated trailing partial line after an unclean daemon shutdown (same semantics as store.rs).
                    truncated = true;
                    break;
                }
                Err(_) => {
                    // Malformed mid-file line: skip and mark truncated so replay still succeeds on valid records.
                    truncated = true;
                }
            }
        }

        builder.finish(truncated)
    }

    /// Loads and parses a JSONL task log from disk.
    pub fn from_jsonl_file(path: &Path) -> Result<Self, ReplayError> {
        let file = File::open(path)?;
        let cap = (MAX_REPLAY_BYTES as u64).saturating_add(1);
        Self::from_jsonl_reader(BufReader::new(file.take(cap)))
    }

    /// Recursively applies `redact_fn` to every human/device/argument text field in this report.
    ///
    /// For `step.args`, walks the JSON AST so string leaves are redacted without corrupting JSON syntax, and sensitive
    /// keys (`password`, `passcode`, `token`, `api_key`, `secret` string, `authorization`, `cookie`, `otp`, `pin`,
    /// `private_key`, etc.) as well as `text` when `secret: true` are replaced with `"<redacted>"`.
    pub fn redact_with(&mut self, mut redact_fn: impl FnMut(&str) -> String) {
        self.task.title = redact_fn(&self.task.title);
        self.task.owner = redact_fn(&self.task.owner);
        self.task.udid = redact_fn(&self.task.udid);
        for app in &mut self.task.apps {
            *app = redact_fn(app);
        }
        for app in &mut self.scope_added {
            *app = redact_fn(app);
        }
        if let Some(summary) = &mut self.summary {
            *summary = redact_fn(summary);
        }
        for step in &mut self.steps {
            if let Some(thought) = &mut step.thought {
                *thought = redact_fn(thought);
            }
            if let Some(result) = &mut step.result {
                *result = redact_fn(result);
            }
            if let Some(confirm) = &mut step.confirm {
                confirm.action = redact_fn(&confirm.action);
                confirm.detail = redact_fn(&confirm.detail);
            }
            redact_json_value(&mut step.args, &mut redact_fn);
        }
        for item in &mut self.timeline {
            match item {
                TimelineItem::Confirm { action, detail, .. } => {
                    *action = redact_fn(action);
                    *detail = redact_fn(detail);
                }
                TimelineItem::Note { text, by, .. } => {
                    *text = redact_fn(text);
                    if let Some(who) = by {
                        *who = redact_fn(who);
                    }
                }
                TimelineItem::Control { by, .. } => {
                    if let Some(who) = by {
                        *who = redact_fn(who);
                    }
                }
                TimelineItem::Annotate { label, .. } => {
                    if let Some(lbl) = label {
                        *lbl = redact_fn(lbl);
                    }
                }
                TimelineItem::Done { summary, .. } => {
                    *summary = redact_fn(summary);
                }
                TimelineItem::Step { .. }
                | TimelineItem::ConfirmTimeout { .. }
                | TimelineItem::State { .. }
                | TimelineItem::Mode { .. } => {}
            }
        }
        for slow in &mut self.stats.slowest_steps {
            if let Some(thought) = &mut slow.thought {
                *thought = redact_fn(thought);
            }
            if let Some(result) = &mut slow.result {
                *result = redact_fn(result);
            }
        }
    }

    /// Returns a cloned copy of this report redacted with [`ictl_ui::redact::redact_diagnostics`].
    pub fn redacted(&self) -> Self {
        let mut copy = self.clone();
        copy.redact_with(|s| ictl_ui::redact::redact_diagnostics(s).0);
        copy
    }

    /// Renders a human-readable bilingual terminal report (`iphone-control task replay <id>`).
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let wall = self.wall_ms.map(format_duration_ms).unwrap_or_else(|| "-".to_owned());
        let scope = if self.task.apps.is_empty() {
            ictl_l10n::tr!("无限制", "unrestricted").to_owned()
        } else if self.scope_added.is_empty() {
            self.task.apps.join(", ")
        } else {
            ictl_l10n::trf!(
                "{}（任务中批准加入：{}）",
                "{} (approved during the task: {})",
                self.task.apps.join(", "),
                self.scope_added.join(", ")
            )
        };
        out.push_str(&ictl_l10n::trf!("任务 {}  [{}]\n", "Task {}  [{}]\n", self.task.id, self.task.state));
        out.push_str(&ictl_l10n::trf!("  标题: {}\n", "  Title: {}\n", self.task.title));
        out.push_str(&ictl_l10n::trf!(
            "  发起方: {}  |  模式: {}  |  墙钟耗时: {}  |  范围: {}\n",
            "  Owner: {}  |  Mode: {}  |  Wall time: {}  |  Scope: {}\n",
            self.task.owner,
            self.task.mode,
            wall,
            scope
        ));
        if self.truncated {
            out.push_str(ictl_l10n::tr!(
                "  注意: 日志不完整（尾部截断、有损坏行，或有事件因达到上限未写入），已按现有记录重放\n",
                "  Note: the log is incomplete (cut off, malformed, or events missing past its cap); what it has was replayed\n"
            ));
        }

        // Aligned step & event table
        out.push('\n');
        out.push_str(&format!(
            "{:>3} | {:<22} | {:<8} | {:>7} | {:>6} | {:>5} | {:>6} | {:>6} | {:>6} | {}\n",
            "#", "Tool", "Status", "Total", "Admit", "Lock", "Obsrv", "Disp", "Settl", "Summary"
        ));
        out.push_str(&"-".repeat(108));
        out.push('\n');

        let steps_by_id: HashMap<u64, &ReplayedStep> = self.steps.iter().map(|s| (s.id, s)).collect();
        for item in &self.timeline {
            match item {
                TimelineItem::Step { id, .. } => {
                    let Some(s) = steps_by_id.get(id) else { continue };
                    let total_s = s
                        .timings_ms
                        .map(|t| format_ms_cell(t.total))
                        .or_else(|| s.ms.map(format_ms_cell))
                        .unwrap_or_else(|| "-".to_owned());
                    let (admit_s, lock_s, obs_s, disp_s, set_s) = match s.timings_ms {
                        Some(t) => (
                            format_ms_cell(t.admit),
                            format_ms_cell(t.lock_wait),
                            format_ms_cell(t.observe),
                            format_ms_cell(t.dispatch),
                            format_ms_cell(t.settle),
                        ),
                        None => ("-".into(), "-".into(), "-".into(), "-".into(), "-".into()),
                    };
                    let mut note = s
                        .thought
                        .as_deref()
                        .or(s.result.as_deref())
                        .or_else(|| s.confirm.as_ref().map(|c| c.action.as_str()))
                        .unwrap_or("")
                        .replace('\n', " ");
                    note = truncate_chars(&note, 48);
                    if s.dry_run {
                        note = if note.is_empty() { "[DRY-RUN]".into() } else { format!("[DRY-RUN] {note}") };
                    }
                    if let Some(t) = s.timings_ms
                        && t.human_wait > 0
                    {
                        let wait_tag = format!("[wait {}]", format_duration_ms(t.human_wait));
                        if note.is_empty() {
                            note = wait_tag;
                        } else {
                            note = format!("{wait_tag} {note}");
                        }
                    } else if s.nested_confirm {
                        let tag = ictl_l10n::tr!("[嵌套确认]", "[nested confirm]");
                        if note.is_empty() {
                            note = tag.to_owned();
                        } else {
                            note = format!("{tag} {note}");
                        }
                    }
                    let tool_cell = truncate_chars(&s.tool, 22);
                    out.push_str(&format!(
                        "{:>3} | {:<22} | {:<8} | {:>7} | {:>6} | {:>5} | {:>6} | {:>6} | {:>6} | {}\n",
                        s.id, tool_cell, s.status, total_s, admit_s, lock_s, obs_s, disp_s, set_s, note
                    ));
                }
                TimelineItem::ConfirmTimeout { step, after_secs } => {
                    out.push_str(&ictl_l10n::trf!(
                        "    ! 确认超时：步骤 #{step} 等待 {after_secs}s 无人回复，已自动拒绝\n",
                        "    ! Confirm timeout: step #{step} waited {after_secs}s with no answer; auto-denied\n"
                    ));
                }
                TimelineItem::Note { id, text, status, how, step, .. } => {
                    let via = match (how.as_deref(), step) {
                        (Some(h), Some(s)) => format!("{status}/{h} -> #{s}"),
                        (Some(h), None) => format!("{status}/{h}"),
                        _ => status.clone(),
                    };
                    out.push_str(&ictl_l10n::trf!(
                        "    * 用户补充 #{id} ({via}): {}\n",
                        "    * User note #{id} ({via}): {}\n",
                        truncate_chars(&text.replace('\n', " "), 64)
                    ));
                }
                TimelineItem::State { state } if state != "running" => {
                    out.push_str(&ictl_l10n::trf!("    · 状态切换 -> {state}\n", "    · State -> {state}\n"));
                }
                TimelineItem::Mode { mode, from } => {
                    if let Some(prev) = from {
                        out.push_str(&ictl_l10n::trf!(
                            "    · 模式切换: {prev} -> {mode}\n",
                            "    · Mode: {prev} -> {mode}\n"
                        ));
                    } else {
                        out.push_str(&ictl_l10n::trf!("    · 模式切换 -> {mode}\n", "    · Mode -> {mode}\n"));
                    }
                }
                TimelineItem::Annotate { style, annotation_kind, label, x, y, .. } => {
                    let coord = match (x, y) {
                        (Some(x), Some(y)) => format!(" @({x:.0},{y:.0})"),
                        _ => String::new(),
                    };
                    let lbl = label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|s| format!(": {}", truncate_chars(&s.replace('\n', " "), 48)))
                        .unwrap_or_default();
                    out.push_str(&ictl_l10n::trf!(
                        "    · 屏幕标注 [{style}/{annotation_kind}{coord}]{lbl}\n",
                        "    · Annotation [{style}/{annotation_kind}{coord}]{lbl}\n"
                    ));
                }
                TimelineItem::Control { action, by, step, approve, mode } => {
                    let actor = by.as_deref().unwrap_or("user");
                    let detail = match (step, approve, mode.as_deref()) {
                        (Some(s), Some(ok), _) => format!(" #{s} approve={ok}"),
                        (Some(s), None, _) => format!(" #{s}"),
                        (None, _, Some(m)) => format!(" -> {m}"),
                        _ => String::new(),
                    };
                    out.push_str(&ictl_l10n::trf!(
                        "    · 人工控制 ({actor}): {action}{detail}\n",
                        "    · Control ({actor}): {action}{detail}\n"
                    ));
                }
                TimelineItem::Confirm { .. } | TimelineItem::State { .. } | TimelineItem::Done { .. } => {}
            }
        }

        // Summary block
        let st = &self.stats;
        let success_rate = (st.ok_steps * 100).checked_div(st.total_steps).unwrap_or(0);
        out.push('\n');
        let extra = if st.dry_run_steps > 0 || st.annotations_count > 0 {
            ictl_l10n::trf!(
                " | 预演 {} 步 · 标注 {} 次",
                " | {} dry-run · {} annotation(s)",
                st.dry_run_steps,
                st.annotations_count
            )
        } else {
            String::new()
        };
        out.push_str(&ictl_l10n::trf!(
            "汇总: {} 步（成功 {} / 失败 {} / 拒绝 {} / 中止 {}，成功率 {}%） | 确认 {} 次（超时 {} 次） | 补充 {} 条{extra}\n",
            "Summary: {} steps ({} ok / {} err / {} rejected / {} stopped, {}% ok) | {} confirms ({} timeouts) | {} notes{extra}\n",
            st.total_steps,
            st.ok_steps,
            st.error_steps,
            st.rejected_steps,
            st.stopped_steps,
            success_rate,
            st.confirm_count,
            st.confirm_timeouts,
            st.notes_count
        ));
        if self.has_timings {
            out.push_str(&ictl_l10n::trf!(
                "耗时拆分: 步骤累计 {}  |  纯自动化 {}  |  人工等待 {}\n",
                "Latency split: step total {}  |  auto {}  |  human wait {}\n",
                format_duration_ms(st.step_total_ms),
                format_duration_ms(st.auto_ms),
                format_duration_ms(st.human_wait_ms)
            ));
        } else {
            out.push_str(&ictl_l10n::trf!(
                "耗时拆分: 步骤累计 {}（历史日志未记录 6 阶段 timings_ms）\n",
                "Latency split: step total {} (legacy log without 6-stage timings_ms)\n",
                format_duration_ms(st.step_total_ms)
            ));
        }

        // 6-stage percentile table
        let p = &st.percentiles;
        out.push('\n');
        out.push_str(&format!(
            "{:<10} | {:>5} | {:>9} | {:>8} | {:>8} | {:>8}\n",
            "Stage", "Count", "Sum", "P50", "P90", "Max"
        ));
        out.push_str(&"-".repeat(62));
        out.push('\n');
        for (name, lat) in [
            ("total", p.total),
            ("auto", p.auto),
            ("admit", p.admit),
            ("lock_wait", p.lock_wait),
            ("observe", p.observe),
            ("dispatch", p.dispatch),
            ("settle", p.settle),
        ] {
            if lat.count == 0 {
                out.push_str(&format!("{name:<10} | {:>5} | {:>9} | {:>8} | {:>8} | {:>8}\n", 0, "-", "-", "-", "-"));
            } else {
                out.push_str(&format!(
                    "{name:<10} | {:>5} | {:>9} | {:>8} | {:>8} | {:>8}\n",
                    lat.count,
                    format_duration_ms(lat.sum_ms),
                    format_ms_cell(lat.p50_ms),
                    format_ms_cell(lat.p90_ms),
                    format_ms_cell(lat.max_ms)
                ));
            }
        }

        if !st.slowest_steps.is_empty() {
            out.push('\n');
            out.push_str(ictl_l10n::tr!("最慢步骤 (Top 3, 按纯自动化耗时):\n", "Slowest steps (Top 3, by auto_ms):\n"));
            for s in &st.slowest_steps {
                let wait_note = if s.human_wait_ms > 0 {
                    format!(" (+wait {})", format_duration_ms(s.human_wait_ms))
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "  #{:<3} {:<22} [{}] auto={} total={}{}\n",
                    s.id,
                    s.tool,
                    s.status,
                    format_duration_ms(s.auto_ms),
                    format_duration_ms(s.total_ms),
                    wait_note
                ));
            }
        }

        if let Some(summary) = self.summary.as_deref().filter(|s| !s.is_empty()) {
            out.push('\n');
            out.push_str(&ictl_l10n::trf!("最终总结: {summary}\n", "Final summary: {summary}\n"));
        }

        out
    }
}

struct ReplayBuilder {
    ended_hint: Option<u64>,
    task: Option<TaskInfo>,
    summary: Option<String>,
    steps: Vec<ReplayedStep>,
    step_idx: HashMap<u64, usize>,
    step_timeline_idx: HashMap<u64, usize>,
    open_steps: Vec<u64>,
    note_timeline_idx: HashMap<u64, usize>,
    timeline: Vec<TimelineItem>,
    confirm_count: usize,
    confirm_timeouts: usize,
    notes_count: usize,
    annotations_count: usize,
    scope_added: Vec<String>,
    /// The `done` event says ordinary events were dropped past the log cap.
    capped: bool,
}

impl ReplayBuilder {
    fn new(ended_hint: Option<u64>) -> Self {
        Self {
            ended_hint,
            task: None,
            summary: None,
            steps: Vec::new(),
            step_idx: HashMap::new(),
            step_timeline_idx: HashMap::new(),
            open_steps: Vec::new(),
            note_timeline_idx: HashMap::new(),
            timeline: Vec::new(),
            confirm_count: 0,
            confirm_timeouts: 0,
            notes_count: 0,
            annotations_count: 0,
            scope_added: Vec::new(),
            capped: false,
        }
    }

    fn push(&mut self, event: &str, data: &Value, disk_t: Option<u64>) {
        match event {
            "task" => {
                if self.task.is_none() {
                    let s = |k: &str| data[k].as_str().unwrap_or_default().to_owned();
                    let apps = data["apps"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                        .unwrap_or_default();
                    let mode = data["mode"].as_str().and_then(ControlMode::parse).unwrap_or_default();
                    self.task = Some(TaskInfo {
                        id: s("id"),
                        title: s("title"),
                        owner: s("owner"),
                        udid: s("udid"),
                        state: "running".to_owned(),
                        started: data["started"].as_u64().unwrap_or(0),
                        ended: None,
                        steps: 0,
                        apps,
                        mode,
                    });
                }
            }
            "step" => {
                let Some(id) = data["id"].as_u64() else { return };
                let incoming_parent = data["parent_step"].as_u64();
                let incoming_status = data["status"].as_str();
                let incoming_dry_run = data["dry_run"].as_bool().unwrap_or(false);
                if let Some(&idx) = self.step_idx.get(&id) {
                    let step = &mut self.steps[idx];
                    if let Some(tool) = data["tool"].as_str()
                        && step.tool.is_empty()
                    {
                        step.tool = tool.to_owned();
                    }
                    if let Some(thought) = data["thought"].as_str() {
                        step.thought = Some(thought.to_owned());
                    }
                    if let Some(status) = incoming_status {
                        step.status = status.to_owned();
                        if is_terminal_step_status(status) {
                            self.open_steps.retain(|&s| s != id);
                        }
                    }
                    if incoming_dry_run {
                        step.dry_run = true;
                    }
                    if let Some(ms) = data["ms"].as_u64() {
                        step.ms = Some(ms);
                    }
                    if let Some(result) = data["result"].as_str() {
                        step.result = Some(result.to_owned());
                    }
                    if let Some(gesture) = data.get("gesture").filter(|v| !v.is_null()) {
                        step.gesture = Some(gesture.clone());
                    }
                    if let Some(parent) = incoming_parent {
                        step.parent_step = Some(parent);
                        if step.tool == "iphone_confirm" {
                            step.nested_confirm = true;
                        }
                    }
                    if let Some(tm_val) = data.get("timings_ms").filter(|v| !v.is_null())
                        && let Ok(tm) = serde_json::from_value::<StepTimingsMs>(tm_val.clone())
                    {
                        step.timings_ms = Some(tm);
                        // In PR-2+ logs, only standalone `iphone_confirm` emits `timings_ms` without `parent_step`;
                        // clear any open-step heuristic flag so a prior unclosed step cannot hide a standalone confirm.
                        if step.tool == "iphone_confirm" && step.parent_step.is_none() {
                            step.nested_confirm = false;
                        }
                    }
                    if let Some(&tl_idx) = self.step_timeline_idx.get(&id)
                        && let Some(TimelineItem::Step { status, ms, timings_ms, nested_confirm, dry_run, .. }) =
                            self.timeline.get_mut(tl_idx)
                    {
                        *status = step.status.clone();
                        *ms = step.ms;
                        *timings_ms = step.timings_ms;
                        *nested_confirm = step.nested_confirm;
                        *dry_run = step.dry_run;
                    }
                } else {
                    let tool = data["tool"].as_str().unwrap_or_default().to_owned();
                    let status = incoming_status.unwrap_or("running").to_owned();
                    let timings_ms = data
                        .get("timings_ms")
                        .filter(|v| !v.is_null())
                        .and_then(|v| serde_json::from_value::<StepTimingsMs>(v.clone()).ok());
                    let nested_confirm = tool == "iphone_confirm"
                        && (incoming_parent.is_some() || (!self.open_steps.is_empty() && timings_ms.is_none()));
                    let step = ReplayedStep {
                        id,
                        tool: tool.clone(),
                        args: data.get("args").cloned().unwrap_or(Value::Null),
                        thought: data["thought"].as_str().map(str::to_owned),
                        status: status.clone(),
                        ms: data["ms"].as_u64(),
                        timings_ms,
                        result: data["result"].as_str().map(str::to_owned),
                        gesture: data.get("gesture").filter(|v| !v.is_null()).cloned(),
                        parent_step: incoming_parent,
                        nested_confirm,
                        dry_run: incoming_dry_run,
                        confirm: None,
                    };
                    let idx = self.steps.len();
                    self.steps.push(step);
                    self.step_idx.insert(id, idx);
                    let tl_idx = self.timeline.len();
                    self.timeline.push(TimelineItem::Step {
                        id,
                        tool: tool.clone(),
                        status: status.clone(),
                        ms: data["ms"].as_u64(),
                        timings_ms,
                        nested_confirm,
                        dry_run: incoming_dry_run,
                    });
                    self.step_timeline_idx.insert(id, tl_idx);
                    if tool != "iphone_confirm" && !is_terminal_step_status(&status) {
                        self.open_steps.push(id);
                    }
                }
            }
            "confirm" => {
                let Some(step_id) = data["step"].as_u64() else { return };
                self.confirm_count += 1;
                let action = data["action"].as_str().unwrap_or_default().to_owned();
                let detail = data["detail"].as_str().unwrap_or_default().to_owned();
                let timeout_secs = data["timeout_secs"].as_u64();
                if let Some(&idx) = self.step_idx.get(&step_id) {
                    self.steps[idx].confirm = Some(ReplayedConfirm {
                        action: action.clone(),
                        detail: detail.clone(),
                        timeout_secs,
                        timed_out: false,
                        timeout_after_secs: None,
                    });
                }
                self.timeline.push(TimelineItem::Confirm { step: step_id, action, detail, timeout_secs });
            }
            "confirm_timeout" => {
                let Some(step_id) = data["step"].as_u64() else { return };
                let after_secs = data["after_secs"].as_u64().unwrap_or(0);
                self.confirm_timeouts += 1;
                if let Some(&idx) = self.step_idx.get(&step_id) {
                    let confirm = self.steps[idx].confirm.get_or_insert_with(|| ReplayedConfirm {
                        action: String::new(),
                        detail: String::new(),
                        timeout_secs: None,
                        timed_out: true,
                        timeout_after_secs: Some(after_secs),
                    });
                    confirm.timed_out = true;
                    confirm.timeout_after_secs = Some(after_secs);
                }
                self.timeline.push(TimelineItem::ConfirmTimeout { step: step_id, after_secs });
            }
            "note" => {
                let Some(id) = data["id"].as_u64() else { return };
                let status = data["status"].as_str().unwrap_or("pending").to_owned();
                let how = data["how"].as_str().map(str::to_owned);
                let step = data["step"].as_u64();
                let by = data["by"].as_str().map(str::to_owned);
                if let Some(&tl_idx) = self.note_timeline_idx.get(&id) {
                    if let Some(TimelineItem::Note {
                        text: existing_text,
                        status: existing_status,
                        how: existing_how,
                        step: existing_step,
                        by: existing_by,
                        ..
                    }) = self.timeline.get_mut(tl_idx)
                    {
                        if let Some(t) = data["text"].as_str() {
                            *existing_text = t.to_owned();
                        }
                        *existing_status = status;
                        if how.is_some() {
                            *existing_how = how;
                        }
                        if step.is_some() {
                            *existing_step = step;
                        }
                        if by.is_some() {
                            *existing_by = by;
                        }
                    }
                } else {
                    self.notes_count += 1;
                    let tl_idx = self.timeline.len();
                    self.timeline.push(TimelineItem::Note {
                        id,
                        text: data["text"].as_str().unwrap_or_default().to_owned(),
                        status,
                        how,
                        step,
                        by,
                    });
                    self.note_timeline_idx.insert(id, tl_idx);
                }
            }
            "state" => {
                if let Some(state) = data["state"].as_str() {
                    if let Some(task) = self.task.as_mut()
                        && task.ended.is_none()
                    {
                        task.state = state.to_owned();
                    }
                    self.timeline.push(TimelineItem::State { state: state.to_owned() });
                }
            }
            "capped" => {
                self.capped = true;
            }
            "scope" => {
                if let Some(apps) = data["apps"].as_array() {
                    let apps: Vec<String> = apps.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
                    if let Some(task) = self.task.as_mut() {
                        task.apps = apps;
                    }
                }
                if let Some(added) = data["added"].as_str().map(str::to_owned)
                    && !self.scope_added.contains(&added)
                {
                    self.scope_added.push(added);
                }
            }
            "mode" => {
                if let Some(mode) = data["mode"].as_str().and_then(ControlMode::parse) {
                    let from = data["from"].as_str().and_then(ControlMode::parse);
                    if let Some(task) = self.task.as_mut() {
                        task.mode = mode;
                    }
                    self.timeline.push(TimelineItem::Mode { mode, from });
                }
            }
            "annotate" => {
                self.annotations_count += 1;
                self.timeline.push(TimelineItem::Annotate {
                    style: data["style"].as_str().unwrap_or("guide").to_owned(),
                    annotation_kind: data["kind"].as_str().unwrap_or("box").to_owned(),
                    label: data["label"].as_str().map(str::to_owned),
                    x: data["x"].as_f64(),
                    y: data["y"].as_f64(),
                    width: data["width"].as_f64(),
                    height: data["height"].as_f64(),
                    x2: data["x2"].as_f64(),
                    y2: data["y2"].as_f64(),
                    ttl_ms: data["ttl_ms"].as_u64().unwrap_or(0),
                });
            }
            "control" => {
                if let Some(action) = data["action"].as_str() {
                    let mode = data["mode"].as_str().map(str::to_owned);
                    if action == "mode"
                        && let Some(parsed) = mode.as_deref().and_then(ControlMode::parse)
                        && let Some(task) = self.task.as_mut()
                    {
                        task.mode = parsed;
                    }
                    self.timeline.push(TimelineItem::Control {
                        action: action.to_owned(),
                        by: data["by"].as_str().map(str::to_owned),
                        step: data["step"].as_u64(),
                        approve: data["approve"].as_bool(),
                        mode,
                    });
                }
            }
            "done" => {
                let ok = data["ok"].as_bool().unwrap_or(false);
                let stopped = data["stopped"].as_bool().unwrap_or(false);
                let outcome = data["outcome"].as_str().map(str::to_owned).unwrap_or_else(|| {
                    if ok {
                        "completed"
                    } else if stopped {
                        "cancelled"
                    } else {
                        "failed"
                    }
                    .into()
                });
                let summary = data["summary"].as_str().unwrap_or_default().to_owned();
                let ended = data["ended"].as_u64().or(disk_t).or(self.ended_hint);
                // ordinary events were dropped from the log past its cap: what it shows is not the whole task
                self.capped |= data["capped"].as_bool().unwrap_or(false);
                if let Some(task) = self.task.as_mut() {
                    task.state = outcome.clone();
                    task.ended = ended;
                }
                self.summary = Some(summary.clone());
                self.timeline.push(TimelineItem::Done { ok, stopped, outcome, summary, ended });
            }
            _ => {}
        }
    }

    fn finish(self, truncated: bool) -> Result<TaskReplayReport, ReplayError> {
        let truncated = truncated || self.capped;
        let Some(mut task) = self.task else {
            return Err(ReplayError::MissingTaskHeader);
        };
        if task.id.is_empty() {
            return Err(ReplayError::MissingTaskHeader);
        }
        task.steps = self.steps.iter().map(|s| s.id).max().unwrap_or(0);
        if task.ended.is_none() && !task.active() {
            task.ended = self.ended_hint;
        }
        let wall_ms = task.ended.map(|e| e.saturating_sub(task.started));

        let mut ok_steps = 0usize;
        let mut error_steps = 0usize;
        let mut rejected_steps = 0usize;
        let mut stopped_steps = 0usize;
        let mut dry_run_steps = 0usize;
        let mut total_steps = 0usize;
        let mut step_total_ms = 0u64;
        let mut human_wait_ms = 0u64;
        let mut has_timings = false;
        let mut totals = StepTimingsMs::default();

        let mut p_total = Vec::new();
        let mut p_auto = Vec::new();
        let mut p_admit = Vec::new();
        let mut p_lock = Vec::new();
        let mut p_obs = Vec::new();
        let mut p_disp = Vec::new();
        let mut p_settle = Vec::new();
        let mut slow_candidates: Vec<SlowStepSummary> = Vec::new();

        for step in &self.steps {
            if step.nested_confirm {
                continue;
            }
            total_steps += 1;
            if step.dry_run {
                dry_run_steps += 1;
            }
            match step.status.as_str() {
                "ok" => ok_steps += 1,
                "error" => error_steps += 1,
                "rejected" => rejected_steps += 1,
                "stopped" => stopped_steps += 1,
                _ => {}
            }
            let total = step.timings_ms.map(|t| t.total).or(step.ms).unwrap_or(0);
            step_total_ms = step_total_ms.saturating_add(total);
            if let Some(tm) = step.timings_ms {
                has_timings = true;
                human_wait_ms = human_wait_ms.saturating_add(tm.human_wait);
                totals = totals.saturating_add(tm);
            }

            // Stage percentiles & slowest-step ranking cover completed tool steps (excluding standalone `iphone_confirm`).
            if step.tool != "iphone_confirm" && is_terminal_step_status(&step.status) {
                if let Some(tm) = step.timings_ms {
                    p_total.push(tm.total);
                    p_auto.push(tm.auto_ms());
                    p_admit.push(tm.admit);
                    p_lock.push(tm.lock_wait);
                    p_obs.push(tm.observe);
                    p_disp.push(tm.dispatch);
                    p_settle.push(tm.settle);
                    slow_candidates.push(SlowStepSummary {
                        id: step.id,
                        tool: step.tool.clone(),
                        status: step.status.clone(),
                        total_ms: tm.total,
                        human_wait_ms: tm.human_wait,
                        auto_ms: tm.auto_ms(),
                        thought: step.thought.clone(),
                        result: step.result.clone(),
                    });
                } else if let Some(ms) = step.ms {
                    p_total.push(ms);
                    p_auto.push(ms);
                    slow_candidates.push(SlowStepSummary {
                        id: step.id,
                        tool: step.tool.clone(),
                        status: step.status.clone(),
                        total_ms: ms,
                        human_wait_ms: 0,
                        auto_ms: ms,
                        thought: step.thought.clone(),
                        result: step.result.clone(),
                    });
                }
            }
        }

        slow_candidates.sort_by(|a, b| {
            b.auto_ms.cmp(&a.auto_ms).then_with(|| b.total_ms.cmp(&a.total_ms)).then_with(|| a.id.cmp(&b.id))
        });
        slow_candidates.truncate(3);

        let stats = ReplayStats {
            total_steps,
            ok_steps,
            error_steps,
            rejected_steps,
            stopped_steps,
            dry_run_steps,
            annotations_count: self.annotations_count,
            confirm_count: self.confirm_count,
            confirm_timeouts: self.confirm_timeouts,
            notes_count: self.notes_count,
            step_total_ms,
            human_wait_ms,
            auto_ms: step_total_ms.saturating_sub(human_wait_ms),
            timings_totals: has_timings.then_some(totals),
            percentiles: StagePercentiles {
                total: summarize_latency(p_total),
                auto: summarize_latency(p_auto),
                admit: summarize_latency(p_admit),
                lock_wait: summarize_latency(p_lock),
                observe: summarize_latency(p_obs),
                dispatch: summarize_latency(p_disp),
                settle: summarize_latency(p_settle),
            },
            slowest_steps: slow_candidates,
        };

        Ok(TaskReplayReport {
            schema_version: REPLAY_SCHEMA_VERSION,
            task,
            summary: self.summary,
            wall_ms,
            truncated,
            has_timings,
            scope_added: self.scope_added,
            steps: self.steps,
            timeline: self.timeline,
            stats,
        })
    }
}

fn is_terminal_step_status(status: &str) -> bool {
    matches!(status, "ok" | "error" | "rejected" | "stopped")
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Deterministic nearest-rank percentile computation (pure integer math, zero float drift).
fn summarize_latency(mut values: Vec<u64>) -> LatencySummary {
    let count = values.len();
    if count == 0 {
        return LatencySummary::default();
    }
    values.sort_unstable();
    let sum_ms = values.iter().copied().fold(0u64, u64::saturating_add);
    let rank = |pct: usize| -> u64 {
        let idx = (count * pct).div_ceil(100).saturating_sub(1).min(count - 1);
        values[idx]
    };
    LatencySummary { count, sum_ms, p50_ms: rank(50), p90_ms: rank(90), max_ms: values[count - 1] }
}

fn is_sensitive_arg_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "password"
            | "passcode"
            | "secret"
            | "token"
            | "api_key"
            | "apikey"
            | "access_token"
            | "refresh_token"
            | "authorization"
            | "cookie"
            | "otp"
            | "pin"
            | "credential"
            | "credentials"
            | "private_key"
            | "bark_key"
    )
}

fn redact_json_value(val: &mut Value, redact_fn: &mut impl FnMut(&str) -> String) {
    match val {
        Value::String(s) => *s = redact_fn(s),
        Value::Array(items) => {
            for item in items {
                redact_json_value(item, redact_fn);
            }
        }
        Value::Object(map) => {
            let secret_flag = map.get("secret").and_then(Value::as_bool).unwrap_or(false);
            let old = std::mem::take(map);
            let mut new_map = Map::with_capacity(old.len());
            for (k, mut v) in old {
                let force_redact = (secret_flag && k.eq_ignore_ascii_case("text")) || is_sensitive_arg_key(&k);
                if force_redact {
                    match &v {
                        // Preserve structural booleans/nulls (e.g., `"secret": true` flag on `iphone_type_text`).
                        Value::Bool(_) | Value::Null => {}
                        Value::String(s) if s.is_empty() || s == "<redacted>" => {}
                        _ => v = Value::String("<redacted>".to_owned()),
                    }
                } else {
                    redact_json_value(&mut v, redact_fn);
                }
                let rk = redact_fn(&k);
                new_map.insert(rk, v);
            }
            *map = new_map;
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub(crate) fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        let mins = secs / 60;
        let rem = secs % 60;
        format!("{mins}m{rem:02}s")
    }
}

fn format_ms_cell(ms: u64) -> String {
    if ms < 10_000 { format!("{ms}ms") } else { format_duration_ms(ms) }
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{head}…") } else { head }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_task_id_blocks_path_traversal_and_special_chars() {
        assert!(is_valid_task_id("a1b2c3d4e5f6"));
        assert!(is_valid_task_id("task_1-ABC"));
        assert!(!is_valid_task_id(""));
        assert!(!is_valid_task_id(".."));
        assert!(!is_valid_task_id("../secret"));
        assert!(!is_valid_task_id("a/b"));
        assert!(!is_valid_task_id(r"a\b"));
        assert!(!is_valid_task_id("a.jsonl"));
        assert!(!is_valid_task_id("a\0b"));
        assert!(!is_valid_task_id("a\"b"));
        assert!(!is_valid_task_id(&"a".repeat(129)));
    }

    #[test]
    fn replays_timings_deduplicates_nested_confirm_and_computes_percentiles() {
        let events = vec![
            TaskEvent {
                event: "task".into(),
                data: json!({"id": "abc123def456", "title": "Open Settings", "owner": "claude", "udid": "00008130-001A2B3C4D5E6F78", "started": 1_000, "apps": ["com.apple.Preferences"]}),
            },
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 1, "tool": "iphone_screenshot", "args": {}, "status": "running"}),
            },
            TaskEvent { event: "step".into(), data: json!({"id": 1, "thought": "Check screen first"}) },
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 1, "status": "ok", "ms": 120, "result": "ok", "timings_ms": {"admit": 2, "lock_wait": 3, "observe": 110, "dispatch": 0, "settle": 0, "total": 120}}),
            },
            // Step 2 triggers a nested implicit confirmation (step 3) with 2000ms human wait.
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 2, "tool": "iphone_tap_element", "args": {"text": "Pay"}, "status": "running"}),
            },
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 3, "tool": "iphone_confirm", "args": {"action": "Pay", "detail": "Confirm"}, "status": "waiting", "parent_step": 2}),
            },
            TaskEvent {
                event: "confirm".into(),
                data: json!({"step": 3, "action": "Pay", "detail": "Confirm", "timeout_secs": 120}),
            },
            TaskEvent {
                event: "control".into(),
                data: json!({"action": "confirm", "by": "viewer", "step": 3, "approve": true}),
            },
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 3, "status": "ok", "ms": 2000, "parent_step": 2, "result": "approved"}),
            },
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 2, "status": "ok", "ms": 2350, "result": "tapped", "timings_ms": {"admit": 2005, "human_wait": 2000, "lock_wait": 5, "observe": 90, "dispatch": 40, "settle": 180, "total": 2350}}),
            },
            // Standalone explicit iphone_confirm (step 4) that times out after 30s.
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 4, "tool": "iphone_confirm", "args": {"action": "Send", "detail": "Send SMS"}, "status": "waiting"}),
            },
            TaskEvent {
                event: "confirm".into(),
                data: json!({"step": 4, "action": "Send", "detail": "Send SMS", "timeout_secs": 30}),
            },
            TaskEvent { event: "confirm_timeout".into(), data: json!({"step": 4, "after_secs": 30}) },
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 4, "status": "rejected", "ms": 30_000, "result": "timed out", "timings_ms": {"admit": 30_000, "human_wait": 30_000, "lock_wait": 0, "observe": 0, "dispatch": 0, "settle": 0, "total": 30_000}}),
            },
            TaskEvent {
                event: "note".into(),
                data: json!({"id": 1, "text": "Use second account", "status": "pending", "by": "cli"}),
            },
            TaskEvent {
                event: "note".into(),
                data: json!({"id": 1, "status": "delivered", "how": "attached", "step": 2}),
            },
            TaskEvent {
                event: "done".into(),
                data: json!({"ok": true, "stopped": false, "outcome": "completed", "summary": "Done", "ended": 35_000}),
            },
        ];

        let report = TaskReplayReport::from_events(&events, None).unwrap();
        assert_eq!(report.schema_version, REPLAY_SCHEMA_VERSION);
        assert_eq!(report.wall_ms, Some(34_000));
        assert!(report.has_timings);
        assert!(!report.truncated);
        assert_eq!(report.steps[0].thought.as_deref(), Some("Check screen first"));
        assert!(report.steps[2].nested_confirm, "step 3 must be flagged as nested_confirm");
        assert!(!report.steps[3].nested_confirm, "step 4 is standalone iphone_confirm");
        assert!(report.steps[3].confirm.as_ref().unwrap().timed_out);

        // Nested confirm (step 3) must NOT be double-counted in total_steps, step_total_ms, or human_wait_ms.
        assert_eq!(report.stats.total_steps, 3);
        assert_eq!(report.stats.ok_steps, 2);
        assert_eq!(report.stats.rejected_steps, 1);
        assert_eq!(report.stats.confirm_count, 2);
        assert_eq!(report.stats.confirm_timeouts, 1);
        assert_eq!(report.stats.notes_count, 1);
        assert_eq!(report.stats.step_total_ms, 120 + 2350 + 30_000);
        assert_eq!(report.stats.human_wait_ms, 2000 + 30_000);
        assert_eq!(report.stats.auto_ms, 120 + 350);

        // Percentiles exclude iphone_confirm (steps 1 and 2 only: auto_ms = [120, 350]).
        assert_eq!(report.stats.percentiles.auto.count, 2);
        assert_eq!(report.stats.percentiles.auto.p50_ms, 120);
        assert_eq!(report.stats.percentiles.auto.p90_ms, 350);
        assert_eq!(report.stats.percentiles.auto.max_ms, 350);
        assert_eq!(report.stats.percentiles.observe.sum_ms, 200);
        assert_eq!(report.stats.slowest_steps.len(), 2);
        assert_eq!(report.stats.slowest_steps[0].id, 2);
        assert_eq!(report.stats.slowest_steps[0].auto_ms, 350);

        // Terminal output contains key columns and wait annotations.
        let txt = report.render_text();
        assert!(txt.contains("abc123def456"), "{txt}");
        assert!(txt.contains("[wait 2.0s]"), "{txt}");
        assert!(txt.contains("Use second account"), "{txt}");
    }

    #[test]
    fn jsonl_handles_legacy_logs_trailing_partial_line_and_redaction() {
        let jsonl = concat!(
            r#"{"t":1000,"seq":1,"event":"task","data":{"id":"legacy000001","title":"Login user@example.com on 192.168.1.9","owner":"cli","udid":"00008130-001A2B3C4D5E6F78","started":1000,"apps":[]}}"#,
            "\n",
            r#"{"t":1200,"seq":2,"event":"step","data":{"id":1,"tool":"iphone_type_text","args":{"text":"hunter2","secret":true,"api_key":"sk-abcdefghijklmnopqrstuv"},"status":"running"}}"#,
            "\n",
            // Legacy implicit nested confirm (no parent_step field) while step 1 is still open.
            r#"{"t":1250,"seq":3,"event":"step","data":{"id":2,"tool":"iphone_confirm","args":{"action":"Type","detail":"OTP 482910 验证码"},"status":"waiting"}}"#,
            "\n",
            r#"{"t":2250,"seq":4,"event":"step","data":{"id":2,"status":"ok","result":"ok"}}"#,
            "\n",
            r#"{"t":2500,"seq":5,"event":"step","data":{"id":1,"status":"ok","ms":1300,"result":"您的验证码是 482910"}}"#,
            "\n",
            r#"{"t":3000,"seq":6,"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"Authorization: Bearer secret-jwt-token-xyz"}}"#,
            "\n",
            r#"{"t":3001,"seq":7,"event":"state","data":{"state":"broken-half-line"#
        );

        let report = TaskReplayReport::from_jsonl_reader(jsonl.as_bytes()).unwrap();
        assert!(report.truncated);
        assert!(!report.has_timings);
        assert_eq!(report.stats.timings_totals, None);
        assert_eq!(report.wall_ms, Some(2_000), "must fall back to DiskLine.t on legacy done event");
        assert!(report.steps[1].nested_confirm, "legacy nested iphone_confirm must be detected");
        assert_eq!(report.stats.total_steps, 1);
        assert_eq!(report.stats.percentiles.observe.count, 0);
        assert_eq!(report.stats.percentiles.total.p50_ms, 1300);

        let redacted = report.redacted();
        let json_str = serde_json::to_string(&redacted).unwrap();
        assert!(!json_str.contains("00008130-001A2B3C4D5E6F78"), "{json_str}");
        assert!(!json_str.contains("user@example.com"), "{json_str}");
        assert!(!json_str.contains("192.168.1.9"), "{json_str}");
        assert!(!json_str.contains("hunter2"), "{json_str}");
        assert!(!json_str.contains("sk-abcdefghijklmnopqrstuv"), "{json_str}");
        assert!(!json_str.contains("482910"), "{json_str}");
        assert!(!json_str.contains("secret-jwt-token-xyz"), "{json_str}");
        assert_eq!(redacted.steps[0].args["secret"], json!(true), "boolean secret flag stays intact");
        assert_eq!(redacted.steps[0].args["text"], json!("<redacted>"));
        assert_eq!(redacted.steps[0].args["api_key"], json!("<redacted>"));

        // Strictly idempotent.
        assert_eq!(redacted.redacted(), redacted);
    }

    #[test]
    fn jsonl_reader_bounds_unterminated_oversized_single_line_without_oom() {
        struct CountingNoNewlineReader {
            remaining: usize,
            consumed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            chunk: [u8; 4096],
        }
        impl Read for CountingNoNewlineReader {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                let n = dst.len().min(self.remaining);
                dst[..n].fill(b'a');
                self.remaining -= n;
                self.consumed.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
                Ok(n)
            }
        }
        impl BufRead for CountingNoNewlineReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                let n = self.chunk.len().min(self.remaining);
                Ok(&self.chunk[..n])
            }
            fn consume(&mut self, amt: usize) {
                let n = amt.min(self.remaining);
                self.remaining -= n;
                self.consumed.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let consumed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader = CountingNoNewlineReader {
            remaining: MAX_REPLAY_BYTES + 4096,
            consumed: std::sync::Arc::clone(&consumed),
            chunk: [b'a'; 4096],
        };
        let err = TaskReplayReport::from_jsonl_reader(reader).unwrap_err();
        assert!(matches!(err, ReplayError::TooLarge { .. }), "expected TooLarge, got {err:?}");
        let read_bytes = consumed.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            read_bytes <= MAX_REPLAY_BYTES + 1,
            "oversized unterminated line read {read_bytes} bytes, exceeding MAX_REPLAY_BYTES + 1 ({})",
            MAX_REPLAY_BYTES + 1
        );
    }

    #[test]
    fn standalone_confirm_with_timings_is_not_hidden_by_prior_unclosed_step() {
        let events = vec![
            TaskEvent {
                event: "task".into(),
                data: json!({"id": "unclosed0001", "title": "Check", "owner": "claude", "udid": "U", "started": 1000, "apps": []}),
            },
            // Step 1 opened and never closed (e.g. lost closing event due to log cap/crash).
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 1, "tool": "iphone_tap", "args": {"x": 1, "y": 2}, "status": "running"}),
            },
            // Step 2 is a standalone `iphone_confirm` (no `parent_step`, closes WITH `timings_ms`).
            TaskEvent {
                event: "step".into(),
                data: json!({"id": 2, "tool": "iphone_confirm", "args": {"action": "Pay", "detail": "Confirm"}, "status": "waiting"}),
            },
            TaskEvent { event: "confirm".into(), data: json!({"step": 2, "action": "Pay", "detail": "Confirm"}) },
            TaskEvent {
                event: "step".into(),
                data: json!({
                    "id": 2,
                    "status": "ok",
                    "ms": 1500,
                    "result": "ok",
                    "timings_ms": {"admit": 1500, "human_wait": 1500, "lock_wait": 0, "observe": 0, "dispatch": 0, "settle": 0, "total": 1500}
                }),
            },
            TaskEvent {
                event: "done".into(),
                data: json!({"ok": true, "stopped": false, "outcome": "completed", "summary": "Done", "ended": 3000}),
            },
        ];

        let report = TaskReplayReport::from_events(&events, None).unwrap();
        let s2 = report.steps.iter().find(|s| s.id == 2).unwrap();
        assert!(!s2.nested_confirm, "standalone iphone_confirm with timings_ms must reset nested_confirm");
        let tl2 = report
            .timeline
            .iter()
            .find_map(|item| match item {
                TimelineItem::Step { id: 2, nested_confirm, .. } => Some(*nested_confirm),
                _ => None,
            })
            .unwrap();
        assert!(!tl2, "timeline entry for step 2 must also reset nested_confirm");
        assert_eq!(report.stats.human_wait_ms, 1500);
        assert_eq!(report.stats.step_total_ms, 1500);
    }

    /// A log whose ordinary events were skipped (past the cap, or a gap in `seq`) is incomplete, not complete
    #[test]
    fn a_log_with_skipped_events_is_marked_incomplete() {
        let with_gap = concat!(
            r#"{"t":1000,"seq":1,"event":"task","data":{"id":"capped000001","title":"Check","owner":"cli","udid":"U","started":1000,"apps":["com.apple.Preferences"]}}"#,
            "\n",
            r#"{"t":1100,"seq":2,"event":"step","data":{"id":1,"tool":"iphone_screenshot","args":{},"status":"running"}}"#,
            "\n",
            r#"{"t":1150,"seq":3,"event":"step","data":{"id":1,"status":"ok","ms":50,"result":"ok"}}"#,
            "\n",
            // events 4..9 were never written; the mandatory `done` still is
            r#"{"t":2000,"seq":10,"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"ok","ended":2000}}"#,
            "\n",
        );
        let report = TaskReplayReport::from_jsonl_reader(with_gap.as_bytes()).unwrap();
        assert!(report.truncated, "a jump in seq means events are missing");
        assert_eq!(report.stats.total_steps, 1, "the steps it has are still replayed");

        // the same up to `done`, which now says ordinary events were skipped (a log without seq numbers)
        let marked = concat!(
            r#"{"t":1000,"event":"task","data":{"id":"capped000001","title":"Check","owner":"cli","udid":"U","started":1000,"apps":[]}}"#,
            "\n",
            r#"{"t":2000,"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"ok","ended":2000,"capped":true}}"#,
            "\n",
        );
        assert!(TaskReplayReport::from_jsonl_reader(marked.as_bytes()).unwrap().truncated);
        let events: Vec<TaskEvent> = marked
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|v| TaskEvent { event: v["event"].as_str().unwrap_or_default().to_owned(), data: v["data"].clone() })
            .collect();
        assert!(TaskReplayReport::from_events(&events, None).unwrap().truncated, "the online path says so too");

        // a log without seq numbers and an ordinary `done` is complete (legacy logs)
        let legacy = concat!(
            r#"{"t":1000,"event":"task","data":{"id":"legacy000001","title":"old","owner":"cli","udid":"U","started":1000,"apps":[]}}"#,
            "\n",
            r#"{"t":2000,"event":"done","data":{"ok":true,"stopped":false,"outcome":"completed","summary":"ok","ended":2000}}"#,
            "\n",
        );
        assert!(!TaskReplayReport::from_jsonl_reader(legacy.as_bytes()).unwrap().truncated);
    }
}
