//! Stops real `push` and `pull` processes with real signals: no staged copy may stay behind (#533). The daemon here
//! takes the request and never answers.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

struct Rig {
    dir: ictl_fs::ShortTempDir,
    listener: UnixListener,
}

/// A transfer waiting for the daemon: the process, its connection, and its file in the staging directory
struct Waiting {
    child: Child,
    _peer: BufReader<UnixStream>,
    staged: PathBuf,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Waiting {
    fn signal(&self, signal: libc::c_int) {
        // SAFETY: a child of this process that hasn't been waited for, so its number is still its own
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }

    fn end(&mut self) -> ExitStatus {
        let until = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < until, "the command goes on");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Rig {
    fn new() -> Self {
        let dir = ictl_fs::short_temp_dir("xferint");
        std::fs::write(dir.path().join("src.bin"), vec![7; 600_000]).unwrap();
        let listener = UnixListener::bind(dir.path().join("d.sock")).unwrap();
        Self { dir, listener }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn start(&self, what: &str, ignored: Option<libc::c_int>) -> Waiting {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iphone-control"));
        cmd.env_clear()
            .env("HOME", self.path())
            .env("XDG_RUNTIME_DIR", self.path())
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "en_US.UTF-8")
            .arg("--socket")
            .arg(self.path().join("d.sock"))
            .arg("--data-dir")
            .arg(self.path().join("data"))
            .arg(what)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match what {
            "push" => cmd.arg(self.path().join("src.bin")).arg("/Downloads/a.bin"),
            _ => cmd.arg("/Downloads/a.bin").arg(self.path().join("out.bin")),
        };
        // SAFETY: signal(2) may be called between fork and exec. The test runner may itself ignore some of these
        unsafe {
            cmd.pre_exec(move || {
                for n in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                    libc::signal(n, if ignored == Some(n) { libc::SIG_IGN } else { libc::SIG_DFL });
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        self.listener.set_nonblocking(true).unwrap();
        let until = Instant::now() + WAIT;
        let peer = loop {
            match self.listener.accept() {
                Ok((peer, _)) => break peer,
                Err(e) => assert!(
                    Instant::now() < until && child.try_wait().unwrap().is_none(),
                    "{what} didn't reach the daemon: {e}"
                ),
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        let mut peer = BufReader::new(peer);
        let mut line = String::new();
        peer.read_line(&mut line).unwrap();
        let rel = line.split('"').find(|s| s.starts_with(".cli-staging/")).expect("a staged path in the request");
        let staged = self.path().join("data/files").join(rel);
        if what == "pull" {
            // as the daemon does once everything has arrived
            std::fs::write(&staged, "pulled").unwrap();
        }
        assert!(staged.is_file(), "{what} staged nothing at {}", staged.display());
        Waiting { child, _peer: peer, staged }
    }
}

#[test]
fn a_stopped_transfer_removes_its_staged_copy() {
    let rig = Rig::new();
    for what in ["push", "pull"] {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut t = rig.start(what, None);
            t.signal(signal);
            assert_eq!(t.end().signal(), Some(signal), "{what} ends the way the signal ends a program");
            assert!(!t.staged.exists(), "{what} left its copy after signal {signal}");
        }
    }
    assert!(!rig.path().join("out.bin").exists());
}

#[test]
fn an_ignored_signal_stays_ignored() {
    let rig = Rig::new();
    // `nohup iphone-control push … &`, then the terminal is closed
    let mut t = rig.start("push", Some(libc::SIGHUP));
    t.signal(libc::SIGHUP);
    std::thread::sleep(Duration::from_millis(500));
    assert!(t.child.try_wait().unwrap().is_none(), "the push ended");
    assert!(t.staged.exists());
    t.signal(libc::SIGTERM);
    assert_eq!(t.end().signal(), Some(libc::SIGTERM));
}

#[test]
fn what_a_killed_transfer_left_goes_with_a_later_one() {
    let rig = Rig::new();
    let mut killed = rig.start("push", None);
    let mut going_on = rig.start("push", None);
    killed.signal(libc::SIGKILL);
    killed.end();
    assert!(killed.staged.exists(), "nothing can clean up after SIGKILL");

    let mut beside = rig.start("pull", None);
    assert!(going_on.staged.exists(), "a transfer under way lost its copy");
    for t in [&mut going_on, &mut beside] {
        t.signal(libc::SIGTERM);
        t.end();
    }

    let _next = rig.start("push", None);
    assert!(!killed.staged.exists(), "the leftover is still there");
}
