//! The transaction on Windows, where a file that runs can't be deleted: what `tests.rs` checks with shell scripts, with
//! this test program itself as the daemon. Its version is what was appended to the file.
use super::*;
use std::cell::RefCell;
use std::process::{Child, Command, Stdio};

const WORKER: &str = "transaction::tests_win::worker";
const MARK: &str = "ictl-test-version:";

/// What the fixture's copies run: answers as the daemon until it is killed
#[tokio::test]
async fn worker() {
    let Some(socket) = std::env::var_os("ICTL_TEST_TX_SOCKET") else { return };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let exe = fs::read(std::env::current_exe().unwrap()).unwrap();
    let tail = String::from_utf8_lossy(&exe[exe.len() - 64..]).into_owned();
    let version = tail.rsplit_once(MARK).unwrap().1.to_owned();
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(90)).await;
        std::process::exit(0);
    });
    let listener = ictl_protocol::ipc::Listener::bind(&socket).unwrap();
    loop {
        let (stream, ()) = listener.accept().await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut line = String::new();
        if BufReader::new(r).read_line(&mut line).await.unwrap_or(0) == 0 {
            continue;
        }
        let snapshot = serde_json::json!({
            "version": version, "pid": std::process::id(), "state": {"state": "absent"}, "device": null,
            "persisted": {}, "auto_unlock": false, "unlock_disabled": false, "notify_configured": false, "log_tail": []
        });
        let reply = serde_json::to_string(&ictl_protocol::Response::text(snapshot.to_string())).unwrap();
        let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
        let _ = w.flush().await;
    }
}

fn program(path: &Path, version: &str) {
    let mut bytes = fs::read(std::env::current_exe().unwrap()).unwrap();
    bytes.extend(format!("{:>64}", format!("{MARK}{version}")).into_bytes());
    fs::write(path, bytes).unwrap();
}

struct Fake {
    socket: PathBuf,
    binary: PathBuf,
    child: RefCell<Option<Child>>,
}

impl Services for Fake {
    fn exclusive(&self) -> Result<ictl_fs::FileLock> {
        Ok(ictl_fs::FileLock::lock_exclusive(&self.binary.with_extension("lock"))?)
    }
    async fn idle(&self, _: &Receipt) -> Result<bool> {
        Ok(self.child.borrow().is_some())
    }
    async fn stop(&self) -> Result<()> {
        if let Some(mut c) = self.child.take() {
            c.kill()?;
            c.wait()?;
        }
        Ok(())
    }
    async fn start_healthy(&self, version: &str) -> Result<()> {
        let child = spawn(&self.binary, &self.socket);
        let pid = child.id();
        self.child.replace(Some(child));
        assert!(same_file(&process_path(pid)?, &self.binary));
        let end = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(s) = ictl_protocol::daemon_snapshot(&self.socket).await {
                ensure!(s.version.as_deref() == Some(version) && s.pid == Some(pid), "another version answers");
                return Ok(());
            }
            ensure!(tokio::time::Instant::now() < end, "no answer");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn spawn(binary: &Path, socket: &Path) -> Child {
    Command::new(binary)
        .args(["--exact", WORKER])
        .env("ICTL_TEST_TX_SOCKET", socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn receipt(bin: &Path, version: &str, file: &Path) -> Receipt {
    Receipt {
        schema: 1,
        publisher: "example/repo".into(),
        target: "fixture".into(),
        version: version.into(),
        binary_path: bin.into(),
        service: "fixture".into(),
        pinned: false,
        sha256: digest(file).unwrap(),
    }
}

/// Two updates in a row under a client that keeps running the first program: the second one finds the old program's
/// last name in use. Then one whose daemon doesn't come up, which puts the program of before back
#[tokio::test]
async fn a_program_that_runs_is_replaced_and_put_back() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::canonical(dir.path()).unwrap();
    let bin = base.join(crate::PROGRAM);
    program(&bin, "0.2.0");
    let host = Fake { socket: base.join("daemon.sock"), binary: bin.clone(), child: RefCell::default() };
    let mut client = spawn(&bin, &base.join("client.sock"));
    host.start_healthy("0.2.0").await.unwrap();

    let next = base.join("next.exe");
    let mut old = receipt(&bin, "0.2.0", &bin);
    for version in ["0.2.1", "0.2.2"] {
        let store = Store::open(&bin, base.join("receipt.json")).unwrap();
        program(&next, version);
        let new = receipt(&bin, version, &next);
        replace(&store, &host, old, new.clone(), &next, false, false).await.unwrap();
        fs::remove_file(&next).unwrap();
        assert_eq!(digest(&bin).unwrap(), new.sha256);
        assert_eq!(ictl_protocol::daemon_snapshot(&host.socket).await.unwrap().version.as_deref(), Some(version));
        assert!(!store.journal().exists());
        old = new;
    }
    assert!(client.try_wait().unwrap().is_none(), "the client wasn't touched");

    let store = Store::open(&bin, base.join("receipt.json")).unwrap();
    program(&next, "0.0.0");
    let broken = receipt(&bin, "0.2.3", &next);
    assert!(replace(&store, &host, old.clone(), broken, &next, false, false).await.is_err());
    assert_eq!(digest(&bin).unwrap(), old.sha256);
    assert_eq!(ictl_protocol::daemon_snapshot(&host.socket).await.unwrap().version.as_deref(), Some("0.2.2"));
    assert_eq!(outcome(&bin).unwrap().unwrap().status, "restored");
    drop(store);

    client.kill().unwrap();
    client.wait().unwrap();
    let store = Store::open(&bin, base.join("receipt.json")).unwrap();
    let left = fs::read_dir(&store.dir).unwrap().flatten();
    assert!(!left.into_iter().any(|e| e.file_name().to_string_lossy().starts_with(ASIDE)), "cleaned up");
}

/// Killed after the program was moved aside and before the new one took its name: no program is left, and the recovery
/// still puts the old one back and starts it
#[tokio::test]
async fn an_update_killed_between_its_renames_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::canonical(dir.path()).unwrap();
    let bin = base.join(crate::PROGRAM);
    program(&bin, "0.2.0");
    let next = base.join("next.exe");
    program(&next, "0.2.1");
    let (old, new) = (receipt(&bin, "0.2.0", &bin), receipt(&bin, "0.2.1", &next));
    let store = Store::open(&bin, base.join("receipt.json")).unwrap();
    store.link(&bin, &store.dir.join(RECOVERY)).unwrap();
    let tx =
        Transaction { old: old.clone(), new, was_running: true, viewer_was_running: false, phase: Phase::Prepared };
    write_json(&store.journal(), &tx).unwrap();
    fs::rename(&bin, store.dir.join(format!("{ASIDE}x"))).unwrap();
    drop(store);

    let store = Store::open(&bin, base.join("receipt.json")).unwrap();
    assert_eq!(digest(&bin).unwrap(), old.sha256);
    let host = Fake { socket: base.join("daemon.sock"), binary: bin.clone(), child: RefCell::default() };
    let tx = read_json(&store.journal()).unwrap().unwrap();
    resume(&store, &host, &tx).await.unwrap();
    assert_eq!(ictl_protocol::daemon_snapshot(&host.socket).await.unwrap().version.as_deref(), Some("0.2.0"));
    assert!(!store.journal().exists());
}

/// A folder that others may write to is refused, as on the other systems
#[test]
fn a_folder_others_may_write_to_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::canonical(dir.path()).unwrap();
    let bin = base.join(crate::PROGRAM);
    fs::write(&bin, "").unwrap();
    let mut r = receipt(&bin, "0.2.0", &bin);
    drop(Store::open(&bin, base.join("receipt.json")).unwrap());
    crate::validate_receipt(&r, &bin).unwrap();
    // S-1-1-0: Everyone, whatever the system's language calls it
    let icacls = |what: &Path, grant: &str| {
        assert!(Command::new("icacls").arg(what).args(["/grant", grant]).output().unwrap().status.success());
    };
    icacls(&bin, "*S-1-1-0:M");
    assert!(crate::validate_receipt(&r, &bin).is_err(), "the program");
    r.binary_path = base.join("other").join(crate::PROGRAM);
    fs::create_dir(base.join("other")).unwrap();
    fs::write(&r.binary_path, "").unwrap();
    icacls(&base.join("other"), "*S-1-1-0:M");
    assert!(crate::validate_receipt(&r, &r.binary_path).is_err(), "its folder");
    assert!(Store::open(&r.binary_path, base.join("receipt.json")).is_err());
}

#[test]
fn a_command_is_known_after_paths_with_spaces() {
    let words = |args| command_words(args).take(2).collect::<Vec<_>>();
    assert!(idles_without_lease(r#""D:\My Apps\iphone-control.exe" mcp --local"#));
    assert!(idles_without_lease(r"D:\iphone-control.exe --instance two mcp"));
    assert!(idles_without_lease(r#"D:\iphone-control.exe --socket "C:\Users\Jo Sam\daemon.sock" mcp --local"#));
    assert!(!idles_without_lease(r#""D:\My Apps\iphone-control.exe" viewer"#));
    assert_eq!(words(r#""D:\My Apps\iphone-control.exe" --instance two service run daemon"#), ["service", "run"]);
    assert_eq!(words(r#"D:\iphone-control.exe task run "do service run x""#), ["task", "run"]);
}

/// Even under an install folder whose inherited ACL allows Everyone to read (`RX`), the updater state and staging
/// directories are created with protected private DACLs; a pre-existing tampered writable state directory is refused.
#[test]
fn store_open_and_stage_close_permissive_parent_acl() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::canonical(dir.path()).unwrap();
    assert!(
        Command::new("icacls").arg(&base).args(["/grant", "*S-1-1-0:(OI)(CI)RX"]).output().unwrap().status.success()
    );
    let bin = base.join(crate::PROGRAM);
    fs::write(&bin, "").unwrap();
    let assert_private = |p: &Path| {
        let f = ictl_fs::unixfs::open_no_follow(fs::OpenOptions::new().read(true), ictl_fs::unixfs::O_DIRECTORY, p)
            .unwrap();
        assert!(ictl_fs::win_acl::only_mine_to_write(&f).unwrap(), "{}", p.display());
        drop(f);
        assert!(!ictl_fs::win_acl::make_private(p).unwrap(), "{}", p.display());
    };

    let store = Store::open(&bin, base.join("receipt.json")).unwrap();
    let state = store.dir.clone();
    let stage = store.stage().unwrap();
    assert_private(&state);
    assert_private(&stage);
    drop(store);

    assert!(Command::new("icacls").arg(&state).args(["/grant", "*S-1-1-0:M"]).output().unwrap().status.success());
    assert!(Store::open(&bin, base.join("receipt.json")).is_err(), "tampered writable state dir must be refused");
}

/// On Windows, `check_windows_clients` verifies both the participating supervisor PID record and `same_file` via
/// `process_path(pid)`, refusing unrecorded `service run` processes and supervisors running another installation.
#[test]
fn windows_check_clients_verifies_same_file_and_supervisor_pid() {
    fn owns(binary: &Path) -> impl Fn(u32) -> bool + '_ {
        move |pid: u32| process_path(pid).is_ok_and(|p| same_file(&p, binary))
    }

    let dir = tempfile::tempdir().unwrap();
    let my_pid = std::process::id();
    let my_exe = std::env::current_exe().unwrap();
    let other_exe = dir.path().join("other-install.exe");
    fs::write(&other_exe, b"other").unwrap();

    let svc_clients = vec![(my_pid, format!("\"{}\" service run daemon", my_exe.display()))];

    // Participating supervisor running the target binary: allowed.
    assert!(check_windows_clients(&svc_clients, 0, None, &[], &[my_pid], owns(&my_exe)).is_ok());

    // Unrecorded `service run` (even from the exact same binary): refused.
    let err = check_windows_clients(&svc_clients, 0, None, &[], &[], owns(&my_exe)).unwrap_err();
    assert!(err.to_string().contains(&my_pid.to_string()), "{err}");

    // Supervisor running a different executable (`same_file` false): refused.
    let err = check_windows_clients(&svc_clients, 0, None, &[], &[my_pid], owns(&other_exe)).unwrap_err();
    assert!(err.to_string().contains(&my_pid.to_string()), "{err}");

    // Non-`service run` command on the same binary and PID: refused.
    let viewer_clients = vec![(my_pid, format!("\"{}\" viewer", my_exe.display()))];
    let err = check_windows_clients(&viewer_clients, 0, None, &[], &[my_pid], owns(&my_exe)).unwrap_err();
    assert!(err.to_string().contains(&my_pid.to_string()), "{err}");
}
