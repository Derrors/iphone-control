//! On-disk JSONL persistence, bounded ordered background writer, and single-pass restart recovery for task event logs.

use std::collections::VecDeque;
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, oneshot};

use ictl_protocol::TaskEvent;

use super::{End, KEEP, Status, Task, TaskState, now_ms};

/// Ordinary events kept per task log before capping (well above burst tests; `task` and `done` are always kept).
pub(super) const MAX_LOG_EVENTS: usize = 16_384;
/// Maximum serialized byte size of a single task's `.jsonl` log before ordinary events stop being persisted (`task`
/// and `done` are always allowed through so restart recovery never misclassifies a finished task as `interrupted`).
pub(super) const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum consecutive lines written per file open for one task on the writer thread.
const MAX_COALESCE: usize = 64;
/// Initial retry delay after a transient OS I/O error on the task-log writer thread.
const RETRY_BASE: Duration = Duration::from_millis(100);
/// Maximum capped exponential backoff interval for automatic disk-recovery retries.
const RETRY_MAX: Duration = Duration::from_secs(2);
/// Tighter retry backoff cap during clean shutdown so files recovering within [`SHUTDOWN_BUDGET`] still flush in time.
const SHUTDOWN_RETRY_MAX: Duration = Duration::from_millis(500);
/// Total time budget shared across flushing and joining the background task-log writer thread on shutdown/drop.
pub(super) const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

/// One accepted task event waiting to be written (or retried after a transient OS I/O error) to [`Task::file`].
///
/// Stored strictly in monotonic `seq` order in [`TaskState::unflushed`] and popped strictly from the front only after
/// `write_all` confirms the contiguous prefix on disk.
pub(super) struct PendingLine {
    pub(super) seq: u64,
    pub(super) event: TaskEvent,
    pub(super) line: String,
    /// Writer generation when this line was emitted, so flush barriers only wait for lines emitted before the barrier.
    pub(super) generation: u64,
}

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

struct DirtyTask {
    state: Weak<Mutex<TaskState>>,
    file: PathBuf,
    /// Generation of the oldest unflushed line in this task's `unflushed` deque.
    min_generation: u64,
}

enum FlushReply {
    Sync(mpsc::SyncSender<()>),
    Async(oneshot::Sender<()>),
}

impl FlushReply {
    fn send(self) {
        match self {
            Self::Sync(tx) => {
                let _ = tx.send(());
            }
            Self::Async(tx) => {
                let _ = tx.send(());
            }
        }
    }
}

struct FlushWaiter {
    target_generation: u64,
    reply: FlushReply,
}

struct RetryTask {
    state: Weak<Mutex<TaskState>>,
    file: PathBuf,
    next_attempt: Instant,
    backoff: Duration,
}

struct PendingRetry {
    state: Weak<Mutex<TaskState>>,
    file: PathBuf,
    generation: u64,
    prev_backoff: Option<Duration>,
}

struct QueueState {
    /// Tasks with unflushed lines ready to write (at most one entry per task).
    dirty: VecDeque<DirtyTask>,
    /// Evicted log files waiting to be deleted, tagged with the generation at eviction time.
    removes: VecDeque<(PathBuf, u64)>,
    /// Tasks whose previous write hit a transient OS I/O error (e.g. `PermissionDenied`, `ENOSPC`).
    /// Retried automatically on capped exponential backoff ([`RETRY_BASE`]..=[`RETRY_MAX`]) so even idle completed
    /// tasks flush once the disk recovers, and also activated immediately on explicit `flush()` / `shutdown()`.
    retry_tasks: Vec<RetryTask>,
    /// One-shot retries activated by a flush or shutdown barrier, tagged with that barrier's generation.
    pending_retries: VecDeque<PendingRetry>,
    /// Flush barriers waiting until all work with `generation <= target_generation` has been processed.
    flushes: VecDeque<FlushWaiter>,
    closed: bool,
    exited: bool,
    /// Shared deadline established on the first shutdown/drop call so `Daemon::shutdown` + `Drop` never wait twice
    /// and a wedged filesystem cannot stall daemon exit beyond the budget.
    shutdown_deadline: Option<Instant>,
    #[cfg(test)]
    write_delay: Duration,
    #[cfg(test)]
    shutdown_budget: Duration,
}

impl QueueState {
    fn has_work_up_to(&self, target: u64) -> bool {
        self.dirty.iter().any(|d| d.min_generation <= target)
            || self.removes.iter().any(|(_, g)| *g <= target)
            || self.pending_retries.iter().any(|r| r.generation <= target)
    }

    fn drain_ready_flushes(&mut self) -> Vec<FlushReply> {
        let mut ready = Vec::new();
        while let Some(front) = self.flushes.front() {
            if self.has_work_up_to(front.target_generation) {
                break;
            }
            if let Some(w) = self.flushes.pop_front() {
                ready.push(w.reply);
            }
        }
        ready
    }

    fn activate_retries(&mut self, generation: u64, reset_backoff: bool) {
        for r in self.retry_tasks.drain(..) {
            if r.state.strong_count() == 0 {
                continue;
            }
            if !self.pending_retries.iter().any(|p| p.file == r.file) {
                self.pending_retries.push_back(PendingRetry {
                    state: r.state,
                    file: r.file,
                    generation,
                    prev_backoff: (!reset_backoff).then_some(r.backoff),
                });
            }
        }
    }

    fn record_retry(&mut self, state: Weak<Mutex<TaskState>>, file: PathBuf, prev_backoff: Option<Duration>) {
        self.retry_tasks.retain(|r| r.state.strong_count() > 0 && r.file != file);
        let max_backoff = if self.closed { SHUTDOWN_RETRY_MAX } else { RETRY_MAX };
        let backoff = prev_backoff.map_or(RETRY_BASE, |b| b.saturating_mul(2)).min(max_backoff);
        self.retry_tasks.push(RetryTask { state, file, next_attempt: Instant::now() + backoff, backoff });
    }

    fn pop_due_retry(&mut self, now: Instant) -> Option<RetryTask> {
        self.retry_tasks.retain(|r| r.state.strong_count() > 0);
        let idx = self
            .retry_tasks
            .iter()
            .enumerate()
            .filter(|(_, r)| r.next_attempt <= now)
            .min_by_key(|(_, r)| r.next_attempt)
            .map(|(i, _)| i)?;
        Some(self.retry_tasks.remove(idx))
    }

    fn next_retry_at(&mut self) -> Option<Instant> {
        self.retry_tasks.retain(|r| r.state.strong_count() > 0);
        self.retry_tasks.iter().map(|r| r.next_attempt).min()
    }
}

struct TaskWriterInner {
    generation: AtomicU64,
    #[cfg(test)]
    write_attempts: AtomicU64,
    queue: Mutex<QueueState>,
    cv: Condvar,
}

/// Ordered background writer shared across all tasks in a [`super::Tasks`] instance.
///
/// Every task owns its single ordered `TaskState::unflushed` queue (bounded by `MAX_LOG_EVENTS` / `MAX_LOG_BYTES`).
/// Foreground `emit()` never blocks on disk I/O; the writer thread always drains strictly from the front of each
/// task's queue in contiguous sequence order, retries unwritten lines after transient I/O errors once the disk is
/// writable again, and isolates flush barriers by generation so subscribing to an older task never reorders or blocks
/// on newer tasks. Shutdown and `Drop` share a single bounded deadline so a wedged filesystem cannot stall daemon exit.
pub(super) struct TaskWriter {
    inner: Arc<TaskWriterInner>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl TaskWriter {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(TaskWriterInner {
                generation: AtomicU64::new(1),
                #[cfg(test)]
                write_attempts: AtomicU64::new(0),
                queue: Mutex::new(QueueState {
                    dirty: VecDeque::new(),
                    removes: VecDeque::new(),
                    retry_tasks: Vec::new(),
                    pending_retries: VecDeque::new(),
                    flushes: VecDeque::new(),
                    closed: false,
                    exited: false,
                    shutdown_deadline: None,
                    #[cfg(test)]
                    write_delay: Duration::ZERO,
                    #[cfg(test)]
                    shutdown_budget: SHUTDOWN_BUDGET,
                }),
                cv: Condvar::new(),
            }),
            thread: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(super) fn write_attempts(&self) -> u64 {
        self.inner.write_attempts.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn set_test_delay(&self, write_delay: Duration) {
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.write_delay = write_delay;
    }

    #[cfg(test)]
    pub(super) fn set_test_shutdown_budget(&self, budget: Duration) {
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.shutdown_budget = budget;
    }

    fn default_shutdown_budget(&self) -> Duration {
        #[cfg(test)]
        {
            self.inner.queue.lock().unwrap_or_else(|p| p.into_inner()).shutdown_budget
        }
        #[cfg(not(test))]
        {
            SHUTDOWN_BUDGET
        }
    }

    pub(super) fn current_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    fn ensure_started(&self) -> bool {
        let mut slot = self.thread.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some() {
            return true;
        }
        if self.inner.queue.lock().unwrap_or_else(|p| p.into_inner()).closed {
            return false;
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

    /// Schedules a task with unflushed lines onto the writer queue. Returns `false` if the writer is already closed or
    /// failed to start.
    pub(super) fn schedule(&self, state: Weak<Mutex<TaskState>>, file: PathBuf, min_generation: u64) -> bool {
        if !self.ensure_started() {
            return false;
        }
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        if q.closed {
            return false;
        }
        q.retry_tasks.retain(|r| r.file != file);
        q.dirty.push_back(DirtyTask { state, file, min_generation });
        self.inner.cv.notify_one();
        true
    }

    /// Enqueues an old log file removal ordered with respect to the current writer generation.
    pub(super) fn enqueue_remove(&self, file: PathBuf) {
        if !self.ensure_started() {
            let _ = std::fs::remove_file(file);
            return;
        }
        let generation = self.current_generation();
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        if q.closed {
            drop(q);
            let _ = std::fs::remove_file(file);
            return;
        }
        q.retry_tasks.retain(|r| r.file != file);
        q.pending_retries.retain(|r| r.file != file);
        q.removes.push_back((file, generation));
        self.inner.cv.notify_one();
    }

    /// Blocks up to `timeout` until all task-log writes and removals emitted before this call have been processed.
    pub(super) fn flush(&self, timeout: Duration) {
        if self.thread.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
            return;
        }
        let target_generation = self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            if q.closed {
                return;
            }
            q.activate_retries(target_generation, false);
            q.flushes.push_back(FlushWaiter { target_generation, reply: FlushReply::Sync(tx) });
            self.inner.cv.notify_one();
        }
        let _ = rx.recv_timeout(timeout);
    }

    /// Asynchronously waits up to `timeout` until all task-log writes and removals emitted before this call have been
    /// processed, without blocking the current tokio worker thread or waiting for tasks created afterward.
    pub(super) async fn flush_async(&self, timeout: Duration) {
        if self.thread.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
            return;
        }
        let target_generation = self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            if q.closed {
                return;
            }
            q.activate_retries(target_generation, false);
            q.flushes.push_back(FlushWaiter { target_generation, reply: FlushReply::Async(tx) });
            self.inner.cv.notify_one();
        }
        let _ = tokio::time::timeout(timeout, rx).await;
    }

    /// Closes the writer and waits up to the shared shutdown budget for queued/retried writes to drain and the
    /// background thread to exit. Subsequent calls (including [`Drop`]) reuse the same deadline and return immediately
    /// once elapsed, detaching a wedged writer thread instead of stalling daemon exit.
    pub(super) fn shutdown(&self) {
        self.shutdown_within(self.default_shutdown_budget());
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn is_shutdown(&self) -> bool {
        let q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.closed && q.exited
    }

    pub(super) fn shutdown_within(&self, budget: Duration) {
        let has_thread = self.thread.lock().unwrap_or_else(|p| p.into_inner()).is_some();
        let target_generation = self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let mut q = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = *q.shutdown_deadline.get_or_insert_with(|| Instant::now() + budget);
        if !q.closed {
            q.activate_retries(target_generation, true);
            q.closed = true;
        }
        self.inner.cv.notify_all();
        if !has_thread {
            q.exited = true;
            return;
        }
        while !q.exited {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (guard, res) = self.inner.cv.wait_timeout(q, remaining).unwrap_or_else(|p| p.into_inner());
            q = guard;
            if res.timed_out() {
                break;
            }
        }
        let exited = q.exited;
        drop(q);
        let handle = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take();
        if exited {
            if let Some(h) = handle {
                let _ = h.join();
            }
        } else if handle.is_some() {
            tracing::warn!(
                "{}",
                ictl_l10n::log_tr!(
                    "等待任务日志写入线程退出超时，放弃等待以保证守护进程按时退出",
                    "Timed out waiting for the task-log writer thread to exit; detaching so the daemon exits on time"
                )
            );
        }
    }
}

impl Drop for TaskWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct WriterExitGuard(Arc<TaskWriterInner>);

impl Drop for WriterExitGuard {
    fn drop(&mut self) {
        let mut q = self.0.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.flushes.clear();
        q.exited = true;
        self.0.cv.notify_all();
    }
}

enum NextWork {
    WriteTask {
        state: Weak<Mutex<TaskState>>,
        file: PathBuf,
        delay: Duration,
        from_retry: bool,
        prev_backoff: Option<Duration>,
    },
    Remove(PathBuf),
    FlushReplies(Vec<FlushReply>),
    Exit,
}

fn writer_loop(inner: Arc<TaskWriterInner>) {
    let _exit = WriterExitGuard(inner.clone());
    loop {
        let work = {
            let mut q = inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if let Some(deadline) = q.shutdown_deadline
                    && Instant::now() >= deadline
                {
                    return;
                }
                let ready = q.drain_ready_flushes();
                if !ready.is_empty() {
                    break NextWork::FlushReplies(ready);
                }

                #[cfg(test)]
                let delay = q.write_delay;
                #[cfg(not(test))]
                let delay = Duration::ZERO;

                if q.dirty.is_empty() && q.removes.is_empty() && q.pending_retries.is_empty() {
                    let now = Instant::now();
                    if let Some(r) = q.pop_due_retry(now) {
                        break NextWork::WriteTask {
                            state: r.state,
                            file: r.file,
                            delay,
                            from_retry: true,
                            prev_backoff: Some(r.backoff),
                        };
                    }
                    if let Some(due) = q.next_retry_at() {
                        if q.closed {
                            let Some(deadline) = q.shutdown_deadline else {
                                break NextWork::Exit;
                            };
                            // Exit cleanly once no further backoff retry can run before the shared shutdown deadline.
                            if due >= deadline {
                                break NextWork::Exit;
                            }
                        }
                        let wait = due.saturating_duration_since(now);
                        if !wait.is_zero() {
                            q = inner.cv.wait_timeout(q, wait).unwrap_or_else(|p| p.into_inner()).0;
                        }
                    } else if q.closed {
                        break NextWork::Exit;
                    } else {
                        q = inner.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                    }
                    continue;
                }

                // When a flush barrier is waiting, prioritize work emitted up to that barrier's generation so newly
                // opened tasks (higher generation) neither stall the flush nor get reordered.
                if let Some(target) = q.flushes.front().map(|f| f.target_generation) {
                    if let Some(idx) = q.dirty.iter().position(|d| d.min_generation <= target) {
                        let task = q.dirty.remove(idx).expect("index valid");
                        break NextWork::WriteTask {
                            state: task.state,
                            file: task.file,
                            delay,
                            from_retry: false,
                            prev_backoff: None,
                        };
                    }
                    if let Some(idx) = q.pending_retries.iter().position(|r| r.generation <= target) {
                        let r = q.pending_retries.remove(idx).expect("index valid");
                        break NextWork::WriteTask {
                            state: r.state,
                            file: r.file,
                            delay,
                            from_retry: true,
                            prev_backoff: r.prev_backoff,
                        };
                    }
                    if let Some(idx) = q.removes.iter().position(|(_, g)| *g <= target) {
                        let (file, _) = q.removes.remove(idx).expect("index valid");
                        q.dirty.retain(|d| d.file != file);
                        q.retry_tasks.retain(|r| r.file != file);
                        q.pending_retries.retain(|r| r.file != file);
                        break NextWork::Remove(file);
                    }
                } else if !q.closed
                    && let Some(r) = q.pop_due_retry(Instant::now())
                {
                    break NextWork::WriteTask {
                        state: r.state,
                        file: r.file,
                        delay,
                        from_retry: true,
                        prev_backoff: Some(r.backoff),
                    };
                }

                // Otherwise drain dirty tasks, removals, and pending retries in generation order.
                let next_dirty_gen = q.dirty.front().map(|d| d.min_generation);
                let next_remove_gen = q.removes.front().map(|(_, g)| *g);
                if next_remove_gen.is_some_and(|rg| next_dirty_gen.is_none_or(|dg| rg < dg)) {
                    let (file, _) = q.removes.pop_front().expect("checked non-empty");
                    q.dirty.retain(|d| d.file != file);
                    q.retry_tasks.retain(|r| r.file != file);
                    q.pending_retries.retain(|r| r.file != file);
                    break NextWork::Remove(file);
                } else if let Some(task) = q.dirty.pop_front() {
                    break NextWork::WriteTask {
                        state: task.state,
                        file: task.file,
                        delay,
                        from_retry: false,
                        prev_backoff: None,
                    };
                } else if let Some(r) = q.pending_retries.pop_front() {
                    break NextWork::WriteTask {
                        state: r.state,
                        file: r.file,
                        delay,
                        from_retry: true,
                        prev_backoff: r.prev_backoff,
                    };
                } else if let Some((file, _)) = q.removes.pop_front() {
                    q.dirty.retain(|d| d.file != file);
                    q.retry_tasks.retain(|r| r.file != file);
                    q.pending_retries.retain(|r| r.file != file);
                    break NextWork::Remove(file);
                }
            }
        };

        match work {
            NextWork::FlushReplies(replies) => {
                for r in replies {
                    r.send();
                }
            }
            NextWork::Remove(file) => {
                let _ = std::fs::remove_file(file);
            }
            NextWork::WriteTask { state, file, delay, from_retry, prev_backoff } => {
                write_task_batch(&inner, &state, &file, delay, from_retry, prev_backoff);
            }
            NextWork::Exit => return,
        }
    }
}

/// Drains up to [`MAX_COALESCE`] entries strictly from the front of one task's `unflushed` deque in contiguous
/// sequence order. On transient OS I/O errors, leaves unwritten lines intact in `unflushed` and registers the task for
/// capped exponential-backoff retry (plus immediate activation on explicit `flush()` / `shutdown()`).
///
/// Strictly maintains `TaskState -> QueueState` lock order (never holds `QueueState` while locking `TaskState`).
fn write_task_batch(
    inner: &TaskWriterInner,
    state: &Weak<Mutex<TaskState>>,
    file: &Path,
    delay: Duration,
    from_retry: bool,
    prev_backoff: Option<Duration>,
) {
    let Some(st_arc) = state.upgrade() else {
        return;
    };
    let (batch, truncate_to): (Vec<(u64, String)>, Option<u64>) = {
        let mut st = st_arc.lock().unwrap_or_else(|p| p.into_inner());
        if st.evicted || st.unflushed.is_empty() {
            if !from_retry {
                st.writer_queued = false;
            }
            st.writer_retry = false;
            return;
        }
        if from_retry {
            if st.writer_queued {
                // Already actively scheduled on `dirty` by a concurrent `emit()`.
                return;
            }
            st.writer_queued = true;
            st.writer_retry = false;
        }
        (st.unflushed.iter().take(MAX_COALESCE).map(|p| (p.seq, p.line.clone())).collect(), st.truncate_to)
    };

    #[cfg(test)]
    inner.write_attempts.fetch_add(1, Ordering::SeqCst);

    if !delay.is_zero() {
        std::thread::sleep(delay);
    }

    let mut written_count: usize = 0;
    let mut last_written_seq: u64 = 0;
    let mut final_pos: u64 = 0;
    let mut io_failed = false;
    let mut truncated = false;

    match std::fs::OpenOptions::new().create(true).append(true).open(file) {
        Ok(mut handle) => match handle.seek(SeekFrom::End(0)) {
            Ok(mut pos) => {
                // If startup recovery observed an unterminated half-line while the file was read-only, truncate back to
                // the last complete newline before appending so the first recovery line is never glued onto garbage.
                let mut ready_to_append = true;
                if let Some(target_len) = truncate_to {
                    if pos > target_len {
                        match handle.set_len(target_len).and_then(|()| handle.seek(SeekFrom::End(0))) {
                            Ok(new_pos) => {
                                pos = new_pos;
                                truncated = true;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "{}",
                                    ictl_l10n::log_trf!(
                                        "截不掉任务日志的半行：{err}",
                                        "Couldn't cut a task log's half line: {err}"
                                    )
                                );
                                io_failed = true;
                                ready_to_append = false;
                            }
                        }
                    } else {
                        truncated = true;
                    }
                }
                if ready_to_append {
                    for (seq, line) in &batch {
                        let line_bytes = line.as_bytes();
                        // All of the line or none of it: a partial write (e.g. ENOSPC) is rolled back to `pos`.
                        match handle.write_all(line_bytes) {
                            Ok(()) => {
                                pos += line_bytes.len() as u64;
                                final_pos = pos;
                                written_count += 1;
                                last_written_seq = *seq;
                            }
                            Err(err) => {
                                let _ = handle.set_len(pos);
                                tracing::warn!(
                                    "{}",
                                    ictl_l10n::log_trf!("写任务日志失败：{err}", "Writing the task log failed: {err}")
                                );
                                io_failed = true;
                                break;
                            }
                        }
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!("写任务日志失败：{err}", "Writing the task log failed: {err}")
                );
                io_failed = true;
            }
        },
        Err(err) => {
            tracing::warn!("{}", ictl_l10n::log_trf!("写任务日志失败：{err}", "Writing the task log failed: {err}"));
            io_failed = true;
        }
    }

    let mut st = st_arc.lock().unwrap_or_else(|p| p.into_inner());
    if truncated {
        st.truncate_to = None;
    }
    if written_count > 0 && !st.evicted {
        // Confirm strictly contiguous prefix only: every popped item must match the exact front sequence number.
        let mut popped = 0;
        for (written_seq, _) in batch.iter().take(written_count) {
            if st.unflushed.front().is_some_and(|p| p.seq == *written_seq) {
                st.unflushed.pop_front();
                popped += 1;
            } else {
                break;
            }
        }
        if popped == written_count {
            st.flushed_bytes = final_pos;
            st.flushed_seq = last_written_seq;
        }
    }

    if st.evicted || st.unflushed.is_empty() {
        st.writer_queued = false;
        st.writer_retry = false;
        return;
    }

    if io_failed {
        st.writer_queued = false;
        st.writer_retry = true;
        // Reset backoff to RETRY_BASE if this attempt still made forward progress; otherwise double up to RETRY_MAX.
        // Never spin-requeue onto `dirty` on I/O failure (even when > MAX_COALESCE lines remain queued).
        let next_prev = if written_count > 0 { None } else { prev_backoff };
        let mut q = inner.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.record_retry(state.clone(), file.to_owned(), next_prev);
        return;
    }

    // Batch succeeded with more unflushed lines remaining: re-schedule immediately in strict order.
    let next_min_generation = st.unflushed.front().expect("checked non-empty").generation;
    st.writer_queued = true;
    st.writer_retry = false;
    let mut q = inner.queue.lock().unwrap_or_else(|p| p.into_inner());
    q.dirty.push_back(DirtyTask { state: state.clone(), file: file.to_owned(), min_generation: next_min_generation });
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
    let mut mode = ictl_protocol::ControlMode::Drive;
    let mut open_steps: Vec<u64> = Vec::new();
    let mut updated_scope: Option<Vec<String>> = None;
    let mut saw_capped = false;
    let mut prev_explicit_seq: Option<u64> = None;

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
                            if prev_explicit_seq.is_some_and(|prev| s > prev + 1) {
                                saw_capped = true;
                            }
                            prev_explicit_seq = Some(prev_explicit_seq.map_or(s, |prev| prev.max(s)));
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
                            if let Some(m) = line.data["mode"].as_str().and_then(ictl_protocol::ControlMode::parse) {
                                mode = m;
                            }
                            first_task = Some(line.data.clone());
                        }
                    }
                    match line.event.as_str() {
                        "step" => {
                            if let Some(id) = line.data["id"].as_u64() {
                                max_step = Some(max_step.map_or(id, |m| m.max(id)));
                                // a step is under way from its open event until its closing one; a late thought is
                                // no closing event
                                if matches!(line.data["status"].as_str(), Some("ok" | "error" | "rejected" | "stopped"))
                                {
                                    open_steps.retain(|&s| s != id);
                                } else if line.data.get("tool").is_some() {
                                    open_steps.retain(|&s| s != id);
                                    open_steps.push(id);
                                }
                            }
                        }
                        "scope" => {
                            if let Some(apps) = line.data["apps"].as_array() {
                                updated_scope =
                                    Some(apps.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect());
                            }
                        }
                        "mode" => {
                            if let Some(m) = line.data["mode"].as_str().and_then(ictl_protocol::ControlMode::parse) {
                                mode = m;
                            }
                        }
                        "control" if line.data["action"].as_str() == Some("mode") => {
                            if let Some(m) = line.data["mode"].as_str().and_then(ictl_protocol::ControlMode::parse) {
                                mode = m;
                            }
                        }
                        "capped" => {
                            saw_capped = true;
                        }
                        "done" => {
                            if line.data["capped"].as_bool().unwrap_or(false) {
                                saw_capped = true;
                            }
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

    let mut truncate_to = None;
    if has_trailing_partial {
        let r = std::fs::OpenOptions::new().write(true).open(file).and_then(|f| f.set_len(valid_bytes));
        if let Err(e) = r {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!("截不掉任务日志的半行：{e}", "Couldn't cut a task log's half line: {e}")
            );
            truncate_to = Some(valid_bytes);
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
            mode,
            // read again from the file when wanted
            log: Vec::new(),
            unflushed: VecDeque::new(),
            flushed_bytes: valid_bytes,
            truncate_to,
            flushed_seq: last_seq,
            writer_queued: false,
            writer_retry: false,
            evicted: false,
            next_seq: last_seq,
            stored_events,
            stored_bytes: valid_bytes,
            capped: saw_capped || stored_events >= MAX_LOG_EVENTS || valid_bytes >= MAX_LOG_BYTES,
            max_events: MAX_LOG_EVENTS,
            max_bytes: MAX_LOG_BYTES,
            next_step: max_step.unwrap_or(0) + 1,
            thought: None,
            last: None,
            // the steps that never got their closing event: the task's end stops them
            in_flight: open_steps,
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
            // the apps the task was opened with, plus any the user let it into afterwards
            scope: updated_scope.unwrap_or_else(|| {
                first["apps"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                    .unwrap_or_default()
            }),
            protected_approved: Vec::new(),
            step_timings: std::collections::HashMap::new(),
            step_started: std::collections::HashMap::new(),
            nested_steps: std::collections::HashSet::new(),
            dry_run_steps: std::collections::HashSet::new(),
            question: None,
        })),
        tx: broadcast::channel(16).0,
        changed: Notify::new(),
        // ended: asks nothing any more
        unanswered: None,
        confirm_timeout: None,
        privacy_policy: super::PrivacyPolicy::disabled(),
        #[cfg(test)]
        test_sync: super::TestSync::default(),
    };
    if done.is_none() {
        task.end_inner(
            End::Interrupted,
            ictl_l10n::log_tr!(
                "守护进程重启了，任务中断。已经做完的操作不会撤销。",
                "The daemon restarted, so the task was interrupted. What was already done isn't undone."
            ),
        );
    } else {
        let mut st = task.lock();
        st.status = Status::Ended(status);
        st.ended = done.as_ref().and_then(|d| d.data["ended"].as_u64()).or(modified_ms);
        st.in_flight.clear();
    }
    RestoreResult::Restored(Box::new(task))
}
