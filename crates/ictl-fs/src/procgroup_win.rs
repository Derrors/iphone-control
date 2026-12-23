//! [`super::procgroup`] on Windows, which has no process groups: the command and what it started are found by parent
//! and ended at once (`taskkill /T /F`; a console program has no SIGTERM to wait on). What outlives its parent isn't
//! found any more

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

pub const GRACE: Duration = Duration::from_secs(3);

fn taskkill(pid: u32) -> Option<Child> {
    // 0 and 4 are the system's own
    if pid <= 4 {
        return None;
    }
    let system = crate::system32("taskkill.exe");
    Command::new(if system.is_file() { system } else { "taskkill".into() })
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .inspect_err(|e| tracing::warn!("taskkill: {e}"))
        .ok()
}

/// Not waited for, as on Unix: the callers run on the async executor. `taskkill` goes on if this program exits
pub fn stop(pid: u32) {
    drop(taskkill(pid));
}

pub fn any_left(pid: u32) -> bool {
    // SAFETY: the handle is owned from here on, and only waited on for no time at all
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            // there, but another user's
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        }
        let h = OwnedHandle::from_raw_handle(h);
        // signalled once it has ended, which a handle someone keeps open doesn't change
        WaitForSingleObject(h.as_raw_handle(), 0) == WAIT_TIMEOUT
    }
}

pub async fn stop_and_wait(leaders: &[u32]) {
    let running: Vec<Child> = leaders.iter().filter_map(|&p| taskkill(p)).collect();
    let wait = move || running.into_iter().for_each(|mut c| drop(c.wait()));
    let _ = tokio::task::spawn_blocking(wait).await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn stopping_a_command_ends_what_it_started() {
        let mut parent = std::process::Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(super::any_left(parent.id()));
        std::thread::sleep(std::time::Duration::from_millis(500));
        let t = std::time::Instant::now();
        super::stop(parent.id());
        parent.wait().unwrap();
        assert!(t.elapsed().as_secs() < 10);
        assert!(!super::any_left(parent.id()));
    }

    /// Other tasks go on while `taskkill` runs, and the command is gone once it is done
    #[tokio::test]
    async fn waiting_for_a_stop_does_not_block_the_executor() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (ids, t) = ([child.id()], std::time::Instant::now());
        let mut stop = std::pin::pin!(super::stop_and_wait(&ids));
        let waits = std::future::poll_fn(|cx| std::task::Poll::Ready(stop.as_mut().poll(cx).is_pending())).await;
        assert!(waits, "blocked until taskkill was done");
        stop.await;
        child.wait().unwrap();
        assert!(t.elapsed().as_secs() < 10, "it ended by itself");
        assert!(!super::any_left(child.id()));
    }
}
