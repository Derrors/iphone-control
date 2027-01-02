//! The WDA the daemon launches in the background (it holds no XCTest session), once it isn't used. It doesn't end
//! with the daemon (that is the point: a restart or an update attaches to it again), so it is ended where it is no
//! longer wanted: preparing a phone for native control, and `iphone-control service stop` / `uninstall`
//! ([`end_recorded`], with the daemon stopped). Each phone keeps its own record, shared by every instance
//! (`crate::adopt`): switching to another device and back, or another instance taking the device over, attaches to it
//! again.

use std::time::Duration;

use ictl_device::Tunnel;

use crate::Config;
use crate::core::Persisted;

/// What became of a WDA launched in the background earlier (by its pid)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoppedWda {
    /// It was running and is gone now
    Ended(u64),
    /// It wasn't running (anymore)
    NotRunning(u64),
    /// It may still be running: why
    Failed(u64, String),
}

impl StoppedWda {
    /// Whether it is gone, so its record can be forgotten
    pub fn gone(&self) -> bool {
        !matches!(self, Self::Failed(..))
    }
}

/// What a stop must find to end process `pid` ([`stop`])
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expect<'a> {
    /// A shared record's process (`crate::adopt`): its creation identity, the executable and the start the phone
    /// reports, must be the one recorded. A record without them proves nothing: the process is left alone (the next
    /// launch ends it)
    Created { executable: Option<&'a str>, started: Option<&'a str> },
    /// A record migrated from a pre-0.4.2 `state.json` entry (`legacy_pid_only = true`): identify by WDA runner path
    Legacy,
}

/// Maps a shared `crate::adopt::Record` to the stop verification strategy (`Expect::Legacy` for PID-only records
/// migrated from pre-0.4.2 `state.json`, `Expect::Created` for everything else).
pub(crate) fn expect_for(record: &crate::adopt::Record) -> Expect<'_> {
    if record.legacy_pid_only {
        Expect::Legacy
    } else {
        Expect::Created { executable: record.executable.as_deref(), started: record.started.as_deref() }
    }
}

/// The executable process `pid` runs, as the phone lists it
pub(crate) fn executable_of(procs: &[(u64, String)], pid: u64) -> Option<String> {
    procs.iter().find(|(p, _)| *p == pid).map(|(_, path)| path.clone())
}

/// Whether a process now is the one recorded ([`same_process`])
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Same {
    Yes,
    /// Another process (another executable, or another start)
    Other,
    /// Its start isn't known now: can't be told
    Unknown,
}

/// The process listed now (`executable`, `started` as the phone gives them) against the one recorded
pub(crate) fn same_process(executable: Option<&str>, started: Option<&str>, rec_exe: &str, rec_started: &str) -> Same {
    match executable {
        // the pid is in the list but its path isn't: not known which process it is
        Some("") => return Same::Unknown,
        None => return Same::Other,
        Some(e) if e == rec_exe => {}
        Some(_) => return Same::Other,
    }
    match started {
        None => Same::Unknown,
        Some(s) if s == rec_started => Same::Yes,
        Some(_) => Same::Other,
    }
}

/// Whether the process list shows `pid` gone or taken by another executable: a path the phone doesn't give
/// proves nothing, so it doesn't confirm the end
fn left_the_list(procs: &[(u64, String)], pid: u64, current: &str) -> bool {
    match executable_of(procs, pid) {
        None => true,
        Some(now) => !now.is_empty() && now != current,
    }
}

trait ProcessList {
    async fn process_list(&mut self) -> Result<Vec<(u64, String)>, ictl_device::DeviceError>;
}

impl ProcessList for Tunnel {
    async fn process_list(&mut self) -> Result<Vec<(u64, String)>, ictl_device::DeviceError> {
        Tunnel::processes(self).await
    }
}

async fn wait_until_left<P: ProcessList>(t: &mut P, pid: u64, current: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    tokio::time::timeout_at(deadline, async {
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if t.process_list().await.is_ok_and(|p| left_the_list(&p, pid, current)) {
                return true;
            }
        }
    })
    .await
    .unwrap_or(false)
}

// A legacy PID can be recognized as the main executable of a WDA bundle installed on this phone.
// Keep ambiguous records. New records match even fully custom bundles by executable and start time.
fn identify_legacy_runner(pid: u64, current: &str, apps: &[ictl_device::apps::AppInfo]) -> Result<(), StoppedWda> {
    fn device_path(path: &str) -> &std::path::Path {
        let path = path.strip_prefix("file://").unwrap_or(path);
        std::path::Path::new(path.strip_prefix("/private/").unwrap_or_else(|| path.trim_start_matches('/')))
    }

    let executable = device_path(current);
    const STOCK_RUNNER: &str = "com.facebook.WebDriverAgentRunner.xctrunner";
    if apps.iter().any(|app| {
        // The signer appends the selected Apple team to the IPA's original bundle ID.
        let id = app.bundle_id.as_str();
        let stock = id == STOCK_RUNNER
            || id.rsplit_once('.').is_some_and(|(base, team)| {
                base == STOCK_RUNNER && team.len() == 10 && team.bytes().all(|b| b.is_ascii_alphanumeric())
            });
        stock
            && !app.path.is_empty()
            && !app.executable.is_empty()
            && executable.parent() == Some(device_path(&app.path))
            && executable.file_name() == Some(app.executable.as_ref())
    }) {
        return Ok(());
    }
    Err(StoppedWda::Failed(
        pid,
        ictl_l10n::tr!(
            "旧记录只有进程号，无法确认这台设备上的 WDA，已保留清理记录",
            "The legacy record contains only a PID. Could not identify WDA on this device. Kept its cleanup record"
        )
        .to_owned(),
    ))
}

/// Ends the WDA launched in the background earlier (`pid`, as `expect` says it must be) if it still runs: SIGKILL
/// through AppService (DVT's `kill_app` leaves WDA running), then waits up to 2 s for it to leave the process list.
/// Another process with that pid, even of the same app, is left alone
pub(crate) async fn stop(device: &ictl_device::Device, t: &mut Tunnel, pid: u64, expect: Expect<'_>) -> StoppedWda {
    let procs = match t.processes().await {
        Ok(p) => p,
        Err(e) => return StoppedWda::Failed(pid, e.to_string()),
    };
    let Some(current) = executable_of(&procs, pid) else { return StoppedWda::NotRunning(pid) };
    // a pid listed without its path isn't another process: not known which one it is, so nothing is ended
    if current.is_empty() {
        let why = ictl_l10n::tr!(
            "手机没给出这个进程的路径，认不出是不是记录里的那个：不结束，记录留着",
            "the phone didn't give this process's path, so it can't be told whether it is the one recorded: not ended, the record stays"
        );
        return StoppedWda::Failed(pid, why.to_string());
    }
    if matches!(expect, Expect::Legacy) {
        let apps = match device.list_apps(false).await {
            Ok(apps) => apps,
            Err(e) => return StoppedWda::Failed(pid, e.to_string()),
        };
        if let Err(outcome) = identify_legacy_runner(pid, &current, &apps) {
            return outcome;
        }
    }
    if let Expect::Created { executable, started } = expect {
        let (Some(executable), Some(started)) = (executable, started) else {
            let why = ictl_l10n::tr!(
                "记录里没有这个进程的创建身份，不结束它（下次启动 WDA 时会替换）",
                "the record has no creation identity for this process, so it isn't ended (the next launch of WDA replaces it)"
            );
            return StoppedWda::Failed(pid, why.to_string());
        };
        let now = match t.process_starts().await {
            Ok(s) => s.get(&pid).cloned(),
            Err(e) => return StoppedWda::Failed(pid, e.to_string()),
        };
        match same_process(Some(&current), now.as_deref(), executable, started) {
            Same::Yes => {}
            // that pid is another process now (the phone restarted, the app launched again)
            Same::Other => return StoppedWda::NotRunning(pid),
            // its start not given: not known which it is, so neither ended nor forgotten
            Same::Unknown => {
                let why = ictl_l10n::tr!(
                    "手机没给出这个进程的启动时间，认不出是不是记录里的那个：不结束，记录留着",
                    "the phone didn't give this process's start, so it can't be told whether it is the one recorded: not ended, the record stays"
                );
                return StoppedWda::Failed(pid, why.to_string());
            }
        }
    }
    if let Err(e) = t.signal(pid, 9).await {
        return StoppedWda::Failed(pid, e.to_string());
    }
    if wait_until_left(t, pid, &current, Duration::from_secs(2)).await {
        return StoppedWda::Ended(pid);
    }
    StoppedWda::Failed(
        pid,
        ictl_l10n::tr!(
            "发了 SIGKILL，但 2 秒内没能确认进程已退出；清理记录已保留",
            "sent SIGKILL, but could not confirm the process exited within 2 s; kept the cleanup record"
        )
        .to_string(),
    )
}

/// For `service stop` and `uninstall`, with the daemon stopped: ends the background WDAs this instance recorded
/// (docs/dev/multi-instance-plan.md 4.5, 4.6) from `wda-adopt/` (after eagerly migrating any legacy `state.json`
/// `detached_*` entries for the default instance via atomic `create_new`). Only on the devices whose lease it can take:
/// - stopped or gone: the record goes;
/// - still running: the record says `cleanup_pending`, for whoever controls the device next;
/// - another instance holds the device: its record isn't touched, an intent asks that instance to end it.
///
/// A phone that isn't connected stays recorded; the daemon deals with it the next time it prepares that phone. By UDID
pub async fn end_recorded(cfg: &Config) -> Vec<(String, StoppedWda)> {
    use crate::adopt::{self, Intent};
    use crate::lease::{Claim, Holder};
    let path = cfg.state_file();
    let dir = cfg.adopt_dir();
    let mut state = Persisted::load(&path);
    // Eagerly migrate pre-0.4.2 `detached_*` entries for the default instance into `wda-adopt/` via atomic
    // `create_new` before reading `adopt::all`. Do NOT rewrite `state.json` here: `service stop` / `uninstall`
    // only wait for the control socket to close without holding `ctl.lock`, while the daemon removes its socket
    // before `SHUTDOWN_CONN_DRAIN` / `Daemon::shutdown` finish saving `state.json`. Leaving `state.json` cleanup
    // to the next daemon start (`Daemon::with_persisted`, under `ctl.lock`) prevents racing a stopping daemon; if
    // a stopped legacy PID is migrated once more before that cleanup, `Expect::Legacy` only signals a live WDA
    // runner and safely treats a gone PID as `NotRunning`.
    state.migrate_legacy_detached_wdas(&dir, &cfg.instance_id, cfg.instance.is_none());

    let recorded: Vec<(String, adopt::Record)> =
        adopt::all(&dir).into_iter().filter(|(_, r)| r.owner_id == cfg.instance_id).collect();
    if recorded.is_empty() {
        return Vec::new();
    }
    let (connected, _) = crate::devices::merge_endpoints(
        ictl_device::list_endpoints().await.unwrap_or_default(),
        &state.wifi_udids,
        &state.wifi_blocked,
    );
    // an update or a re-sign holding the phones: leave them to the daemon
    let _lease = match cfg.maintenance_shared() {
        Ok(l) => l,
        Err(e) => {
            let why =
                ictl_l10n::trf!("别的维护操作正占着手机：{e}", "another maintenance operation holds the phones: {e}");
            return recorded.into_iter().map(|(udid, r)| (udid, StoppedWda::Failed(r.pid, why.clone()))).collect();
        }
    };
    let mut out = Vec::new();
    for (udid, rec) in recorded {
        let pid = rec.pid;
        let Some(endpoint) = connected.iter().find(|d| d.udid.eq_ignore_ascii_case(&udid)) else {
            out.push((udid, StoppedWda::Failed(pid, ictl_l10n::tr!("没接着", "not connected").to_string())));
            continue;
        };
        let _device = match crate::lease::try_claim(&cfg.devices_dir(), &udid, Holder::instance(cfg.instance_name())) {
            Ok(Claim::Got(l)) => l,
            Ok(Claim::Held(h)) => {
                let by = h.and_then(|h| h.instance_name().map(str::to_owned)).unwrap_or_else(|| "?".into());
                let i = Intent {
                    owner_id: cfg.instance_id.clone(),
                    generation: rec.generation,
                    pid,
                    bundle: rec.bundle.clone(),
                    record_owner: cfg.instance_id.clone(),
                    started: rec.started.clone(),
                };
                if let Err(e) = adopt::add_intent(&dir, &udid, &i) {
                    tracing::warn!("asking for the background WDA of {udid} to be ended failed: {e}");
                }
                let why = ictl_l10n::trf!(
                    "设备由实例 {by} 控制：交给它结束",
                    "the device is controlled by the instance {by}: left to it to end"
                );
                out.push((udid, StoppedWda::Failed(pid, why)));
                continue;
            }
            Err(e) => {
                out.push((udid, StoppedWda::Failed(pid, e.to_string())));
                continue;
            }
        };
        // the lease held: the shared record read again, the process still ours to end only if nothing changed since
        // it was listed (no other instance took it over, wrote it again, or recorded one at all)
        // one that can't be read is left alone: not taken for none (which would let the older pid end something)
        let now = adopt::read(&dir, &udid);
        let still_ours = matches!(
            now,
            Ok(Some(r))
                if r.owner_id == cfg.instance_id
                    && r.generation == rec.generation
                    && r.pid == pid
                    && r.started == rec.started
                    && r.legacy_pid_only == rec.legacy_pid_only
        );
        if !still_ours {
            let why = ictl_l10n::tr!(
                "这台设备上的后台 WDA 记录已经换了（别的实例接手了）：不动它",
                "the background WDA record of this device changed (another instance took over): left alone"
            );
            out.push((udid, StoppedWda::Failed(pid, why.to_string())));
            continue;
        }
        let device = ictl_device::Device::from_endpoint(endpoint);
        let s = match device.open_tunnel().await {
            Ok(mut t) => {
                let expect = expect_for(&rec);
                let s = stop(&device, &mut t, pid, expect).await;
                t.close().await;
                s
            }
            Err(_) if device.identity_failed() => {
                // The daemon is stopped. Record the failed pin before releasing this device's lease.
                let mut state = Persisted::load(&path);
                if state.wifi_enabled(&udid) && state.block_wifi_udid(&udid) {
                    state.save_async(path.clone()).await;
                }
                StoppedWda::Failed(pid, crate::wifi::identity_message().into())
            }
            Err(e) => StoppedWda::Failed(pid, e.to_string()),
        };
        // the lease is held: the record is this process's to change
        let r = match &s {
            StoppedWda::Ended(_) | StoppedWda::NotRunning(_) => adopt::remove(&dir, &udid),
            StoppedWda::Failed(..) => match adopt::read(&dir, &udid) {
                Ok(Some(r)) if r.pid == pid => {
                    adopt::write(&dir, &udid, adopt::Record { cleanup_pending: true, ..r }).map(drop)
                }
                other => other.map(drop),
            },
        };
        if let Err(e) = r {
            tracing::warn!("updating the background WDA record of {udid} failed: {e}");
        }
        out.push((udid, s));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SlowProcessList;

    impl ProcessList for SlowProcessList {
        async fn process_list(&mut self) -> Result<Vec<(u64, String)>, ictl_device::DeviceError> {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_slow_post_signal_process_list_is_bounded_by_the_deadline() {
        let started = tokio::time::Instant::now();
        assert!(!wait_until_left(&mut SlowProcessList, 17, "/wda", Duration::from_millis(250)).await);
        assert!(started.elapsed() < Duration::from_secs(2), "post-signal read exceeded its deadline");
    }

    /// A start the phone doesn't give (a missing entry, an empty list) isn't another start: not known, the process is
    /// neither ended nor forgotten; another start or executable is another process
    #[test]
    fn a_missing_start_isn_t_another_process() {
        let exe = "/private/var/containers/Bundle/Application/X/WebDriverAgentRunner-Runner.app/R";
        assert_eq!(same_process(Some(exe), Some("1.5"), exe, "1.5"), Same::Yes);
        assert_eq!(same_process(Some(exe), None, exe, "1.5"), Same::Unknown);
        assert_eq!(same_process(Some(exe), Some("2.0"), exe, "1.5"), Same::Other);
        assert_eq!(same_process(Some("/Applications/X.app/X"), None, exe, "1.5"), Same::Other);
        assert_eq!(same_process(None, Some("1.5"), exe, "1.5"), Same::Other);
    }

    /// A pid the phone lists without its path isn't another process and isn't proof that it ended: neither ended
    /// nor forgotten, and the same holds after the signal
    #[test]
    fn a_missing_path_isn_t_another_process() {
        let exe = "/private/var/containers/Bundle/Application/X/WebDriverAgentRunner-Runner.app/R";
        assert_eq!(same_process(Some(""), Some("1.5"), exe, "1.5"), Same::Unknown);
        assert_eq!(executable_of(&[(17, String::new())], 17).as_deref(), Some(""));
        // the phone still lists that pid with the same path: it didn't go
        assert!(!left_the_list(&[(17, exe.into())], 17, exe));
        // listed without a path: no proof either way
        assert!(!left_the_list(&[(17, String::new())], 17, exe));
        // gone from the list, or another executable now holds that pid
        assert!(left_the_list(&[], 17, exe));
        assert!(left_the_list(&[(17, "/Applications/X.app/X".into())], 17, exe));
    }

    #[test]
    fn legacy_cleanup_keeps_an_unidentified_live_pid_on_its_own_device() {
        let standard = "/A/WebDriverAgentRunner-Runner.app/WebDriverAgentRunner-Runner";
        let custom = "/B/Custom.app/CustomRunner";
        // Both phones report PID 17. A recognized runner on one says nothing about the other.
        let app = ictl_device::apps::AppInfo {
            bundle_id: "com.facebook.WebDriverAgentRunner.xctrunner.ABCDE12345".into(),
            path: "/A/WebDriverAgentRunner-Runner.app".into(),
            executable: "WebDriverAgentRunner-Runner".into(),
            name: "Runner".into(),
            schemes: vec![],
            hidden: false,
        };
        let custom_name = ictl_device::apps::AppInfo {
            path: "/private/B/Custom.app".into(),
            executable: "CustomRunner".into(),
            ..app.clone()
        };
        assert_eq!(identify_legacy_runner(17, standard, &[app]), Ok(()));
        assert_eq!(identify_legacy_runner(17, custom, &[custom_name]), Ok(()));
        assert!(!identify_legacy_runner(17, standard, &[]).unwrap_err().gone());
        assert!(!identify_legacy_runner(17, custom, &[]).unwrap_err().gone());
    }

    #[test]
    fn custom_usb_runner_keeps_its_process_identity() {
        let path = "/private/var/containers/Bundle/Application/X/Custom.app/AutomationHost";
        let procs = vec![(17, path.into())];
        assert_eq!(same_process(executable_of(&procs, 17).as_deref(), Some("1"), path, "1"), Same::Yes);
        assert_eq!(same_process(executable_of(&procs, 17).as_deref(), Some("2"), path, "1"), Same::Other);
    }

    #[test]
    fn expect_for_routes_legacy_pid_only_to_legacy_and_normal_to_created() {
        let migrated = crate::adopt::Record {
            pid: 3001,
            bundle: "com.example.WebDriverAgentRunner.xctrunner".into(),
            team: Some("TEAM0000AA".into()),
            executable: None,
            started: None,
            loopback: true,
            tunnel_address: None,
            owner_id: "default".into(),
            generation: 1,
            cleanup_pending: false,
            legacy_pid_only: true,
        };
        assert_eq!(expect_for(&migrated), Expect::Legacy);

        let normal = crate::adopt::Record {
            executable: Some("/app/WebDriverAgentRunner-Runner".into()),
            started: Some("786000000.5".into()),
            legacy_pid_only: false,
            ..migrated.clone()
        };
        assert_eq!(
            expect_for(&normal),
            Expect::Created { executable: Some("/app/WebDriverAgentRunner-Runner"), started: Some("786000000.5") }
        );

        let incomplete_non_legacy = crate::adopt::Record { legacy_pid_only: false, ..migrated };
        assert_eq!(expect_for(&incomplete_non_legacy), Expect::Created { executable: None, started: None });
    }

    /// Entry-point 2 (`detached::end_recorded`, e.g. `service stop` before the new daemon ever starts):
    /// eagerly migrates pre-0.4.2 `state.json` `detached_*` entries into `wda-adopt/<UDID>.json` via `create_new`
    /// (without overwriting existing records and without rewriting `state.json`), and includes them in its output.
    #[tokio::test]
    async fn end_recorded_eagerly_migrates_legacy_state_json_for_default_instance() {
        const UDID_A: &str = "00008130-00000000000000AA";
        const UDID_B: &str = "00008020-00000000000000BB";
        let _tmp = tempfile::tempdir().unwrap();
        let dir = _tmp.path().to_path_buf();
        let raw_v038 = include_str!("../testdata/legacy_state_v0_3_8.json");
        std::fs::write(dir.join("state.json"), raw_v038).unwrap();

        let cfg = Config::for_test(&dir);
        let results = end_recorded(&cfg).await;
        // Both synthetic devices were migrated and reported (not connected on host).
        assert_eq!(results.len(), 2, "expected both migrated legacy devices: {results:?}");
        assert!(results.iter().any(|(u, s)| u == UDID_A && matches!(s, StoppedWda::Failed(3001, _))));
        assert!(results.iter().any(|(u, s)| u == UDID_B && matches!(s, StoppedWda::Failed(3002, _))));

        let rec_a = crate::adopt::read(&cfg.adopt_dir(), UDID_A).unwrap().expect("A migrated");
        assert_eq!(rec_a.pid, 3001);
        assert!(rec_a.loopback && rec_a.tunnel_address.is_none() && rec_a.legacy_pid_only);
        assert!(rec_a.executable.is_none() && rec_a.started.is_none());
        assert_eq!(expect_for(&rec_a), Expect::Legacy);

        let rec_b = crate::adopt::read(&cfg.adopt_dir(), UDID_B).unwrap().expect("B migrated");
        assert_eq!(rec_b.pid, 3002);
        assert!(
            !rec_b.loopback && rec_b.tunnel_address == Some("fd35:a1::1".parse().unwrap()) && rec_b.legacy_pid_only
        );
        assert_eq!(expect_for(&rec_b), Expect::Legacy);

        // `end_recorded` does not hold `ctl.lock`, so it must leave `state.json` untouched on disk.
        assert_eq!(std::fs::read_to_string(dir.join("state.json")).unwrap(), raw_v038);

        // Idempotent second call: generations stay unchanged (not overwritten).
        let _ = end_recorded(&cfg).await;
        assert_eq!(crate::adopt::read(&cfg.adopt_dir(), UDID_A).unwrap().unwrap().generation, rec_a.generation);
        assert_eq!(crate::adopt::read(&cfg.adopt_dir(), UDID_B).unwrap().unwrap().generation, rec_b.generation);

        // Named instance must NOT migrate legacy state.json entries.
        let _named_tmp = tempfile::tempdir().unwrap();
        let named_dir = _named_tmp.path().to_path_buf();
        std::fs::write(named_dir.join("state.json"), raw_v038).unwrap();
        let mut named_cfg = Config::for_test(&named_dir);
        named_cfg.instance = Some("second".into());
        named_cfg.instance_id = "inst-second".into();
        let named_results = end_recorded(&named_cfg).await;
        assert!(named_results.is_empty(), "named instance must not migrate legacy state.json: {named_results:?}");
        assert!(crate::adopt::all(&named_cfg.adopt_dir()).is_empty());
    }
}
