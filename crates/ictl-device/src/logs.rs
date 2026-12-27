//! Device unified log stream (`os_trace_relay`) and crash report retrieval (`crashreportcopymobile`).

use std::time::Duration;

use idevice::{
    crashreportcopymobile::CrashReportCopyMobileClient,
    os_trace_relay::{OsTraceRelayClient, OsTraceRelayReceiver, stream_flags},
};

use crate::{Device, QUERY, Result, limit};

/// A running log stream from the phone; see [`Device::log_stream`]
pub struct LogStream(OsTraceRelayReceiver);

/// One line of the phone's unified log
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub pid: u32,
    /// Path of the process' executable
    pub process: String,
    pub level: LogLevel,
    pub subsystem: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Notice,
    Error,
    Fault,
}

impl LogStream {
    /// The next entry; an error means the stream is gone (phone unplugged, service stopped)
    pub async fn next(&mut self) -> Result<LogEntry> {
        let e = self.0.next().await?;
        Ok(LogEntry {
            pid: e.pid,
            process: e.filename,
            level: match e.level {
                idevice::os_trace_relay::LogLevel::Info => LogLevel::Info,
                idevice::os_trace_relay::LogLevel::Debug => LogLevel::Debug,
                idevice::os_trace_relay::LogLevel::Error => LogLevel::Error,
                idevice::os_trace_relay::LogLevel::Fault => LogLevel::Fault,
                idevice::os_trace_relay::LogLevel::Notice => LogLevel::Notice,
            },
            subsystem: e.label.map(|l| format!("{}:{}", l.subsystem, l.category)),
            message: e.message,
        })
    }
}

impl Device {
    /// Triggers `com.apple.crashreportmover` on the kept lockdown session so recent crash logs are
    /// moved into the AFC-accessible directory before listing.
    async fn flush_crash_reports(&self) -> Result<()> {
        let mut idevice = self.start_service_stream("com.apple.crashreportmover").await?;
        let _ = idevice.read_raw(4).await?;
        if let Some(mut socket) = idevice.get_socket() {
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut socket).await;
        }
        Ok(())
    }

    /// Names of the crash reports in the top directory, after asking the phone to move new ones there
    pub async fn crash_reports(&self) -> Result<Vec<String>> {
        limit(ictl_l10n::text!("列出崩溃报告", "list crash reports"), Duration::from_secs(30), async {
            // without the flush, reports from the last minutes may not be visible yet; it is only a hint
            let _ = self.flush_crash_reports().await;
            let mut c = self.connect_service::<CrashReportCopyMobileClient>().await?;
            Ok(c.ls(None).await?)
        })
        .await
    }

    /// One crash report's content
    pub async fn crash_report(&self, name: &str) -> Result<Vec<u8>> {
        limit(ictl_l10n::text!("读取崩溃报告", "read crash report"), Duration::from_secs(30), async {
            let mut c = self.connect_service::<CrashReportCopyMobileClient>().await?;
            Ok(c.pull(name).await?)
        })
        .await
    }

    /// Starts the phone's unified log stream (`os_trace_relay`), every process, live only without debug messages
    /// (`stream_flags::LIVE`). Asking for debug messages makes every process on the phone emit them (~650 lines/s
    /// instead of ~80 on an idle iPhone) and visibly slows gestures; asking for historical entries replays past lines
    /// as if they just happened.
    pub async fn log_stream(&self) -> Result<LogStream> {
        let inner = limit(ictl_l10n::text!("打开日志流", "open the log stream"), QUERY, async {
            let client = self.connect_service::<OsTraceRelayClient>().await?;
            Ok(client.start_trace_with_flags(None, 65_535, stream_flags::LIVE).await?)
        })
        .await?;
        Ok(LogStream(inner))
    }
}

#[cfg(test)]
mod tests {
    /// Neither debug messages (they slow the phone) nor the past (it was read as new)
    #[test]
    fn the_stream_is_live_only() {
        use idevice::os_trace_relay::stream_flags::*;
        assert_eq!(LIVE & (DEBUG | HISTORICAL), 0);
        assert_eq!(LIVE, PAYLOAD | CALLSTACK);
    }
}
