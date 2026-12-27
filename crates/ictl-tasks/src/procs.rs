//! Which process is on the other end, and whether it was started by an agent: a task's agent may not answer the
//! questions it asks the user, nor resume itself (docs/task-control.md §2.5).
//!
//! Not a security boundary: the agent runs as the same user, and a process it double-forks into a daemon is
//! adopted by init (or a subreaper) and no longer descends from it. It does stop an agent that runs
//! `iphone-control task approve`, or calls the page's API, from its own shell.

/// The process that started `pid`; `None` when it is gone or can't be read
#[cfg(test)]
pub(crate) fn parent(pid: u32) -> Option<u32> {
    #[cfg(windows)]
    let found = process_parents()?.get(&pid).copied();
    #[cfg(not(windows))]
    let found = parent_of(pid);
    found.filter(|&p| p != pid)
}

#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (name) state ppid …`; the name may hold spaces and parentheses
    stat[stat.rfind(')')? + 1..].split_whitespace().nth(1)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn parent_of(pid: u32) -> Option<u32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a plain C struct of exactly `size` bytes, which proc_pidinfo fills
    let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (n == size).then_some(info.pbi_ppid)
}

/// Highest system/init PID that is never treated as an ancestor (`1` on Unix; `4` on Windows, matching
/// `ictl_fs::procgroup` where PIDs 0 and 4 are Windows system processes).
const ROOT_PID_CUTOFF: u32 = if cfg!(windows) { 4 } else { 1 };

#[cfg(windows)]
fn process_parents() -> Option<std::collections::HashMap<u32, u32>> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    // SAFETY: snapshot handle is validated before wrapping in `OwnedHandle` (closed on drop); `e.dwSize` is
    // initialized before `Process32FirstW`/`Process32NextW` as required by Win32.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return None;
        }
        let snap = OwnedHandle::from_raw_handle(snap);
        let mut parents = std::collections::HashMap::new();
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap.as_raw_handle(), &mut e) != 0;
        while ok {
            parents.insert(e.th32ProcessID, e.th32ParentProcessID);
            ok = Process32NextW(snap.as_raw_handle(), &mut e) != 0;
        }
        Some(parents)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn parent_of(_pid: u32) -> Option<u32> {
    None
}

fn descends_from_with(
    pid: u32,
    ancestor: u32,
    root_cutoff: u32,
    mut parent_of: impl FnMut(u32) -> Option<u32>,
) -> bool {
    if ancestor <= root_cutoff {
        return false;
    }
    let mut cur = pid;
    // a chain of processes is short; the bound guards against a cycle read while pids are reused
    for _ in 0..128 {
        if cur == ancestor {
            return true;
        }
        match parent_of(cur).filter(|&p| p != cur) {
            Some(p) if p > root_cutoff => cur = p,
            _ => return false,
        }
    }
    false
}

/// Whether `pid` is `ancestor` or was started by it, directly or further down
pub(crate) fn descends_from(pid: u32, ancestor: u32) -> bool {
    if ancestor <= ROOT_PID_CUTOFF {
        return false;
    }
    if pid == ancestor {
        return true;
    }
    #[cfg(windows)]
    {
        let Some(parents) = process_parents() else {
            return false;
        };
        descends_from_with(pid, ancestor, ROOT_PID_CUTOFF, |p| parents.get(&p).copied())
    }
    #[cfg(not(windows))]
    {
        descends_from_with(pid, ancestor, ROOT_PID_CUTOFF, parent_of)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn a_child_descends_from_its_parent_and_not_the_other_way() {
        let me = std::process::id();
        #[cfg(unix)]
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        #[cfg(windows)]
        let mut child = std::process::Command::new("ping")
            .args(["-n", "6", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let kid = child.id();
        assert_eq!(parent(kid), Some(me));
        assert!(descends_from(kid, me));
        assert!(descends_from(me, me), "a process counts as its own");
        assert!(!descends_from(me, kid));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn init_or_nothing_is_nobody_s_ancestor() {
        assert!(!descends_from(std::process::id(), 1));
        assert!(!descends_from(std::process::id(), 0));
        #[cfg(windows)]
        assert!(!descends_from(std::process::id(), 4));
    }

    #[test]
    fn descends_from_with_handles_windows_cutoff_cycles_and_chains() {
        use std::collections::HashMap;

        let map: HashMap<u32, u32> = HashMap::from([
            (400, 300),
            (300, 200),
            (200, 5),
            (5, 4),
            (4, 0),
            // Cycle simulating PID reuse
            (10, 20),
            (20, 30),
            (30, 10),
            // Self-parent edge
            (50, 50),
        ]);
        let lookup = |p: u32| map.get(&p).copied();

        // Multi-hop ancestry walk with Windows cutoff `p > 4`
        assert!(descends_from_with(400, 400, 4, lookup));
        assert!(descends_from_with(400, 200, 4, lookup));
        assert!(descends_from_with(400, 5, 4, lookup));
        assert!(!descends_from_with(400, 4, 4, lookup), "PID 4 (Windows System) is never an ancestor");
        assert!(!descends_from_with(400, 1, 4, lookup));
        assert!(!descends_from_with(400, 0, 4, lookup));
        assert!(!descends_from_with(4, 4, 4, lookup));

        // Unix cutoff `p > 1` still accepts PID 4 as a regular ancestor while rejecting 0 and 1
        assert!(descends_from_with(400, 4, 1, lookup));
        assert!(!descends_from_with(400, 1, 1, lookup));
        assert!(!descends_from_with(400, 0, 1, lookup));

        // Cycles terminate cleanly within the 128-step bound; self-parent stops on first step.
        let mut steps = 0usize;
        assert!(!descends_from_with(10, 999, 4, |p| {
            steps += 1;
            map.get(&p).copied()
        }));
        assert_eq!(steps, 128);

        let mut self_steps = 0usize;
        assert!(!descends_from_with(50, 999, 4, |p| {
            self_steps += 1;
            map.get(&p).copied()
        }));
        assert_eq!(self_steps, 1);
    }
}
