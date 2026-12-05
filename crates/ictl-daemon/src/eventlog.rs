//! 守护进程的事件日志（`logs/daemon.log`）：一行一条，带时间，超过 5MB 轮转成 `.1`。
//! 相当于 toolkit 的 supervisor.log，`iphone-control status` 显示它的最后几行。
//!
//! 写入在后台线程异步落盘（避免在 `LocalSet` 上同步打开/轮转文件阻塞事件循环），同时在内存中维护最近
//! 64 行环形缓冲：状态快照的 [`EventLog::tail`] 零磁盘 I/O，退出或看门狗触发前调用 [`EventLog::flush`]
//! 确保已入队日志落盘。

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

pub const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Lines kept in memory for zero-I/O `tail()` (status snapshots request 15 lines).
const RING_CAP: usize = 64;
/// Bounded queue between `log()` callers and the background writer thread.
const QUEUE_CAP: usize = 1024;

enum LogMsg {
    Line(String),
    Flush(mpsc::SyncSender<()>),
}

#[derive(Debug)]
struct Inner {
    path: PathBuf,
    max: u64,
    ring: Mutex<VecDeque<String>>,
    /// Lazily spawned on first `log()`, so unit tests that construct a `Daemon` without logging spawn no extra thread.
    /// Dropping the last `Arc<Inner>` drops the sender and lets the background writer thread exit cleanly.
    writer: Mutex<Option<mpsc::SyncSender<LogMsg>>>,
}

#[derive(Debug, Clone)]
pub struct EventLog {
    inner: Arc<Inner>,
}

impl EventLog {
    pub fn new(dir: &Path) -> Self {
        Self::with_max(dir, MAX_BYTES)
    }

    fn with_max(dir: &Path, max: u64) -> Self {
        let path = dir.join("daemon.log");
        let seed = read_tail_from_disk(&path, RING_CAP);
        Self { inner: Arc::new(Inner { path, max, ring: Mutex::new(VecDeque::from(seed)), writer: Mutex::new(None) }) }
    }

    #[cfg(test)]
    fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn log(&self, msg: &str) {
        tracing::info!("{msg}");
        let line = format!("{} {msg}", timestamp());
        {
            let mut ring = self.inner.ring.lock().unwrap_or_else(|p| p.into_inner());
            if ring.len() >= RING_CAP {
                ring.pop_front();
            }
            ring.push_back(line.clone());
        }
        let sender = self.ensure_writer();
        match sender {
            Some(tx) => match tx.try_send(LogMsg::Line(line)) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    tracing::warn!("event log writer queue full; dropping line from disk");
                }
                Err(mpsc::TrySendError::Disconnected(LogMsg::Line(line))) => {
                    // Writer thread exited unexpectedly: fall back once without losing the entry.
                    if let Err(e) = append_line(&self.inner.path, self.inner.max, &line) {
                        tracing::warn!(
                            "{}",
                            ictl_l10n::log_trf!("写事件日志失败：{e}", "Writing the event log failed: {e}")
                        );
                    }
                }
                Err(mpsc::TrySendError::Disconnected(LogMsg::Flush(_))) => {}
            },
            None => {
                if let Err(e) = append_line(&self.inner.path, self.inner.max, &line) {
                    tracing::warn!(
                        "{}",
                        ictl_l10n::log_trf!("写事件日志失败：{e}", "Writing the event log failed: {e}")
                    );
                }
            }
        }
    }

    /// Waits (up to 2 s) for all previously queued log lines to be written to disk.
    /// Called on clean daemon shutdown and before watchdog process exit. Uses `try_send` so a full queue on a wedged
    /// filesystem can never deadlock the watchdog or prevent process exit.
    pub fn flush(&self) {
        let tx = { self.inner.writer.lock().unwrap_or_else(|p| p.into_inner()).clone() };
        let Some(tx) = tx else { return };
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if tx.try_send(LogMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        }
    }

    fn ensure_writer(&self) -> Option<mpsc::SyncSender<LogMsg>> {
        let mut slot = self.inner.writer.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tx) = slot.as_ref() {
            return Some(tx.clone());
        }
        let (tx, rx) = mpsc::sync_channel::<LogMsg>(QUEUE_CAP);
        let path = self.inner.path.clone();
        let max = self.inner.max;
        let spawned = std::thread::Builder::new().name("ictl-eventlog".into()).spawn(move || {
            while let Ok(msg) = rx.recv() {
                match msg {
                    LogMsg::Line(line) => {
                        if let Err(e) = append_line(&path, max, &line) {
                            tracing::warn!(
                                "{}",
                                ictl_l10n::log_trf!("写事件日志失败：{e}", "Writing the event log failed: {e}")
                            );
                        }
                    }
                    LogMsg::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
        match spawned {
            Ok(_) => {
                *slot = Some(tx.clone());
                Some(tx)
            }
            Err(_) => None,
        }
    }

    /// 最后 n 行。常见的小窗口（<= `RING_CAP`）直接从内存环形缓冲返回（零磁盘 I/O）；更大窗口读文件末尾。
    pub fn tail(&self, n: usize) -> Vec<String> {
        if n == 0 {
            return Vec::new();
        }
        if n <= RING_CAP {
            let ring = self.inner.ring.lock().unwrap_or_else(|p| p.into_inner());
            let skip = ring.len().saturating_sub(n);
            return ring.iter().skip(skip).cloned().collect();
        }
        self.flush();
        read_tail_from_disk(&self.inner.path, n)
    }
}

fn append_line(path: &Path, max: u64, line: &str) -> std::io::Result<()> {
    if std::fs::metadata(path).map(|m| m.len() >= max).unwrap_or(false) {
        std::fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

fn read_tail_from_disk(path: &Path, n: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    const WINDOW: u64 = 16 * 1024;
    let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(WINDOW);
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    // 从中间截开的话第一行不完整，丢掉
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    lines[lines.len().saturating_sub(n)..].iter().map(|s| (*s).to_owned()).collect()
}

/// 现在的本地时间，带时区偏移（见 [`format_local`]）
pub fn timestamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    format_local(secs)
}

pub use crate::protocol::time::{format_local, format_utc};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_when_too_big_and_tails() {
        let dir = std::env::temp_dir().join(format!("ictl-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = EventLog::with_max(&dir, 64);
        for i in 0..10 {
            log.log(&format!("第 {i} 行"));
        }
        // In-memory ring reflects logged lines immediately without waiting for disk flush.
        let tail = log.tail(5);
        assert_eq!(tail.len(), 5);
        assert!(tail.last().unwrap().ends_with("第 9 行"));
        // After flush, disk file rotated cleanly and stays bounded.
        log.flush();
        assert!(dir.join("daemon.log.1").exists());
        let disk_tail = read_tail_from_disk(log.path(), 5);
        assert!(!disk_tail.is_empty() && disk_tail.len() <= 3, "轮转后当前文件只留最近几行：{disk_tail:?}");
        assert!(disk_tail.last().unwrap().ends_with("第 9 行"));
        assert!(std::fs::metadata(log.path()).unwrap().len() < 64 + 40);
        // Reopening seeds the ring from disk.
        let reopened = EventLog::with_max(&dir, 64);
        assert_eq!(reopened.tail(5), disk_tail);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
