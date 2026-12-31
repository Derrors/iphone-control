//! Exercise the real executable before its config/runtime/maintenance initialization.

#![cfg(unix)]

use std::ffi::CString;
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn run(root: &Path, args: &[&str], language: &str) -> Output {
    let stdout = root.join("stdout");
    let stderr = root.join("stderr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_iphone-control"))
        .args(args)
        .env_clear()
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("ICTL_DATA_DIR", root.join("data"))
        .env("ICTL_SOCKET", root.join("ctl.sock"))
        .env("IPHONE_CONTROL_LANG", language)
        .stdin(Stdio::null())
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("completion command blocked (possibly reading the settings FIFO): {args:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Output { status, stdout: fs::read(stdout).unwrap(), stderr: fs::read(stderr).unwrap() }
}

fn check_shell_candidates(shell: &str, script: &Path) {
    for (line, expected, present) in [
        ("iphone-control setup --rec", "--reconfigure", true),
        ("iphone-control pa", "pair", true),
        ("iphone-control pair --", "--device", true),
        ("iphone-control pair --", "--wait", true),
        ("iphone-control pair --", "--timeout", true),
        ("iphone-control update po", "policy", true),
        ("iphone-control update --", "--yes", true),
        ("iphone-control completions ", "bash", true),
        ("iphone-control rec", "record", true),
        ("iphone-control record --", "--duration", true),
        ("iphone-control pu", "pull", true),
        ("iphone-control pu", "push", true),
        ("iphone-control mcp --", "--mode", true),
        ("iphone-control task run --", "--record", true),
        ("iphone-control task run --", "--mode", true),
        ("iphone-control task ", "mode", true),
        ("iphone-control task mode ", "dry_run", true),
        ("iphone-control task mode ", "guide", true),
        ("iphone-control task mode ", "read_only", true),
        ("iphone-control --data-dir policy completions ", "zsh", true),
        ("iphone-control --data-dir status completions b", "bash", true),
        ("iphone-control --data-dir check update ", "apply", true),
        ("iphone-control --data-dir check update --", "--json", false),
        ("iphone-control --socket=policy update policy ", "manual", true),
        ("iphone-control update policy ", "auto-patch", true),
        ("iphone-control update policy manual ", "auto-patch", false),
        ("iphone-control --data-dir policy update check ", "manual", false),
        ("iphone-control --data-dir completions status ", "bash", false),
        ("iphone-control select policy ", "auto-patch", false),
        ("iphone-control ", "debug", false),
        ("iphone-control update ", "schedule", false),
        ("iphone-control update ", "run", false),
        ("iphone-control update ", "rollback", false),
        ("iphone-control update recover --", "--scheduled", false),
    ] {
        let mut cmd = Command::new(shell);
        if shell == "fish" {
            cmd.args(["--no-config", "-c", "source $argv[1]; complete -C $argv[2]", "--"]).arg(script).arg(line);
        } else {
            cmd.args([
                "--noprofile",
                "--norc",
                "-c",
                r#"
                source "$1" || exit 1
                shift
                COMP_WORDS=("$@")
                COMP_CWORD=$(( ${#COMP_WORDS[@]} - 1 ))
                fn=$(complete -p iphone-control) || exit 1
                fn=${fn#* -F }
                "${fn%% *}" iphone-control "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD-1]}"
                printf '%s\n' "${COMPREPLY[@]}"
            "#,
                "--",
            ])
            .arg(script)
            .args(line.split(' '));
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let candidates = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            candidates.lines().any(|value| value.split('\t').next() == Some(expected)),
            present,
            "{shell} {line:?}: {candidates}"
        );
    }
}

#[test]
fn scripts_help_and_errors_do_not_read_settings_create_state_or_contact_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("config/iphone-control")).unwrap();
    // With no writer, reading this FIFO hangs. The bounded subprocess check catches config
    // access reliably, even when tests run as root and mode 000 would still be readable.
    let fifo = CString::new(root.join("config/iphone-control/env").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let listener = UnixListener::bind(root.join("ctl.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    for shell in ["bash", "zsh", "fish"] {
        let output = run(root, &["completions", shell], "en");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.stderr.is_empty());
        let script = String::from_utf8(output.stdout).unwrap();
        assert!(script.contains("iphone-control"));
        assert!(script.contains("auto-patch"));
        let path = root.join(format!("completion.{shell}"));
        fs::write(&path, script).unwrap();
        // Syntax-check each available shell. The Linux CI job installs fish so
        // its candidate assertions actually run; elsewhere a missing shell is
        // reported (not silently ignored) so the gap stays visible.
        match Command::new(shell).arg("--version").output() {
            Ok(_) => {
                let check = Command::new(shell).arg("-n").arg(&path).output().unwrap();
                assert!(check.status.success(), "{shell}: {}", String::from_utf8_lossy(&check.stderr));
                if shell != "zsh" {
                    check_shell_candidates(shell, &path);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping {shell} syntax and completion checks: shell not installed");
            }
            Err(error) => panic!("cannot run {shell}: {error}"),
        }
    }
    let output = run(root, &["--data-dir", "completions", "--socket=completions", "completions", "fish"], "en");
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    for (language, description) in [("en", "Generate Bash"), ("zh", "生成 Bash")] {
        for args in [["completions", "--help"], ["help", "completions"]] {
            let output = run(root, &args, language);
            assert!(output.status.success());
            assert!(output.stderr.is_empty());
            assert!(String::from_utf8(output.stdout).unwrap().contains(description));
        }
    }
    for args in [vec!["completions"], vec!["completions", "powershell"], vec!["completions", "bash", "extra"]] {
        let output = run(root, &args, "en");
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    for name in ["home", "data", "runtime"] {
        assert!(!root.join(name).exists(), "completion created {name}");
    }
}

#[test]
fn cli_help_follows_system_locale_unless_explicitly_configured() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let help = |envs: &[(&str, &str)]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iphone-control"));
        cmd.arg("--help")
            .env_clear()
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"));
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let en = "Control an iPhone from Linux, macOS or Windows";
    let zh = "在 Linux、macOS 或 Windows 上控制 iPhone";

    assert!(help(&[]).contains(en));
    assert!(help(&[("LANG", "en_US.UTF-8")]).contains(en));
    assert!(help(&[("LANG", "ja_JP.UTF-8")]).contains(en));
    assert!(help(&[("LANG", "zh_CN.UTF-8")]).contains(zh));
    assert!(help(&[("LANG", "zh_CN.UTF-8"), ("LC_ALL", "C")]).contains(en));
    assert!(help(&[("LANG", "zh_CN.UTF-8"), ("IPHONE_CONTROL_LANG", "en")]).contains(en));
    assert!(help(&[("LANG", "en_US.UTF-8"), ("IPHONE_CONTROL_LANG", "zh")]).contains(zh));

    // Existing setups that saved IPHONE_CONTROL_LANG=zh in the settings file stay Chinese even on an English locale.
    let cfg = root.join("config/iphone-control");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(cfg.join("env"), "IPHONE_CONTROL_LANG=zh\n").unwrap();
    assert!(help(&[("LANG", "en_US.UTF-8")]).contains(zh));
    // Explicit env var still overrides the settings file.
    assert!(help(&[("LANG", "en_US.UTF-8"), ("IPHONE_CONTROL_LANG", "en")]).contains(en));
}
