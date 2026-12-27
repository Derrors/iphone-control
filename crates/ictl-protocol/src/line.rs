//! Cancel-safe bounded `\n`-delimited line reader that truncates oversized lines and continues reading.
//!
//! Shared by `ictl-viewer` (reading local agent stdout/stderr) and `ictl-video` (draining `ffmpeg` stderr), where
//! oversized lines must be drained to `\n` without allocating unboundedly or aborting the pipe. Streams that must
//! fail on oversized header lines (such as MJPEG framing in `ictl-video/src/mjpeg.rs` or NDJSON daemon replies in
//! `client.rs`) intentionally do **not** use this reader.

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Cancel-safe `\n`-delimited line reader capped at `limit` bytes (raw bytes, never failing on non-UTF-8).
///
/// Holding the partial-line buffer in the struct guarantees that cancelling [`Self::next_line`] inside
/// `tokio::select!` (e.g. when `child.wait()` completes mid-line) never drops already-consumed bytes.
/// Bytes beyond `limit` up to the next `\n` (or EOF) are drained without growing memory.
pub struct CappedLineReader<R> {
    reader: R,
    buf: Vec<u8>,
    saw_any: bool,
    truncated: bool,
    limit: usize,
}

impl<R: AsyncBufRead + Unpin> CappedLineReader<R> {
    pub fn new(reader: R, limit: usize) -> Self {
        Self { reader, buf: Vec::new(), saw_any: false, truncated: false, limit }
    }

    /// Reads the next `\n`-delimited line (excluding the trailing `\n`), capped at `limit` bytes.
    /// Returns `Ok(None)` at EOF when no trailing partial bytes remain.
    pub async fn next_line(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                if self.saw_any {
                    self.saw_any = false;
                    self.truncated = false;
                    return Ok(Some(std::mem::take(&mut self.buf)));
                }
                return Ok(None);
            }
            self.saw_any = true;
            if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                if !self.truncated {
                    let take = self.limit.saturating_sub(self.buf.len()).min(nl);
                    self.buf.extend_from_slice(&chunk[..take]);
                }
                self.reader.consume(nl + 1);
                self.saw_any = false;
                self.truncated = false;
                return Ok(Some(std::mem::take(&mut self.buf)));
            }
            let n = chunk.len();
            if !self.truncated {
                let rem = self.limit.saturating_sub(self.buf.len());
                if n <= rem {
                    self.buf.extend_from_slice(chunk);
                } else {
                    self.buf.extend_from_slice(&chunk[..rem]);
                    self.truncated = true;
                }
            }
            self.reader.consume(n);
        }
    }

    /// Takes any non-empty partial line buffered before an I/O error or early stop, resetting partial state.
    pub fn take_partial(&mut self) -> Option<Vec<u8>> {
        self.saw_any = false;
        self.truncated = false;
        let partial = std::mem::take(&mut self.buf);
        (!partial.is_empty()).then_some(partial)
    }
}

/// Reads a single `\n`-delimited line (raw bytes, never failing on non-UTF-8) capped at `limit` bytes.
/// Bytes beyond `limit` up to the next `\n` (or EOF) are drained without growing memory. Returns `Ok(None)` at EOF.
pub async fn read_line_capped<R: AsyncBufRead + Unpin>(r: &mut R, limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    CappedLineReader::new(r, limit).next_line().await
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, BufReader, ReadBuf};

    use super::*;

    struct FailAfter {
        first: Option<Vec<u8>>,
    }

    impl AsyncRead for FailAfter {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(chunk) = self.first.take() {
                buf.put_slice(&chunk);
                Poll::Ready(Ok(()))
            } else {
                Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "boom")))
            }
        }
    }

    #[tokio::test]
    async fn capped_line_reader_truncates_oversized_lines_handles_non_utf8_and_preserves_partial_on_error() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"ok-\xff\n");
        raw.extend(std::iter::repeat_n(b'x', 64));
        raw.push(b'\n');
        raw.extend_from_slice(b"tail");

        let mut reader = CappedLineReader::new(BufReader::new(&raw[..]), 16);
        assert_eq!(reader.next_line().await.unwrap(), Some(b"ok-\xff".to_vec()));
        assert_eq!(reader.next_line().await.unwrap(), Some(vec![b'x'; 16]));
        assert_eq!(reader.next_line().await.unwrap(), Some(b"tail".to_vec()));
        assert_eq!(reader.next_line().await.unwrap(), None);
        assert_eq!(reader.take_partial(), None);

        let mut failing = CappedLineReader::new(BufReader::new(FailAfter { first: Some(b"partial".to_vec()) }), 16);
        assert!(failing.next_line().await.is_err());
        assert_eq!(failing.take_partial(), Some(b"partial".to_vec()));
        assert_eq!(failing.take_partial(), None);
    }
}
