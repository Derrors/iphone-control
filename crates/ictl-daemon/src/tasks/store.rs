//! On-disk JSONL persistence, bounded ordered background writer, and single-pass restart recovery for task event logs.

use std::collections::VecDeque;
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, oneshot};

use crate::protocol::TaskEvent;

use super::{End, KEEP, Status, Task, TaskState, now_ms};

/// Ordinary events kept per task log before capping (well above burst tests; `task` and `done` are always kept).
pub(super) const MAX_LOG_EVENTS: usize = 16_384;
/// Maximum serialized byte size of a single task's `.jsonl` log before ordinary events stop being persisted (`task`
/// and `done` are always allowed through so restart recovery never misclassifies a finished task as `interrupted`).
pub(super) const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum number of ordinary (non-`task`/`done`) write commands queued for the background task-log writer.
pub(super) const WRITE_QUEUE_CAP: usize = 1024;
/// Maximum consecutive same-file appends coalesced per file open on the writer thread.
const MAX_COALESCE: usize = 64;

#[derive(serde::Deserialize)]
struct DiskLine {
    seq: Option<u64>,
    event: String,
    data: Value,
}

/// Outcome of reading a task log's first line during startup discovery.
pub(super) enum HeaderRead {
    /// Parsed `data.started` timestamp from the first line.
    Started(u64),
    /// The file was readable, but empty, truncated, invalid JSON, or missing a valid `task` header.
    Corrupt,
    /// Opening or reading failed with an OS I/O error (e.g. `PermissionDenied`, `EMFILE`); keep the file intact.
    Io(std::io::Error),
}

/// Outcome of single-pass streaming task restoration during startup.
pub(super) enum RestoreResult {
    Restored(Box<Task>),
    Corrupt,
    Io(std::io::Error),
}

enum WriteCmd {
    Append {
        state: Weak<Mutex<TaskState>>,
        file: PathBuf,
        seq: u64,
        line: String,
        essential: bool,
    },
    /// Best-effort append of a terminal `done` record after a task fell back to in-memory logging due to queue
    /// backpressure, so restart recovery still sees the terminal outcome without duplicating live/replayed events.
    BestEffortDone {
        file: PathBuf,
        line: String,
    },
    Remove(PathBuf),
    FlushSync(mpsc::SyncSender<()>),
    FlushAsync(oneshot::Sender<()>),
}

struct QueueState {
    items: VecDeque<WriteCmd>,
    ordinary_queued: usize,
    ordinary_cap: usize,
    closed: bool,
    #[cfg(test)]
    write_delay: Duration,
}

struct TaskWriterInner {
    queue: Mutex<QueueState>,
    cv: Condvar,
}

/// Bounded, FIFO-ordered background writer shared across all tasks in a [`super::Tasks`] instance.
///
/// Appends never perform blocking filesystem I/O on the daemon's `LocalSet` thread. When the queue is full under slow
/// disk backpressure, ordinary events fall back immediately to in-memory storage while essential `task`/`done` records
/// and deletion/flush barriers still proceed in order.
pub(super) struct TaskWriter {
    inner: Arc<TaskWriterInner>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl TaskWriter {
    pub(super) fn new() -> Self {
        Self::with_capacity(WRITE_QUEUE_CAP)
    }

    pub(super) fn with_capacity(ordinary_cap: usize) -> Self {
        Self {
            inner: Arc::new(TaskWriterInner {
                queue: Mutex::new(QueueState {
                    items: VecDeque::new(),
                    ordinary_queued: 0,
                    ordinary_cap,
                    closed: false,
                    #[cfg(test)]
                    write_delay: Duration::ZERO,
                }),
                cv: Condvar::new(),
            }),
            thread: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(super) fn set_test_limits(&self, ordinary_cap: usize, write_delay: Duration) {
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.ordinary_cap = ordinary_cap;
        q.write_delay = write_delay;
    }

    fn ensure_started(&self) -> bool {
        let mut slot = self.thread.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some() {
            return true;
        }
        let inner = self.inner.clone();
        match std::thread::Builder::new().name("ictl-tasklog".into()).spawn(move || writer_loop(inner)) {
            Ok(h) => {
                *slot = Some(h);
                true
            }
            Err(e) => {
                tracing::warn!("failed to spawn task-log writer thread: {e}");
                false
            }
        }
    }

    /// Enqueues an ordered append for `file`. Returns `false` if the bounded queue is full (for non-essential events)
    /// or the writer could not start, signaling the caller to fall back to in-memory logging immediately without
    /// blocking the `LocalSet`.
    pub(super) fn enqueue_append(
        &self,
        state: Weak<Mutex<TaskState>>,
        file: PathBuf,
        seq: u64,
        line: String,
        essential: bool,
    ) -> bool {
        if !self.ensure_started() {
            return false;
        }
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        if q.closed || (!essential && q.ordinary_queued >= q.ordinary_cap) {
            return false;
        }
        if !essential {
            q.ordinary_queued += 1;
        }
        q.items.push_back(WriteCmd::Append { state, file, seq, line, essential });
        self.inner.cv.notify_one();
        true
    }

    /// Enqueues a best-effort terminal `done` append after an earlier backpressure fallback.
    pub(super) fn enqueue_best_effort_done(&self, file: PathBuf, line: String) {
        if !self.ensure_started() {
            return;
        }
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        if q.closed {
            return;
        }
        q.items.push_back(WriteCmd::BestEffortDone { file, line });
        self.inner.cv.notify_one();
    }

    /// Enqueues an old log file removal ordered after any earlier appends to it.
    pub(super) fn enqueue_remove(&self, file: PathBuf) {
        if !self.ensure_started() {
            let _ = std::fs::remove_file(file);
            return;
        }
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        if q.closed {
            drop(q);
            let _ = std::fs::remove_file(file);
            return;
        }
        q.items.push_back(WriteCmd::Remove(file));
        self.inner.cv.notify_one();
    }

    /// Blocks up to `timeout` until all previously enqueued task-log writes have been processed.
    pub(super) fn flush(&self, timeout: Duration) {
        if self.thread.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            if q.closed {
                return;
            }
            q.items.push_back(WriteCmd::FlushSync(tx));
            self.inner.cv.notify_one();
        }
        let _ = rx.recv_timeout(timeout);
    }

    /// Asynchronously waits up to `timeout` until all previously enqueued task-log writes have been processed, without
    /// blocking the current tokio worker thread.
    pub(super) async fn flush_async(&self, timeout: Duration) {
        if self.thread.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
            return;
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            if q.closed {
                return;
            }
            q.items.push_back(WriteCmd::FlushAsync(tx));
            self.inner.cv.notify_one();
        }
        let _ = tokio::time::timeout(timeout, rx).await;
    }
}

impl Drop for TaskWriter {
    fn drop(&mut self) {
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            q.closed = true;
            self.inner.cv.notify_all();
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

struct PendingAppend {
    state: Weak<Mutex<TaskState>>,
    seq: u64,
    line: String,
    essential: bool,
}

fn writer_loop(inner: Arc<TaskWriterInner>) {
    loop {
        let (cmd, batch, delay) = {
            let mut q = inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            while q.items.is_empty() && !q.closed {
                q = inner.cv.wait(q).unwrap_or_else(|p| p.into_inner());
            }
            let Some(first) = q.items.pop_front() else {
                // Queue is empty and closed: exit cleanly after draining every enqueued record.
                return;
            };
            #[cfg(test)]
            let delay = q.write_delay;
            #[cfg(not(test))]
            let delay = Duration::ZERO;

            match first {
                WriteCmd::Append { state, file, seq, line, essential } => {
                    if !essential {
                        q.ordinary_queued = q.ordinary_queued.saturating_sub(1);
                    }
                    let mut batch = Vec::with_capacity(1);
                    batch.push(PendingAppend { state, seq, line, essential });
                    while batch.len() < MAX_COALESCE {
                        let same_file = matches!(q.items.front(), Some(WriteCmd::Append { file: f, .. }) if *f == file);
                        if !same_file {
                            break;
                        }
                        if let Some(WriteCmd::Append { state, seq, line, essential, .. }) = q.items.pop_front() {
                            if !essential {
                                q.ordinary_queued = q.ordinary_queued.saturating_sub(1);
                            }
                            batch.push(PendingAppend { state, seq, line, essential });
                        }
                    }
                    (Some(file), batch, delay)
                }
                other => {
                    drop(q);
                    handle_non_append(other, delay);
                    continue;
                }
            }
        };

        if let Some(file) = cmd {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            write_append_batch(&file, batch);
        }
    }
}

fn handle_non_append(cmd: WriteCmd, delay: Duration) {
    match cmd {
        WriteCmd::BestEffortDone { file, line } => {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let _ = append_line_atomic(&file, &line);
        }
        WriteCmd::Remove(file) => {
            let _ = std::fs::remove_file(file);
        }
        WriteCmd::FlushSync(tx) => {
            let _ = tx.send(());
        }
        WriteCmd::FlushAsync(tx) => {
            let _ = tx.send(());
        }
        WriteCmd::Append { .. } => unreachable!("handled in loop"),
    }
}

/// Writes a coalesced batch of appends to `file` using a single open/close while preserving per-line all-or-nothing
/// rollback and updating each task's `flushed_bytes` / in-memory fallback state.
fn write_append_batch(file: &Path, batch: Vec<PendingAppend>) {
    // Essential lines (`task` header and `done` terminal record) are always written even if a subsequent ordinary
    // burst triggered queue backpressure before the header finished flushing, so restart recovery still has the
    // header + terminal outcome on disk. Ordinary lines for tasks already in memory-fallback mode are skipped.
    let active: Vec<PendingAppend> = batch
        .into_iter()
        .filter(|item| {
            item.essential
                || item.state.upgrade().is_some_and(|st| st.lock().unwrap_or_else(|p| p.into_inner()).on_disk)
        })
        .collect();
    if active.is_empty() {
        return;
    }
    let mut handle = match std::fs::OpenOptions::new().create(true).append(true).open(file) {
        Ok(f) => f,
        Err(err) => {
            tracing::warn!("{}", ictl_l10n::log_trf!("写任务日志失败：{err}", "Writing the task log failed: {err}"));
            for item in active {
                fallback_to_memory(&item.state);
            }
            return;
        }
    };
    let mut pos = match handle.seek(SeekFrom::End(0)) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!("{}", ictl_l10n::log_trf!("写任务日志失败：{err}", "Writing the task log failed: {err}"));
            for item in active {
                fallback_to_memory(&item.state);
            }
            return;
        }
    };
    let mut failed = false;
    for item in active {
        if failed {
            fallback_to_memory(&item.state);
            continue;
        }
        // Check again in case this task fell back due to queue pressure while the previous item was being written.
        let still_on_disk = item.essential
            || item.state.upgrade().is_some_and(|st| st.lock().unwrap_or_else(|p| p.into_inner()).on_disk);
        if !still_on_disk {
            continue;
        }
        let line_bytes = item.line.as_bytes();
        // All of the line or none of it: a partial write (e.g. ENOSPC) is rolled back to `pos`.
        match handle.write_all(line_bytes) {
            Ok(()) => {
                pos += line_bytes.len() as u64;
                if let Some(st_arc) = item.state.upgrade() {
                    let mut st = st_arc.lock().unwrap_or_else(|p| p.into_inner());
                    if st.on_disk {
                        st.flushed_bytes = pos;
                        while st.pending_disk.front().is_some_and(|(s, _)| *s <= item.seq) {
                            st.pending_disk.pop_front();
                        }
                    }
                }
            }
            Err(err) => {
                let _ = handle.set_len(pos);
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!("写任务日志失败：{err}", "Writing the task log failed: {err}")
                );
                failed = true;
                fallback_to_memory(&item.state);
            }
        }
    }
}

fn fallback_to_memory(state: &Weak<Mutex<TaskState>>) {
    let Some(st_arc) = state.upgrade() else { return };
    let mut st = st_arc.lock().unwrap_or_else(|p| p.into_inner());
    if !st.on_disk {
        return;
    }
    st.disk_prefix_bytes = st.flushed_bytes;
    st.on_disk = false;
    while let Some(entry) = st.pending_disk.pop_front() {
        st.log.push(entry);
    }
}

/// Appends one serialized JSONL line atomically (rolling back any partial write) and returns the new length.
fn append_line_atomic(file: &Path, line: &str) -> std::io::Result<u64> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file)?;
    let end = f.seek(SeekFrom::End(0))?;
    f.write_all(line.as_bytes()).inspect_err(|_| {
        let _ = f.set_len(end);
    })?;
    Ok(end + line.len() as u64)
}

pub(super) fn encode_line(seq: u64, e: &TaskEvent) -> String {
    format!("{}\n", json!({"t": now_ms(), "seq": seq, "event": e.event, "data": e.data}))
}

/// Moves a confirmed corrupt task log out of the active directory into `<dir>/corrupt/` instead of deleting it
/// outright, while keeping the quarantine directory bounded.
pub(super) fn quarantine_corrupt(file: &Path) {
    let Some(parent) = file.parent() else { return };
    let Some(name) = file.file_name() else { return };
    let qdir = parent.join("corrupt");
    if let Err(err) = std::fs::create_dir_all(&qdir) {
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!(
                "任务日志内容损坏，但创建隔离目录失败（{}）：{err}",
                "Task log is corrupt, but creating the quarantine directory failed ({}): {err}",
                file.display()
            )
        );
        return;
    }
    let mut dest = qdir.join(name);
    if dest.exists() {
        let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("corrupt");
        dest = qdir.join(format!("{stem}-{}.jsonl", now_ms()));
    }
    match std::fs::rename(file, &dest) {
        Ok(()) => {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "任务日志内容损坏，已隔离到：{}",
                    "A corrupt task log was quarantined to: {}",
                    dest.display()
                )
            );
            prune_quarantine(&qdir);
        }
        Err(err) => {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "隔离损坏的任务日志失败，保留原文件（{}）：{err}",
                    "Quarantining a corrupt task log failed; keeping the file ({}): {err}",
                    file.display()
                )
            );
        }
    }
}

fn prune_quarantine(qdir: &Path) {
    let mut entries: Vec<_> = std::fs::read_dir(qdir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let p = e.path();
            let modified = e.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH);
            (modified, p)
        })
        .collect();
    if entries.len() <= KEEP {
        return;
    }
    entries.sort_by_key(|(t, _)| *t);
    let extra = entries.len().saturating_sub(KEEP);
    for (_, p) in entries.drain(..extra) {
        let _ = std::fs::remove_file(p);
    }
}

/// Reads at most the first `limit` bytes of `file` and parses each complete JSONL event together with its monotonic
/// sequence number. Legacy lines written without a `seq` field receive sequential numbers starting at 1.
pub(super) fn read_events_prefix(file: &Path, limit: u64) -> Vec<(u64, TaskEvent)> {
    if limit == 0 {
        return Vec::new();
    }
    let f = match std::fs::File::open(file) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!("读任务日志失败（{}）：{e}", "Reading a task log failed ({}): {e}", file.display())
            );
            return Vec::new();
        }
    };
    let mut reader = std::io::BufReader::new(f.take(limit));
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut fallback_seq: u64 = 0;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                if let Ok(line) = serde_json::from_slice::<DiskLine>(&buf) {
                    let seq = match line.seq {
                        Some(s) if s > 0 => {
                            fallback_seq = fallback_seq.max(s);
                            s
                        }
                        _ => {
                            fallback_seq += 1;
                            fallback_seq
                        }
                    };
                    out.push((seq, TaskEvent { event: line.event, data: line.data }));
                }
            }
            Err(e) => {
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "读任务日志失败（{}）：{e}",
                        "Reading a task log failed ({}): {e}",
                        file.display()
                    )
                );
                break;
            }
        }
    }
    out
}

/// Reads the first line of `file` to extract `data.started`, distinguishing OS I/O errors from confirmed corruption.
pub(super) fn first_started(file: &Path) -> HeaderRead {
    let f = match std::fs::File::open(file) {
        Ok(f) => f,
        Err(e) => return HeaderRead::Io(e),
    };
    let mut reader = std::io::BufReader::new(f);
    let mut buf = Vec::new();
    match reader.read_until(b'\n', &mut buf) {
        Err(e) => return HeaderRead::Io(e),
        Ok(0) => return HeaderRead::Corrupt,
        Ok(_) => {}
    }
    // A first line cut off before `\n` (power cut on the header) is truncated/corrupt.
    if !buf.ends_with(b"\n") {
        return HeaderRead::Corrupt;
    }
    match serde_json::from_slice::<Value>(&buf)
        .ok()
        .filter(|v| v["event"].as_str() == Some("task"))
        .and_then(|v| v["data"]["started"].as_u64())
    {
        Some(started) => HeaderRead::Started(started),
        None => HeaderRead::Corrupt,
    }
}

/// Restores a task from its JSONL log in a single streaming pass (no whole-file read into RAM, no second scan).
///
/// - Distinguishes OS I/O failures ([`RestoreResult::Io`]) from confirmed content corruption ([`RestoreResult::Corrupt`]).
/// - Truncates any trailing unterminated partial line (from a power cut) at the exact byte offset observed during the
///   streaming pass, before appending an `interrupted` `done` record for unfinished tasks.
pub(super) fn restore(file: &Path, writer: Option<Arc<TaskWriter>>) -> RestoreResult {
    let f = match std::fs::File::open(file) {
        Ok(f) => f,
        Err(e) => return RestoreResult::Io(e),
    };
    let modified_ms = f
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_millis() as u64));

    let mut reader = std::io::BufReader::new(f);
    let mut buf = Vec::new();
    let mut valid_bytes: u64 = 0;
    let mut has_trailing_partial = false;

    let mut first_event_seen = false;
    let mut first_task: Option<Value> = None;
    let mut max_step: Option<u64> = None;
    let mut done: Option<TaskEvent> = None;
    let mut last_seq: u64 = 0;
    let mut fallback_seq: u64 = 0;
    let mut stored_events: usize = 0;
    let mut undelivered: Vec<(u64, String)> = Vec::new();
    let mut last_note: u64 = 0;

    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Err(e) => return RestoreResult::Io(e),
            Ok(0) => break,
            Ok(n) => {
                if !buf.ends_with(b"\n") {
                    has_trailing_partial = true;
                    break;
                }
                valid_bytes += n as u64;
                if let Ok(line) = serde_json::from_slice::<DiskLine>(&buf) {
                    let seq = match line.seq {
                        Some(s) if s > 0 => {
                            fallback_seq = fallback_seq.max(s);
                            s
                        }
                        _ => {
                            fallback_seq += 1;
                            fallback_seq
                        }
                    };
                    last_seq = seq;
                    stored_events += 1;
                    if !first_event_seen {
                        first_event_seen = true;
                        if line.event == "task" {
                            first_task = Some(line.data.clone());
                        }
                    }
                    match line.event.as_str() {
                        "step" => {
                            if let Some(id) = line.data["id"].as_u64() {
                                max_step = Some(max_step.map_or(id, |m| m.max(id)));
                            }
                        }
                        "done" => {
                            done = Some(TaskEvent { event: line.event, data: line.data });
                        }
                        "note" => {
                            if let Some(id) = line.data["id"].as_u64() {
                                last_note = last_note.max(id);
                                match line.data["status"].as_str() {
                                    Some("pending") => {
                                        undelivered
                                            .push((id, line.data["text"].as_str().unwrap_or_default().to_owned()));
                                    }
                                    _ => undelivered.retain(|(i, _)| *i != id),
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    drop(reader);

    let Some(first) = first_task else {
        return RestoreResult::Corrupt;
    };
    let s = |k: &str| first[k].as_str().unwrap_or_default().to_owned();
    let id = s("id");
    if id.is_empty() {
        return RestoreResult::Corrupt;
    }

    let mut file_len = valid_bytes;
    if has_trailing_partial {
        let r = std::fs::OpenOptions::new().write(true).open(file).and_then(|f| f.set_len(valid_bytes));
        if let Err(e) = r {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!("截不掉任务日志的半行：{e}", "Couldn't cut a task log's half line: {e}")
            );
            file_len = std::fs::metadata(file).map(|m| m.len()).unwrap_or(valid_bytes);
        }
    }

    let status = match done.as_ref().and_then(|d| d.data["outcome"].as_str()) {
        Some("completed") => End::Completed,
        Some("cancelled") => End::Cancelled,
        Some("rejected") => End::Rejected,
        Some("abandoned") => End::Abandoned,
        Some("interrupted") => End::Interrupted,
        _ if done.is_some() => End::Failed,
        _ => End::Interrupted,
    };
    let task = Task {
        id,
        // nobody holds a token for a task from before this daemon started
        token: String::new(),
        title: s("title"),
        owner: s("owner"),
        udid: s("udid"),
        started: first["started"].as_u64().unwrap_or(0),
        opener: None,
        file: Some(file.to_owned()),
        writer,
        st: Arc::new(Mutex::new(TaskState {
            status: Status::Running,
            // read again from the file when wanted
            log: Vec::new(),
            pending_disk: VecDeque::new(),
            on_disk: true,
            flushed_bytes: file_len,
            disk_prefix_bytes: 0,
            next_seq: last_seq,
            stored_events,
            stored_bytes: file_len,
            capped: stored_events >= MAX_LOG_EVENTS || file_len >= MAX_LOG_BYTES,
            max_events: MAX_LOG_EVENTS,
            max_bytes: MAX_LOG_BYTES,
            next_step: max_step.unwrap_or(0) + 1,
            thought: None,
            last: None,
            in_flight: Vec::new(),
            taps_by_text: Vec::new(),
            recheck: false,
            confirm: None,
            rejected: false,
            ended: None,
            declined: Vec::new(),
            agent_below_opener: false,
            // the user's messages the agent hadn't been given: logged as not delivered when the task is interrupted
            said: undelivered,
            last_note,
            scope: first["apps"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default(),
        })),
        tx: broadcast::channel(16).0,
        changed: Notify::new(),
    };
    if done.is_none() {
        task.end(
            End::Interrupted,
            ictl_l10n::log_tr!(
                "守护进程重启了，任务中断。已经做完的操作不会撤销。",
                "The daemon restarted, so the task was interrupted. What was already done isn't undone."
            ),
        );
    } else {
        let mut st = task.lock();
        st.status = Status::Ended(status);
        st.ended = modified_ms;
    }
    RestoreResult::Restored(Box::new(task))
}
