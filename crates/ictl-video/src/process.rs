//! Shared piped `ffmpeg` subprocess and bounded stderr draining primitives.
//!
//! Kept free of FLV / viewer-stream details so both `ictl-video` encoders/transcoders and `ictl-daemon`'s
//! grayscale settle decoder (`feed_settle`) share one spawn and stderr-drain implementation.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// Maximum bytes captured per stderr line from `ffmpeg`; longer lines are drained without growing memory.
pub const MAX_STDERR_LINE: usize = 4096;

/// A spawned `ffmpeg` process (`kill_on_drop(true)`) with all three stdio pipes taken.
pub struct PipedFfmpeg {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

impl PipedFfmpeg {
    /// Spawns `ffmpeg` with `args`, piped stdin/stdout/stderr, and `kill_on_drop(true)`.
    pub fn spawn<S: AsRef<OsStr>>(ffmpeg: &Path, args: &[S]) -> Result<Self, String> {
        let mut child = Command::new(ffmpeg)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ictl_l10n::trf!("启动 ffmpeg 失败:{e}", "Starting ffmpeg failed: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("ffmpeg pipes".into());
        };
        Ok(Self { child, stdin, stdout, stderr })
    }
}

/// Drains an `ffmpeg` stderr stream to EOF using raw byte reads so invalid UTF-8 never aborts reading
/// (which would leave the pipe closed and kill `ffmpeg` with `SIGPIPE`). Captures up to `keep` recent
/// non-empty lines, capping each at [`MAX_STDERR_LINE`] bytes without allocating unboundedly on long lines.
pub async fn drain_stderr<R: AsyncRead + Unpin>(
    stderr: R,
    prefix: &'static str,
    errors: Arc<Mutex<VecDeque<String>>>,
    keep: usize,
) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut truncated = false;
    loop {
        let buf = match reader.fill_buf().await {
            Ok([]) | Err(_) => break,
            Ok(b) => b,
        };
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            if !truncated {
                let take = MAX_STDERR_LINE.saturating_sub(line.len()).min(nl);
                line.extend_from_slice(&buf[..take]);
            }
            reader.consume(nl + 1);
            push_stderr_line(&mut line, prefix, &errors, keep);
            truncated = false;
        } else {
            let n = buf.len();
            if !truncated {
                let rem = MAX_STDERR_LINE.saturating_sub(line.len());
                if n <= rem {
                    line.extend_from_slice(buf);
                } else {
                    line.extend_from_slice(&buf[..rem]);
                    truncated = true;
                }
            }
            reader.consume(n);
        }
    }
    if !line.is_empty() {
        push_stderr_line(&mut line, prefix, &errors, keep);
    }
}

fn push_stderr_line(line: &mut Vec<u8>, prefix: &'static str, errors: &Mutex<VecDeque<String>>, keep: usize) {
    while line.last() == Some(&b'\r') {
        line.pop();
    }
    let text = String::from_utf8_lossy(line).into_owned();
    line.clear();
    if text.trim().is_empty() {
        return;
    }
    tracing::debug!("{prefix}: {text}");
    if keep == 0 {
        return;
    }
    let mut q = errors.lock().unwrap_or_else(|p| p.into_inner());
    while q.len() >= keep {
        q.pop_front();
    }
    q.push_back(text);
}

/// Joins the captured stderr lines with `"; "`, returning `fallback` when none were captured.
pub fn format_errors(errors: &Mutex<VecDeque<String>>, fallback: &str) -> String {
    let q = errors.lock().unwrap_or_else(|p| p.into_inner());
    if q.is_empty() { fallback.to_owned() } else { q.iter().cloned().collect::<Vec<_>>().join("; ") }
}

/// Joins the captured stderr lines with `"; "`, clipping each line to at most `max_chars` characters.
pub fn format_errors_clipped(errors: &Mutex<VecDeque<String>>, max_chars: usize) -> String {
    let q = errors.lock().unwrap_or_else(|p| p.into_inner());
    q.iter().map(|s| s.chars().take(max_chars).collect::<String>()).collect::<Vec<_>>().join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drain_stderr_handles_non_utf8_and_caps_oversized_lines() {
        let mut input = Vec::new();
        input.extend_from_slice(b"bad \xff\xfe bytes\r\n");
        input.extend(std::iter::repeat_n(b'a', MAX_STDERR_LINE * 3));
        input.push(b'\n');
        input.extend_from_slice(b"   \r\n");
        input.extend_from_slice(b"tail line");

        let errors = Arc::new(Mutex::new(VecDeque::new()));
        drain_stderr(&input[..], "test", errors.clone(), 3).await;
        let lines: Vec<String> = errors.lock().unwrap().iter().cloned().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("bad") && lines[0].contains("bytes"), "{lines:?}");
        assert_eq!(lines[1].len(), MAX_STDERR_LINE);
        assert_eq!(lines[2], "tail line");
        assert_eq!(format_errors_clipped(&errors, 4).split("; ").nth(2), Some("tail"));
    }
}
