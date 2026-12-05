//! 守护进程的事件日志（`logs/daemon.log`）：一行一条，带时间，超过 5MB 轮转成 `.1`。
//! 相当于 toolkit 的 supervisor.log，`iphone-control status` 显示它的最后几行。

use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct EventLog {
    path: PathBuf,
    max: u64,
}

impl EventLog {
    pub fn new(dir: &Path) -> Self {
        Self { path: dir.join("daemon.log"), max: MAX_BYTES }
    }

    #[cfg(test)]
    fn with_max(dir: &Path, max: u64) -> Self {
        Self { path: dir.join("daemon.log"), max }
    }

    #[cfg(test)]
    fn path(&self) -> &Path {
        &self.path
    }

    pub fn log(&self, msg: &str) {
        tracing::info!("{msg}");
        if let Err(e) = self.append(msg) {
            tracing::warn!("{}", ictl_l10n::log_trf!("写事件日志失败：{e}", "Writing the event log failed: {e}"));
        }
    }

    fn append(&self, msg: &str) -> std::io::Result<()> {
        if std::fs::metadata(&self.path).map(|m| m.len() >= self.max).unwrap_or(false) {
            std::fs::rename(&self.path, self.path.with_extension("log.1"))?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(f, "{} {msg}", timestamp())
    }

    /// 最后 n 行。只读文件末尾一段（日志最大 5MB，每次 status 都整个读太浪费）
    pub fn tail(&self, n: usize) -> Vec<String> {
        use std::io::{Read, Seek, SeekFrom};
        const WINDOW: u64 = 16 * 1024;
        let Ok(mut f) = std::fs::File::open(&self.path) else { return Vec::new() };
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
        std::fs::create_dir_all(&dir).unwrap();
        let log = EventLog::with_max(&dir, 64);
        for i in 0..10 {
            log.log(&format!("第 {i} 行"));
        }
        assert!(dir.join("daemon.log.1").exists());
        let tail = log.tail(5);
        assert!(!tail.is_empty() && tail.len() <= 3, "轮转后当前文件只留最近几行：{tail:?}");
        assert!(tail.last().unwrap().ends_with("第 9 行"));
        assert!(std::fs::metadata(log.path()).unwrap().len() < 64 + 40);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
