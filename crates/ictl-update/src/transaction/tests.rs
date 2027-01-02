use super::*;
use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};

// The installed fixture really runs as a separate process, answers Daemon snapshots on a
// private socket and knows its own version. No host service or attached phone is involved.
#[test]
fn fixture_daemon() {
    let Some(socket) = std::env::var_os("ICTL_TEST_TX_SOCKET") else { return };
    let version = std::env::var("ICTL_TEST_TX_VERSION").unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(90));
        std::process::exit(0);
    });
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
            continue;
        }
        if line.trim_end() == "fixture-stop" {
            return;
        }
        let snapshot = serde_json::json!({
            "version": version, "pid":std::process::id(), "state":{"state":"absent"}, "device":null,
            "persisted":{}, "auto_unlock":false, "unlock_disabled":false, "notify_configured":false, "log_tail":[]
        });
        let response = ictl_protocol::Response::text(snapshot.to_string());
        let _ = writeln!(stream, "{}", serde_json::to_string(&response).unwrap());
    }
}

fn binary(path: &Path, version: &str, reported: &str) {
    let text = format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'iphone-control {version}'; exit; fi\nexport ICTL_TEST_TX_VERSION='{reported}'\nexec \"$ICTL_TEST_TX_HARNESS\" --exact transaction::tests::fixture_daemon\n"
    );
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn receipt(bin: &Path, version: &str, sha256: String) -> Receipt {
    Receipt {
        schema: 1,
        publisher: "example/repo".into(),
        target: "fixture".into(),
        version: version.into(),
        binary_path: bin.into(),
        service: "fixture".into(),
        pinned: false,
        sha256,
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    host: TestService,
    old: Receipt,
    new: Receipt,
    candidate: PathBuf,
}

struct TestService {
    socket: PathBuf,
    binary: PathBuf,
    child: RefCell<Option<Child>>,
    busy: Cell<bool>,
    /// The named instances' daemons don't come up with this version
    members_fail_on: RefCell<Option<String>>,
    /// What the named instances' daemons were asked to do, in order
    members: RefCell<Vec<String>>,
}

impl TestService {
    fn terminate(&self, strict: bool) {
        if let Some(mut child) = self.child.borrow_mut().take() {
            let _ = child.kill();
            let res = child.wait();
            if strict {
                res.unwrap();
            }
        } else if let Ok(mut orphan) = UnixStream::connect(&self.socket) {
            // A replacement launched by the killed worker is still running under its supervisor.
            let _ = orphan.set_read_timeout(Some(Duration::from_secs(2)));
            if writeln!(orphan, "fixture-stop").is_ok() {
                let res = BufReader::new(orphan).read_line(&mut String::new());
                if strict {
                    assert_eq!(res.unwrap(), 0);
                }
            } else if strict {
                panic!("failed to send fixture-stop to orphan fixture at {}", self.socket.display());
            }
        }
        let _ = fs::remove_file(&self.socket);
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        // Never panic during unwind (which aborts the whole test binary) or tear down strictly on Drop.
        self.terminate(false);
    }
}

impl Services for TestService {
    fn exclusive(&self) -> Result<ictl_fs::FileLock> {
        ensure!(!self.busy.get(), "busy: fixture device control");
        Ok(ictl_fs::FileLock::try_lock_shared(&self.binary.with_extension("exclusive.lock"))?)
    }

    async fn idle(&self, _: &Receipt) -> Result<bool> {
        Ok(self.child.borrow().is_some())
    }
    async fn stop(&self) -> Result<()> {
        self.terminate(true);
        Ok(())
    }
    async fn start_healthy(&self, version: &str) -> Result<()> {
        let child = spawn_fixture(|| {
            Command::new(&self.binary)
                .arg("daemon")
                .env("ICTL_TEST_TX_HARNESS", std::env::current_exe()?)
                .env("ICTL_TEST_TX_SOCKET", &self.socket)
                .stdout(Stdio::null())
                .spawn()
        })?;
        let pid = child.id();
        self.child.replace(Some(child));
        for _ in 0..2 {
            let snap = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(s) = ictl_protocol::daemon_snapshot(&self.socket).await {
                        break s;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
            ensure!(snap.version.as_deref() == Some(version) && snap.pid == Some(pid), "bad fixture health");
        }
        Ok(())
    }
    async fn stop_members(&self) -> Result<()> {
        self.members.borrow_mut().push("stop".into());
        Ok(())
    }
    async fn start_members(&self, version: &str) -> Result<()> {
        self.members.borrow_mut().push(format!("start {version}"));
        ensure!(self.members_fail_on.borrow().as_deref() != Some(version), "a named daemon didn't come up");
        Ok(())
    }
}

/// Starts a fixture binary that was just written. Another test that spawns a process meanwhile can leave a copy of the
/// writing descriptor in its child until that execs, and executing the file then fails with "text file busy"
/// (ETXTBSY): tried again shortly, as `archive.rs` does for the real candidate
fn spawn_fixture(spawn: impl Fn() -> io::Result<Child>) -> io::Result<Child> {
    for _ in 0..50 {
        match spawn() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(Duration::from_millis(20)),
            r => return r,
        }
    }
    spawn()
}

impl Fixture {
    fn new(reported: &str) -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let base = dir.path().canonicalize().unwrap();
        let bin = base.join("iphone-control");
        let candidate = base.join("patch");
        binary(&bin, "0.2.0", "0.2.0");
        binary(&candidate, "0.2.1", reported);
        let store = Store::open(&bin, base.join("receipt.json")).unwrap();
        let old = receipt(&bin, "0.2.0", digest(&bin).unwrap());
        let new = receipt(&bin, "0.2.1", digest(&candidate).unwrap());
        write_json(&store.receipt, &old).unwrap();
        let host = TestService {
            socket: base.join("daemon.sock"),
            binary: bin,
            child: RefCell::default(),
            busy: Cell::new(false),
            members_fail_on: RefCell::default(),
            members: RefCell::default(),
        };
        Self { _dir: dir, host, store, old, new, candidate }
    }

    async fn apply(&self) -> Result<()> {
        replace(&self.store, &self.host, self.old.clone(), self.new.clone(), &self.candidate, false, false).await
    }

    fn assert_installed(&self, expected: &Receipt) {
        assert_eq!(read_json::<Receipt>(&self.store.receipt).unwrap().unwrap().sha256, expected.sha256);
        assert_eq!(digest(&self.store.binary).unwrap(), expected.sha256);
        assert!(!self.store.journal().exists());
    }
}

#[tokio::test]
async fn busy_then_replace_while_daemon_is_running() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::new("0.2.1");
    let state = f.store.dir.parent().unwrap().join("state.json");
    fs::write(&state, "untouched device state").unwrap();
    f.host.start_healthy(&f.old.version).await.unwrap();
    let pid = f.host.child.borrow().as_ref().unwrap().id();
    f.host.busy.set(true);
    assert!(f.apply().await.is_err());
    f.assert_installed(&f.old);
    assert_eq!(outcome(&f.store.binary).unwrap().unwrap().status, "busy");
    assert_eq!(f.host.child.borrow().as_ref().unwrap().id(), pid);
    f.host.busy.set(false);
    f.apply().await.unwrap();
    f.assert_installed(&f.new);
    assert_eq!(ictl_protocol::daemon_snapshot(&f.host.socket).await.unwrap().version.unwrap(), f.new.version);
    assert_eq!(outcome(&f.store.binary).unwrap().unwrap().status, "installed");
    assert_eq!(fs::read_to_string(&state).unwrap(), "untouched device state");
}

#[tokio::test]
async fn unhealthy_daemon_restores_last_verified_executable_and_service() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::new("incorrect-version");
    f.host.start_healthy(&f.old.version).await.unwrap();
    assert!(f.apply().await.is_err());
    f.assert_installed(&f.old);
    assert_eq!(ictl_protocol::daemon_snapshot(&f.host.socket).await.unwrap().version.unwrap(), f.old.version);
    let result = outcome(&f.store.binary).unwrap().unwrap();
    assert_eq!(result.status, "restored");
    assert_eq!(result.suppressed_version.unwrap(), f.new.version);
}

/// The named instances' daemons are part of the transaction: one that doesn't come up with the new program puts the
/// old one back for every instance, started again on it, and the update fails (docs/dev/multi-instance-plan.md 5.3)
#[tokio::test]
async fn a_named_daemon_that_does_not_come_up_puts_the_old_program_back() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::new("0.2.1");
    f.host.start_healthy(&f.old.version).await.unwrap();
    f.host.members_fail_on.replace(Some(f.new.version.clone()));
    assert!(f.apply().await.is_err());
    f.assert_installed(&f.old);
    assert_eq!(ictl_protocol::daemon_snapshot(&f.host.socket).await.unwrap().version.unwrap(), f.old.version);
    assert_eq!(
        *f.host.members.borrow(),
        // stopped once the exclusive lease is held, started on the new program, stopped again, back on the old one
        ["stop".to_string(), format!("start {}", f.new.version), "stop".into(), format!("start {}", f.old.version)]
    );
    assert_eq!(outcome(&f.store.binary).unwrap().unwrap().status, "restored");
}

#[tokio::test]
async fn operator_update_preserves_stopped_state() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::new("0.2.1");
    f.apply().await.unwrap();
    f.assert_installed(&f.new);
    assert!(f.host.child.borrow().is_none());
}

struct Interrupted {
    stage: String,
    host: TestService,
}
impl Interrupted {
    fn die(&self, phase: &str) {
        if self.stage == phase {
            unsafe {
                libc::kill(libc::getpid(), libc::SIGKILL);
            }
        }
    }
}
impl Services for Interrupted {
    fn exclusive(&self) -> Result<ictl_fs::FileLock> {
        self.host.exclusive()
    }
    async fn idle(&self, _: &Receipt) -> Result<bool> {
        Ok(true)
    }
    async fn stop(&self) -> Result<()> {
        self.die("prepared");
        Ok(())
    }
    async fn start_healthy(&self, version: &str) -> Result<()> {
        self.die("replaced");
        self.host.start_healthy(version).await?;
        self.die("starting");
        Ok(())
    }
    // killed once the first named daemon is up on the new program (docs/dev/multi-instance-plan.md 5.3)
    async fn start_members(&self, _version: &str) -> Result<()> {
        self.die("members");
        Ok(())
    }
}

#[tokio::test]
async fn interrupted_worker() {
    let Some(dir) = std::env::var_os("ICTL_TEST_INTERRUPTED") else { return };
    let dir = PathBuf::from(dir);
    let b = dir.join("iphone-control");
    let c = dir.join("patch");
    let store = Store::open(&b, dir.join("receipt.json")).unwrap();
    let old = receipt(&b, "0.2.0", digest(&b).unwrap());
    let new = receipt(&b, "0.2.1", digest(&c).unwrap());
    let host = Interrupted {
        stage: std::env::var("ICTL_TEST_PHASE").unwrap(),
        host: TestService {
            socket: dir.join("daemon.sock"),
            binary: b,
            child: RefCell::default(),
            busy: Cell::new(false),
            members_fail_on: RefCell::default(),
            members: RefCell::default(),
        },
    };
    let viewer_was_running = std::env::var_os("ICTL_TEST_VIEWER_RUNNING").is_some();
    replace(&store, &host, old, new, &c, false, viewer_was_running).await.unwrap();
}

#[tokio::test]
async fn recovers_after_process_death_using_only_durable_records() {
    use std::os::unix::process::ExitStatusExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for phase in ["prepared", "replaced", "starting", "members"] {
        let f = Fixture::new("0.2.1");
        let binary = f.store.binary.clone();
        let receipt_file = f.store.receipt.clone();
        drop(f.store);
        // what the worker printed, shown if it wasn't killed. A file, not a pipe: the fixture daemon it may have
        // started holds the descriptor on, and reading a pipe to its end would wait for that daemon
        let log = binary.parent().unwrap().join("worker.log");
        let out = File::create(&log).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "transaction::tests::interrupted_worker", "--nocapture"])
            .env("ICTL_TEST_INTERRUPTED", binary.parent().unwrap())
            .env("ICTL_TEST_PHASE", phase)
            .env("ICTL_TEST_VIEWER_RUNNING", "1")
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .status()
            .unwrap();
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "{phase}: the worker ended otherwise ({status}):\n{}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        let store = Store::open(&binary, receipt_file).unwrap();
        let mut tx: Transaction = read_json(&store.journal()).unwrap().unwrap();
        assert!(tx.viewer_was_running, "{phase}: journal must preserve viewer_was_running across crash");
        assert_eq!(
            digest(&store.binary).unwrap(),
            if phase == "prepared" { &f.old.sha256 } else { &f.new.sha256 }.as_str()
        );
        // A kill in the interval after the rename but before its phase checkpoint leaves a
        // prepared journal with the new digest on disk.
        if phase == "replaced" {
            tx.phase = Phase::Prepared;
            write_json(&store.journal(), &tx).unwrap();
        }
        if phase == "starting" || phase == "members" {
            assert_eq!(ictl_protocol::daemon_snapshot(&f.host.socket).await.unwrap().version.unwrap(), f.new.version);
        }
        resume(&store, &f.host, &tx).await.unwrap();
        // the named daemons (some may run the new program) were stopped and started again on the old one
        assert_eq!(*f.host.members.borrow(), ["stop".to_string(), format!("start {}", f.old.version)], "{phase}");
        assert_eq!(digest(&store.binary).unwrap(), f.old.sha256);
        assert!(!store.journal().exists());
        assert_eq!(ictl_protocol::daemon_snapshot(&f.host.socket).await.unwrap().version.unwrap(), f.old.version);
    }
}

/// The named instances' daemons recorded for the update are let past (an update killed after starting some of them
/// on the new program must be able to stop them and put the old one back); any other iphone-control process isn't
#[test]
fn only_the_recorded_named_daemons_are_let_past() {
    let ps = "1000 10 iphone-control\n1000 11 iphone-control\n1000 12 bash\n1001 13 iphone-control\n";
    let args = |_| {
        ProcessArgs::Args(
            ["iphone-control", "--instance", "ipad", "daemon"].into_iter().map(std::ffi::OsString::from).collect(),
        )
    };
    assert!(busy_client(ps, 1000, Some(10), &[11], args).is_ok());
    let e = busy_client(ps, 1000, Some(10), &[], args).unwrap_err().to_string();
    assert!(e.contains("11"), "{e}");
    assert!(busy_client(ps, 1000, None, &[11], args).is_err(), "the default daemon isn't let past by itself");
    // A process that already exited between `ps` and inspection is skipped; an unreadable live process fails closed.
    assert!(busy_client(ps, 1000, Some(10), &[], |_| ProcessArgs::Exited).is_ok());
    let e = busy_client(ps, 1000, Some(10), &[], |_| ProcessArgs::Unavailable).unwrap_err().to_string();
    assert!(e.contains("11"), "{e}");
}

#[test]
fn a_suppressed_background_version_is_skipped_before_viewers_are_paused() {
    assert!(suppressed_background_version(true, Some("0.2.1"), "0.2.1"));
    assert!(!suppressed_background_version(true, Some("0.2.1"), "0.2.2"));
    assert!(!suppressed_background_version(true, None, "0.2.1"));
    assert!(!suppressed_background_version(false, Some("0.2.1"), "0.2.1"));
}

#[test]
fn automatic_policy_rejects_minor_releases_replays_and_prereleases() {
    for new in ["0.2.0", "0.1.9", "0.2.1-beta.1", "0.3.0", "1.2.1"] {
        assert!(eligible("0.2.0", new, true).is_err());
    }
    assert!(eligible("0.2.0", "0.2.1", true).is_ok());
    assert!(eligible("0.2.0", "0.3.0", false).is_ok());
}

#[tokio::test]
async fn confirmed_checkpoint_finishes_metadata_and_unknown_disk_is_preserved() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::new("0.2.1");
    f.store.link(&f.store.binary, &f.store.dir.join("recovery")).unwrap();
    f.store.link(&f.candidate, &f.store.binary).unwrap();
    let mut tx = Transaction {
        old: f.old.clone(),
        new: f.new.clone(),
        was_running: false,
        viewer_was_running: false,
        phase: Phase::Confirmed,
    };
    // what 0.2.2 left for `update rollback` goes with the next confirmed installation
    for name in LEGACY_PREVIOUS {
        fs::write(f.store.dir.join(name), "left by 0.2.2").unwrap();
    }
    write_json(&f.store.journal(), &tx).unwrap();
    resume(&f.store, &f.host, &tx).await.unwrap();
    f.assert_installed(&f.new);
    assert!(LEGACY_PREVIOUS.iter().all(|n| !f.store.dir.join(n).exists()));

    tx.phase = Phase::Replaced;
    write_json(&f.store.journal(), &tx).unwrap();
    fs::write(&f.store.binary, "changed outside updater").unwrap();
    assert!(resume(&f.store, &f.host, &tx).await.is_err());
    assert!(f.store.journal().is_file());
    assert_eq!(fs::read_to_string(&f.store.binary).unwrap(), "changed outside updater");
    assert_eq!(outcome(&f.store.binary).unwrap().unwrap().status, "recovery_failed");
    assert_eq!(digest(&f.store.dir.join("recovery")).unwrap(), f.old.sha256);
}

/// Staging failures and what is recorded: a release only not marked unattended is left to `update apply`,
/// distinct from a broken download
#[test]
fn a_release_without_unattended_mark_is_not_a_failure() {
    let e = anyhow::Error::from(archive::NeedsOperator("0.2.2".into()));
    assert_eq!(failure_status(&e), "needs_operator");
    assert!(e.to_string().ends_with("iphone-control update"), "{e}");
    assert_eq!(failure_status(&anyhow::anyhow!("archive digest mismatch")), "failed");
}

/// Linux exposes the real argv in `/proc/<pid>/cmdline`; executable and socket paths with spaces stay single words
#[test]
fn only_mcp_servers_idle_without_the_lease() {
    for args in [
        &["iphone-control", "mcp"][..],
        &["/home/u/My Apps/bin/iphone-control", "mcp"],
        &["iphone-control", "--socket", "/run/user/1000/My Socket.sock", "mcp", "--local"],
        &["/home/u/My Apps/bin/iphone-control", "--socket=/run/user/1000/My Socket.sock", "mcp"],
        &["iphone-control", "--data-dir=/home/u/My Data", "--instance", "ipad", "mcp"],
    ] {
        let args = args.iter().map(|arg| std::ffi::OsString::from(*arg)).collect::<Vec<_>>();
        assert!(idles_without_lease(&args), "{args:?}");
    }
    for args in [
        &["iphone-control"][..],
        &["iphone-control", "viewer"],
        &["iphone-control", "mcp-config"],
        &["iphone-control", "--socket", "mcp", "viewer"],
        &["iphone-control", "task", "run", "claude", "mcp"],
    ] {
        let args = args.iter().map(|arg| std::ffi::OsString::from(*arg)).collect::<Vec<_>>();
        assert!(!idles_without_lease(&args), "{args:?}");
    }
}

#[test]
fn parse_os_process_args_preserves_spaces_and_empty_arguments() {
    let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();

    // Linux `/proc/<pid>/cmdline` format: NUL-terminated args, preserving interior empty args.
    let linux = b"/home/u/My Apps/iphone-control\0--socket\0/tmp/My Socket.sock\0\0mcp\0";
    assert_eq!(
        parse_proc_cmdline(linux),
        Some(os(&["/home/u/My Apps/iphone-control", "--socket", "/tmp/My Socket.sock", "", "mcp"]))
    );
    assert_eq!(parse_proc_cmdline(b""), None);
    assert_eq!(parse_proc_cmdline(b"\0"), None);
    assert_eq!(parse_proc_cmdline(b"\0mcp\0"), None, "empty argv[0] is rejected");

    // macOS `KERN_PROCARGS2` format: native i32 argc, exec_path\0, padding NULs, argv[0..argc]\0, envp...
    let mut mac = Vec::new();
    mac.extend_from_slice(&5i32.to_ne_bytes());
    mac.extend_from_slice(b"/Users/u/My Apps/iphone-control\0\0\0\0");
    mac.extend_from_slice(b"/Users/u/My Apps/iphone-control\0--socket\0/tmp/My Socket.sock\0\0mcp\0");
    mac.extend_from_slice(b"HOME=/Users/u\0PATH=/usr/bin\0");
    assert_eq!(
        parse_kern_procargs2(&mac),
        Some(os(&["/Users/u/My Apps/iphone-control", "--socket", "/tmp/My Socket.sock", "", "mcp"]))
    );
    assert_eq!(parse_kern_procargs2(&[]), None);
    assert_eq!(parse_kern_procargs2(&0i32.to_ne_bytes()), None);
    assert_eq!(parse_kern_procargs2(&(-1i32).to_ne_bytes()), None);
    let mut truncated = Vec::new();
    truncated.extend_from_slice(&3i32.to_ne_bytes());
    truncated.extend_from_slice(b"/bin/x\0/bin/x\0only-two\0");
    assert_eq!(parse_kern_procargs2(&truncated), None, "truncated before argc args");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn live_process_args_reads_real_argv_distinguishes_exited_and_unreadable() {
    // 1. Current process argv matches std::env::args_os().
    let expected: Vec<OsString> = std::env::args_os().collect();
    assert_eq!(process_args(std::process::id()), ProcessArgs::Args(expected));

    // 2. Spawned child in a path with spaces + spaced --socket + empty argument.
    let dir = tempfile::tempdir().unwrap();
    let spaced = dir.path().join("My Apps");
    fs::create_dir_all(&spaced).unwrap();
    let sh_link = spaced.join("iphone-control");
    std::os::unix::fs::symlink("/bin/sh", &sh_link).unwrap();
    let mut child = Command::new(&sh_link)
        // a builtin that waits for its input: with an external command, some shells exec it and lose these arguments
        .args(["-c", "read x", "ignored-arg0", "--socket", "/tmp/My Socket.sock", "", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    // Linux shows an empty command line for a moment while a process starts its program
    let mut live = process_args(pid);
    for _ in 0..100 {
        if live != ProcessArgs::Unavailable {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
        live = process_args(pid);
    }
    let _ = child.kill();
    let _ = child.wait();
    match live {
        ProcessArgs::Args(args) => {
            assert_eq!(args[0], sh_link.as_os_str());
            assert_eq!(args[4], OsString::from("--socket"));
            assert_eq!(args[5], OsString::from("/tmp/My Socket.sock"));
            assert_eq!(args[6], OsString::from(""));
            assert_eq!(args[7], OsString::from("mcp"));
        }
        other => panic!("expected live child args, got {other:?}"),
    }

    // 3. Reaped child PID must report Exited (not Unavailable).
    assert_eq!(process_args(pid), ProcessArgs::Exited);

    // 4. Live root PID 1 (when unprivileged) must report Unavailable (not Exited).
    if unsafe { libc::geteuid() } != 0 {
        let pid1 = process_args(1);
        assert!(
            matches!(pid1, ProcessArgs::Unavailable | ProcessArgs::Args(_)),
            "live PID 1 must never be misclassified as Exited (got {pid1:?})"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(pid1, ProcessArgs::Unavailable, "macOS sysctl on PID 1 fails EINVAL while kill(1,0) is EPERM");
    }
}

#[test]
fn instance_process_detection_matches_only_target_instance_and_fails_closed() {
    let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
    assert!(args_target_instance(&os(&["iphone-control", "--instance", "ipad", "daemon"]), "ipad"));
    assert!(args_target_instance(
        &os(&["iphone-control", "--socket", "/tmp/a b.sock", "--instance=ipad", "viewer"]),
        "ipad"
    ));
    assert!(!args_target_instance(&os(&["iphone-control", "--instance", "phone", "daemon"]), "ipad"));
    assert!(!args_target_instance(&os(&["iphone-control", "daemon"]), "ipad"));
    assert!(!args_target_instance(&os(&["iphone-control", "viewer", "--instance", "ipad"]), "ipad"));

    let ps = "1000 10 iphone-control\n1000 11 iphone-control\n1000 12 iphone-control\n1001 13 iphone-control\n";
    assert_eq!(
        instance_process_in_ps(ps, 1000, 10, "ipad", |pid| match pid {
            11 => ProcessArgs::Args(os(&["iphone-control", "daemon"])),
            12 => ProcessArgs::Exited,
            _ => unreachable!(),
        }),
        Some(false)
    );
    assert_eq!(
        instance_process_in_ps(ps, 1000, 10, "ipad", |pid| match pid {
            11 => ProcessArgs::Args(os(&["iphone-control", "--instance", "ipad", "viewer"])),
            _ => ProcessArgs::Exited,
        }),
        Some(true)
    );
    assert_eq!(
        instance_process_in_ps(ps, 1000, 10, "ipad", |pid| match pid {
            11 => ProcessArgs::Unavailable,
            _ => ProcessArgs::Exited,
        }),
        None,
        "unreadable live process must fail closed"
    );
}

#[test]
fn transaction_json_defaults_viewer_was_running_for_older_journals() {
    let f = Fixture::new("0.2.1");
    let raw = serde_json::json!({
        "old": f.old,
        "new": f.new,
        "was_running": true,
        "phase": "prepared",
    });
    let tx: Transaction = serde_json::from_value(raw).unwrap();
    assert!(tx.was_running);
    assert!(!tx.viewer_was_running);
}

#[test]
fn single_instance_viewer_recovery_treats_uninstalled_viewer_as_settled_and_keeps_errors() {
    // 1. Paused right now: delegates directly to resume (never queries find_viewer).
    assert!(recover_single_instance_viewer_with(
        Some("svc"),
        false,
        || panic!("find_viewer must not run when paused is Some"),
        |s| s == Some("svc"),
    ));
    assert!(!recover_single_instance_viewer_with(Some("svc"), true, || Ok(None), |_| false));

    // 2. Viewer was paused before a crash (`viewer_was_running == true`):
    //    - Installed and resumes cleanly -> Ok (true).
    assert!(recover_single_instance_viewer_with(None, true, || Ok(Some("svc")), |s| s == Some("svc")));
    //    - Installed but fails to start -> Err (false, caller writes pending record).
    assert!(!recover_single_instance_viewer_with(None, true, || Ok(Some("svc")), |_| false));
    //    - Explicitly uninstalled (`Ok(None)`) -> Ok (true, no pending record, no error).
    assert!(recover_single_instance_viewer_with(
        None::<&str>,
        true,
        || Ok(None),
        |_| panic!("resume must not run when viewer service is uninstalled"),
    ));
    //    - Lookup error (`Err`) -> fail closed (false, caller writes pending record).
    assert!(!recover_single_instance_viewer_with(None::<&str>, true, || Err("permission denied".into()), |_| true));

    // 3. Viewer was not running -> settled immediately without querying or starting.
    assert!(recover_single_instance_viewer_with(
        None::<&str>,
        false,
        || panic!("find_viewer must not run when viewer was not running"),
        |_| panic!("resume must not run when viewer was not running"),
    ));
}

#[test]
fn store_open_and_stage_create_private_dirs_and_refuse_tampered_or_symlink() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
    let bin = base.join("iphone-control");
    binary(&bin, "0.2.0", "0.2.0");

    let store = Store::open(&bin, base.join("receipt.json")).unwrap();
    let state = state_dir(&bin).unwrap();
    let stage = store.stage().unwrap();
    assert_eq!(fs::symlink_metadata(&state).unwrap().mode() & 0o777, 0o700);
    assert_eq!(fs::symlink_metadata(&stage).unwrap().mode() & 0o777, 0o700);
    drop(store);

    // Pre-existing permissive `.iphone-control-update` must be refused without silently tightening and trusting it.
    fs::set_permissions(&state, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(Store::open(&bin, base.join("receipt.json")).is_err());
    assert_eq!(fs::symlink_metadata(&state).unwrap().mode() & 0o777, 0o775);

    // Pre-existing symlink at `.iphone-control-update` must be refused without altering its target.
    fs::remove_dir_all(&state).unwrap();
    let target = base.join("elsewhere");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o775)).unwrap();
    symlink(&target, &state).unwrap();
    assert!(Store::open(&bin, base.join("receipt.json")).is_err());
    assert_eq!(fs::symlink_metadata(&target).unwrap().mode() & 0o777, 0o775);
}

#[test]
fn windows_check_clients_exempts_only_participating_same_file_supervisors() {
    let base_clients = vec![
        (100, r#""C:\Program Files\iphone-control\iphone-control.exe" daemon"#.into()),
        (101, r#""C:\Program Files\iphone-control\iphone-control.exe" service run daemon"#.into()),
        (200, r#""C:\Program Files\iphone-control\iphone-control.exe" --instance ipad daemon"#.into()),
        (201, r#""C:\Program Files\iphone-control\iphone-control.exe" --instance ipad service run daemon"#.into()),
        (300, r#""C:\Program Files\iphone-control\iphone-control.exe" mcp --local"#.into()),
        (400, r#""C:\Program Files\iphone-control\iphone-control.exe" update apply"#.into()),
    ];

    // Participating default + member supervisors whose executable matches `same_file` are exempted.
    assert!(
        check_windows_clients(&base_clients, 400, Some(100), &[200], &[101, 201], |pid| matches!(pid, 101 | 201))
            .is_ok()
    );

    // Another installation's `service run` (different binary -> owns_pid == false) must be blocked even if PID listed.
    let err = check_windows_clients(&base_clients, 400, Some(100), &[200], &[101, 201], |pid| pid == 101).unwrap_err();
    assert!(err.to_string().contains("201"), "{err}");

    // Same installation's `service run` for an unrecorded/non-participating service (PID not in supervisors) must fail.
    let mut with_rogue = base_clients.clone();
    with_rogue.push((
        501,
        r#""C:\Program Files\iphone-control\iphone-control.exe" --instance rogue service run daemon"#.into(),
    ));
    let err = check_windows_clients(&with_rogue, 400, Some(100), &[200], &[101, 201], |_| true).unwrap_err();
    assert!(err.to_string().contains("501"), "{err}");

    // Recorded supervisor PID running a non-`service run` command (e.g. PID reuse by `viewer`) must still be blocked.
    let reused = vec![(101, r#""C:\Program Files\iphone-control\iphone-control.exe" viewer"#.into())];
    let err = check_windows_clients(&reused, 400, Some(100), &[], &[101], |_| true).unwrap_err();
    assert!(err.to_string().contains("101"), "{err}");
}
