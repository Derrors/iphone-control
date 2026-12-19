//! [`super::procgroup`] on Windows, which has no process groups: the command and what it started are found by parent
//! and ended at once (`taskkill /T /F`; a console program has no SIGTERM to wait on). What outlives its parent isn't
//! found any more

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Command, Stdio};
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

pub const GRACE: Duration = Duration::from_secs(3);

pub fn stop(pid: u32) {
    // 0 and 4 are the system's own
    if pid > 4 {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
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
    leaders.iter().for_each(|&p| stop(p));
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
}
