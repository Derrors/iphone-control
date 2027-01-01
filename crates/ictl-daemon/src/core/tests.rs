use std::time::SystemTime;

use super::dispatch::{Lane, Waiting, admit, check_request, lane, recheck_front, with_unlock_note};
use super::*;

/// What takes seconds without needing the device lock doesn't hold it: `doctor` checks this machine before
/// taking it, crash reports and uninstalling (lockdown services of their own) don't take it at all
#[test]
fn slow_checks_and_lockdown_tools_dont_hold_the_device_lock() {
    assert!(matches!(lane(&Request::Doctor), Lane::Doctor));
    assert!(matches!(lane(&Request::CrashReports { filter: String::new(), name: String::new() }), Lane::Apart));
    assert!(matches!(lane(&Request::UninstallApp { app: "x".into() }), Lane::Apart));
    assert!(matches!(
        lane(&Request::AppLogs {
            process: String::new(),
            grep: String::new(),
            since_secs: 10,
            limit: 10,
            errors_only: false,
            after_seq: None,
        }),
        Lane::Device
    ));
}

/// What a process is, is known for a while, then asked again: by then its number may be another process's
#[test]
fn what_a_process_is_is_asked_again_after_a_while() {
    let t0 = Instant::now();
    let mut c = PidCache::default();
    c.insert_at(42, "com.apple.Preferences".to_owned(), t0);
    assert_eq!(c.get_at(42, t0 + Duration::from_secs(60)).map(String::as_str), Some("com.apple.Preferences"));
    assert_eq!(c.get_at(42, t0 + PidCache::<String>::FOR), None, "too old to go by");
    c.remove(42);
    assert_eq!(c.get_at(42, t0), None);
    // full: the old ones go first, and only when all are recent does it start again
    for p in 0..PidCache::<String>::MAX as i64 {
        c.insert_at(p, String::new(), if p == 0 { t0 } else { t0 + PidCache::<String>::FOR });
    }
    c.insert_at(1000, String::new(), t0 + PidCache::<String>::FOR + Duration::from_secs(1));
    assert_eq!(c.entries.len(), PidCache::<String>::MAX, "the stale one made room");
    c.insert_at(5, String::new(), t0 + PidCache::<String>::FOR + Duration::from_secs(2));
    assert_eq!(c.entries.len(), PidCache::<String>::MAX, "one renewed: nothing cleared");
    c.insert_at(1001, String::new(), t0 + PidCache::<String>::FOR + Duration::from_secs(2));
    assert_eq!(c.entries.len(), 1, "all recent: cleared");
}

#[test]
fn raw_scroll_collect_validates_scope_and_bounds() {
    let mut scan = crate::protocol::ScrollCollect {
        down: true,
        max_scrolls: 1,
        filter: String::new(),
        until: String::new(),
        limit: 1,
        x: None,
    };
    let req = Request::ScrollCollect(scan.clone());
    assert!(check_request(&req).is_ok());
    assert_eq!(ictl_tasks::scope_check(&req), Some(ictl_tasks::Check::Foreground));
    assert!(!ictl_tasks::observes(&req), "this cannot clear a takeover's observation requirement");
    let mut wire = serde_json::to_value(&req).unwrap();
    assert_eq!(serde_json::from_value::<Request>(wire.clone()).unwrap(), req);
    // a key this daemon doesn't know (a newer client's) is ignored, as for every other request
    wire["added_by_a_newer_client"] = serde_json::json!(true);
    assert_eq!(serde_json::from_value::<Request>(wire.clone()).unwrap(), req);
    // the scan's own fields are still checked: a wrong type is an error
    wire["max_scrolls"] = serde_json::json!("sideways");
    assert!(serde_json::from_value::<Request>(wire).is_err());
    for (max, limit) in [(0, 1), (16, 1), (1, 0), (1, 151)] {
        scan.max_scrolls = max;
        scan.limit = limit;
        assert!(check_request(&Request::ScrollCollect(scan.clone())).is_err());
    }
    (scan.max_scrolls, scan.limit) = (1, 1);
    for (x, ok) in [(Some(160.0), true), (Some(0.0), true), (Some(-1.0), false), (Some(f64::NAN), false)] {
        scan.x = x;
        assert_eq!(check_request(&Request::ScrollCollect(scan.clone())).is_ok(), ok, "{x:?}");
    }
}

/// The phone's loopback: where a background WDA reached over USB listens
const LO: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

const LEGACY_STATE_KEYS: [&str; 7] =
    ["screen", "screen_udid", "last_resign", "detached_wda", "detached_wdas", "loopback_wdas", "tunnel_wdas"];

fn assert_no_legacy_state_keys(v: &serde_json::Value, ctx: &str) {
    let obj = v.as_object().unwrap_or_else(|| panic!("{ctx}: expected JSON object, got {v}"));
    for key in LEGACY_STATE_KEYS {
        assert!(!obj.contains_key(key), "{ctx}: legacy key `{key}` must not be serialized: {v}");
    }
}

/// Multi-device upgrade: migrating a legacy multi-device `state.json` puts every device's background WDA into
/// `wda-adopt/<UDID>.json` with `legacy_pid_only = true` (`Expect::Legacy`); connecting and saving for device A
/// leaves device B's migrated record intact and writes zero legacy keys back to `state.json`.
#[tokio::test]
async fn each_device_keeps_its_background_wda() {
    const UDID_A: &str = "00008130-00000000000000AA";
    const UDID_B: &str = "00008020-00000000000000BB";
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("state.json"), include_str!("../../testdata/legacy_state_v0_3_2.json")).unwrap();

    let d = TestDaemon::from_parts(Daemon::new(Config::for_test(dir.path())), dir);
    // Trigger an unrelated save for device A (as happens when A connects and reports its screen size).
    {
        let mut g = d.inner.lock().await;
        assert!(g.persisted.record_screen(UDID_A, ictl_protocol::ScreenSize { width: 430.0, height: 933.0 }));
        g.persisted.try_save(&d.cfg.state_file()).unwrap();
    }

    // Device B's legacy PID must still live in wda-adopt/ with legacy_pid_only = true -> Expect::Legacy.
    let rec_a = crate::adopt::read(&d.cfg.adopt_dir(), UDID_A).unwrap().expect("A in wda-adopt/");
    let rec_b = crate::adopt::read(&d.cfg.adopt_dir(), UDID_B).unwrap().expect("B in wda-adopt/");
    assert_eq!(rec_a.pid, 2001);
    assert_eq!(rec_b.pid, 2002);
    assert!(rec_a.loopback && rec_a.legacy_pid_only && rec_a.executable.is_none() && rec_a.started.is_none());
    assert!(rec_b.loopback && rec_b.legacy_pid_only && rec_b.executable.is_none() && rec_b.started.is_none());
    assert_eq!(crate::detached::expect_for(&rec_b), crate::detached::Expect::Legacy);

    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(d.cfg.state_file()).unwrap()).unwrap();
    assert_no_legacy_state_keys(&saved, "after saving device A");
}

/// A background WDA migrated from a pre-loopback `state.json` (no matching `loopback_wdas` / `tunnel_wdas` entry)
/// carries `loopback: false` and `tunnel_address: None` (`address() == None`, not adoptable); a matching
/// `loopback_wdas` entry preserves `loopback: true`, while a mismatched older PID in `loopback_wdas` is ignored.
#[test]
fn only_a_loopback_only_background_wda_is_attached_to_again() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // Pre-loopback entry (no loopback_wdas) -> address() == None, legacy_pid_only == true.
    let mut p: Persisted =
        serde_json::from_str(r#"{"detached_wdas":{"IPHONE":7},"detached_wda":{"udid":"IPHONE","pid":7}}"#).unwrap();
    let m = p.migrate_legacy_detached_wdas(dir, "default", true);
    assert_eq!(m.migrated, 1);
    let rec = crate::adopt::read(dir, "IPHONE").unwrap().unwrap();
    assert_eq!((rec.pid, rec.address(), rec.adoptable(), rec.legacy_pid_only), (7, None, false, true));

    // Mismatched stale PID in loopback_wdas (9 vs detached_wdas 12) must NOT be treated as loopback.
    crate::adopt::remove(dir, "IPHONE").unwrap();
    let mut p2: Persisted =
        serde_json::from_str(r#"{"detached_wdas":{"IPHONE":12},"loopback_wdas":{"IPHONE":9}}"#).unwrap();
    assert_eq!(p2.migrate_legacy_detached_wdas(dir, "default", true).migrated, 1);
    let rec2 = crate::adopt::read(dir, "IPHONE").unwrap().unwrap();
    assert_eq!((rec2.pid, rec2.address(), rec2.legacy_pid_only), (12, None, true));

    // Matching loopback_wdas entry preserves loopback = true (still legacy_pid_only -> not adoptable).
    crate::adopt::remove(dir, "IPHONE").unwrap();
    let mut p3: Persisted =
        serde_json::from_str(r#"{"detached_wdas":{"IPHONE":9},"loopback_wdas":{"IPHONE":9}}"#).unwrap();
    assert_eq!(p3.migrate_legacy_detached_wdas(dir, "default", true).migrated, 1);
    let rec3 = crate::adopt::read(dir, "IPHONE").unwrap().unwrap();
    assert_eq!((rec3.pid, rec3.address(), rec3.adoptable(), rec3.legacy_pid_only), (9, Some(LO), false, true));
    assert_no_legacy_state_keys(&serde_json::to_value(&p3).unwrap(), "clean after migration");
}

/// A background WDA migrated from `tunnel_wdas` preserves its tunnel address (taking precedence over `loopback_wdas`),
/// and saving `Persisted` afterwards emits no legacy `detached_*` keys.
#[test]
fn a_background_wda_launched_over_wifi_keeps_its_tunnel_address() {
    let tunnel: std::net::IpAddr = "fd35:a1::1".parse().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut p: Persisted = serde_json::from_value(serde_json::json!({
        "detached_wdas": { "IPAD": 30 },
        "loopback_wdas": { "IPAD": 30 },
        "tunnel_wdas": { "IPAD": [30, "fd35:a1::1"] }
    }))
    .unwrap();
    assert_eq!(p.migrate_legacy_detached_wdas(dir, "default", true).migrated, 1);
    let rec = crate::adopt::read(dir, "IPAD").unwrap().unwrap();
    assert_eq!(rec.pid, 30);
    assert!(!rec.loopback);
    assert_eq!(rec.tunnel_address, Some(tunnel));
    assert_eq!(rec.address(), Some(tunnel));
    assert!(rec.legacy_pid_only);
    assert_no_legacy_state_keys(&serde_json::to_value(&p).unwrap(), "after tunnel migration");
}

/// A `state.json` from v0.2.4 with only singular `detached_wda` migrates cleanly into `wda-adopt/` as
/// `legacy_pid_only = true` (`Expect::Legacy`), and `state.json` no longer emits `detached_wda`.
#[test]
fn an_older_versions_background_wda_is_still_known() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut p: Persisted = serde_json::from_str(r#"{"detached_wda":{"udid":"IPHONE","pid":7}}"#).unwrap();
    assert_eq!(p.migrate_legacy_detached_wdas(dir, "default", true).migrated, 1);
    let rec = crate::adopt::read(dir, "IPHONE").unwrap().unwrap();
    assert_eq!((rec.pid, rec.address(), rec.legacy_pid_only), (7, None, true));
    assert_eq!(crate::detached::expect_for(&rec), crate::detached::Expect::Legacy);
    assert_no_legacy_state_keys(&serde_json::to_value(&p).unwrap(), "after singular detached_wda migration");
}

/// Resign results are persisted solely as structured `resign_result` (no legacy `last_resign` written);
/// legacy `last_resign` strings are parsed into `resign_result` on load when parseable, or kept in memory only
/// for display/wire fallback when unparseable.
#[test]
fn resign_result_is_shown_in_the_reader_language() {
    use ictl_l10n::{Lang, with_lang};
    let mut p = Persisted::default();
    p.record_resign(1_800_000_000, None);
    let json_ok = serde_json::to_value(&p).unwrap();
    assert_no_legacy_state_keys(&json_ok, "record_resign success");
    // shown in local time with its offset (this machine's zone, whatever it is)
    let when = crate::eventlog::format_local(1_800_000_000);
    assert_eq!(with_lang(Lang::En, || p.last_resign_text()), Some(format!("{when} succeeded")));
    assert_eq!(with_lang(Lang::Zh, || p.last_resign_text()), Some(format!("{when} 成功")));
    p.record_resign(1_800_000_000, Some("boom".into()));
    assert_eq!(with_lang(Lang::En, || p.last_resign_text()), Some(format!("{when} failed: boom")));
    assert_no_legacy_state_keys(&serde_json::to_value(&p).unwrap(), "record_resign error");

    // Legacy success string is migrated into structured `resign_result` (UTC -> local display in active language).
    let old_ok: Persisted = serde_json::from_str(r#"{"last_resign":"2026-12-06 10:00:00 成功"}"#).unwrap();
    assert_eq!(old_ok.resign_result, Some(ResignRecord { at: 1_796_551_200, error: None }));
    let when_old = crate::eventlog::format_local(1_796_551_200);
    assert_eq!(with_lang(Lang::En, || old_ok.last_resign_text()), Some(format!("{when_old} succeeded")));
    assert_no_legacy_state_keys(&serde_json::to_value(&old_ok).unwrap(), "migrated legacy ok");

    // Legacy failure string is migrated into structured `resign_result` with its error reason preserved.
    let old_err: Persisted =
        serde_json::from_str(r#"{"last_resign":"2026-12-06 10:00:00 失败：apple id session expired"}"#).unwrap();
    assert_eq!(
        old_err.resign_result,
        Some(ResignRecord { at: 1_796_551_200, error: Some("apple id session expired".into()) })
    );
    assert_eq!(
        with_lang(Lang::En, || old_err.last_resign_text()),
        Some(format!("{when_old} failed: apple id session expired"))
    );
    assert_no_legacy_state_keys(&serde_json::to_value(&old_err).unwrap(), "migrated legacy err");

    // Unparseable legacy string stays in memory for display and wire fallback, but is never written back to disk.
    let unparseable: Persisted = serde_json::from_str(r#"{"last_resign":"custom legacy note"}"#).unwrap();
    assert_eq!(unparseable.resign_result, None);
    assert_eq!(with_lang(Lang::En, || unparseable.last_resign_text()).as_deref(), Some("custom legacy note"));
    assert_eq!(unparseable.to_wire().last_resign.as_deref(), Some("custom legacy note"));
    assert_no_legacy_state_keys(&serde_json::to_value(&unparseable).unwrap(), "unparseable legacy last_resign");
}

/// RAII guard for a test [`Daemon`] and its short private `/tmp` directory.
///
/// Uses `tempfile::Builder::new().prefix("ic-").tempdir_in(ictl_fs::tmp_root())` so Unix sockets inside it
/// (e.g. `daemon.cfg.socket` = `/tmp/ic-XXXXXX/daemon.sock`, ~26 bytes) stay well under macOS's
/// 104-byte `SUN_LEN` limit. On drop — including panic unwind — shuts down the background task-log
/// and event-log writer threads before `TempDir` removes the directory, preventing `DirectoryNotEmpty`
/// races (especially on macOS APFS) and `/tmp` leaks.
pub(crate) struct TestDaemon {
    daemon: Arc<Daemon>,
    dir: tempfile::TempDir,
}

impl TestDaemon {
    /// Wraps a custom-configured test `daemon` together with its owning `TempDir`.
    pub(crate) fn from_parts(daemon: Arc<Daemon>, dir: tempfile::TempDir) -> Self {
        Self { daemon, dir }
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        self.dir.path()
    }
}

impl std::ops::Deref for TestDaemon {
    type Target = Arc<Daemon>;

    fn deref(&self) -> &Self::Target {
        &self.daemon
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.daemon.tasks.shutdown();
        self.daemon.log.shutdown();
    }
}

/// Shuts down a test [`Daemon`]'s background task-log and event-log writer threads on drop.
/// Useful when multiple daemons sequentially share a single `tempfile::TempDir` (e.g. restart tests).
pub(crate) struct ShutdownGuard(Arc<Daemon>);

impl ShutdownGuard {
    pub(crate) fn new(daemon: Arc<Daemon>) -> Self {
        Self(daemon)
    }
}

impl std::ops::Deref for ShutdownGuard {
    type Target = Arc<Daemon>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.0.tasks.shutdown();
        self.0.log.shutdown();
    }
}

pub(crate) fn test_daemon(_tag: &str) -> TestDaemon {
    test_daemon_with(_tag, |_| {})
}

pub(crate) fn test_daemon_with(_tag: &str, f: impl FnOnce(&mut Config)) -> TestDaemon {
    let dir = tempfile::Builder::new().prefix("ic-").tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut cfg = Config::for_test(dir.path());
    f(&mut cfg);
    let daemon = Daemon::new(cfg);
    TestDaemon { daemon, dir }
}

#[test]
fn test_daemon_guard_cleans_up_temp_dir_on_panic() {
    let recorded = Arc::new(std::sync::Mutex::new(None::<(std::path::PathBuf, Arc<Daemon>)>));
    let slot = Arc::clone(&recorded);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let d = test_daemon("panic-cleanup");
        let p = d.path().to_path_buf();
        // Hold an extra Arc<Daemon> outside the guard (as spawn_local tasks do) so Daemon's own Drop
        // does not fire on unwind; only TestDaemon::drop can shut down the background writer threads.
        *slot.lock().unwrap() = Some((p.clone(), d.clone()));
        assert!(p.is_dir(), "temp dir must exist while guard is alive");
        assert!(
            d.cfg.socket.as_os_str().len() <= 104,
            "socket path {} exceeds macOS 104-byte SUN_LEN limit",
            d.cfg.socket.display()
        );
        // Spawn both background writer threads so TestDaemon::drop must explicitly close and join them.
        d.log.log("before panic");
        let _ = d.tasks.open("panic cleanup", "test", Some("00008130-00000000000000AA"), vec![], None).unwrap();
        assert!(!d.log.is_shutdown(), "eventlog writer must be running before unwind");
        assert!(!d.tasks.is_shutdown(), "tasklog writer must be running before unwind");
        panic!("simulated test failure");
    }));
    let panic_payload = res.expect_err("closure must have panicked");
    assert_eq!(
        panic_payload.downcast_ref::<&str>().copied(),
        Some("simulated test failure"),
        "closure must have reached the simulated panic rather than failing an earlier assertion"
    );
    let (p, surviving) = recorded.lock().unwrap().take().expect("guard recorded path and daemon before panic");
    assert!(
        surviving.tasks.is_shutdown(),
        "TestDaemon::drop must shut down tasks writer even when another Arc<Daemon> clone survives"
    );
    assert!(
        surviving.log.is_shutdown(),
        "TestDaemon::drop must shut down eventlog writer even when another Arc<Daemon> clone survives"
    );
    assert!(!p.exists(), "TestDaemon guard must remove {} on panic unwind", p.display());
    drop(surviving);
}

#[tokio::test]
async fn dropping_an_unconfirmed_hid_session_keeps_its_recovery_marker() {
    let d = test_daemon("hid-close-ack");
    let mut g = d.inner.lock().await;
    let marker = crate::hidmark::mark(&d.cfg.hid_marker_dir(), "PHONE").unwrap();
    g.session.hid.marker = Some(marker.clone());
    close_tunnel_only(&mut g).await;
    assert!(marker.is_file() && g.session.hid_orphans.contains_key("PHONE"));
    // No second teardown, or cleanup of another phone, can clear this marker.
    close_tunnel_only(&mut g).await;
    assert!(marker.is_file());
    g.session.hid.marker = Some(marker.clone());
    hid_closed(&mut g, true, Vec::new());
    assert!(!marker.exists() && !g.session.hid_orphans.contains_key("PHONE"));
}

#[test]
fn a_hid_session_is_reopened_only_a_gap_after_the_last_closed() {
    let ms = Duration::from_millis;
    assert_eq!(hid_reopen_in(Some(ms(0))), Some(HID_REOPEN_GAP));
    assert_eq!(hid_reopen_in(Some(ms(7))), Some(HID_REOPEN_GAP - ms(7)));
    assert_eq!(hid_reopen_in(Some(HID_REOPEN_GAP)), None);
    assert_eq!(hid_reopen_in(Some(ms(60_000))), None);
    assert_eq!(hid_reopen_in(None), None, "never closed, or on a new tunnel");
}

#[tokio::test]
async fn dropping_the_session_forgets_when_hid_last_closed() {
    let d = test_daemon("hid-reopen-gap");
    let mut g = d.inner.lock().await;
    // nothing was open: nothing to wait for
    close_hid(&mut g).await;
    assert_eq!(g.session.hid.closed_at, None);
    g.session.hid.closed_at = Some(Instant::now());
    d.drop_session(&mut g).await;
    assert_eq!(g.session.hid.closed_at, None);
}

#[tokio::test]
async fn a_gesture_a_lost_session_left_down_is_finished_on_that_phone_only() {
    let d = test_daemon("hid-lost-contact");
    let mut g = d.inner.lock().await;
    let dir_m = d.cfg.hid_marker_dir();
    // lost with its connection, fingers down: kept for that phone's next session, and this daemon's leftover
    g.session.hid.marker = crate::hidmark::mark(&dir_m, "PHONE");
    hid_closed(&mut g, false, vec![(0, 100, 200), (1, 300, 400)]);
    assert!(g.session.hid_lost_here.contains("PHONE"));
    assert!(take_lost_contacts(&mut g, "other").is_empty());
    assert_eq!(take_lost_contacts(&mut g, "phone"), vec![(0, 100, 200), (1, 300, 400)]);
    assert!(take_lost_contacts(&mut g, "PHONE").is_empty(), "finished once");
    // stopped properly: its release went with it, nothing to finish; no longer this daemon's leftover
    g.session.hid.marker = crate::hidmark::mark(&dir_m, "PHONE");
    hid_closed(&mut g, true, vec![(0, 1, 2)]);
    assert!(g.session.lost_contact.is_none());
    assert!(!g.session.hid_lost_here.contains("PHONE") && !g.session.hid_orphans.contains_key("PHONE"));
    // lost with no finger down: nothing to finish
    g.session.hid.marker = crate::hidmark::mark(&dir_m, "PHONE");
    hid_closed(&mut g, false, Vec::new());
    assert!(g.session.lost_contact.is_none());
}

#[tokio::test]
async fn a_marker_an_earlier_daemon_left_is_not_this_daemons() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::for_test(dir.path());
    crate::hidmark::mark(&cfg.hid_marker_dir(), "PHONE").unwrap();
    let d = TestDaemon::from_parts(Daemon::new(cfg), dir);
    let g = d.inner.lock().await;
    assert!(g.session.hid_orphans.contains_key("PHONE") && !g.session.hid_lost_here.contains("PHONE"));
}

#[tokio::test]
async fn a_touch_cannot_continue_on_a_different_connection() {
    let d = test_daemon("wifi-touch");
    let mut g = d.inner.lock().await;
    let endpoint = Endpoint { udid: "test".into(), device_id: 6, link: Link::Wifi, network_address: None };
    g.conn.set_device_for_test(Some(Device::from_endpoint(&endpoint)));
    g.session.hid.touch_device_id = Some(5);
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    let req = Request::Touch { phase: crate::protocol::TouchPhase::Move, x: 1., y: 2. };
    let old_gen = d.gate.generation();
    d.gate.advance_attachment_for_test();
    assert!(d.check_attachment(&req, &g, old_gen, None).is_err());
    assert!(
        d.touch(
            &mut g,
            crate::protocol::TouchPhase::Move,
            1.,
            2.,
            None,
            crate::tools::PrivacyCtx::default(),
            ictl_tasks::SensitivePermit::test_permit(),
        )
        .await
        .is_err()
    );
    assert!(g.session.hid.touch_rotation.is_none());
    assert!(g.session.hid.touch_device_id.is_none());
}

#[tokio::test]
async fn touch_move_distinguishes_closed_hid_from_changed_connection() {
    let d = test_daemon("touch-move-error-order");
    let mut g = d.inner.lock().await;
    let endpoint = Endpoint { udid: "test".into(), device_id: 6, link: Link::Wifi, network_address: None };
    g.conn.set_device_for_test(Some(Device::from_endpoint(&endpoint)));

    // After close_hid clears both touch fields, Move must report "no finger is down" rather than "connection changed".
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    g.session.hid.touch_device_id = Some(6);
    close_hid(&mut g).await;
    let after_close = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        d.touch(
            &mut g,
            crate::protocol::TouchPhase::Move,
            1.,
            2.,
            None,
            crate::tools::PrivacyCtx::default(),
            ictl_tasks::SensitivePermit::test_permit(),
        ),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&after_close, Response::Error { message, .. } if message.contains("没有按下的手指")),
        "Move after close_hid must report no finger down: {after_close:?}"
    );

    // While a finger is still down (touch_rotation is Some) and the device id changes, Move must report
    // "connection changed" and clear both touch fields.
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    g.session.hid.touch_device_id = Some(5);
    let after_swap = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        d.touch(
            &mut g,
            crate::protocol::TouchPhase::Move,
            1.,
            2.,
            None,
            crate::tools::PrivacyCtx::default(),
            ictl_tasks::SensitivePermit::test_permit(),
        ),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&after_swap, Response::Error { message, .. } if message.contains("连接已变化")),
        "Move with active finger on swapped device id must report connection changed: {after_swap:?}"
    );
    assert!(g.session.hid.touch_rotation.is_none());
    assert!(g.session.hid.touch_device_id.is_none());
}

/// Without WDA, both `route` and `after_wda` follow the device and the backend setting: iOS 27 natively by default,
/// the HID fallback when set to use WDA, nothing below iOS 27; an unknown version is given the HID fallback, as before
#[tokio::test]
async fn the_route_without_wda_follows_the_ios_version_and_backend() {
    let kind = |r: Route<'_>| match r {
        Route::Wda { .. } => "wda",
        Route::Native => "native",
        Route::Hid => "hid",
        Route::Unavailable => "unavailable",
    };
    let info = |v: &str| ictl_device::DeviceInfo {
        udid: "u".into(),
        name: "n".into(),
        product_type: "iPhone16,2".into(),
        product_version: v.into(),
    };
    for (backend, version, want, want_after) in [
        (crate::config::IosBackend::Auto, Some("27.2.1"), "native", After::Native),
        (crate::config::IosBackend::Native, Some("27.0"), "native", After::Native),
        (crate::config::IosBackend::Wda, Some("27.2.1"), "hid", After::Hid),
        (crate::config::IosBackend::Auto, Some("26.7.3"), "unavailable", After::None),
        (crate::config::IosBackend::Wda, None, "hid", After::Hid),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::for_test(dir.path());
        cfg.ios_backend = backend;
        let d = TestDaemon::from_parts(Daemon::new(cfg), dir);
        let mut g = d.inner.lock().await;
        g.conn.info = version.map(info);
        assert_eq!(d.after_wda(&g), want_after, "{backend:?} {version:?}");
        assert_eq!(want_after.has_hid(), want != "unavailable", "{backend:?} {version:?}");
        assert_eq!(kind(d.route(&mut g)), want, "{backend:?} {version:?}");
    }
}

/// Every fallback-capable action routed through [`Daemon::route`] fails fast with `wda_down` and preserves its
/// delivery/stage classification when WDA is down without an HID fallback (`Route::Unavailable`), and `replace_text`
/// refuses `Route::Hid` as well since HID cannot read back fields.
#[tokio::test]
async fn fallback_actions_fail_fast_on_unavailable_route() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_test(dir.path());
    cfg.ios_backend = crate::config::IosBackend::Wda;
    let d = TestDaemon::from_parts(Daemon::new(cfg), dir);
    let mut g = d.inner.lock().await;
    g.conn.state = DeviceState::Ready;
    g.conn.info = Some(ictl_device::DeviceInfo {
        udid: "u".into(),
        name: "n".into(),
        product_type: "iPhone16,2".into(),
        product_version: "26.7.3".into(),
    });

    ictl_l10n::scope(ictl_l10n::Lang::Zh, async {
        let pctx = crate::tools::PrivacyCtx::default();
        let tap_err =
            d.tap(&mut g, 10., 20., 1, None, pctx, ictl_tasks::SensitivePermit::test_permit()).await.unwrap_err();
        assert!(
            matches!(
                &tap_err,
                crate::error::Error::Action {
                    delivery: crate::protocol::Delivery::NotSent,
                    stage: crate::protocol::FailureStage::Preflight,
                    message,
                } if message.contains("WDA 不可用")
            ),
            "tap on Unavailable: {tap_err:?}"
        );

        let seq_err =
            d.tap_sequence(&mut g, &[(10., 20.)], pctx, ictl_tasks::SensitivePermit::test_permit()).await.unwrap_err();
        assert!(seq_err.to_string().contains("WDA 不可用"), "tap_sequence on Unavailable: {seq_err:?}");

        let lp_err = d
            .long_press(&mut g, 10., 20., 0.5, None, pctx, ictl_tasks::SensitivePermit::test_permit())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &lp_err,
                crate::error::Error::Action {
                    delivery: crate::protocol::Delivery::NotSent,
                    stage: crate::protocol::FailureStage::Preflight,
                    message,
                } if message.contains("WDA 不可用")
            ),
            "long_press on Unavailable: {lp_err:?}"
        );

        let swipe_err = d
            .swipe(
                &mut g,
                crate::tools::Stroke { from: (10., 20.), to: (10., 80.), seconds: 0.3, hold: 0.0 },
                None,
                false,
                pctx,
                ictl_tasks::SensitivePermit::test_permit(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &swipe_err,
                crate::error::Error::Action {
                    delivery: crate::protocol::Delivery::NotSent,
                    stage: crate::protocol::FailureStage::Preflight,
                    message,
                } if message.contains("WDA 不可用")
            ),
            "swipe on Unavailable: {swipe_err:?}"
        );

        let touch_err = d
            .touch(
                &mut g,
                crate::protocol::TouchPhase::Down,
                10.,
                20.,
                None,
                pctx,
                ictl_tasks::SensitivePermit::test_permit(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &touch_err,
                Response::Error { retry_as_gesture: true, message, .. } if message.contains("WDA 不可用")
            ),
            "touch Down on Unavailable must set retry_as_gesture: {touch_err:?}"
        );

        let mut outcome = crate::protocol::Outcome::default();
        let type_err = d.type_text(&mut g, "hi", false, false, pctx, &mut outcome).await.unwrap_err();
        assert!(
            matches!(
                &type_err,
                crate::error::Error::Action {
                    delivery: crate::protocol::Delivery::NotSent,
                    stage: crate::protocol::FailureStage::Connect,
                    message,
                } if message.contains("WDA 不可用")
            ),
            "type_text on Unavailable: {type_err:?}"
        );

        let mut outcome = crate::protocol::Outcome::default();
        let rep_err = d.replace_text(&mut g, "hi", false, false, pctx, &mut outcome).await.unwrap_err();
        assert!(
            matches!(
                &rep_err,
                crate::error::Error::Action {
                    delivery: crate::protocol::Delivery::NotSent,
                    stage: crate::protocol::FailureStage::Preflight,
                    message,
                } if message.contains("WDA 不可用")
            ),
            "replace_text on Unavailable: {rep_err:?}"
        );

        let home_err = d.press_button(&mut g, "home", false).await.unwrap_err();
        assert!(home_err.to_string().contains("WDA 不可用"), "press_button(home) on Unavailable: {home_err:?}");

        let lock_err = d.press_button(&mut g, "lock", false).await.unwrap_err();
        assert!(lock_err.to_string().contains("WDA 不可用"), "press_button(lock) on Unavailable: {lock_err:?}");

        let shot_err = d.screenshot(&mut g, None, Duration::ZERO).await.unwrap_err();
        assert!(shot_err.to_string().contains("WDA 不可用"), "screenshot on Unavailable: {shot_err:?}");

        // Switch to iOS 27 WDA-mode (Route::Hid): replace_text still refuses because HID cannot read back fields.
        g.conn.info.as_mut().unwrap().product_version = "27.2.1".into();
        assert_eq!(d.after_wda(&g), After::Hid);
        let mut outcome = crate::protocol::Outcome::default();
        let rep_hid = d.replace_text(&mut g, "hi", false, false, pctx, &mut outcome).await.unwrap_err();
        assert!(
            matches!(
                &rep_hid,
                crate::error::Error::Action {
                    delivery: crate::protocol::Delivery::NotSent,
                    stage: crate::protocol::FailureStage::Preflight,
                    message,
                } if message.contains("WDA 不可用")
            ),
            "replace_text on Hid: {rep_hid:?}"
        );
    })
    .await;

    drop(g);
}

/// A tap sequence that sent no tap is `NotSent`, fails at preflight and leaves `screen_gen` alone: WDA down with no
/// HID fallback is classified like a plain tap's refusal, not as an unknown outcome that moved the screen on
#[tokio::test]
async fn a_tap_sequence_that_sent_nothing_reports_not_sent_and_keeps_screen_gen() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_test(dir.path());
    cfg.ios_backend = crate::config::IosBackend::Wda;
    let d = TestDaemon::from_parts(Daemon::new(cfg), dir);
    {
        let mut g = d.inner.lock().await;
        let ep = ictl_device::Endpoint {
            udid: "SEQ-UNAVAIL".into(),
            device_id: 2,
            link: ictl_device::Link::Usb,
            network_address: None,
        };
        g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: ep.udid.clone(),
            name: "Old iPhone".into(),
            product_type: "iPhone14,2".into(),
            product_version: "18.5".into(),
        });
        g.conn.state = DeviceState::WdaStarting { last_error: None };
        g.cache.unlocked_at = Some(Instant::now());
    }
    let req = Request::TapSequence { points: vec![(200.0, 400.0)] };
    let g_before = d.inner.lock().await.screen_gen;
    let resp = ictl_l10n::scope(ictl_l10n::Lang::En, d.handle(req.clone(), Instant::now(), CallCtx::default())).await;
    assert_eq!(resp.delivery(&req), crate::protocol::Delivery::NotSent, "no tap went out: {resp:?}");
    assert_eq!(resp.failure_stage(), Some(crate::protocol::FailureStage::Preflight), "{resp:?}");
    assert!(matches!(&resp, Response::Error { message, .. } if message.contains("WDA unavailable")), "{resp:?}");
    assert_eq!(d.inner.lock().await.screen_gen, g_before, "no tap was sent, so the screen did not move on");
}

/// An HID-only pinch in landscape measures the rotation first and validates against the oriented screen: a center
/// beyond the saved portrait width is a valid pinch on the landscape screen, not a preflight refusal
#[tokio::test]
async fn hid_only_pinch_in_landscape_validates_against_the_measured_oriented_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_test(dir.path());
    cfg.ios_backend = crate::config::IosBackend::Wda; // WDA down on iOS 27 -> HID fallback only
    cfg.screen_fallback = Some(ScreenSize { width: 430.0, height: 932.0 });
    let d = TestDaemon::from_parts(Daemon::new(cfg), dir);
    *d.test_interface_rotation.lock().unwrap() = Some(Arc::new(|| Some(Rotation::TopToRight)));
    let mut g = d.inner.lock().await;
    g.conn.state = DeviceState::Ready;
    g.conn.info = Some(ictl_device::DeviceInfo {
        udid: "HID-LANDSCAPE".into(),
        name: "iPhone".into(),
        product_type: "iPhone16,2".into(),
        product_version: "27.2.1".into(),
    });
    g.cache.unlocked_at = Some(Instant::now());
    let err = d
        .pinch(
            &mut g,
            600.0,
            215.0,
            2.0,
            0.0,
            350,
            None,
            crate::tools::PrivacyCtx::default(),
            ictl_tasks::SensitivePermit::test_permit(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            &err,
            crate::error::Error::Action {
                delivery: crate::protocol::Delivery::NotSent,
                stage: crate::protocol::FailureStage::Connect,
                ..
            }
        ),
        "the pinch plan must validate on 932x430 and get as far as opening the HID session: {err:?}"
    );
}

/// A background check (the page's status and alert polls) gives way: it doesn't wait for the device lock, nor
/// start while an action waits for it; without the flag the same request waits as before
#[tokio::test]
async fn a_background_check_gives_way_to_actions() {
    let d = test_daemon("background");
    let busy = |r: &Response| matches!(r, Response::Text { data: Some(crate::protocol::Data::Busy), .. });
    let bg = || CallCtx { background: true, ..Default::default() };
    // the lock taken (an action runs): at once, busy
    let held = d.inner.lock().await;
    let t = Instant::now();
    let r = d.handle(Request::AlertCheck, Instant::now(), bg()).await;
    assert!(busy(&r) && t.elapsed() < Duration::from_millis(100), "{r:?}");
    let plain = d.handle(Request::Status, Instant::now(), CallCtx::default());
    tokio::pin!(plain);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut plain).await.is_err(),
        "a check without the flag waits for the lock"
    );
    drop(held);
    assert!(!busy(&plain.await));
    // an action waiting for the lock: not started
    let waiting = Waiting::new(&d);
    assert!(busy(&d.handle(Request::Status, Instant::now(), bg()).await));
    drop(waiting);
    // nothing else wants the phone: it runs
    let r = d.handle(Request::Status, Instant::now(), bg()).await;
    assert!(matches!(r, Response::Text { data: Some(crate::protocol::Data::Status(_)), .. }), "{r:?}");
    // right after an action: not yet (the alert check waits longer than the status check)
    *d.last_action.lock().unwrap() = Some(Instant::now() - Duration::from_secs(2));
    assert!(d.acting_now(Duration::from_secs(3)) && !d.acting_now(Duration::from_secs(1)), "slow requests wait too");
    assert!(!busy(&d.handle(Request::Status, Instant::now(), bg()).await), "status: 1 s after");
    assert!(busy(&d.handle(Request::AlertCheck, Instant::now(), bg()).await), "the alert check: 4 s after");
    assert!(!busy(&d.handle(Request::AlertCheck, Instant::now(), CallCtx::default()).await), "unless asked outright");
}

/// P2 regression: a background `ListApps` request (used by Viewer to hydrate foreground app display names) holding the
/// device lock during a slow usbmuxd/installation_proxy call must immediately yield (`Data::Busy`) when a foreground
/// user query arrives instead of blocking it for the duration of the device RPC.
#[cfg(unix)]
#[tokio::test]
async fn background_list_apps_yields_immediately_to_foreground_query() {
    let d = test_daemon("bg-list-apps-yield");
    let mux_sock = d.path().join("usbmuxd.sock");
    let listener = tokio::net::UnixListener::bind(&mux_sock).unwrap();
    let accepted = Arc::new(tokio::sync::Notify::new());
    let accepted_srv = accepted.clone();
    let mux_server = tokio::spawn(async move {
        if let Ok((peer, _)) = listener.accept().await {
            accepted_srv.notify_one();
            // Hold the usbmuxd socket open for 600 ms without replying (simulates a slow installation_proxy query).
            tokio::time::sleep(Duration::from_millis(600)).await;
            drop(peer);
        }
    });

    {
        let mut g = d.inner.lock().await;
        let ep = Endpoint { udid: "PHONE-A".into(), device_id: 7, link: Link::Usb, network_address: None };
        g.conn.set_device_for_test(Some(Device::from_endpoint_at(
            &ep,
            ictl_device::UsbmuxdAddr::UnixSocket(mux_sock.to_string_lossy().into_owned()),
        )));
        g.conn.state = DeviceState::Ready;
        // Pre-populate the system-apps cache so a foreground cached query completes instantly once it gets the lock.
        g.dev.insert_apps(
            true,
            vec![ictl_device::AppInfo {
                name: "Settings".into(),
                bundle_id: "com.apple.Preferences".into(),
                executable: "Preferences".into(),
                path: "/Applications/Preferences.app".into(),
                schemes: Vec::new(),
                hidden: false,
            }],
        );
    }

    let bg_ctx = CallCtx { background: true, expect_udid: Some("PHONE-A".into()), ..Default::default() };
    let bg_fut = async {
        let resp = d.handle(Request::ListApps { include_system: false }, Instant::now(), bg_ctx).await;
        (resp, Instant::now())
    };
    let fg_fut = async {
        // Wait until the background `ListApps` has acquired `d.inner` and dialed our stalling usbmuxd socket.
        tokio::time::timeout(Duration::from_secs(2), accepted.notified())
            .await
            .expect("background ListApps entered usbmuxd I/O");

        // A foreground user query hitting the daemon cache must preempt the background ListApps immediately
        // (< 150 ms), NOT stall for 600 ms waiting on usbmuxd.
        let t0 = Instant::now();
        let fg_resp = d
            .handle(
                Request::ListApps { include_system: true },
                Instant::now(),
                CallCtx { expect_udid: Some("PHONE-A".into()), ..Default::default() },
            )
            .await;
        (fg_resp, t0, t0.elapsed())
    };

    let ((bg_resp, bg_done), (fg_resp, fg_start, fg_elapsed)) =
        tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(bg_fut, fg_fut) })
            .await
            .expect("background yield and foreground query complete without stalling");

    assert!(
        fg_elapsed < Duration::from_millis(150),
        "foreground query was blocked by background ListApps for {fg_elapsed:?}"
    );
    assert!(
        bg_done.saturating_duration_since(fg_start) < Duration::from_millis(200),
        "background ListApps did not yield promptly when foreground arrived"
    );
    assert!(
        matches!(fg_resp, Response::Text { data: Some(crate::protocol::Data::Apps { ref apps }), .. } if apps.len() == 1),
        "foreground cached query must succeed: {fg_resp:?}"
    );
    assert!(
        matches!(bg_resp, Response::Text { data: Some(crate::protocol::Data::Busy), .. }),
        "background ListApps must yield with Data::Busy: {bg_resp:?}"
    );

    mux_server.abort();
    let _ = mux_server.await;
}

/// P2 regression: automatic background alert button hydration uses read-only `ListElements { keep_locked: true }` on
/// the daemon background lane and must immediately yield (`Data::Busy`) when a foreground query arrives instead of
/// blocking it behind slow native device I/O; meanwhile `keep_locked: false` (which may type the passcode to unlock)
/// must NEVER enter the preemptible background lane.
#[cfg(unix)]
#[tokio::test]
async fn background_list_elements_yields_immediately_to_foreground_query() {
    let d = test_daemon("bg-list-elements-yield");
    let mux_sock = d.path().join("usbmuxd.sock");
    let listener = tokio::net::UnixListener::bind(&mux_sock).unwrap();
    let accepted = Arc::new(tokio::sync::Notify::new());
    let accepted_srv = accepted.clone();
    let mux_server = tokio::spawn(async move {
        if let Ok((peer, _)) = listener.accept().await {
            accepted_srv.notify_one();
            // Hold usbmuxd open for 600 ms without replying (simulates stalled native lock/tree device I/O).
            tokio::time::sleep(Duration::from_millis(600)).await;
            drop(peer);
        }
    });

    {
        let mut g = d.inner.lock().await;
        let ep = Endpoint { udid: "PHONE-A".into(), device_id: 8, link: Link::Usb, network_address: None };
        g.conn.set_device_for_test(Some(Device::from_endpoint_at(
            &ep,
            ictl_device::UsbmuxdAddr::UnixSocket(mux_sock.to_string_lossy().into_owned()),
        )));
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: "PHONE-A".into(),
            name: "Native Phone".into(),
            product_type: "iPhone17,1".into(),
            product_version: "27.0".into(),
        });
        g.conn.state = DeviceState::Ready;
        g.dev.insert_apps(
            true,
            vec![ictl_device::AppInfo {
                name: "Settings".into(),
                bundle_id: "com.apple.Preferences".into(),
                executable: "Preferences".into(),
                path: "/Applications/Preferences.app".into(),
                schemes: Vec::new(),
                hidden: false,
            }],
        );
    }

    let bg_req = Request::ListElements { filter: String::new(), limit: 300, max_age_ms: 0, keep_locked: true };
    let bg_ctx = CallCtx { background: true, expect_udid: Some("PHONE-A".into()), ..Default::default() };
    let bg_fut = async {
        let resp = d.handle(bg_req, Instant::now(), bg_ctx).await;
        (resp, Instant::now())
    };
    let fg_fut = async {
        tokio::time::timeout(Duration::from_secs(2), accepted.notified())
            .await
            .expect("background ListElements entered native device I/O");
        let t0 = Instant::now();
        let fg_resp = d
            .handle(
                Request::ListApps { include_system: true },
                Instant::now(),
                CallCtx { expect_udid: Some("PHONE-A".into()), ..Default::default() },
            )
            .await;
        (fg_resp, t0, t0.elapsed())
    };

    let ((bg_resp, bg_done), (fg_resp, fg_start, fg_elapsed)) =
        tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(bg_fut, fg_fut) })
            .await
            .expect("background ListElements yield and foreground query complete without stalling");

    assert!(
        fg_elapsed < Duration::from_millis(150),
        "foreground query was blocked by background ListElements for {fg_elapsed:?}"
    );
    assert!(
        bg_done.saturating_duration_since(fg_start) < Duration::from_millis(200),
        "background ListElements did not yield promptly when foreground arrived"
    );
    assert!(
        matches!(fg_resp, Response::Text { data: Some(crate::protocol::Data::Apps { ref apps }), .. } if apps.len() == 1),
        "foreground cached query must succeed: {fg_resp:?}"
    );
    assert!(
        matches!(bg_resp, Response::Text { data: Some(crate::protocol::Data::Busy), .. }),
        "background ListElements must yield with Data::Busy: {bg_resp:?}"
    );

    // Non-read-only `keep_locked: false` must NOT enter the preemptible background lane (it may unlock the phone),
    // whereas `keep_locked: true` honors the quiet window after an action and yields immediately.
    *d.last_action.lock().unwrap() = Some(Instant::now());
    let ro_quiet = d
        .handle(
            Request::ListElements { filter: String::new(), limit: 10, max_age_ms: 0, keep_locked: true },
            Instant::now(),
            CallCtx { background: true, expect_udid: Some("PHONE-A".into()), ..Default::default() },
        )
        .await;
    assert!(
        matches!(ro_quiet, Response::Text { data: Some(crate::protocol::Data::Busy), .. }),
        "read-only background ListElements must yield during quiet window: {ro_quiet:?}"
    );

    // Dropping the device so `keep_locked: false` fails fast without blocking, confirming it did NOT yield as Busy.
    d.inner.lock().await.conn.set_device_for_test(None);
    let rw_resp = d
        .handle(
            Request::ListElements { filter: String::new(), limit: 10, max_age_ms: 0, keep_locked: false },
            Instant::now(),
            CallCtx { background: true, ..Default::default() },
        )
        .await;
    assert!(
        !matches!(rw_resp, Response::Text { data: Some(crate::protocol::Data::Busy), .. }),
        "keep_locked: false must NOT enter background lane: {rw_resp:?}"
    );

    mux_server.abort();
    let _ = mux_server.await;
}

/// An action counts as waiting for the phone (background checks give way) only while it waits for the lock, not
/// while its task is paused: the page's checks went on giving way for as long as the pause lasted
#[tokio::test]
async fn waiting_for_a_paused_task_doesnt_hold_off_the_checks() {
    use std::sync::atomic::Ordering::SeqCst;
    let d = test_daemon("waiting-paused");
    let (t, _) = d.tasks.open("x", "test", Some("phone"), Vec::new(), None).unwrap();
    let tap = Request::Tap { x: 1.0, y: 1.0, count: 1 };
    let admission = ictl_tasks::TaskPermit::test_actor(t.clone());
    let (mut queued, mut gone) = (Instant::now(), None);
    {
        let held = d.inner.lock().await;
        let locked = d.lock_admitted(&d.inner, &tap, admission.queue_check(), &mut queued, &mut gone, true);
        tokio::pin!(locked);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut locked).await.is_err());
        assert_eq!(d.waiting.load(SeqCst), 1, "waits for the lock: counted");
        t.control_as_user("pause").unwrap();
        drop(held);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut locked).await.is_err(), "the task is paused");
        assert_eq!(d.waiting.load(SeqCst), 0, "waits for the task: not counted");
        t.control_as_user("resume").unwrap();
        assert!(locked.await.is_ok());
        assert_eq!(d.waiting.load(SeqCst), 0);
    }
    // the Web lane's lock isn't the device's: never counted
    let held = d.web.lock().await;
    let web = d.lock_admitted(&d.web, &tap, admission.queue_check(), &mut queued, &mut gone, false);
    tokio::pin!(web);
    assert!(tokio::time::timeout(Duration::from_millis(30), &mut web).await.is_err());
    assert_eq!(d.waiting.load(SeqCst), 0);
    drop(held);
    assert!(web.await.is_ok());
}

/// A scoped task's action on the app in front is checked again with the lock held; it can't act blind. Unscoped
/// tasks, requests that don't act on the front app and scripts in pages (checked by the page's app) aren't
#[tokio::test]
async fn a_scoped_action_is_checked_again_with_the_lock_held() {
    let d = test_daemon("scope-recheck");
    let (scoped, _) = d.tasks.open("x", "test", Some("phone"), vec!["com.apple.Preferences".into()], None).unwrap();
    let tap = Request::Tap { x: 1.0, y: 1.0, count: 1 };
    let mut g = d.inner.lock().await;
    let actor = ictl_tasks::TaskPermit::test_actor(scoped.clone());
    let mut probe = crate::tools::env_guard::LockProbeCache::default();
    let r = d.scope_recheck(&mut g, &tap, &actor, &mut probe).await;
    assert!(
        matches!(&r, Err(Response::Error { message, .. }) if message.contains("看不出前台") || message.contains("Can't tell")),
        "{r:?}"
    );
    let home = Request::PressButton { button: "home".into() };
    assert!(d.scope_recheck(&mut g, &home, &actor, &mut probe).await.is_ok(), "the way back is never held");
    let eval = Request::WebEval { target: String::new(), expression: "1".into(), timeout_ms: 1000 };
    assert!(
        d.scope_recheck(&mut g, &eval, &actor, &mut probe).await.is_ok(),
        "the page's app is checked in the Web lane"
    );
    assert!(d.scope_recheck(&mut g, &tap, &ictl_tasks::TaskPermit::test_free(), &mut probe).await.is_ok());
    scoped.end(ictl_tasks::End::Cancelled, "");
    let (open, _) = d.tasks.open("y", "test", Some("phone"), Vec::new(), None).unwrap();
    let r = d.scope_recheck(&mut g, &tap, &ictl_tasks::TaskPermit::test_actor(open), &mut probe).await;
    assert!(r.is_ok(), "no scope: nothing to look up");
    drop(g);
}

/// The app in front, read again with the lock held: within the scope it goes on; another one is refused and
/// named; an unknown one only when the user just allowed acting on an unknown screen (it never joins the scope)
#[test]
fn the_app_in_front_is_judged_again_without_asking() {
    let ts = ictl_tasks::Tasks::load(None);
    let (t, _) = ts.open("x", "test", Some("phone"), vec!["com.apple.Preferences".into()], None).unwrap();
    let refused = |r: Result<(), Response>| match r {
        Err(Response::Error { message, .. }) => message,
        other => panic!("{other:?}"),
    };
    assert!(recheck_front(&t, "com.apple.Preferences", false).is_ok());
    assert!(recheck_front(&t, "com.apple.springboard", false).is_ok(), "the home screen is always in scope");
    let m = refused(recheck_front(&t, "com.tencent.xin", false));
    assert!(m.contains("com.tencent.xin"), "{m}");
    assert!(refused(recheck_front(&t, "com.tencent.xin", true)).contains("com.tencent.xin"), "allowed was the unknown");
    assert!(recheck_front(&t, "", true).is_ok(), "the user just allowed this on an unknown screen");
    let m = refused(recheck_front(&t, "", false));
    assert!(m.contains("看不出前台") || m.contains("Can't tell"), "{m}");
    assert!(!m.contains("的 ，"), "no empty name in the text: {m}");
}

/// Requests that can't run are refused before they take the device lock and drop the cached tree
#[test]
fn hopeless_requests_are_refused_up_front() {
    let keys = |keys: &[(u64, &[u64])]| Request::Keys {
        keys: keys
            .iter()
            .map(|(key, modifiers)| crate::protocol::KeyChord { key: *key, modifiers: modifiers.to_vec() })
            .collect(),
    };
    let bad = [
        Request::Tap { x: 1.0, y: 1.0, count: 0 },
        Request::Tap { x: 1.0, y: 1.0, count: crate::protocol::MAX_TAP_COUNT + 1 },
        Request::Tap { x: f64::NAN, y: 1.0, count: 1 },
        Request::LongPress { x: 1.0, y: f64::INFINITY, seconds: 1.0 },
        Request::Swipe { from: (1.0, f64::NAN), to: (1.0, 2.0), seconds: 0.3, hold: 0.0 },
        Request::TapSequence { points: vec![] },
        Request::TapSequence { points: vec![(1.0, 1.0); crate::protocol::MAX_SEQUENCE_POINTS + 1] },
        Request::TapSequence { points: vec![(1.0, f64::NAN)] },
        Request::PressButton { button: "power".into() },
        keys(&[]),
        keys(&vec![(0x04, &[] as &[u64]); crate::protocol::MAX_KEYS + 1]),
        keys(&[(0x03, &[])]),
        keys(&[(0xE8, &[])]),
        keys(&[(0x04, &[]), (0x04, &[0x05])]),
        keys(&[(0x04, &[0xDF])]),
        keys(&[(0x04, &[0xE8])]),
        keys(&[(0x04, &[0xE1, 0xE3, 0xE1])]),
        keys(&[(0xE1, &[0xE1])]),
    ];
    for r in bad {
        assert!(check_request(&r).is_err(), "{r:?}");
    }
    let good = [
        Request::Tap { x: 1.0, y: 1.0, count: crate::protocol::MAX_TAP_COUNT },
        Request::TapSequence { points: vec![(1.0, 1.0); crate::protocol::MAX_SEQUENCE_POINTS] },
        Request::PressButton { button: "home".into() },
        Request::PressButton { button: "volume_up".into() },
        keys(&vec![(0x04, &[] as &[u64]); crate::protocol::MAX_KEYS]),
        keys(&[(0x1D, &[0xE3, 0xE1]), (0xE7, &[]), (0x04, &[0xE0, 0xE7])]),
    ];
    for r in good {
        assert!(check_request(&r).is_ok(), "{r:?}");
    }
}

#[test]
fn a_tap_by_text_scrolls_within_bounds() {
    let tap = |max| Request::TapElement {
        text: "x".into(),
        index: 0,
        max_age_ms: 0,
        scroll: Some(crate::protocol::ScrollSearch { down: true, max }),
        selector: crate::protocol::ElementSelector::default(),
        method: Default::default(),
    };
    for (max, ok) in
        [(0, false), (1, true), (crate::protocol::MAX_SEARCH_SCROLLS, true), (16, false), (u32::MAX, false)]
    {
        assert_eq!(check_request(&tap(max)).is_ok(), ok, "{max}");
    }
    let plain = Request::TapElement {
        text: "x".into(),
        index: 0,
        max_age_ms: 0,
        scroll: None,
        selector: crate::protocol::ElementSelector::default(),
        method: Default::default(),
    };
    assert!(check_request(&plain).is_ok());
}

/// 调用方已经断开：还在排队等设备锁的请求不执行
#[tokio::test]
async fn queued_request_is_dropped_when_caller_is_gone() {
    let d = test_daemon("gone");
    let busy = d.inner.lock().await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(()).unwrap();
    let r = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        d.handle(Request::Status, Instant::now(), CallCtx { gone: Some(rx), expect_udid: None, ..Default::default() }),
    )
    .await;
    drop(busy);
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("已取消")), "{r:?}");
}

#[test]
fn display_identity_expires_on_rotation_resize_and_reconnect() {
    let size = ScreenSize { width: 393.0, height: 852.0 };
    let portrait = Some((size, Rotation::Portrait));
    let mut display = None;
    assert!(crate::core::update_display_geometry(&mut display, portrait));
    let first = display.clone().unwrap().id;
    assert!(!crate::core::update_display_geometry(&mut display, portrait));
    assert_eq!(display.as_ref().unwrap().id, first);
    assert!(crate::core::update_display_geometry(&mut display, Some((size, Rotation::UpsideDown))));
    assert_ne!(display.as_ref().unwrap().id, first);
    let zoom = ScreenSize { width: 375.0, height: 812.0 };
    assert!(crate::core::update_display_geometry(&mut display, Some((zoom, Rotation::UpsideDown))));
    assert!(crate::core::update_display_geometry(&mut display, None));
    assert!(!crate::core::update_display_geometry(&mut display, None));
    assert!(crate::core::update_display_geometry(&mut display, portrait));
    assert_ne!(display.as_ref().unwrap().id, first);
}

#[test]
fn a_down_dropped_in_the_queue_cannot_be_replayed() {
    let req = Request::Touch { phase: crate::protocol::TouchPhase::Down, x: 1., y: 2. };
    let ctx = CallCtx { expect_udid: Some("phone".into()), expect_view: Some("portrait".into()), ..Default::default() };
    let expired = Instant::now() - STALE - Duration::from_secs(1);
    assert!(matches!(admit(&req, expired, &ctx, Some("phone")), Err(Response::Error { retry_as_gesture: false, .. })));
}

#[test]
fn wireless_revocation_survives_a_busy_queue_with_or_without_udid() {
    for udid in [Some("phone".into()), None] {
        let req = Request::Wifi { on: false, udid };
        assert!(admit(&req, Instant::now() - STALE, &CallCtx::default(), None).is_ok());
    }
}

#[tokio::test]
async fn a_handoff_exposes_errors_and_signing_prompt_while_staying_active_during_initial_start() {
    let d = test_daemon("handoff-needs-signing");
    let mut g = d.inner.lock().await;
    g.conn.handoff = Some(Link::Wifi);
    d.set_state(&mut g, DeviceState::Preparing { last_error: None });
    assert_eq!(g.conn.handoff, Some(Link::Wifi));
    d.set_state(&mut g, DeviceState::WdaStarting { last_error: None });
    assert_eq!(g.conn.handoff, Some(Link::Wifi));

    let queued_gen = d.gate.generation();
    d.set_state(&mut g, DeviceState::WdaStarting { last_error: Some("boom".into()) });
    assert!(g.conn.handoff.is_none());
    assert!(d.check_attachment(&Request::Tap { x: 0., y: 0., count: 1 }, &g, queued_gen, None).is_err());

    g.conn.handoff = Some(Link::Wifi);
    d.set_state(&mut g, DeviceState::Preparing { last_error: Some("ddi failed".into()) });
    assert!(g.conn.handoff.is_none());

    g.conn.handoff = Some(Link::Wifi);
    d.set_state(&mut g, DeviceState::NeedsSigning);
    assert!(g.conn.handoff.is_none());
}

#[tokio::test]
async fn non_handoff_ready_transition_preserves_attachment_generation_and_allows_queued_actions() {
    let d = test_daemon("non-handoff-ready-gen");
    let mut g = d.inner.lock().await;
    let ep = Endpoint { udid: "SIM-PHONE".into(), device_id: 7, link: Link::Usb, network_address: None };
    g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
    g.conn.connected = vec![ep];
    g.conn.state = DeviceState::Preparing { last_error: None };

    let received_gen = d.gate.generation();
    let endpoint_before = d.endpoint_id();
    d.set_state(&mut g, DeviceState::Ready);

    assert_eq!(d.gate.generation(), received_gen, "non-handoff Ready does not replace the attachment");
    assert_eq!(d.endpoint_id(), endpoint_before);
    assert!(
        d.check_attachment(&Request::Tap { x: 10., y: 20., count: 1 }, &g, received_gen, Some(&endpoint_before))
            .is_ok(),
        "actions queued on the same attachment before Preparing->Ready must stay admitted"
    );
}

#[tokio::test]
async fn sleeping_wifi_blocks_actions_and_streams_without_claiming_handoff() {
    let d = test_daemon("wifi-sleep-guard");
    let mut g = d.inner.lock().await;
    let ep = Endpoint { udid: "phone".into(), device_id: 9, link: Link::Wifi, network_address: None };
    g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
    g.conn.missing = Some(crate::devices::Missing {
        udid: "phone".into(),
        link: Link::Wifi,
        since: Instant::now(),
        was_ready: true,
    });
    g.conn.handoff = None;
    g.conn.offline_wifi = true;
    d.publish(&g);
    assert!(g.waiting());
    let snapshot = serde_json::to_value(&*d.snap.borrow()).unwrap();
    assert_eq!(snapshot["device"]["udid"], "phone");
    assert_eq!(snapshot.get("endpoint_id"), Some(&serde_json::Value::Null));
    assert!(d.check_attachment(&Request::Tap { x: 0., y: 0., count: 1 }, &g, d.gate.generation(), None).is_err());
    assert_eq!(d.controlled_udid(), None);
    let (status, _) = d.status(&mut g).await;
    assert!(status.ends_with(&d.connection_issue(&g).unwrap()), "{status}");

    // Once offline, devices_line explains why another USB phone was not auto-selected.
    g.conn.set_device_for_test(None);
    let other = Endpoint { udid: "other".into(), device_id: 2, link: Link::Usb, network_address: None };
    g.conn.connected = vec![other];
    let line = d.devices_line(&g).expect("should explain why other USB device is idle");
    assert!(line.contains("phone") && line.contains("other"), "{line}");
}

#[tokio::test]
async fn dropping_a_tunnel_keeps_usb_wda_and_mjpeg_route() {
    let d = test_daemon("usb-drop-tunnel");
    let mut g = d.inner.lock().await;
    let usb = Endpoint { udid: "phone".into(), device_id: 4, link: Link::Usb, network_address: None };
    let usb_dev = Device::from_endpoint(&usb);
    let transport = DeviceTransport::new(usb_dev.usb_provider().unwrap(), ictl_wda::runner::WDA_PORT);

    g.conn.set_device_for_test(Some(usb_dev));
    g.session.wda = Some(WdaClient::new(transport.clone()));
    d.mjpeg_route.send_replace(Some(crate::mjpeg::PublishedRoute {
        udid: "phone".into(),
        transport: transport.clone(),
        usb_mux_generation: Some(0),
    }));
    d.drop_tunnel(&mut g).await;
    assert!(g.session.wda.is_some(), "USB WDA does not depend on the CoreDevice tunnel");
    assert!(d.mjpeg_route.borrow().is_some());
}

/// Over Wi-Fi WDA is reached through the tunnel (D20): dropping the tunnel (a failed HID fallback, the control
/// page's stream) drops the WDA session and its MJPEG route with it, and WDA is started again at once instead of
/// looking ready on a dead connection
#[tokio::test]
async fn dropping_the_tunnel_drops_wifi_wda_and_its_mjpeg_route() {
    let d = test_daemon("wifi-drop-tunnel");
    let mut g = d.inner.lock().await;
    let usb = Endpoint { udid: "phone".into(), device_id: 4, link: Link::Usb, network_address: None };
    let wifi = Endpoint {
        device_id: 5,
        link: Link::Wifi,
        network_address: Some("192.168.10.14:0".parse().unwrap()),
        ..usb.clone()
    };
    // A tunnel transport (Wi-Fi WDA): drop_tunnel checks `transport.rides_tunnel()`, not `device.link()`.
    let transport = DeviceTransport::for_test_tunnel("fd00::1".parse().unwrap(), ictl_wda::runner::WDA_PORT);
    g.conn.set_device_for_test(Some(Device::from_endpoint(&wifi)));
    g.session.wda = Some(WdaClient::new(transport.clone()));
    g.conn.state = DeviceState::Ready;
    d.mjpeg_route.send_replace(Some(crate::mjpeg::PublishedRoute {
        udid: "phone".into(),
        transport,
        usb_mux_generation: None,
    }));
    let woken = d.wake.notified();
    d.drop_tunnel(&mut g).await;
    assert!(g.session.wda.is_none() && g.session.runner.is_none());
    assert!(d.mjpeg_route.borrow().is_none());
    assert_eq!(g.conn.state, DeviceState::WdaStarting { last_error: None }, "not ready on a dead connection");
    tokio::time::timeout(std::time::Duration::from_secs(1), woken).await.expect("a round is asked for at once");
}

#[tokio::test]
async fn drop_tunnel_checks_transport_rides_tunnel() {
    let d = test_daemon("drop-tunnel-transport");
    let mut g = d.inner.lock().await;
    let usb = Endpoint { udid: "phone".into(), device_id: 4, link: Link::Usb, network_address: None };
    let wifi = Endpoint {
        device_id: 5,
        link: Link::Wifi,
        network_address: Some("192.168.10.14:0".parse().unwrap()),
        ..usb.clone()
    };
    // Even if g.conn.device is Link::Wifi, a non-tunnel transport must not be torn down by drop_tunnel.
    let non_tunnel =
        DeviceTransport::new(Device::from_endpoint(&usb).usb_provider().unwrap(), ictl_wda::runner::WDA_PORT);
    assert!(!non_tunnel.rides_tunnel());
    g.conn.set_device_for_test(Some(Device::from_endpoint(&wifi)));
    g.session.wda = Some(WdaClient::new(non_tunnel.clone()));
    g.conn.state = DeviceState::Ready;
    d.mjpeg_route.send_replace(Some(crate::mjpeg::PublishedRoute {
        udid: "phone".into(),
        transport: non_tunnel,
        usb_mux_generation: None,
    }));
    d.drop_tunnel(&mut g).await;
    assert!(g.session.wda.is_some(), "non-tunnel transport must survive drop_tunnel");
    assert!(d.mjpeg_route.borrow().is_some());

    // Conversely, a tunnel transport tears down WDA even if g.conn.device is absent or USB.
    let tunnel = DeviceTransport::for_test_tunnel("fd00::2".parse().unwrap(), ictl_wda::runner::WDA_PORT);
    assert!(tunnel.rides_tunnel());
    g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
    g.session.wda = Some(WdaClient::new(tunnel.clone()));
    g.conn.state = DeviceState::Ready;
    d.mjpeg_route.send_replace(Some(crate::mjpeg::PublishedRoute {
        udid: "phone".into(),
        transport: tunnel,
        usb_mux_generation: None,
    }));
    d.drop_tunnel(&mut g).await;
    assert!(g.session.wda.is_none(), "tunnel transport must be dropped by drop_tunnel");
    assert!(d.mjpeg_route.borrow().is_none());
    assert_eq!(g.conn.state, DeviceState::WdaStarting { last_error: None });
}

#[cfg(unix)]
#[tokio::test]
async fn ensure_tunnel_reuses_live_tunnel_and_drops_closed_tunnel() {
    let d = test_daemon("ensure-tunnel-closed");
    let absent_mux = d.path().join("absent-usbmuxd.sock");
    let ep = Endpoint { udid: "phone".into(), device_id: 9, link: Link::Usb, network_address: None };
    let device =
        Device::from_endpoint_at(&ep, ictl_device::UsbmuxdAddr::UnixSocket(absent_mux.to_string_lossy().into_owned()));

    // 1. Live tunnel is reused directly without calling `device.open_tunnel()` or disturbing WDA.
    let (live_tunnel, peer) = Tunnel::for_test_duplex();
    let expected_addr = live_tunnel.server_address();
    let tunnel_wda = DeviceTransport::for_test_tunnel(expected_addr, ictl_wda::runner::WDA_PORT);
    let mut g = d.inner.lock().await;
    g.conn.set_device_for_test(Some(device.clone()));
    g.conn.state = DeviceState::Ready;
    g.session.tunnel = Some(live_tunnel);
    g.session.wda = Some(WdaClient::new(tunnel_wda.clone()));
    d.mjpeg_route.send_replace(Some(crate::mjpeg::PublishedRoute {
        udid: "phone".into(),
        transport: tunnel_wda.clone(),
        usb_mux_generation: None,
    }));

    let reused = tokio::time::timeout(Duration::from_secs(2), d.ensure_tunnel(&mut g, &device))
        .await
        .expect("ensure_tunnel must return promptly for a live tunnel")
        .expect("live tunnel must be reused without dialing usbmuxd");
    assert_eq!(reused.server_address(), expected_addr);
    assert!(g.session.wda.is_some());
    assert!(d.mjpeg_route.borrow().is_some());
    assert_eq!(g.conn.state, DeviceState::Ready);

    // 2. Once the peer drops and the jktcp driver exits, `ensure_tunnel` must drop the dead tunnel
    //    (tearing down tunnel-riding WDA + waking supervision) and attempt to open a replacement.
    let connector = g.session.tunnel.as_ref().unwrap().connector();
    drop(peer);
    let _ = tokio::time::timeout(Duration::from_secs(2), connector.connect(1))
        .await
        .expect("driver exit must fail connect promptly")
        .unwrap_err();

    let woken = d.wake.notified();
    let reopen = tokio::time::timeout(Duration::from_secs(3), d.ensure_tunnel(&mut g, &device))
        .await
        .expect("ensure_tunnel must not hang when dropping a closed tunnel");
    assert!(reopen.is_err(), "closed tunnel must be evicted and reopened (failing against absent usbmuxd)");
    assert!(g.session.tunnel.is_none(), "dead tunnel must not remain cached after reopen fails");
    assert!(g.session.wda.is_none(), "tunnel-riding WDA must be cleared when closed tunnel is dropped");
    assert!(d.mjpeg_route.borrow().is_none(), "mjpeg route riding closed tunnel must be cleared");
    assert_eq!(g.conn.state, DeviceState::WdaStarting { last_error: None });
    tokio::time::timeout(Duration::from_secs(1), woken)
        .await
        .expect("supervision must be woken after dropping tunnel-riding WDA");

    // 3. When WDA is NOT riding the tunnel (USB), dropping a closed tunnel preserves WDA and Ready state.
    let (dead_tunnel2, peer2) = Tunnel::for_test_duplex();
    let connector2 = dead_tunnel2.connector();
    drop(peer2);
    let _ = tokio::time::timeout(Duration::from_secs(2), connector2.connect(1))
        .await
        .expect("driver exit must fail connect promptly")
        .unwrap_err();
    let usb_wda = DeviceTransport::new(device.usb_provider().unwrap(), ictl_wda::runner::WDA_PORT);
    assert!(!usb_wda.rides_tunnel());
    g.session.tunnel = Some(dead_tunnel2);
    g.session.wda = Some(WdaClient::new(usb_wda.clone()));
    g.conn.state = DeviceState::Ready;
    d.mjpeg_route.send_replace(Some(crate::mjpeg::PublishedRoute {
        udid: "phone".into(),
        transport: usb_wda,
        usb_mux_generation: None,
    }));

    let reopen2 = tokio::time::timeout(Duration::from_secs(3), d.ensure_tunnel(&mut g, &device))
        .await
        .expect("ensure_tunnel must finish promptly for USB WDA case");
    assert!(reopen2.is_err(), "closed tunnel must still be dropped and reopened");
    assert!(g.session.tunnel.is_none());
    assert!(g.session.wda.is_some(), "USB WDA does not ride the tunnel and must survive");
    assert!(d.mjpeg_route.borrow().is_some());
    assert_eq!(g.conn.state, DeviceState::Ready);
}

#[test]
fn persisted_wifi_helpers_are_case_insensitive() {
    let mut p = Persisted::default();
    p.set_wifi("AbCd", true);
    assert!(p.wifi_enabled("abcd"));
    assert!(p.block_wifi_udid("ABCD"));
    assert!(p.wifi_is_blocked("abcd"));
    assert!(!p.block_wifi_udid("abcd"), "already blocked");
    p.set_wifi("abcd", true);
    assert!(p.wifi_enabled("ABCD") && !p.wifi_is_blocked("ABCD"));
    p.set_wifi("ABCD", false);
    assert!(!p.wifi_enabled("abcd"));
}

#[tokio::test]
async fn coordinate_from_a_previous_view_is_rejected_before_dispatch() {
    let d = test_daemon("previous-view");
    let ctx = CallCtx { expect_view: Some("old-view".into()), ..Default::default() };
    let r =
        ictl_l10n::scope(ictl_l10n::Lang::Zh, d.handle(Request::Tap { x: 3.0, y: 4.0, count: 1 }, Instant::now(), ctx))
            .await;
    assert!(matches!(r, Response::Error { message, retry_as_gesture: false, .. } if message.contains("画面")));
}

#[tokio::test]
async fn transient_status_miss_keeps_the_view_and_finger_until_loss_is_confirmed() {
    let d = test_daemon("status-miss-display");
    let mut g = d.inner.lock().await;
    let size = ScreenSize { width: 393., height: 852. };
    crate::core::update_display_geometry(&mut g.dev.display, Some((size, Rotation::Portrait)));
    let id = g.dev.display.as_ref().unwrap().id.clone();
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    for _ in 1..Misses::LIMIT {
        assert!(!d.confirm_wda_loss(&mut g, true).await);
        assert_eq!(g.dev.display.as_ref().unwrap().id, id);
        assert_eq!(g.session.hid.touch_rotation, Some(Rotation::Portrait));
    }
    assert!(d.confirm_wda_loss(&mut g, true).await);
    assert!(g.dev.display.is_none());
    assert!(g.session.hid.touch_rotation.is_none());
}

#[tokio::test]
async fn drag_continuations_only_validate_the_existing_view() {
    let d = test_daemon("display-move-up");
    let mut g = d.inner.lock().await;
    crate::core::update_display_geometry(
        &mut g.dev.display,
        Some((ScreenSize { width: 393., height: 852. }, Rotation::Portrait)),
    );
    let id = g.dev.display.as_ref().unwrap().id.clone();
    // No WDA in this fixture: resampling would invalidate the geometry before the HID path.
    for phase in [crate::protocol::TouchPhase::Move, crate::protocol::TouchPhase::Up] {
        g.session.hid.touch_rotation = Some(Rotation::Portrait);
        let _ = d
            .touch(
                &mut g,
                phase,
                20.,
                50.,
                Some(&id),
                crate::tools::PrivacyCtx::default(),
                ictl_tasks::SensitivePermit::test_permit(),
            )
            .await;
        assert_eq!(g.dev.display.as_ref().unwrap().id, id);
        let stale = d
            .touch(
                &mut g,
                phase,
                20.,
                50.,
                Some("old"),
                crate::tools::PrivacyCtx::default(),
                ictl_tasks::SensitivePermit::test_permit(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(stale, Response::Error { message, retry_as_gesture: false, .. } if message.contains("画面") || message.contains("display changed"))
        );
    }
}

#[tokio::test]
async fn a_known_view_losing_its_measurement_cannot_start_a_finger() {
    let d = test_daemon("lost-display");
    let mut g = d.inner.lock().await;
    let size = ScreenSize { width: 393.0, height: 852.0 };
    crate::core::update_display_geometry(&mut g.dev.display, Some((size, Rotation::Portrait)));
    let ctx = CallCtx { expect_view: Some(g.dev.display.as_ref().unwrap().id.clone()), ..Default::default() };
    drop(g);
    let req = Request::Touch { phase: crate::protocol::TouchPhase::Down, x: 20.0, y: 50.0 };
    let response = ictl_l10n::scope(ictl_l10n::Lang::Zh, d.handle(req, Instant::now(), ctx)).await;
    assert!(matches!(response, Response::Error { message, retry_as_gesture: false, .. } if message.contains("画面")));
    let g = d.inner.lock().await;
    assert!(g.dev.display.is_none());
    assert!(g.session.hid.touch_rotation.is_none());
}

#[tokio::test]
async fn observe_rotation_without_display_sample_invalidates_stale_view_and_touch() {
    let d = test_daemon("observe-rotation-invalidation");
    let mut g = d.inner.lock().await;
    let size = ScreenSize { width: 393.0, height: 852.0 };
    assert!(
        d.record_display_sample(&mut g, Some(size), Some(Rotation::Portrait), false, RotationSource::SpringBoard).await
    );
    let old_id = g.dev.display.as_ref().unwrap().id.clone();
    let verified_at = g.dev.display_verified_at.unwrap();
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    g.session.hid.touch_device_id = Some(7);

    // Observing the same rotation keeps the view token, verified_at, and active drag intact.
    assert!(!d.observe_rotation(&mut g, Rotation::Portrait, RotationSource::SpringBoard).await);
    assert_eq!(g.dev.display.as_ref().unwrap().id, old_id);
    assert_eq!(g.dev.display_verified_at, Some(verified_at));
    assert_eq!(g.session.hid.touch_rotation, Some(Rotation::Portrait));

    // Observing a different rotation outside sample_display must invalidate the old view token
    // and clear the active finger immediately so gesture.rs rejects stale `expect_view` requests.
    assert!(d.observe_rotation(&mut g, Rotation::TopToLeft, RotationSource::SpringBoard).await);
    assert_eq!(g.dev.last_rotation().map(|(_, r)| r), Some(Rotation::TopToLeft));
    assert!(g.dev.display.is_none());
    assert!(g.dev.display_verified_at.is_none());
    assert!(g.session.hid.touch_rotation.is_none());
    assert!(g.session.hid.touch_device_id.is_none());

    let err_move = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        d.touch(
            &mut g,
            crate::protocol::TouchPhase::Move,
            20.,
            50.,
            Some(&old_id),
            crate::tools::PrivacyCtx::default(),
            ictl_tasks::SensitivePermit::test_permit(),
        ),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err_move, Response::Error { message, retry_as_gesture: false, .. } if message.contains("画面")),
        "stale view id must be rejected on Move: {err_move:?}"
    );
    let err_start = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        d.tap(
            &mut g,
            20.,
            50.,
            1,
            Some(&old_id),
            crate::tools::PrivacyCtx::default(),
            ictl_tasks::SensitivePermit::test_permit(),
        ),
    )
    .await
    .unwrap_err();
    assert!(err_start.to_string().contains("画面"), "stale view id must be rejected on start: {err_start}");
}

/// `g1.18`: a screen size a background read recorded and is still saving (the read preempted at the disk write) has
/// already invalidated the old view token, bumped the screen generation and retired the drag's finger, so the next
/// Move carrying the previous view token is refused instead of going on with the old geometry
#[tokio::test]
async fn a_screen_size_preempted_while_saving_leaves_no_old_view_or_drag() {
    let d = test_daemon("preempted-screen-size");
    let old = ScreenSize { width: 393.0, height: 852.0 };
    let new = ScreenSize { width: 430.0, height: 932.0 };
    let mut g = d.inner.lock().await;
    assert!(
        d.record_display_sample(&mut g, Some(old), Some(Rotation::Portrait), false, RotationSource::SpringBoard).await
    );
    let view = g.dev.display.as_ref().unwrap().id.clone();
    let gen_before = g.screen_gen;
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    g.session.hid.touch_device_id = Some(8);
    assert!(g.persisted.record_screen("PHONE-A", new));
    // preempted at the publish's first await: the future is polled once (the size is recorded, the disk write is
    // not waited for) and then dropped
    {
        use std::future::Future as _;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let fut = d.publish_new_screen_size(&mut g, new.portrait());
        tokio::pin!(fut);
        let _ = fut.as_mut().poll(&mut cx);
    }
    assert!(g.dev.display.is_none(), "the old view token must be invalidated");
    assert_eq!(g.screen_gen, gen_before + 1);
    assert!(
        g.session.hid.touch_rotation.is_none() && g.session.hid.touch_device_id.is_none(),
        "the drag's finger must be retired"
    );
    let err_move = ictl_l10n::scope(
        ictl_l10n::Lang::Zh,
        d.touch(
            &mut g,
            crate::protocol::TouchPhase::Move,
            20.,
            50.,
            Some(&view),
            crate::tools::PrivacyCtx::default(),
            ictl_tasks::SensitivePermit::test_permit(),
        ),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err_move, Response::Error { message, retry_as_gesture: false, .. } if message.contains("画面")),
        "a Move carrying the previous view token must be refused: {err_move:?}"
    );
}

#[tokio::test]
async fn session_caches_and_hid_state_reset_cleanly_while_preserving_recovery_ledger() {
    let d = test_daemon("session-caches-hid-reset");
    let mut g = d.inner.lock().await;
    let now = Instant::now();

    // Populate every SessionCaches field
    g.cache.elements = Some((now, ictl_ui::Tree::default()));
    g.cache.screenshot = Some(CachedShot {
        at: now,
        img: Arc::new(ictl_imaging::solid_decoded_for_test(1, 1, [0, 0, 0, 0])),
        thumb: vec![1, 2, 3],
        png_len: 10,
        via: "CoreDevice",
        foreground_bundle: Some("com.apple.Preferences".into()),
    });
    g.cache.swiped_tree = Some(Swiped::now(ictl_ui::Tree::default(), true));
    g.cache.swiped_snap = Some(Swiped::now(
        ictl_device::ax::AxScreen {
            app: Vec::new(),
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: 1,
            springboard_front: false,
            at: now,
        },
        true,
    ));
    g.cache.sparse_pid = Some((now, 42));
    g.cache.unlocked_at = Some(now);
    g.cache.seen.saw_thumb(vec![9, 9]);
    g.cache.before_action = Some(g.cache.seen.clone());
    g.cache.repeats.start(&Request::Status);
    g.cache.acted_at = Some(now);

    // Populate HidState ephemeral fields
    g.session.hid.used = Some(now);
    g.session.hid.closed_at = Some(now);
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    g.session.hid.touch_device_id = Some(9);

    // Populate cross-session recovery ledger (must survive close_hid, drop_session, and forget_device)
    g.session.hid_orphans.insert("PHONE-A".into(), 1);
    g.session.hid_lost_here.insert("PHONE-A".into());
    g.session.lost_contact = Some(("PHONE-A".into(), vec![(0, 12, 34)]));

    // Populate device-scoped PerDevice fields (must survive drop_session, cleared on forget_device)
    g.dev.last_lock = Some(now);
    g.dev.bundles.insert(42, "com.example.app".into());
    d.observe_rotation(&mut g, Rotation::TopToRight, RotationSource::SpringBoard).await;

    // 1. close_hid clears active HID/touch fields without wiping SessionCaches, closed_at, or recovery ledger
    close_hid(&mut g).await;
    assert!(g.session.hid.touch_rotation.is_none());
    assert!(g.session.hid.touch_device_id.is_none());
    assert!(g.session.hid.used.is_none());
    assert!(g.session.hid.closed_at.is_some());
    assert!(g.cache.unlocked_at.is_some() && g.cache.sparse_pid.is_some() && g.cache.seen.thumb.is_some());
    assert!(g.session.hid_orphans.contains_key("PHONE-A") && g.session.lost_contact.is_some());

    // 2. drop_session resets every SessionCaches field + HidState::closed_at while keeping recovery ledger & PerDevice
    g.session.hid.used = Some(now);
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    g.session.hid.touch_device_id = Some(9);
    d.drop_session(&mut g).await;
    assert!(g.cache.elements.is_none());
    assert!(g.cache.screenshot.is_none());
    assert!(g.cache.swiped_tree.is_none());
    assert!(g.cache.swiped_snap.is_none());
    assert!(g.cache.sparse_pid.is_none());
    assert!(g.cache.unlocked_at.is_none());
    assert!(g.cache.seen.tree.is_none() && g.cache.seen.thumb.is_none());
    assert!(g.cache.before_action.is_none());
    assert_eq!(g.cache.repeats, Default::default());
    assert!(g.cache.acted_at.is_none());
    assert!(g.session.hid.used.is_none() && g.session.hid.closed_at.is_none());
    assert!(g.session.hid.touch_rotation.is_none() && g.session.hid.touch_device_id.is_none());
    assert!(g.session.hid_orphans.contains_key("PHONE-A") && g.session.hid_lost_here.contains("PHONE-A"));
    assert_eq!(g.session.lost_contact, Some(("PHONE-A".into(), vec![(0, 12, 34)])));
    assert!(g.dev.last_lock.is_some());
    assert_eq!(g.dev.bundles.get(42).map(String::as_str), Some("com.example.app"));
    assert_eq!(g.dev.last_rotation().map(|(_, r)| r), Some(Rotation::TopToRight));

    // 3. forget_device clears device-scoped PerDevice state while STILL preserving cross-session recovery ledger
    d.forget_device(&mut g).await;
    assert!(g.dev.last_lock.is_none());
    assert!(g.dev.bundles.get(42).is_none());
    assert!(g.dev.last_rotation().is_none());
    assert!(g.session.hid_orphans.contains_key("PHONE-A") && g.session.hid_lost_here.contains("PHONE-A"));
    assert_eq!(g.session.lost_contact, Some(("PHONE-A".into(), vec![(0, 12, 34)])));
}

/// 批量执行要求的设备不是正在控制的那台（例如拔线后改控了另一台）：不执行
#[tokio::test]
async fn request_for_another_device_is_refused() {
    let d = test_daemon("expect");
    let ctx = CallCtx { gone: None, expect_udid: Some("00008130-AAAA".into()), ..Default::default() };
    let r = ictl_l10n::scope(ictl_l10n::Lang::Zh, d.handle(Request::Status, Instant::now(), ctx)).await;
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("设备变了")), "{r:?}");
}

/// 手机上的描述文件：CMS 外壳里包着 XML plist（同 ictl-sign 的解析方式）
fn profile(app_id: &str, devices: &[&str], expires: &str) -> Vec<u8> {
    let devs: String = devices.iter().map(|d| format!("<string>{d}</string>")).collect();
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
<key>Name</key><string>iOS Team Provisioning Profile</string>
<key>TeamIdentifier</key><array><string>TEAM1</string></array>
<key>ExpirationDate</key><date>{expires}</date>
<key>ProvisionedDevices</key><array>{devs}</array>
<key>Entitlements</key><dict><key>application-identifier</key><string>{app_id}</string></dict>
</dict></plist>"#
    );
    [&[0x30u8, 0x82][..], xml.as_bytes(), &[0x00, 0xa0]].concat()
}

#[test]
fn wda_down_when_no_device_does_not_promise_recovery() {
    ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
        assert!(wda_down(&DeviceState::Ready, None).starts_with("WDA 不可用(刚掉线)"));
        let m = wda_down(&DeviceState::Absent, None);
        assert!(m.contains("手机未连接") && !m.contains("1~2 分钟") && !m.contains("可照常用"), "{m}");
    });
}

#[test]
fn wda_down_mentions_hid_fallback_only_from_ios_27() {
    ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
        let info = |v: &str| DeviceInfo { product_version: v.into(), ..Default::default() };
        let st = DeviceState::WdaStarting { last_error: None };
        assert!(wda_down(&st, Some(&info("27.0.1"))).contains("可照常用"));
        assert!(wda_down(&st, None).contains("可照常用"));
        let old = wda_down(&st, Some(&info("26.6.1")));
        assert!(old.contains("没有 HID 后备路线") && !old.contains("可照常用"), "{old}");
    });
}

const WDA: &str = "com.facebook.WebDriverAgentRunner.xctrunner.TEAM1";

/// 和上面 XML 里的日期对应的时刻
fn at(s: &str) -> SystemTime {
    let secs = match s {
        "2026-11-10T15:35:00Z" => 1794324900,
        "2026-11-12T00:00:00Z" => 1794441600,
        _ => unreachable!(),
    };
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// 真机情况：iPhone 上装的是 11-03 签的（11-10 到期），之后给 iPad 签的那份（11-13）只装到了 iPad 上
#[test]
fn wda_profile_is_the_one_on_this_phone() {
    let iphone = "00008130-00AA00AA00AA00AA";
    let ps = vec![
        profile(&format!("TEAM1.{WDA}"), &[iphone], "2026-11-10T15:35:00Z"),
        profile("TEAM1.com.example.other", &[iphone], "2027-01-01T00:00:00Z"),
        profile(&format!("TEAM2.{WDA}"), &[iphone], "2027-01-01T00:00:00Z"),
        profile(&format!("TEAM1.{WDA}"), &["00008020-00BB00BB00BB00BB"], "2026-11-13T12:26:31Z"),
        b"not a profile".to_vec(),
    ];
    assert_eq!(wda_profile(&ps, Some("TEAM1"), WDA, iphone).map(|p| p.expires), Some(at("2026-11-10T15:35:00Z")));
    // UDID 大小写不敏感；装过两次取晚的
    let mut twice = ps.clone();
    twice.push(profile(&format!("TEAM1.{WDA}"), &[&iphone.to_lowercase()], "2026-11-12T00:00:00Z"));
    assert_eq!(wda_profile(&twice, Some("TEAM1"), WDA, iphone).map(|p| p.expires), Some(at("2026-11-12T00:00:00Z")));
    // 没装过：没有包含这台手机的
    assert_eq!(wda_profile(&ps, Some("TEAM1"), WDA, "00008101-AAAA").map(|p| p.expires), None);
    // 不知道团队 ID 时只看 Bundle ID
    assert!(wda_profile(&ps, None, WDA, iphone).is_some());
}

#[test]
fn device_profile_left_falls_back_to_signing_record_only_when_unknown() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let mut p = Persisted::default();
    p.profile_expires = Some(now + 6 * 86400);
    let wire = p.to_wire();
    let days = |d: Option<Duration>| d.map(|d| (d.as_secs() + 3600) / 86400);
    assert_eq!(days(DeviceProfile::Expires(now + 4 * 86400).left_with_fallback(p.profile_expires)), Some(4));
    assert_eq!(days(DeviceProfile::Unknown("x".into()).left_with_fallback(p.profile_expires)), Some(6));
    assert_eq!(days(DeviceProfile::NotChecked.left_with_fallback(p.profile_expires)), Some(6));
    assert_eq!(DeviceProfile::Missing.left_with_fallback(p.profile_expires), None);
    assert_eq!(DeviceProfile::Expires(now - 10).left_with_fallback(p.profile_expires), Some(Duration::ZERO));
    assert_eq!(days(DeviceProfile::Expires(now + 4 * 86400).left(&wire)), Some(4));
    assert_eq!(days(DeviceProfile::Unknown("x".into()).left(&wire)), Some(6));
    assert_eq!(days(DeviceProfile::NotChecked.left(&wire)), Some(6));
    assert_eq!(DeviceProfile::Missing.left(&wire), None);
    assert_eq!(DeviceProfile::Expires(now - 10).left(&wire), Some(Duration::ZERO));
}

/// Switching to another device and back: the first one's size is still known (the HID fallback needs it while
/// its WDA is down)
#[test]
fn every_device_keeps_its_screen_size() {
    let (phone, pad) = (
        ictl_protocol::ScreenSize { width: 430.0, height: 932.0 },
        ictl_protocol::ScreenSize { width: 768.0, height: 1024.0 },
    );
    let mut p = Persisted::default();
    assert!(p.record_screen("PHONE", phone));
    assert!(!p.record_screen("PHONE", phone), "nothing new: not saved again");
    assert!(p.record_screen("PAD", pad));
    assert_eq!(p.screen_for(Some("phone")), Some(phone), "after the switch, the phone's own");
    assert_eq!(p.screen_for(Some("PAD")), Some(pad));
    assert_eq!(p.last_udid.as_deref(), Some("PAD"), "last_udid tracks the last device");
    assert_eq!(p.screen_for(Some("OTHER")), None);
    assert_eq!(p.screen_for(None), None);
    let json = serde_json::to_value(&p).unwrap();
    assert_no_legacy_state_keys(&json, "record_screen must not emit screen/screen_udid");
    assert_eq!(json["last_udid"], "PAD");
    assert_eq!(json["screens"]["PHONE"]["width"], 430.0);

    // state.json from 0.1.x–0.2.3 (no `screens`, no `last_udid`) migrates into `screens` + `last_udid` on load.
    let old: Persisted =
        serde_json::from_str(r#"{"screen":{"width":430.0,"height":932.0},"screen_udid":"PHONE"}"#).unwrap();
    assert_eq!(old.screen_for(Some("phone")), Some(phone));
    assert_eq!(old.screens.get("PHONE"), Some(&phone));
    assert_eq!(old.last_udid.as_deref(), Some("PHONE"));
    let old_resaved = serde_json::to_value(&old).unwrap();
    assert_no_legacy_state_keys(&old_resaved, "migrated screen/screen_udid saves clean");
    assert_eq!(old_resaved["last_udid"], "PHONE");

    // Existing `screens` entry (case-insensitive) and `last_udid` are never overwritten by legacy fields.
    let kept: Persisted = serde_json::from_str(
        r#"{"screen":{"width":100.0,"height":200.0},"screen_udid":"phone","screens":{"PHONE":{"width":430.0,"height":932.0}},"last_udid":"PAD"}"#,
    )
    .unwrap();
    assert_eq!(kept.screen_for(Some("PHONE")), Some(phone));
    assert_eq!(kept.last_udid.as_deref(), Some("PAD"));

    // Very old state with only `screen` and no `screen_udid` stays in memory as fallback only, never written back.
    let no_udid: Persisted = serde_json::from_str(r#"{"screen":{"width":430.0,"height":932.0}}"#).unwrap();
    assert_eq!(no_udid.screen_for(Some("ANY")), Some(phone));
    assert_eq!(no_udid.screen_for(None), Some(phone));
    assert!(no_udid.screens.is_empty());
    assert_eq!(no_udid.last_udid, None);
    assert_eq!(no_udid.to_wire().screen, Some(phone));
    assert_no_legacy_state_keys(&serde_json::to_value(&no_udid).unwrap(), "screen-only fallback is not written back");
}

/// Captured verbatim from pre-E1-a `c97ee09` (`serde_json::to_string_pretty(&Persisted { .. })`).
const PRE_E1A_STATE_JSON: &str = r#"{
  "team_id": "TEAM123456",
  "wda_bundle": "com.example.WebDriverAgentRunner.xctrunner",
  "profile_expires": 1800000000,
  "screen": {
    "width": 430.0,
    "height": 932.0
  },
  "screen_udid": "PHONE-UDID-1",
  "screens": {
    "PAD-UDID-2": {
      "width": 768.0,
      "height": 1024.0
    },
    "PHONE-UDID-1": {
      "width": 430.0,
      "height": 932.0
    }
  },
  "last_resign": "2026-12-06 10:00:00 成功",
  "resign_result": {
    "at": 1796551200
  },
  "selected_udid": "PHONE-UDID-1",
  "wifi_udids": [
    "PAD-UDID-2",
    "PHONE-UDID-1"
  ],
  "wifi_blocked": [
    "BLOCKED-UDID"
  ],
  "detached_wda": {
    "udid": "PAD-UDID-2",
    "pid": 4321
  },
  "detached_wdas": {
    "PAD-UDID-2": 4321,
    "PHONE-UDID-1": 1234
  },
  "loopback_wdas": {
    "PHONE-UDID-1": 1234
  },
  "tunnel_wdas": {
    "PAD-UDID-2": [
      4321,
      "fd00::2"
    ]
  },
  "button_ways": {
    "PHONE-UDID-1": {
      "home_via_xctest": true,
      "lock_via_wda": true
    }
  }
}"#;

/// Clean default `state.json` output after D26 stopped writing legacy keys (`screen`, `screen_udid`, `last_resign`).
const CLEAN_DEFAULT_STATE_JSON: &str = r#"{
  "team_id": null,
  "wda_bundle": null,
  "profile_expires": null,
  "selected_udid": null
}"#;

/// Pre-E1-a `state.json` upgrades cleanly: all state (including `last_udid` and both background WDAs) is preserved
/// via eager migration, and saving afterwards emits zero legacy keys (both populated and default).
#[test]
fn state_json_format_is_unchanged_for_upgrade_and_downgrade() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let old_path = dir.join("state-old.json");
    let new_path = dir.join("state-new.json");
    let empty_path = dir.join("state-empty.json");
    let adopt_dir = dir.join("wda-adopt");
    std::fs::write(&old_path, PRE_E1A_STATE_JSON).unwrap();

    // Upgrade: load genuine pre-E1-a state.json and run eager detached WDA migration.
    let mut loaded = Persisted::load(&old_path);
    assert_eq!(loaded.team_id.as_deref(), Some("TEAM123456"));
    assert_eq!(loaded.wda_bundle.as_deref(), Some("com.example.WebDriverAgentRunner.xctrunner"));
    assert_eq!(loaded.profile_expires, Some(1_800_000_000));
    assert_eq!(loaded.last_udid.as_deref(), Some("PHONE-UDID-1"));
    assert_eq!(loaded.screens.len(), 2);
    assert_eq!(loaded.resign_result, Some(ResignRecord { at: 1_796_551_200, error: None }));
    assert_eq!(loaded.selected_udid.as_deref(), Some("PHONE-UDID-1"));
    assert!(loaded.wifi_enabled("phone-udid-1") && loaded.wifi_enabled("PAD-UDID-2"));
    assert!(loaded.wifi_is_blocked("blocked-udid"));
    assert_eq!(loaded.ways_for(Some("PHONE-UDID-1")), ButtonWays { home_via_xctest: true, lock_via_wda: true });

    let migrated = loaded.migrate_legacy_detached_wdas(&adopt_dir, "default", true);
    assert_eq!(migrated.migrated, 2);
    let phone_rec = crate::adopt::read(&adopt_dir, "PHONE-UDID-1").unwrap().unwrap();
    assert_eq!((phone_rec.pid, phone_rec.address(), phone_rec.legacy_pid_only), (1234, Some(LO), true));
    let pad_rec = crate::adopt::read(&adopt_dir, "PAD-UDID-2").unwrap().unwrap();
    assert_eq!(
        (pad_rec.pid, pad_rec.address(), pad_rec.legacy_pid_only),
        (4321, Some("fd00::2".parse().unwrap()), true)
    );

    // Populated save emits clean schema with zero legacy keys.
    loaded.try_save(&new_path).unwrap();
    let resaved: serde_json::Value = serde_json::from_slice(&std::fs::read(&new_path).unwrap()).unwrap();
    assert_no_legacy_state_keys(&resaved, "populated save after migration");
    assert_eq!(resaved["last_udid"], "PHONE-UDID-1");

    // Empty/default save omits every legacy key as well.
    Persisted::default().try_save(&empty_path).unwrap();
    let saved_empty = std::fs::read_to_string(&empty_path).unwrap();
    assert_eq!(saved_empty, CLEAN_DEFAULT_STATE_JSON);
    let reloaded_empty = Persisted::load(&empty_path);
    assert!(reloaded_empty.team_id.is_none() && reloaded_empty.wifi_blocked.is_empty());
}

/// E1-a + D26: both initial (`Daemon::new`) and live (`publish`) snapshots keep the `"persisted"` wire key
/// populated with only the active externally read fields, omitting internal bookkeeping and unset legacy keys.
#[tokio::test]
async fn daemon_snapshot_omits_internal_persisted_fields_from_wire() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("state.json"), PRE_E1A_STATE_JSON).unwrap();
    let d = TestDaemon::from_parts(Daemon::new(Config::for_test(dir.path())), dir);

    let expected_wire_persisted = serde_json::json!({
        "wda_bundle": "com.example.WebDriverAgentRunner.xctrunner",
        "profile_expires": 1_800_000_000u64,
        "screens": {
            "PAD-UDID-2": { "width": 768.0, "height": 1024.0 },
            "PHONE-UDID-1": { "width": 430.0, "height": 932.0 },
        },
        "resign_result": { "at": 1_796_551_200u64 },
        "wifi_udids": ["PAD-UDID-2", "PHONE-UDID-1"],
    });

    let check = |snap: &Snapshot, label: &str| {
        let v = serde_json::to_value(snap).unwrap();
        assert_eq!(v["persisted"], expected_wire_persisted, "{label}: full wire snapshot = {v}");
    };

    // 1) Initial snapshot constructed in Daemon::new from state.json on disk.
    check(&d.snap.borrow(), "initial snapshot");
    // 2) Live snapshot published via Daemon::publish.
    {
        let g = d.inner.lock().await;
        d.publish(&g);
    }
    check(&d.snap.borrow(), "published snapshot");
}

#[test]
fn gesture_seconds_are_bounded() {
    let swipe = |s| Request::Swipe { from: (0.0, 0.0), to: (1.0, 1.0), seconds: s, hold: 0.0 };
    assert!(check_request(&swipe(0.3)).is_ok());
    // a held drag counts the hold too, and the hold can't be negative
    let held = |s, h| Request::Swipe { from: (0.0, 0.0), to: (1.0, 1.0), seconds: s, hold: h };
    assert!(check_request(&held(0.7, 0.6)).is_ok());
    assert!(check_request(&held(5.0, 5.0)).is_ok());
    let too_long = check_request(&held(5.0, 5.5)).unwrap_err();
    assert!(too_long.contains("hold"), "{too_long}");
    // a negative seconds isn't made up for by the hold
    assert!(check_request(&held(-0.5, 1.0)).is_err());
    assert!(check_request(&held(0.3, 20.0)).is_err());
    assert!(check_request(&held(0.7, -0.1)).is_err());
    assert!(check_request(&held(0.7, f64::NAN)).is_err());
    assert!(check_request(&swipe(1e6)).is_err());
    assert!(check_request(&swipe(-1.0)).is_err());
    assert!(check_request(&swipe(f64::NAN)).is_err());
    assert!(check_request(&Request::LongPress { x: 0.0, y: 0.0, seconds: 10.0 }).is_ok());
}

#[test]
fn corrupt_state_file_loads_as_default() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let p = dir.join("state.json");
    std::fs::write(&p, b"{not json").unwrap();
    assert!(Persisted::load(&p).wda_bundle.is_none());
    assert!(!p.exists(), "corrupt file should have been moved aside to .corrupt");
    assert_eq!(std::fs::read(dir.join("state.json.corrupt")).unwrap(), b"{not json");
}

#[test]
fn an_unlock_first_is_said_on_the_answers_first_line() {
    let took = Some(Duration::from_millis(14_100));
    // an action with `then=elements`: the note goes on the action's line, the screen after it stays below
    let r = with_unlock_note(
        Response::text_with("已按 home\n--- 操作后的界面 ---\nButton \"设置\"", Default::default()),
        took,
    );
    let Response::Text { text, outcome, .. } = &r else { panic!("{r:?}") };
    let lines: Vec<_> = text.lines().collect();
    assert!(lines[0].starts_with("已按 home") && lines[0].contains("14.1"), "{text}");
    assert_eq!(lines[1..], ["--- 操作后的界面 ---", "Button \"设置\""]);
    assert!(outcome.is_some());
    // a screenshot's caption, and an action that failed after the unlock
    let r = with_unlock_note(Response::image("x".into(), "430x932".into(), None), took);
    assert!(
        matches!(&r, Response::Image { caption, .. } if caption.starts_with("430x932") && caption.contains("14.1"))
    );
    let r = with_unlock_note(Response::error("没找到"), took);
    assert!(matches!(&r, Response::Error { message, .. } if message.starts_with("没找到") && message.contains("14.1")));
    // no unlock: the answer as it was
    let plain = Response::text_with("已按 home", Default::default());
    assert_eq!(with_unlock_note(plain.clone(), None), plain);
}

/// An older version's single flag is migrated when the daemon starts: every device counts as disabled, and
/// unlock-reset re-enables only the device it is for; with no device to go by it refuses
#[tokio::test]
async fn unlock_reset_re_enables_only_its_device() {
    use ictl_l10n::{Lang, with_lang};
    const A: &str = "00008130-00AA00AA00AA00AA";
    const B: &str = "00008020-00BB00BB00BB00BB";
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("logs")).unwrap();
    std::fs::write(
        dir.path().join("logs/UNLOCK-DISABLED"),
        "1700000000 still locked after entering the whole passcode\n",
    )
    .unwrap();
    let d = TestDaemon::from_parts(Daemon::new(Config::for_test(dir.path())), dir);
    assert!(
        !d.path().join("logs/UNLOCK-DISABLED").exists(),
        "start-up migration removes the legacy flag after writing LEGACY"
    );
    d.cfg.write_passcode(A, "1111").unwrap();
    d.cfg.write_passcode(B, "2222").unwrap();
    assert!(d.unlock_cfg(Some(A)).disabled_by_failure() && d.unlock_cfg(Some(B)).disabled_by_failure());
    let mut g = d.inner.lock().await;
    assert!(d.unlock_reset(&g, None, None).is_err(), "no device controlled, none named");
    connect(&mut g, A, "phone");
    let text = with_lang(Lang::En, || d.unlock_reset(&g, Some(A), None)).unwrap();
    assert!(text.contains("re-enabled") && text.contains("older version"), "{text}");
    assert!(!d.unlock_cfg(Some(A)).disabled_by_failure());
    assert!(d.unlock_cfg(Some(B)).disabled_by_failure(), "B wasn't reset");
    assert!(!d.path().join("logs/UNLOCK-DISABLED").exists(), "shadow file is no longer written for downgrades");
    // B, the last device with a passcode: the older version's flag goes, a device connected later isn't disabled
    connect(&mut g, B, "iPad");
    let text = with_lang(Lang::En, || d.unlock_reset(&g, Some(B), None)).unwrap();
    assert!(text.contains("is removed"), "{text}");
    assert!(!d.path().join("logs/UNLOCK-DISABLED").exists() && !d.unlock_cfg(Some("NEW-DEVICE")).disabled_by_failure());
}

/// Sets up a daemon connected to a simulated USB phone with an action recorder, returning the guarded daemon,
/// recorded device operations, and a dummy `.ipa` path.
fn simulated_phone_daemon(tag: &str) -> (TestDaemon, Arc<std::sync::Mutex<Vec<String>>>, String) {
    let d = test_daemon(tag);
    let ops = Arc::new(std::sync::Mutex::new(Vec::new()));
    *d.test_device_ops.lock().unwrap() = Some(ops.clone());
    let ipa = d.path().join("demo.ipa");
    std::fs::write(&ipa, b"dummy").unwrap();
    let ep = Endpoint { udid: "SIM-PHONE".into(), device_id: 7, link: Link::Usb, network_address: None };
    {
        let mut g = d.inner.try_lock().expect("inner unlocked");
        g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
        g.conn.connected = vec![ep];
        g.conn.state = DeviceState::Ready;
        g.conn.missing = None;
    }
    (d, ops, ipa.to_string_lossy().into_owned())
}

fn task_state_of(d: &Arc<Daemon>, id: &str) -> String {
    d.tasks.infos().into_iter().find(|t| t.id == id).map(|t| t.state).unwrap_or_default()
}

/// Waits until `task_id` enters `waiting` (confirmation prompt) and answers it via normal `TaskControl` dispatch.
async fn answer_pending_confirm(d: &Arc<Daemon>, task_id: &str, approve: bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while task_state_of(d, task_id) != "waiting" {
        assert!(Instant::now() < deadline, "task never entered waiting state (now {})", task_state_of(d, task_id));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let resp = d
        .handle(
            Request::TaskControl {
                id: task_id.to_owned(),
                action: "confirm".into(),
                step: None,
                approve,
                by: None,
                for_pid: None,
                text: None,
            },
            Instant::now(),
            CallCtx::default(),
        )
        .await;
    assert!(matches!(resp, Response::Text { .. }), "confirm control failed: {resp:?}");
}

/// P1 regression: an `InstallApp` or `UninstallApp` queued behind the device lock must never submit to the device if
/// the task is paused, taken over (and handed back), or stopped while waiting for the lock.
#[tokio::test]
async fn queued_install_and_uninstall_respect_task_pause_takeover_and_stop() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for kind in ["install", "uninstall"] {
                for action in ["pause", "takeover", "stop"] {
                    let (d, ops, ipa) = simulated_phone_daemon(&format!("p1-{kind}-{action}"));
                    if kind == "uninstall" {
                        let entered = Arc::new(tokio::sync::Notify::new());
                        let release = Arc::new(tokio::sync::Notify::new());
                        release.notify_one();
                        *d.test_uninstall_resolve.lock().unwrap() =
                            Some(UninstallResolveHook { entered, release, bundle_id: "com.example.demo".into() });
                    }
                    let (task, token) =
                        d.tasks.open("安装卸载测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                    // Hold the device lock so the incoming install/uninstall queues right behind it.
                    let held = d.inner.lock().await;
                    let req = if kind == "install" {
                        Request::InstallApp { path: ipa.clone() }
                    } else {
                        Request::UninstallApp { app: "com.example.demo".into() }
                    };
                    let d2 = d.clone();
                    let req_task = tokio::task::spawn_local(async move {
                        let ctx = CallCtx { task: Some(token), ..Default::default() };
                        d2.handle(req, Instant::now(), ctx).await
                    });
                    // In-task `UninstallApp` always asks for human confirmation before proceeding to the device lock.
                    if kind == "uninstall" {
                        answer_pending_confirm(&d, task.id(), true).await;
                    }
                    // Let the request pass initial `tasks.admit` and block on `self.inner`.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    assert!(!req_task.is_finished(), "{kind}/{action}: should still be waiting on device lock");

                    // Pause, take over, or stop the task while the request is queued on the lock.
                    task.control_as_user(action).unwrap();
                    drop(held);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    assert!(
                        ops.lock().unwrap().is_empty(),
                        "{kind}/{action}: device must not receive request while task is {action}: {:?}",
                        *ops.lock().unwrap()
                    );

                    match action {
                        "stop" => {
                            let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                            assert!(
                                matches!(resp, Response::Error { .. }),
                                "{kind}/stop: expected refusal, got {resp:?}"
                            );
                            assert!(ops.lock().unwrap().is_empty());
                        }
                        "takeover" => {
                            assert!(!req_task.is_finished(), "{kind}/takeover: must stay held during takeover");
                            // Handing back sets `recheck = true`: queued action must be refused so the agent looks first.
                            task.control_as_user("handback").unwrap();
                            let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                            assert!(
                                matches!(resp, Response::Error { .. }),
                                "{kind}/takeover: expected recheck refusal after handback, got {resp:?}"
                            );
                            assert!(ops.lock().unwrap().is_empty(), "{kind}/takeover: device must never be touched");
                        }
                        "pause" => {
                            assert!(!req_task.is_finished(), "{kind}/pause: must stay held while paused");
                            // Stopping from pause must reject without ever touching the device.
                            task.control_as_user("stop").unwrap();
                            let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                            assert!(matches!(resp, Response::Error { .. }), "{kind}/pause->stop: got {resp:?}");
                            assert!(ops.lock().unwrap().is_empty());
                        }
                        _ => unreachable!(),
                    }
                }
            }
        })
        .await;
}

/// P1 regression: `UninstallApp` resolves the target bundle ID asynchronously under `Inner`; pausing, taking over,
/// or stopping the task during that async resolution must block the subsequent `device.uninstall` submission.
#[tokio::test]
async fn uninstall_rechecks_task_state_after_async_app_resolution() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for action in ["pause", "takeover", "stop", "allow"] {
                let (d, ops, _ipa) = simulated_phone_daemon(&format!("p1-uninstall-resolve-{action}"));
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                *d.test_uninstall_resolve.lock().unwrap() = Some(UninstallResolveHook {
                    entered: entered.clone(),
                    release: release.clone(),
                    bundle_id: "com.example.demo".into(),
                });
                let (task, token) =
                    d.tasks.open("卸载解析竞态测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let d2 = d.clone();
                let req_task = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(Request::UninstallApp { app: "Demo".into() }, Instant::now(), ctx).await
                });

                // Approve the mandatory in-task uninstall confirmation so execution proceeds into async app resolution.
                answer_pending_confirm(&d, task.id(), true).await;
                // Wait until `uninstall_target_of` has started its async resolution.
                tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.expect("entered resolve hook");
                if action != "allow" {
                    task.control_as_user(action).unwrap();
                }
                // Let async resolution finish.
                release.notify_one();

                match action {
                    "allow" => {
                        let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                        assert!(matches!(resp, Response::Text { .. }), "allow: expected ok, got {resp:?}");
                        assert_eq!(*ops.lock().unwrap(), vec!["uninstall:com.example.demo"]);
                    }
                    "stop" => {
                        let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                        assert!(matches!(resp, Response::Error { .. }), "stop: expected refusal, got {resp:?}");
                        assert!(ops.lock().unwrap().is_empty(), "stop: uninstall must not reach device");
                    }
                    "takeover" => {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        assert!(!req_task.is_finished(), "takeover: must wait instead of uninstalling");
                        assert!(ops.lock().unwrap().is_empty());
                        task.control_as_user("handback").unwrap();
                        let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                        assert!(
                            matches!(resp, Response::Error { .. }),
                            "takeover: expected recheck refusal, got {resp:?}"
                        );
                        assert!(ops.lock().unwrap().is_empty(), "takeover: uninstall must never reach device");
                    }
                    "pause" => {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        assert!(!req_task.is_finished(), "pause: must wait instead of uninstalling");
                        assert!(ops.lock().unwrap().is_empty());
                        // Also verify the admission gate wasn't left pinned while paused: another pass can still be taken.
                        assert!(d.gate.check_open().is_ok());
                        task.control_as_user("stop").unwrap();
                        let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                        assert!(matches!(resp, Response::Error { .. }), "pause->stop: got {resp:?}");
                        assert!(ops.lock().unwrap().is_empty());
                    }
                    _ => unreachable!(),
                }
            }
        })
        .await;
}

/// P1 regression: when the client cancels (`CallCtx::gone`) while `UninstallApp` is resolving its target bundle ID
/// (and the task is still running / admitted, or there is no task), the daemon must return `Delivery::NotSent` right
/// away without consuming the one-shot cancellation signal twice, looping back, or submitting uninstall to the device.
#[tokio::test]
async fn client_cancel_during_uninstall_resolution_returns_not_sent_without_submitting() {
    use crate::protocol::{Delivery, FailureStage};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for with_task in [true, false] {
                let (d, ops, _ipa) = simulated_phone_daemon(&format!("p1-uninstall-cancel-{with_task}"));
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                *d.test_uninstall_resolve.lock().unwrap() = Some(UninstallResolveHook {
                    entered: entered.clone(),
                    release: release.clone(),
                    bundle_id: "com.example.demo".into(),
                });
                let (task_opt, token) = if with_task {
                    let (task, tok) =
                        d.tasks.open("取消卸载测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                    (Some(task), Some(tok))
                } else {
                    (None, None)
                };
                let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
                let d2 = d.clone();
                let req_task = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: token, gone: Some(gone_rx), ..Default::default() };
                    d2.handle(Request::UninstallApp { app: "Demo".into() }, Instant::now(), ctx).await
                });

                if let Some(task) = &task_opt {
                    answer_pending_confirm(&d, task.id(), true).await;
                }
                tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.expect("entered resolve hook");
                // Caller cancels while the task remains running and admitted.
                gone_tx.send(()).unwrap();
                release.notify_one();

                let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                let req = Request::UninstallApp { app: "Demo".into() };
                assert!(
                    matches!(resp, Response::Error { .. }),
                    "with_task={with_task}: expected refusal, got {resp:?}"
                );
                assert_eq!(resp.delivery(&req), Delivery::NotSent, "with_task={with_task}: {resp:?}");
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight), "with_task={with_task}: {resp:?}");
                assert!(ops.lock().unwrap().is_empty(), "with_task={with_task}: cancelled uninstall reached device!");
                assert!(d.gate.check_open().is_ok(), "admission pass leaked after cancellation");
            }

            // Shared preflight check used by UninstallApp, Web, and Resign returns Refused(NotSent) on first read.
            let (d, _ops, _ipa) = simulated_phone_daemon("p1-preflight-cancel");
            let (task, _) = d.tasks.open("通用取消测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
            let admission = ictl_tasks::TaskPermit::test_actor(task);
            let req = Request::WebTargets;
            let (gone_tx, gone_rx) = tokio::sync::oneshot::channel();
            gone_tx.send(()).unwrap();
            let mut gone = Some(gone_rx);
            match d.preflight_task_check(&req, admission.queue_check(), &mut gone) {
                crate::core::TaskCheck::Refused(resp) => {
                    assert_eq!(resp.delivery(&req), Delivery::NotSent);
                    assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                }
                _ => panic!("expected Refused on cancelled oneshot"),
            }
        })
        .await;
}

/// Upgrades all four real historical `state.json` fixtures (`v0.1.3`, `v0.2.4`, `v0.3.2`, `v0.3.8`):
/// screen sizes, resign results, `last_udid`, Wi-Fi/button settings, and background WDA records are preserved
/// losslessly (`wda-adopt/` with `legacy_pid_only = true` and `tunnel_wdas > loopback_wdas > None` priority),
/// and re-saving `state.json` emits zero legacy keys.
#[tokio::test]
async fn legacy_state_fixtures_upgrade_migrate_and_save_clean() {
    const UDID_A: &str = "00008130-00000000000000AA";
    const UDID_B: &str = "00008020-00000000000000BB";
    const SCREEN_A: ictl_protocol::ScreenSize = ictl_protocol::ScreenSize { width: 430.0, height: 932.0 };
    const SCREEN_B: ictl_protocol::ScreenSize = ictl_protocol::ScreenSize { width: 768.0, height: 1024.0 };
    const FIXTURES: [(&str, &str); 4] = [
        ("v0_1_3", include_str!("../../testdata/legacy_state_v0_1_3.json")),
        ("v0_2_4", include_str!("../../testdata/legacy_state_v0_2_4.json")),
        ("v0_3_2", include_str!("../../testdata/legacy_state_v0_3_2.json")),
        ("v0_3_8", include_str!("../../testdata/legacy_state_v0_3_8.json")),
    ];

    for (tag, raw) in FIXTURES {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.json"), raw).unwrap();

        let d = TestDaemon::from_parts(Daemon::new(Config::for_test(dir.path())), dir);
        let adopt_dir = d.cfg.adopt_dir();
        {
            let g = d.inner.lock().await;
            let p = &g.persisted;
            assert_eq!(p.team_id.as_deref(), Some("TEAM0000AA"), "{tag}");
            assert_eq!(p.wda_bundle.as_deref(), Some("com.example.WebDriverAgentRunner.xctrunner"), "{tag}");
            assert_eq!(p.profile_expires, Some(1_800_000_000), "{tag}");
            assert_eq!(p.screen_for(Some(UDID_A)), Some(SCREEN_A), "{tag}: screen A");
            assert!(p.last_resign_text().is_some(), "{tag}: resign text");

            match tag {
                "v0_1_3" => {
                    assert_eq!(p.selected_udid, None);
                    assert_eq!(p.last_udid.as_deref(), Some(UDID_A));
                    assert_eq!(p.screens.get(UDID_A), Some(&SCREEN_A));
                    assert_eq!(p.screen_for(Some(UDID_B)), None);
                    assert_eq!(p.resign_result, Some(ResignRecord { at: 1_796_551_200, error: None }));
                    assert!(crate::adopt::all(&adopt_dir).is_empty());
                }
                "v0_2_4" => {
                    assert_eq!(p.selected_udid.as_deref(), Some(UDID_A));
                    assert_eq!(p.last_udid.as_deref(), Some(UDID_A));
                    assert_eq!(
                        p.resign_result,
                        Some(ResignRecord { at: 1_796_551_200, error: Some("signing timeout".into()) })
                    );
                    let rec_a = crate::adopt::read(&adopt_dir, UDID_A).unwrap().expect("v0.2.4 A migrated");
                    assert_eq!(rec_a.pid, 1024);
                    assert!(!rec_a.loopback && rec_a.tunnel_address.is_none());
                    assert!(rec_a.executable.is_none() && rec_a.started.is_none() && rec_a.legacy_pid_only);
                    assert_eq!(crate::detached::expect_for(&rec_a), crate::detached::Expect::Legacy);
                }
                "v0_3_2" => {
                    assert_eq!(p.screen_for(Some(UDID_B)), Some(SCREEN_B));
                    assert_eq!(p.last_udid.as_deref(), Some(UDID_B));
                    assert_eq!(p.resign_result, Some(ResignRecord { at: 1_796_551_200, error: None }));
                    let rec_a = crate::adopt::read(&adopt_dir, UDID_A).unwrap().expect("v0.3.2 A migrated");
                    let rec_b = crate::adopt::read(&adopt_dir, UDID_B).unwrap().expect("v0.3.2 B migrated");
                    assert_eq!((rec_a.pid, rec_a.address(), rec_a.legacy_pid_only), (2001, Some(LO), true));
                    assert_eq!((rec_b.pid, rec_b.address(), rec_b.legacy_pid_only), (2002, Some(LO), true));
                    assert_eq!(crate::detached::expect_for(&rec_a), crate::detached::Expect::Legacy);
                    assert_eq!(crate::detached::expect_for(&rec_b), crate::detached::Expect::Legacy);
                }
                "v0_3_8" => {
                    assert_eq!(p.screen_for(Some(UDID_B)), Some(SCREEN_B));
                    assert_eq!(p.last_udid.as_deref(), Some(UDID_B));
                    assert_eq!(p.resign_result, Some(ResignRecord { at: 1_796_551_200, error: None }));
                    assert!(p.wifi_enabled(UDID_A) && p.wifi_enabled(UDID_B));
                    assert!(!p.wifi_is_blocked(UDID_A) && p.wifi_is_blocked(UDID_B));
                    assert_eq!(p.ways_for(Some(UDID_A)), ButtonWays { home_via_xctest: true, lock_via_wda: false });
                    let rec_a = crate::adopt::read(&adopt_dir, UDID_A).unwrap().expect("v0.3.8 A migrated");
                    let rec_b = crate::adopt::read(&adopt_dir, UDID_B).unwrap().expect("v0.3.8 B migrated");
                    assert_eq!((rec_a.pid, rec_a.address(), rec_a.legacy_pid_only), (3001, Some(LO), true));
                    assert_eq!(
                        (rec_b.pid, rec_b.loopback, rec_b.tunnel_address, rec_b.legacy_pid_only),
                        (3002, false, Some("fd35:a1::1".parse().unwrap()), true)
                    );
                    assert_eq!(crate::detached::expect_for(&rec_b), crate::detached::Expect::Legacy);
                }
                _ => unreachable!(),
            }

            // Re-saving after upgrade must emit zero legacy keys.
            p.try_save(&d.cfg.state_file()).unwrap();
            let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(d.cfg.state_file()).unwrap()).unwrap();
            assert_no_legacy_state_keys(&saved, &format!("{tag} resaved state.json"));
        }
    }
}

/// End-to-end chain: legacy `v0.1.3` `screen_udid` (with `selected_udid: null`) migrates to `last_udid`, and
/// `Daemon::round_target_at` in automatic mode resumes that device instead of picking index 0 from `connected`.
#[tokio::test]
async fn legacy_screen_udid_migrates_to_last_udid_and_resumes_automatic_claim() {
    const UDID_A: &str = "00008130-00000000000000AA";
    const UDID_B: &str = "00008020-00000000000000BB";
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("state.json"), include_str!("../../testdata/legacy_state_v0_1_3.json")).unwrap();

    let d = TestDaemon::from_parts(Daemon::new(Config::for_test(dir.path())), dir);
    let mut g = d.inner.lock().await;
    assert_eq!(g.persisted.selected_udid, None);
    assert_eq!(g.persisted.last_udid.as_deref(), Some(UDID_A));

    // Place device B first and device A second so automatic mode picks A only via `last_udid` resume.
    g.conn.connected = vec![
        ictl_device::Endpoint {
            udid: UDID_B.into(),
            device_id: 1,
            link: ictl_device::Link::Usb,
            network_address: None,
        },
        ictl_device::Endpoint {
            udid: UDID_A.into(),
            device_id: 2,
            link: ictl_device::Link::Usb,
            network_address: None,
        },
    ];
    for (u, name) in [(UDID_B, "iPad"), (UDID_A, "iPhone")] {
        g.conn.infos.entry(u.into()).or_default().value = Some(ictl_protocol::DeviceInfo {
            udid: u.into(),
            name: name.into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.2.1".into(),
        });
    }

    match d.round_target_at(&mut g, Instant::now()).await {
        crate::claim::Round::Device(ep) => {
            assert_eq!(ep.udid, UDID_A, "automatic mode must resume device A via migrated last_udid");
        }
        crate::claim::Round::Held => panic!("expected Round::Device({UDID_A}), got Round::Held"),
        crate::claim::Round::Waiting => panic!("expected Round::Device({UDID_A}), got Round::Waiting"),
        crate::claim::Round::Offline => panic!("expected Round::Device({UDID_A}), got Round::Offline"),
    }
    drop(g);
}

/// Full failure-retention chain:
/// 1) When eager migration fails, failed entries stay in memory and `save` writes each back ONLY under the single
///    legacy key it originated from (exact original shape, never duplicated across multiple legacy keys).
/// 2) When all entries fail at startup, the daemon does not touch `state.json` on disk until an explicit save.
/// 3) On restart after the write failure is resolved, migration succeeds with original bindings preserved and the
///    subsequent save writes zero legacy keys.
#[cfg(unix)]
#[tokio::test]
async fn eager_migration_failure_retains_original_legacy_key_across_save_and_retries_on_restart() {
    use std::os::unix::fs::PermissionsExt;

    const UDID_A: &str = "00008130-00000000000000AA";
    const UDID_B: &str = "00008020-00000000000000BB";

    // Case 1: v0.3.8 total failure -> save writes A only to loopback_wdas and B only to tunnel_wdas -> restart succeeds.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let raw = include_str!("../../testdata/legacy_state_v0_3_8.json");
        std::fs::write(dir.join("state.json"), raw).unwrap();
        // Block `wda-adopt` with a plain file so every migration write fails.
        std::fs::write(dir.join("wda-adopt"), b"not a directory").unwrap();

        let d1 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
        // All entries failed -> startup must NOT have touched state.json on disk.
        assert_eq!(std::fs::read_to_string(dir.join("state.json")).unwrap(), raw);

        // An unrelated save during runtime must preserve the failed entries under their single original keys.
        {
            let mut g = d1.inner.lock().await;
            g.persisted.record_screen(UDID_A, ictl_protocol::ScreenSize { width: 431.0, height: 932.0 });
            g.persisted.try_save(&d1.cfg.state_file()).unwrap();
        }
        let mid: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        // Never duplicate across detached_wda / detached_wdas or emit screen/screen_udid/last_resign.
        for absent in ["screen", "screen_udid", "last_resign", "detached_wda", "detached_wdas"] {
            assert!(mid.get(absent).is_none(), "key `{absent}` must not appear on failure save: {mid}");
        }
        assert_eq!(mid["loopback_wdas"], serde_json::json!({ UDID_A: 3001 }));
        assert_eq!(mid["tunnel_wdas"], serde_json::json!({ UDID_B: [3002, "fd35:a1::1"] }));
        drop(d1);

        // Remove blocker and restart -> migration retries, succeeds, and cleans state.json immediately.
        std::fs::remove_file(dir.join("wda-adopt")).unwrap();
        let d2 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
        let rec_a = crate::adopt::read(&d2.cfg.adopt_dir(), UDID_A).unwrap().expect("A retried");
        let rec_b = crate::adopt::read(&d2.cfg.adopt_dir(), UDID_B).unwrap().expect("B retried");
        assert_eq!((rec_a.pid, rec_a.address(), rec_a.legacy_pid_only), (3001, Some(LO), true));
        assert_eq!(
            (rec_b.pid, rec_b.loopback, rec_b.tunnel_address, rec_b.legacy_pid_only),
            (3002, false, Some("fd35:a1::1".parse().unwrap()), true)
        );
        let after_restart: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert_no_legacy_state_keys(&after_restart, "after retry succeeded");
        // Another save stays completely clean.
        d2.inner.lock().await.persisted.try_save(&d2.cfg.state_file()).unwrap();
        let after_save: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert_no_legacy_state_keys(&after_save, "subsequent save after retry");
    }

    // Case 2: v0.2.4 singular detached_wda failure -> save keeps only `detached_wda` -> restart succeeds.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("state.json"), include_str!("../../testdata/legacy_state_v0_2_4.json")).unwrap();
        std::fs::write(dir.join("wda-adopt"), b"not a directory").unwrap();

        let d1 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
        d1.inner.lock().await.persisted.try_save(&d1.cfg.state_file()).unwrap();
        let mid: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert_eq!(mid["detached_wda"], serde_json::json!({ "udid": UDID_A, "pid": 1024 }));
        for absent in ["detached_wdas", "loopback_wdas", "tunnel_wdas", "screen", "screen_udid", "last_resign"] {
            assert!(mid.get(absent).is_none(), "singular detached_wda failure must not emit `{absent}`: {mid}");
        }
        drop(d1);

        std::fs::remove_file(dir.join("wda-adopt")).unwrap();
        let d2 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
        let rec_a = crate::adopt::read(&d2.cfg.adopt_dir(), UDID_A).unwrap().expect("v0.2.4 retried");
        assert_eq!((rec_a.pid, rec_a.address(), rec_a.legacy_pid_only), (1024, None, true));
        let after: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert_no_legacy_state_keys(&after, "v0.2.4 clean after retry");
    }

    // Case 3: partial drain (A already exists in wda-adopt/ so it is skipped; read-only wda-adopt/ makes B fail)
    // -> immediate save drops A's legacy key and retains only B's `tunnel_wdas` entry -> chmod back & restart clears B.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("state.json"), include_str!("../../testdata/legacy_state_v0_3_8.json")).unwrap();
        let adopt_dir = dir.join("wda-adopt");
        crate::adopt::write(
            &adopt_dir,
            UDID_A,
            crate::adopt::Record {
                pid: 9001,
                bundle: "com.example.WebDriverAgentRunner.xctrunner".into(),
                team: Some("TEAM0000AA".into()),
                executable: Some("/app/WebDriverAgentRunner-Runner".into()),
                started: Some("786000000.5".into()),
                loopback: true,
                tunnel_address: None,
                owner_id: "inst-other".into(),
                generation: 0,
                cleanup_pending: false,
                legacy_pid_only: false,
            },
        )
        .unwrap();
        std::fs::set_permissions(&adopt_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let d1 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
        let mid: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert!(mid.get("loopback_wdas").is_none(), "drained device A must be cleared: {mid}");
        assert_eq!(mid["tunnel_wdas"], serde_json::json!({ UDID_B: [3002, "fd35:a1::1"] }));
        drop(d1);

        std::fs::set_permissions(&adopt_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _d2 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
        assert_eq!(crate::adopt::read(&adopt_dir, UDID_A).unwrap().unwrap().pid, 9001);
        let rec_b = crate::adopt::read(&adopt_dir, UDID_B).unwrap().expect("B migrated after chmod");
        assert_eq!(
            (rec_b.pid, rec_b.tunnel_address, rec_b.legacy_pid_only),
            (3002, Some("fd35:a1::1".parse().unwrap()), true)
        );
        let final_state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert_no_legacy_state_keys(&final_state, "partial drain clean after retry");
    }
}

/// Multi-instance safety (B12): an existing newer `wda-adopt/<UDID>.json` written by another instance (or earlier run)
/// must never be overwritten by eager migration from an older `state.json`, and `state.json` is still cleaned.
#[tokio::test]
async fn eager_migration_does_not_overwrite_newer_wda_adopt_record() {
    const UDID_A: &str = "00008130-00000000000000AA";
    const UDID_B: &str = "00008020-00000000000000BB";
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("state.json"), include_str!("../../testdata/legacy_state_v0_3_8.json")).unwrap();

    let adopt_dir = dir.path().join("wda-adopt");
    let newer_a = crate::adopt::write(
        &adopt_dir,
        UDID_A,
        crate::adopt::Record {
            pid: 9999,
            bundle: "com.example.WebDriverAgentRunner.xctrunner".into(),
            team: Some("TEAM0000AA".into()),
            executable: Some("/private/var/containers/Bundle/Application/X/WebDriverAgentRunner-Runner.app/R".into()),
            started: Some("786000000.500000".into()),
            loopback: true,
            tunnel_address: None,
            owner_id: "inst-peer".into(),
            generation: 0,
            cleanup_pending: false,
            legacy_pid_only: false,
        },
    )
    .unwrap();

    let d = TestDaemon::from_parts(Daemon::new(Config::for_test(dir.path())), dir);
    // Device A's newer record is untouched (exact equality including generation and legacy_pid_only = false).
    assert_eq!(crate::adopt::read(&adopt_dir, UDID_A).unwrap(), Some(newer_a));
    // Device B (absent before) was migrated cleanly.
    let rec_b = crate::adopt::read(&adopt_dir, UDID_B).unwrap().expect("absent B migrated");
    assert_eq!(
        (rec_b.pid, rec_b.tunnel_address, rec_b.legacy_pid_only),
        (3002, Some("fd35:a1::1".parse().unwrap()), true)
    );

    // state.json was cleaned immediately because both entries drained.
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(d.path().join("state.json")).unwrap()).unwrap();
    assert_no_legacy_state_keys(&saved, "after no-clobber migration");
}

/// Immediate post-migration cleanup (B16): once startup migrates legacy WDA records and cleans `state.json`,
/// stopping and removing device A's `wda-adopt/A.json` (without any further `state.json` writes) must NOT cause
/// device A's stopped legacy PID to resurrect on the next daemon restart.
#[tokio::test]
async fn migrated_legacy_wda_stopped_and_removed_does_not_resurrect_on_restart() {
    const UDID_A: &str = "00008130-00000000000000AA";
    const UDID_B: &str = "00008020-00000000000000BB";
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("state.json"), include_str!("../../testdata/legacy_state_v0_3_2.json")).unwrap();

    // 1. First start migrates A and B and immediately saves clean state.json.
    let d1 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
    assert!(crate::adopt::read(&d1.cfg.adopt_dir(), UDID_A).unwrap().is_some());
    assert!(crate::adopt::read(&d1.cfg.adopt_dir(), UDID_B).unwrap().is_some());
    // 2. Simulate stopping A (e.g. native_online -> detached_stopped) and removing wda-adopt/A.json without saving state.json.
    crate::adopt::remove(&d1.cfg.adopt_dir(), UDID_A).unwrap();
    assert!(crate::adopt::read(&d1.cfg.adopt_dir(), UDID_A).unwrap().is_none());
    drop(d1);

    // 3. Restart daemon -> A must stay gone (not re-migrated from stale state.json), while B stays in wda-adopt/.
    let d2 = ShutdownGuard::new(Daemon::new(Config::for_test(dir)));
    assert_eq!(
        crate::adopt::read(&d2.cfg.adopt_dir(), UDID_A).unwrap(),
        None,
        "stopped legacy WDA for A must not resurrect from state.json on restart"
    );
    let rec_b = crate::adopt::read(&d2.cfg.adopt_dir(), UDID_B).unwrap().expect("B stays recorded");
    assert_eq!((rec_b.pid, rec_b.legacy_pid_only), (2002, true));
}

/// Case-insensitive dedup on load (M6): if `state.json` already has device A under a lowercase key in `screens`
/// with size X, and legacy `screen` + `screen_udid` carry uppercase A with size Y, loading must keep the single
/// existing entry with size X, and saving must not emit a second key differing only by case.
#[test]
fn legacy_screen_migration_preserves_existing_case_insensitive_screens_entry() {
    const LOWER_A: &str = "00008130-00000000000000aa";
    const UPPER_A: &str = "00008130-00000000000000AA";
    const SIZE_X: ictl_protocol::ScreenSize = ictl_protocol::ScreenSize { width: 430.0, height: 932.0 };
    const SIZE_Y: ictl_protocol::ScreenSize = ictl_protocol::ScreenSize { width: 100.0, height: 200.0 };

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let state_path = dir.join("state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "screens": {
                LOWER_A: { "width": SIZE_X.width, "height": SIZE_X.height }
            },
            "screen_udid": UPPER_A,
            "screen": { "width": SIZE_Y.width, "height": SIZE_Y.height }
        }))
        .unwrap(),
    )
    .unwrap();

    let p = Persisted::load_checked(&state_path).unwrap();
    assert_eq!(p.screens.len(), 1, "must not duplicate key differing only by case: {:?}", p.screens);
    assert_eq!(p.screens.get(LOWER_A), Some(&SIZE_X));
    assert!(!p.screens.contains_key(UPPER_A));
    assert_eq!(p.screen_for(Some(LOWER_A)), Some(SIZE_X));
    assert_eq!(p.screen_for(Some(UPPER_A)), Some(SIZE_X));

    p.try_save(&state_path).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert_no_legacy_state_keys(&saved, "after case-insensitive screen dedup save");
    let screens = saved["screens"].as_object().expect("screens object");
    assert_eq!(screens.len(), 1, "saved state.json must contain only one key for device A: {saved}");
    assert_eq!(screens.get(LOWER_A), Some(&serde_json::json!({ "width": SIZE_X.width, "height": SIZE_X.height })));
    assert!(!screens.contains_key(UPPER_A));
}

/// Named instances (M7): loading a `state.json` that happens to contain legacy `detached_wdas` and running
/// `migrate_legacy_detached_wdas(..., is_default_instance = false)` must neither create/write `adopt_dir` nor
/// write any `detached_*` legacy keys back when `try_save` runs.
#[test]
fn named_instance_drops_legacy_detached_wdas_without_touching_adopt_dir_or_saving_legacy_keys() {
    const UDID_A: &str = "00008130-00000000000000AA";
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let state_path = dir.join("state.json");
    let adopt_dir = dir.join("wda-adopt");
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "team_id": "TEAM0000AA",
            "detached_wdas": { UDID_A: 2048 },
            "loopback_wdas": { UDID_A: 2048 }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut p = Persisted::load_checked(&state_path).unwrap();
    let summary = p.migrate_legacy_detached_wdas(&adopt_dir, "inst-named", false);
    assert_eq!(summary, crate::core::persist::LegacyWdaMigration::default());
    assert!(!adopt_dir.exists(), "named instance must not create or write adopt_dir");

    p.try_save(&state_path).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert_no_legacy_state_keys(&saved, "named instance save after dropping legacy detached_wdas");
    assert_eq!(saved["team_id"], "TEAM0000AA");
}

fn connect(g: &mut Inner, udid: &str, name: &str) {
    g.conn.connected.push(Endpoint {
        udid: udid.into(),
        device_id: g.conn.connected.len() as u32 + 1,
        link: Link::Usb,
        network_address: None,
    });
    g.conn.infos.entry(udid.into()).or_default().value =
        Some(ictl_device::DeviceInfo { udid: udid.into(), name: name.into(), ..Default::default() });
}

/// unlock-reset never waits behind what holds the device (it may be entering a passcode whose wrong entry it would
/// clear), and an AI task can't send it
#[tokio::test]
async fn unlock_reset_is_refused_while_busy_and_to_tasks() {
    use ictl_l10n::Lang;
    const A: &str = "00008130-00AA00AA00AA00AA";
    let d = test_daemon("unlock-reset-busy");
    connect(&mut *d.inner.lock().await, A, "phone");
    let req = || Request::UnlockResetDevice { udid: Some(A.into()) };
    let refused = |r: &Response| matches!(r, Response::Error { .. });
    let held = d.inner.lock().await;
    let r = tokio::time::timeout(Duration::from_secs(2), d.handle(req(), Instant::now(), CallCtx::default()))
        .await
        .expect("answered at once, not queued");
    assert!(refused(&r), "{r:?}");
    drop(held);
    let r = d.handle(req(), Instant::now(), CallCtx::default()).await;
    assert!(!refused(&r), "{r:?}");
    // what older clients send means the controlled device: with none, there is nothing to re-enable
    let old = ictl_l10n::scope(Lang::En, d.handle(Request::UnlockReset, Instant::now(), CallCtx::default())).await;
    assert!(matches!(&old, Response::Error { message, .. } if message.contains("--device")), "{old:?}");
    let task = CallCtx { task: Some("some-task-token".into()), ..Default::default() };
    assert!(refused(&d.handle(req(), Instant::now(), task).await));
}

/// unlock-reset --device takes the UDID of a device connected now, in either case: never a name (which may be
/// another device's by now), nor a device that isn't there; the caller's expected device is checked against the one
/// re-enabled
#[tokio::test]
async fn unlock_reset_takes_a_connected_udid_only() {
    const A: &str = "00008130-00AA00AA00AA00AA";
    const B: &str = "00008020-00BB00BB00BB00BB";
    let d = test_daemon("unlock-reset-udid");
    // an older version's flag: every device disabled until reset one by one
    std::fs::create_dir_all(d.cfg.logs()).unwrap();
    std::fs::write(d.cfg.unlock_disabled_flag(), "1700000000 x\n").unwrap();
    d.cfg.unlock_disabled().migrate().unwrap();
    d.cfg.write_passcode(A, "1111").unwrap();
    d.cfg.write_passcode(B, "2222").unwrap();
    let mut g = d.inner.lock().await;
    assert!(d.unlock_reset(&g, Some(B), None).is_err(), "not connected");
    connect(&mut g, B, "iPad");
    assert!(d.unlock_reset(&g, Some("iPad"), None).is_err(), "a name, even one that matches now");
    assert!(d.unlock_cfg(Some(B)).disabled_by_failure());
    d.unlock_reset(&g, Some(&B.to_lowercase()), None).unwrap();
    assert!(!d.unlock_cfg(Some(B)).disabled_by_failure() && d.unlock_cfg(Some(A)).disabled_by_failure());
    connect(&mut g, A, "phone");
    drop(g);
    let wrong = CallCtx { expect_udid: Some(B.into()), ..Default::default() };
    let r = d.handle(Request::UnlockResetDevice { udid: Some(A.into()) }, Instant::now(), wrong).await;
    assert!(matches!(r, Response::Error { .. }), "{r:?}");
    assert!(d.unlock_cfg(Some(A)).disabled_by_failure(), "the expected device didn't match: nothing re-enabled");
    let right = CallCtx { expect_udid: Some(A.into()), ..Default::default() };
    let r = d.handle(Request::UnlockResetDevice { udid: Some(A.into()) }, Instant::now(), right).await;
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    assert!(!d.unlock_cfg(Some(A)).disabled_by_failure());
}

#[tokio::test]
async fn pure_usb_status_and_empty_device_list_keep_usb_text() {
    use ictl_l10n::{Lang, scope, with_lang};
    scope(Lang::Zh, async {
        let d = test_daemon("pure-usb-d10");
        let mut g = d.inner.lock().await;

        // Empty device list without Wi-Fi grants keeps the original USB wording.
        assert_eq!(d.list_devices_text(&g, false), "USB 上没有接着设备");
        assert_eq!(with_lang(Lang::En, || d.list_devices_text(&g, false)), "No device connected over USB");
        g.persisted.selected_udid = Some("AAA".into());
        assert_eq!(d.list_devices_text(&g, false), "USB 上没有接着设备(选定的是 AAA)");
        g.persisted.selected_udid = None;

        // Pure USB status omits the redundant ` · USB` link suffix.
        let usb = Endpoint { udid: "A".into(), device_id: 1, link: Link::Usb, network_address: None };
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
        g.conn.connected = vec![usb];
        g.conn.links.insert("A".into(), vec![Link::Usb]);
        g.conn.info = Some(DeviceInfo { udid: "A".into(), product_version: "27.0".into(), ..Default::default() });
        let (text, _) = d.status(&mut g).await;
        assert!(!text.contains(" · USB"), "pure USB status must stay unchanged: {text}");

        // Once Wi-Fi is also available, status reports the dual link.
        g.conn.links.insert("A".into(), vec![Link::Usb, Link::Wifi]);
        let (dual, _) = d.status(&mut g).await;
        assert!(dual.contains(" · USB（Wi-Fi 也可用）"), "{dual}");
    })
    .await;
}

#[tokio::test]
async fn invalidated_usb_route_rejects_requests_without_expect_endpoint_and_hides_endpoint_id() {
    let d = test_daemon("invalid-usb-route");
    let mut g = d.inner.lock().await;
    let usb = Endpoint { udid: "A".into(), device_id: 1, link: Link::Usb, network_address: None };
    g.conn.set_device_for_test(Some(Device::from_endpoint(&usb)));
    g.conn.usb_mux_generation = 1;
    d.mux_session.send_replace(1);
    d.publish(&g);
    assert!(d.snap.borrow().endpoint_id.is_some());
    assert!(d.route_valid(&g).is_ok());

    // Simulate a usbmuxd restart bumping mux_session before supervision reattaches.
    d.mux_session.send_replace(2);
    assert!(d.usb_route_invalidated(&g));
    assert!(d.route_valid(&g).is_err());
    d.publish(&g);
    assert!(d.snap.borrow().endpoint_id.is_none(), "invalidated USB route must not publish an endpoint_id");
    let current_gen = d.gate.generation();
    assert!(d.check_attachment(&Request::Tap { x: 1.0, y: 1.0, count: 1 }, &g, current_gen, None).is_err());
    assert!(d.check_attachment(&Request::InstallApp { path: "/tmp/app.ipa".into() }, &g, current_gen, None).is_err());
    assert!(d.check_attachment(&Request::WebTargets, &g, current_gen, None).is_err());
    // Metadata-only requests still work without dialing the invalidated USB handle.
    assert!(d.check_attachment(&Request::ListDevices { links: false }, &g, current_gen, None).is_ok());
}

/// Q2 (PR-4): inside any task (`Admission::Actor`), `UninstallApp` ALWAYS asks for human confirmation whether or not
/// the task has an `--app` scope (even when the target app is whitelisted); meanwhile non-task `UninstallApp` calls
/// and unscoped-task `InstallApp` calls keep their existing behavior without extra daemon confirmation prompts.
#[tokio::test]
async fn uninstall_app_requires_confirmation_in_any_task_while_non_task_and_unscoped_install_unchanged() {
    use crate::protocol::{Delivery, FailureStage};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let install_hook = |d: &Arc<Daemon>| {
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                release.notify_one();
                *d.test_uninstall_resolve.lock().unwrap() =
                    Some(UninstallResolveHook { entered, release, bundle_id: "com.example.demo".into() });
            };

            // 1. Positive (unscoped task): UninstallApp enters `waiting`, refusal blocks device with NotSent,
            //    and approval submits the uninstall to the device.
            {
                let (d, ops, _ipa) = simulated_phone_daemon("q2-unscoped-uninstall");
                install_hook(&d);
                let (task, token) =
                    d.tasks.open("无范围卸载测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();

                // 1a. Rejected by human -> NotSent / Preflight, device untouched.
                let d2 = d.clone();
                let tok2 = token.clone();
                let req_task = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(tok2), ..Default::default() };
                    d2.handle(Request::UninstallApp { app: "Demo".into() }, Instant::now(), ctx).await
                });
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                let probe_req = Request::UninstallApp { app: "Demo".into() };
                assert!(matches!(resp, Response::Error { .. }), "rejected uninstall must error: {resp:?}");
                assert_eq!(resp.delivery(&probe_req), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                assert!(ops.lock().unwrap().is_empty(), "rejected uninstall must not touch device");
                assert_eq!(task_state_of(&d, task.id()), "running");

                // 1b. Approved by human -> proceeds to uninstall.
                let d2 = d.clone();
                let req_task = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(Request::UninstallApp { app: "Demo".into() }, Instant::now(), ctx).await
                });
                answer_pending_confirm(&d, task.id(), true).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Text { .. }), "approved uninstall must succeed: {resp:?}");
                assert_eq!(*ops.lock().unwrap(), vec!["uninstall:com.example.demo"]);
            }

            // 2. Positive (scoped task): UninstallApp still asks even when the target app IS in `--app` scope.
            {
                let (d, ops, _ipa) = simulated_phone_daemon("q2-scoped-uninstall");
                install_hook(&d);
                let (task, token) = d
                    .tasks
                    .open("范围任务卸载测试", "test", Some("SIM-PHONE"), vec!["com.example.demo".into()], None)
                    .unwrap();
                let d2 = d.clone();
                let req_task = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(Request::UninstallApp { app: "com.example.demo".into() }, Instant::now(), ctx).await
                });
                answer_pending_confirm(&d, task.id(), true).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Text { .. }), "scoped approved uninstall must succeed: {resp:?}");
                assert_eq!(*ops.lock().unwrap(), vec!["uninstall:com.example.demo"]);
            }

            // 3. Negative (non-task call): UninstallApp runs directly without any task confirmation gate.
            {
                let (d, ops, _ipa) = simulated_phone_daemon("q2-non-task-uninstall");
                install_hook(&d);
                let resp = tokio::time::timeout(
                    Duration::from_secs(2),
                    d.handle(Request::UninstallApp { app: "Demo".into() }, Instant::now(), CallCtx::default()),
                )
                .await
                .expect("non-task uninstall must not block waiting for confirmation");
                assert!(matches!(resp, Response::Text { .. }), "non-task uninstall failed: {resp:?}");
                assert_eq!(*ops.lock().unwrap(), vec!["uninstall:com.example.demo"]);
            }

            // 4. Negative (InstallApp): unscoped task does NOT prompt; scoped task STILL prompts.
            {
                let (d, ops, ipa) = simulated_phone_daemon("q2-unscoped-install");
                let (task, token) =
                    d.tasks.open("无范围安装测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let _ = task;
                let resp = tokio::time::timeout(
                    Duration::from_secs(2),
                    d.handle(
                        Request::InstallApp { path: ipa.clone() },
                        Instant::now(),
                        CallCtx { task: Some(token), ..Default::default() },
                    ),
                )
                .await
                .expect("unscoped task InstallApp must not block waiting for confirmation");
                assert!(matches!(resp, Response::Text { .. }), "unscoped install failed: {resp:?}");
                assert_eq!(ops.lock().unwrap().len(), 1);

                let (d, ops, ipa) = simulated_phone_daemon("q2-scoped-install");
                let (task, token) = d
                    .tasks
                    .open("范围安装测试", "test", Some("SIM-PHONE"), vec!["com.apple.Preferences".into()], None)
                    .unwrap();
                let d2 = d.clone();
                let req_task = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(Request::InstallApp { path: ipa }, Instant::now(), ctx).await
                });
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), req_task).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Error { .. }), "rejected scoped install must error: {resp:?}");
                assert!(ops.lock().unwrap().is_empty(), "rejected scoped install must not touch device");
            }
        })
        .await;
}

#[tokio::test]
async fn brief_wifi_dropout_preserves_same_lease_for_app_cache_invalidation_while_rejecting_stale_actions() {
    let d = test_daemon("wifi-dropout-app-cache");
    let mut g = d.inner.lock().await;
    let wifi = Endpoint { udid: "A".into(), device_id: 9, link: Link::Wifi, network_address: None };
    let crate::lease::Claim::Got(lease) = crate::lease::try_claim(&d.cfg.devices_dir(), "A", d.holder(&g)).unwrap()
    else {
        panic!("expected lease");
    };
    d.took(&mut g, lease);
    g.conn.set_device_for_test(Some(Device::from_endpoint(&wifi)));
    g.dev.insert_apps(
        false,
        vec![AppInfo {
            bundle_id: "com.example.old".into(),
            name: "Old".into(),
            executable: String::new(),
            path: String::new(),
            schemes: Vec::new(),
            hidden: false,
        }],
    );
    let cd_now = Instant::now();
    assert!(g.dev.try_refresh_apps(cd_now), "first refresh starts cooldown");
    assert!(!g.dev.try_refresh_apps(cd_now + Duration::from_secs(1)), "cooldown blocks immediate repeat");
    g.dev.insert_apps(
        false,
        vec![AppInfo {
            bundle_id: "com.example.old".into(),
            name: "Old".into(),
            executable: String::new(),
            path: String::new(),
            schemes: Vec::new(),
            hidden: false,
        }],
    );

    let old_endpoint = d.endpoint_id();
    let pass = d.gate.admit(Some(crate::admission::Long::Install)).unwrap();
    assert!(pass.current() && pass.same_lease());

    // Brief Wi-Fi advertisement dropout advances the attachment generation without ending the lease.
    d.connection_changed(&mut g, "A");
    assert_ne!(d.endpoint_id(), old_endpoint);
    assert!(d.check_endpoint(&g, Some(&old_endpoint)).is_err(), "stale endpoint_id must still be rejected");
    assert!(!pass.current(), "attachment generation moved on");
    assert!(pass.same_lease(), "lease stayed the same across brief Wi-Fi dropout");

    // In-flight install/uninstall completion still clears cached apps and refresh cooldown for the same device.
    if pass.same_lease() && g.conn.device().is_some_and(|dev| dev.udid.eq_ignore_ascii_case("A")) {
        g.dev.invalidate_apps();
    }
    assert!(!g.dev.has_cached_apps(), "app cache must be invalidated when install finishes during brief Wi-Fi dropout");
    assert!(
        g.dev.try_refresh_apps(cd_now + Duration::from_secs(2)),
        "refresh cooldown must be cleared alongside cached apps by invalidate_apps"
    );

    // Releasing the lease ends same_lease as well.
    drop(pass);
    let pass2 = d.gate.admit(Some(crate::admission::Long::Install)).unwrap();
    d.let_go(&mut g).await;
    assert!(!pass2.same_lease(), "letting go of the lease invalidates same_lease");
}

#[test]
fn registry_scan_caches_steady_state_and_detects_rapid_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_test(dir.path());
    cfg.registry = dir.path().join("instances");
    let d = TestDaemon::from_parts(Daemon::new(cfg), dir);

    // Missing registry directory returns empty scan cleanly.
    assert!(!d.registry.cached_scan(&d.cfg.registry_dir()).unwrap().any());

    // Creating directory + writing a pending file within the same coarse OS tick must be seen immediately.
    std::fs::create_dir_all(&d.cfg.registry).unwrap();
    assert!(!d.registry.cached_scan(&d.cfg.registry_dir()).unwrap().any());
    let p = crate::instance::Pending {
        name: "ipad".into(),
        udid: "00008130-00000000000000AA".into(),
        port: 8203,
        started: 1,
    };
    let pending_path = d.cfg.registry.join("ipad.pending");
    std::fs::write(&pending_path, serde_json::to_vec(&p).unwrap()).unwrap();
    let scan = d.registry.cached_scan(&d.cfg.registry_dir()).unwrap();
    assert_eq!(scan.reserved_by("00008130-00000000000000AA"), Some("ipad"));

    // After aging past the racy window, steady-state lookup hits the cache and returns the same data.
    std::thread::sleep(Duration::from_millis(60));
    let scan2 = d.registry.cached_scan(&d.cfg.registry_dir()).unwrap();
    assert_eq!(scan2.reserved_by("00008130-00000000000000AA"), Some("ipad"));
    let scan3 = d.registry.cached_scan(&d.cfg.registry_dir()).unwrap();
    assert_eq!(scan3.reserved_by("00008130-00000000000000AA"), Some("ipad"));

    // Removing the file updates dir mtime/ctime and invalidates the cache immediately.
    std::fs::remove_file(&pending_path).unwrap();
    assert!(!d.registry.cached_scan(&d.cfg.registry_dir()).unwrap().any());
}

async fn daemon_with_ready_device(name: &str, udid: &str) -> TestDaemon {
    let d = test_daemon(name);
    let mut g = d.inner.lock().await;
    let ep = Endpoint { udid: udid.into(), device_id: 1, link: Link::Usb, network_address: None };
    g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
    g.conn.connected = vec![ep];
    g.conn.info = Some(DeviceInfo { udid: udid.into(), name: "TestPhone".into(), ..Default::default() });
    g.conn.state = DeviceState::Ready;
    drop(g);
    d
}

fn sample_web_apps_and_pages(
    host_bundle: &str,
    host_name: &str,
    app_id: &str,
    page_id: u64,
    title: &str,
    url: &str,
) -> (Vec<ictl_webinspector::App>, Vec<ictl_webinspector::Page>) {
    let apps = vec![
        ictl_webinspector::App {
            id: "PID:640".into(),
            name: host_name.into(),
            bundle_id: host_bundle.into(),
            host: None,
            active: true,
        },
        ictl_webinspector::App {
            id: app_id.into(),
            name: "WebContent".into(),
            bundle_id: "com.apple.WebKit.WebContent".into(),
            host: Some("PID:640".into()),
            active: true,
        },
    ];
    let pages = vec![ictl_webinspector::Page {
        app_id: app_id.into(),
        id: page_id,
        kind: "WebPage".into(),
        title: title.into(),
        url: url.into(),
        in_use: false,
    }];
    (apps, pages)
}

async fn recv_confirm_event(sub: &mut ictl_tasks::Subscription) -> crate::protocol::TaskEvent {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match tokio::time::timeout(Duration::from_millis(200), sub.rx.recv()).await {
            Ok(Ok((_, ev))) if ev.event == "confirm" => return ev,
            Ok(Ok(_)) => {}
            _ => assert!(Instant::now() < deadline, "WebEval never entered confirmation"),
        }
    }
}

fn assert_preflight_not_sent(resp: &Response) {
    match resp {
        Response::Error { failure: Some(f), .. } => {
            assert_eq!(f.delivery, Delivery::NotSent, "expected Delivery::NotSent, got {resp:?}");
            assert_eq!(f.stage, FailureStage::Preflight, "expected FailureStage::Preflight, got {resp:?}");
        }
        other => panic!("expected preflight NotSent error, got {other:?}"),
    }
}

/// A successful WebEval can move controls without changing apps; a cached element tree must not survive it.
#[tokio::test]
async fn successful_web_eval_invalidates_cached_element_tree() {
    const UDID: &str = "00008130-00WEB00000000002";
    let d = daemon_with_ready_device("web-eval-invalidates-ui-cache", UDID).await;
    {
        let mut g = d.inner.lock().await;
        g.cache.elements = Some((Instant::now(), ictl_ui::Tree::default()));
    }
    *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
        list_pages: Arc::new(|| {
            Ok(sample_web_apps_and_pages(
                "com.apple.mobilesafari",
                "Safari",
                "PID:812",
                1,
                "Home",
                "https://example.test",
            ))
        }),
        evaluate: Arc::new(|_, _, _| Ok(ictl_webinspector::Eval::Value(Some(serde_json::json!("changed"))))),
    });

    let response = d
        .handle(
            Request::WebEval {
                target: "PID:812/1".into(),
                expression: "document.body.append('x')".into(),
                timeout_ms: 5000,
            },
            Instant::now(),
            CallCtx::default(),
        )
        .await;
    assert!(matches!(response, Response::Text { .. }), "{response:?}");
    assert!(d.inner.lock().await.cache.elements.is_none(), "the prior page's coordinates must be discarded");
}

/// B1-1 & D31: while a scoped `WebEval` waits for interactive user confirmation (single prompt folding the out-of-scope
/// notice), `self.web`, `self.inner`, and the admission pass must all be released so device switching/handoff drains
/// cleanly; once approved and evaluated, the response carries `device` and the out-of-scope app is NOT added to scope.
#[tokio::test]
async fn web_eval_releases_admission_pass_while_waiting_for_scope_approval_and_tags_device() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(ictl_l10n::scope(ictl_l10n::Lang::Zh, async {
            const UDID: &str = "00008130-00WEB00000000001";
            let d = daemon_with_ready_device("web-eval-pass-release", UDID).await;
            let (task, token) =
                d.tasks.open("web scope check", "test", Some(UDID), vec!["com.example.allowed".into()], None).unwrap();
            let task_id = task.id().to_owned();
            let mut sub = task.subscribe().await;

            let eval_calls = Arc::new(AtomicUsize::new(0));
            let eval_calls_hook = eval_calls.clone();
            *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
                list_pages: Arc::new(|| {
                    Ok(sample_web_apps_and_pages(
                        "com.apple.mobilesafari",
                        "Safari",
                        "PID:812",
                        1,
                        "Checkout",
                        "https://shop.example/pay",
                    ))
                }),
                evaluate: Arc::new(move |page, expr, _timeout| {
                    assert_eq!(page.app_id, "PID:812");
                    assert_eq!(page.id, 1);
                    assert_eq!(expr, "21 * 2");
                    eval_calls_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(ictl_webinspector::Eval::Value(Some(serde_json::json!(42))))
                }),
            });

            let d_eval = d.clone();
            let tok_eval = token.clone();
            let eval_task = tokio::task::spawn_local(ictl_l10n::scope(ictl_l10n::Lang::Zh, async move {
                let req =
                    Request::WebEval { target: "PID:812/1".into(), expression: "21 * 2".into(), timeout_ms: 5000 };
                let ctx = CallCtx { task: Some(tok_eval), ..Default::default() };
                d_eval.handle(req, Instant::now(), ctx).await
            }));

            // Wait until the task actually enters `confirm` waiting on user approval.
            let confirm_ev = recv_confirm_event(&mut sub).await;
            let action = confirm_ev.data["action"].as_str().unwrap_or_default();
            let detail = confirm_ev.data["detail"].as_str().unwrap_or_default();
            assert!(
                action.contains("任务范围以外") && action.contains("com.apple.mobilesafari"),
                "scoped out-of-scope action must say out-of-scope + app: {action}"
            );
            assert!(
                detail.contains("com.example.allowed")
                    && detail.contains("Checkout")
                    && detail.contains("https://shop.example/pay")
                    && detail.contains("21 * 2"),
                "single prompt detail must show scope, page title/URL, and expression: {detail}"
            );
            assert_eq!(eval_calls.load(Ordering::SeqCst), 0, "evaluate must not run before confirmation");

            // All locks (`self.web`, `self.inner`) and the admission pass must be released while waiting.
            assert!(d.web.try_lock().is_ok(), "self.web lock leaked across confirmation");
            assert!(d.inner.try_lock().is_ok(), "self.inner lock leaked across confirmation");
            let guard = d.gate.close_guard().expect("no long work should be active");
            let drained = d.gate.drain(Duration::from_millis(100)).await;
            assert!(drained.is_ok(), "admission pass was leaked across interactive confirmation: {drained:?}");
            drop(guard);

            // Approve ONCE through normal control dispatch: no second scope popup may occur.
            let approve_resp = d
                .handle(
                    Request::TaskControl {
                        id: task_id.clone(),
                        action: "confirm".into(),
                        step: None,
                        approve: true,
                        by: Some("tester".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            assert!(matches!(approve_resp, Response::Text { .. }), "{approve_resp:?}");

            let resp = tokio::time::timeout(Duration::from_secs(2), eval_task).await.unwrap().unwrap();
            match resp {
                Response::Text { text, device, .. } => {
                    assert_eq!(text, "42");
                    let dev = device.expect("WebEval response must carry device metadata");
                    assert_eq!(dev.udid, UDID);
                }
                other => panic!("expected WebEval text response with device, got {other:?}"),
            }
            assert_eq!(eval_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                task.scope(),
                vec!["com.example.allowed".to_owned()],
                "approving one out-of-scope WebEval must not add the app to the task scope whitelist"
            );

            // Even an IN-SCOPE page inside a scoped task still requires confirmation (without out-of-scope wording).
            let eval_calls_in_scope = eval_calls.clone();
            *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
                list_pages: Arc::new(|| {
                    Ok(sample_web_apps_and_pages(
                        "com.example.allowed",
                        "AllowedApp",
                        "PID:900",
                        2,
                        "Home",
                        "capacitor://localhost/home",
                    ))
                }),
                evaluate: Arc::new(move |_, _, _| {
                    eval_calls_in_scope.fetch_add(1, Ordering::SeqCst);
                    Ok(ictl_webinspector::Eval::Value(Some(serde_json::json!("in-scope-ok"))))
                }),
            });
            let d_in = d.clone();
            let in_scope_task = tokio::task::spawn_local(ictl_l10n::scope(ictl_l10n::Lang::En, async move {
                let req = Request::WebEval { target: "PID:900/2".into(), expression: "1 + 1".into(), timeout_ms: 5000 };
                let ctx = CallCtx { task: Some(token), ..Default::default() };
                d_in.handle(req, Instant::now(), ctx).await
            }));
            let in_ev = recv_confirm_event(&mut sub).await;
            let in_action = in_ev.data["action"].as_str().unwrap_or_default();
            let in_detail = in_ev.data["detail"].as_str().unwrap_or_default();
            assert!(
                in_action.contains("com.example.allowed") && !in_action.contains("outside the task's scope"),
                "in-scope action should confirm without out-of-scope wording: {in_action}"
            );
            assert!(
                in_detail.contains("capacitor://localhost/home") && !in_detail.contains("Task scope:"),
                "in-scope detail should show page without out-of-scope line: {in_detail}"
            );
            assert_eq!(eval_calls.load(Ordering::SeqCst), 1);
            let _ = d
                .handle(
                    Request::TaskControl {
                        id: task_id,
                        action: "confirm".into(),
                        step: None,
                        approve: true,
                        by: Some("tester".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            let in_resp = tokio::time::timeout(Duration::from_secs(2), in_scope_task).await.unwrap().unwrap();
            assert!(matches!(in_resp, Response::Text { ref text, .. } if text == "\"in-scope-ok\""), "{in_resp:?}");
            assert_eq!(eval_calls.load(Ordering::SeqCst), 2);
        }))
        .await;
}

/// D31 (PR-1C): unscoped AI tasks must still confirm every `WebEval` before calling `WebInspector::evaluate`,
/// returning `Delivery::NotSent` + `FailureStage::Preflight` (and marking the step `rejected`) when declined,
/// executing once when approved, and prompting again on subsequent calls.
#[tokio::test]
async fn unscoped_task_web_eval_requires_confirmation_and_respects_rejection_and_approval() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(ictl_l10n::scope(ictl_l10n::Lang::Zh, async {
            const UDID: &str = "00008130-00WEB00000000002";
            let d = daemon_with_ready_device("web-eval-unscoped", UDID).await;
            let (task, token) = d.tasks.open("unscoped web eval", "test", Some(UDID), Vec::new(), None).unwrap();
            assert!(!task.scoped());
            let task_id = task.id().to_owned();
            let mut sub = task.subscribe().await;

            let eval_calls = Arc::new(AtomicUsize::new(0));
            let eval_calls_hook = eval_calls.clone();
            *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
                list_pages: Arc::new(|| {
                    Ok(sample_web_apps_and_pages(
                        "com.apple.mobilesafari",
                        "Safari",
                        "PID:500",
                        3,
                        "Inbox",
                        "https://mail.example/inbox",
                    ))
                }),
                evaluate: Arc::new(move |_page, expr, _timeout| {
                    eval_calls_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(ictl_webinspector::Eval::Value(Some(serde_json::json!(expr))))
                }),
            });

            // 1. Declined call: enters confirm without holding locks/pass, never calls evaluate, marks step rejected.
            let step_resp = d
                .handle(
                    Request::TaskStep {
                        tool: "iphone_web_eval".into(),
                        args: serde_json::json!({"target": "PID:500/3", "expression": "document.cookie"}),
                        steer: false,
                    },
                    Instant::now(),
                    CallCtx { task: Some(token.clone()), ..Default::default() },
                )
                .await;
            let Response::Text { text: step_txt, .. } = step_resp else {
                panic!("expected step id, got {step_resp:?}");
            };
            let step_id: u64 = step_txt.trim().parse().unwrap();

            let d_reject = d.clone();
            let tok_reject = token.clone();
            let reject_task = tokio::task::spawn_local(ictl_l10n::scope(ictl_l10n::Lang::Zh, async move {
                let req = Request::WebEval {
                    target: "PID:500/3".into(),
                    expression: "document.cookie".into(),
                    timeout_ms: 5000,
                };
                let ctx = CallCtx { task: Some(tok_reject), task_step: Some(step_id), ..Default::default() };
                d_reject.handle(req, Instant::now(), ctx).await
            }));

            let ev = recv_confirm_event(&mut sub).await;
            assert!(ev.data["action"].as_str().unwrap_or_default().contains("com.apple.mobilesafari"));
            assert!(!ev.data["action"].as_str().unwrap_or_default().contains("任务范围以外"));
            assert!(ev.data["detail"].as_str().unwrap_or_default().contains("document.cookie"));
            assert_eq!(eval_calls.load(Ordering::SeqCst), 0);
            assert!(d.web.try_lock().is_ok());
            assert!(d.inner.try_lock().is_ok());
            let guard = d.gate.close_guard().expect("no long work");
            assert!(d.gate.drain(Duration::from_millis(100)).await.is_ok());
            drop(guard);

            let deny_resp = d
                .handle(
                    Request::TaskControl {
                        id: task_id.clone(),
                        action: "confirm".into(),
                        step: None,
                        approve: false,
                        by: Some("tester".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            assert!(matches!(deny_resp, Response::Text { .. }), "{deny_resp:?}");

            let resp = tokio::time::timeout(Duration::from_secs(2), reject_task).await.unwrap().unwrap();
            assert_preflight_not_sent(&resp);
            assert_eq!(eval_calls.load(Ordering::SeqCst), 0, "rejected WebEval must never invoke evaluate");
            assert!(task.is_active(), "rejecting one WebEval must keep the task running");

            let _ = d
                .handle(
                    Request::TaskStepDone { step: step_id, ok: false, ms: 5, text: "refused".into(), steer: false },
                    Instant::now(),
                    CallCtx { task: Some(token.clone()), ..Default::default() },
                )
                .await;
            let hist = task.subscribe().await.events;
            let step_status = hist
                .iter()
                .rev()
                .find(|(_, e)| e.event == "step" && e.data["id"] == step_id && e.data.get("ms").is_some())
                .and_then(|(_, e)| e.data["status"].as_str());
            assert_eq!(step_status, Some("rejected"));

            // 2. Approved call runs evaluate once, and a second call on the same page MUST ask again (one-shot).
            for expected_calls in [1usize, 2] {
                let d_ok = d.clone();
                let tok_ok = token.clone();
                let ok_task = tokio::task::spawn_local(async move {
                    let req = Request::WebEval {
                        target: "PID:500/3".into(),
                        expression: "document.title".into(),
                        timeout_ms: 5000,
                    };
                    let ctx = CallCtx { task: Some(tok_ok), ..Default::default() };
                    d_ok.handle(req, Instant::now(), ctx).await
                });
                let _ = recv_confirm_event(&mut sub).await;
                let _ = d
                    .handle(
                        Request::TaskControl {
                            id: task_id.clone(),
                            action: "confirm".into(),
                            step: None,
                            approve: true,
                            by: Some("tester".into()),
                            for_pid: None,
                            text: None,
                        },
                        Instant::now(),
                        CallCtx::default(),
                    )
                    .await;
                let resp = tokio::time::timeout(Duration::from_secs(2), ok_task).await.unwrap().unwrap();
                match resp {
                    Response::Text { text, device, .. } => {
                        assert_eq!(text, "\"document.title\"");
                        assert_eq!(device.expect("device").udid, UDID);
                    }
                    other => panic!("expected approved WebEval text, got {other:?}"),
                }
                assert_eq!(eval_calls.load(Ordering::SeqCst), expected_calls);
            }
        }))
        .await;
}

/// D31 (PR-1C): missing or ambiguous `target` must fail immediately before prompting (zero blind popups).
#[tokio::test]
async fn task_web_eval_does_not_prompt_when_target_missing_or_ambiguous() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            const UDID: &str = "00008130-00WEB00000000003";
            let d = daemon_with_ready_device("web-eval-no-blind-popup", UDID).await;
            let (task, token) = d.tasks.open("no blind popup", "test", Some(UDID), Vec::new(), None).unwrap();
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let eval_calls_hook = eval_calls.clone();
            *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
                list_pages: Arc::new(|| {
                    let apps = vec![ictl_webinspector::App {
                        id: "PID:1".into(),
                        name: "Safari".into(),
                        bundle_id: "com.apple.mobilesafari".into(),
                        host: None,
                        active: true,
                    }];
                    let pages = vec![
                        ictl_webinspector::Page {
                            app_id: "PID:1".into(),
                            id: 1,
                            kind: "WebPage".into(),
                            title: "Tab A".into(),
                            url: "https://a.example".into(),
                            in_use: false,
                        },
                        ictl_webinspector::Page {
                            app_id: "PID:1".into(),
                            id: 2,
                            kind: "WebPage".into(),
                            title: "Tab B".into(),
                            url: "https://b.example".into(),
                            in_use: false,
                        },
                    ];
                    Ok((apps, pages))
                }),
                evaluate: Arc::new(move |_, _, _| {
                    eval_calls_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(ictl_webinspector::Eval::Value(None))
                }),
            });

            for bad_target in ["missing-page", ""] {
                let resp = d
                    .handle(
                        Request::WebEval { target: bad_target.into(), expression: "1".into(), timeout_ms: 5000 },
                        Instant::now(),
                        CallCtx { task: Some(token.clone()), ..Default::default() },
                    )
                    .await;
                assert_preflight_not_sent(&resp);
            }
            assert_eq!(eval_calls.load(Ordering::SeqCst), 0);
            let confirm_count = task.subscribe().await.events.iter().filter(|(_, e)| e.event == "confirm").count();
            assert_eq!(confirm_count, 0, "missing/ambiguous target must never emit a confirm prompt");
        })
        .await;
}

/// D31 (PR-1C): if the resolved page's `app_id`, `id`, `host_bundle`, or `url` (including hash-route navigation inside
/// the same `WKWebView`/tab) drifts — or the page vanishes — while waiting for human confirmation, round 2 refuses with
/// `Delivery::NotSent` + `FailureStage::Preflight` without re-asking or calling `WebInspector::evaluate`; conversely,
/// title-only changes (e.g. unread badge `(1) -> (2)`) still execute after approval.
#[tokio::test]
async fn task_web_eval_refuses_when_page_identity_drifts_during_confirmation() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Copy)]
    enum Drift {
        AppId,
        PageId,
        HostBundle,
        Url,
        HashRoute,
        Vanished,
    }

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for (idx, drift) in
                [Drift::AppId, Drift::PageId, Drift::HostBundle, Drift::Url, Drift::HashRoute, Drift::Vanished]
                    .into_iter()
                    .enumerate()
            {
                let udid = format!("00008130-00WEB0000000010{idx}");
                let d = daemon_with_ready_device(&format!("web-eval-drift-{idx}"), &udid).await;
                let (task, token) = d.tasks.open("drift test", "test", Some(&udid), Vec::new(), None).unwrap();
                let task_id = task.id().to_owned();
                let mut sub = task.subscribe().await;

                let list_round = Arc::new(AtomicUsize::new(0));
                let eval_calls = Arc::new(AtomicUsize::new(0));
                let list_round_hook = list_round.clone();
                let eval_calls_hook = eval_calls.clone();
                *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
                    list_pages: Arc::new(move || {
                        let round = list_round_hook.fetch_add(1, Ordering::SeqCst);
                        if round == 0 {
                            return Ok(sample_web_apps_and_pages(
                                "com.apple.mobilesafari",
                                "Safari",
                                "PID:10",
                                1,
                                "Example",
                                "https://news.example/article",
                            ));
                        }
                        match drift {
                            Drift::AppId => Ok(sample_web_apps_and_pages(
                                "com.apple.mobilesafari",
                                "Safari",
                                "PID:20",
                                1,
                                "Example",
                                "https://news.example/article",
                            )),
                            Drift::PageId => Ok(sample_web_apps_and_pages(
                                "com.apple.mobilesafari",
                                "Safari",
                                "PID:10",
                                2,
                                "Example",
                                "https://news.example/article",
                            )),
                            Drift::HostBundle => Ok(sample_web_apps_and_pages(
                                "com.tencent.xin",
                                "WeChat",
                                "PID:10",
                                1,
                                "Example",
                                "https://news.example/article",
                            )),
                            Drift::Url => Ok(sample_web_apps_and_pages(
                                "com.apple.mobilesafari",
                                "Safari",
                                "PID:10",
                                1,
                                "Checkout",
                                "https://pay.example/checkout",
                            )),
                            Drift::HashRoute => Ok(sample_web_apps_and_pages(
                                "com.apple.mobilesafari",
                                "Safari",
                                "PID:10",
                                1,
                                "Example",
                                "https://news.example/article#/pay",
                            )),
                            Drift::Vanished => Ok((Vec::new(), Vec::new())),
                        }
                    }),
                    evaluate: Arc::new(move |_, _, _| {
                        eval_calls_hook.fetch_add(1, Ordering::SeqCst);
                        Ok(ictl_webinspector::Eval::Value(None))
                    }),
                });

                // For `Url` / `HashRoute`, pass the exact `PID:10/1` or default `""` target so round 2 `pick` still
                // resolves the same `WKWebView`/tab and `check_eval_gate` itself intercepts the URL navigation.
                let target_arg = match drift {
                    Drift::Url => "PID:10/1",
                    Drift::HashRoute => "",
                    _ => "Example",
                };
                let d_eval = d.clone();
                let eval_task = tokio::task::spawn_local(async move {
                    let req = Request::WebEval { target: target_arg.into(), expression: "1".into(), timeout_ms: 5000 };
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d_eval.handle(req, Instant::now(), ctx).await
                });

                let _ = recv_confirm_event(&mut sub).await;
                let _ = d
                    .handle(
                        Request::TaskControl {
                            id: task_id,
                            action: "confirm".into(),
                            step: None,
                            approve: true,
                            by: Some("tester".into()),
                            for_pid: None,
                            text: None,
                        },
                        Instant::now(),
                        CallCtx::default(),
                    )
                    .await;

                let resp = tokio::time::timeout(Duration::from_secs(2), eval_task).await.unwrap().unwrap();
                assert_preflight_not_sent(&resp);
                if matches!(drift, Drift::Url | Drift::HashRoute) {
                    let Response::Error { ref message, .. } = resp else { unreachable!() };
                    let want_url = match drift {
                        Drift::Url => "https://pay.example/checkout",
                        Drift::HashRoute => "https://news.example/article#/pay",
                        _ => unreachable!(),
                    };
                    assert!(
                        message.contains("https://news.example/article") && message.contains(want_url),
                        "URL drift refusal must come from check_eval_gate with both URLs: {message}"
                    );
                }
                assert_eq!(eval_calls.load(Ordering::SeqCst), 0, "drifted/vanished page must never invoke evaluate");
                let confirm_count = task.subscribe().await.events.iter().filter(|(_, e)| e.event == "confirm").count();
                assert_eq!(confirm_count, 1, "drift must refuse immediately without asking a second time");
            }

            // Title-only flicker (e.g. unread badge `(1) Chat -> (2) Chat`) on the same page & URL must NOT refuse.
            const TITLE_UDID: &str = "00008130-00WEB00000000109";
            let d = daemon_with_ready_device("web-eval-title-flicker", TITLE_UDID).await;
            let (task, token) = d.tasks.open("title flicker", "test", Some(TITLE_UDID), Vec::new(), None).unwrap();
            let task_id = task.id().to_owned();
            let mut sub = task.subscribe().await;
            let list_round = Arc::new(AtomicUsize::new(0));
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let list_round_hook = list_round.clone();
            let eval_calls_hook = eval_calls.clone();
            *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
                list_pages: Arc::new(move || {
                    let title =
                        if list_round_hook.fetch_add(1, Ordering::SeqCst) == 0 { "(1) Chat" } else { "(2) Chat" };
                    Ok(sample_web_apps_and_pages(
                        "com.apple.mobilesafari",
                        "Safari",
                        "PID:10",
                        1,
                        title,
                        "https://chat.example/room",
                    ))
                }),
                evaluate: Arc::new(move |_, _, _| {
                    eval_calls_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(ictl_webinspector::Eval::Value(Some(serde_json::json!("ok"))))
                }),
            });
            let d_eval = d.clone();
            let eval_task = tokio::task::spawn_local(async move {
                let req = Request::WebEval { target: "PID:10/1".into(), expression: "1".into(), timeout_ms: 5000 };
                let ctx = CallCtx { task: Some(token), ..Default::default() };
                d_eval.handle(req, Instant::now(), ctx).await
            });
            let _ = recv_confirm_event(&mut sub).await;
            let _ = d
                .handle(
                    Request::TaskControl {
                        id: task_id,
                        action: "confirm".into(),
                        step: None,
                        approve: true,
                        by: Some("tester".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            let resp = tokio::time::timeout(Duration::from_secs(2), eval_task).await.unwrap().unwrap();
            assert!(matches!(resp, Response::Text { ref text, .. } if text == "\"ok\""), "{resp:?}");
            assert_eq!(eval_calls.load(Ordering::SeqCst), 1);
        })
        .await;
}

/// D31 (PR-1C): caller cancellation while waiting for confirmation returns `NotSent`/`Preflight` without calling
/// `evaluate`; a user `say` sent before approval stops round 2 at `preflight_task_check`; non-task (`Free`) and
/// human-takeover (`Supervisor`) `WebEval` calls run directly without prompting.
#[tokio::test]
async fn task_web_eval_cancellation_preflight_recheck_and_non_task_direct_execution() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            const UDID: &str = "00008130-00WEB00000000004";
            let d = daemon_with_ready_device("web-eval-cancel-and-free", UDID).await;
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let eval_calls_hook = eval_calls.clone();
            *d.test_web_eval.lock().unwrap() = Some(crate::core::TestWebBackend {
                list_pages: Arc::new(|| {
                    Ok(sample_web_apps_and_pages(
                        "com.apple.mobilesafari",
                        "Safari",
                        "PID:90",
                        1,
                        "Docs",
                        "https://docs.example",
                    ))
                }),
                evaluate: Arc::new(move |_, _, _| {
                    eval_calls_hook.fetch_add(1, Ordering::SeqCst);
                    Ok(ictl_webinspector::Eval::Value(Some(serde_json::json!("ok"))))
                }),
            });

            // 1. Non-task (`Admission::Free`) runs directly without confirmation.
            let free_resp = d
                .handle(
                    Request::WebEval { target: "PID:90/1".into(), expression: "'ok'".into(), timeout_ms: 5000 },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            assert!(matches!(free_resp, Response::Text { ref text, .. } if text == "\"ok\""), "{free_resp:?}");
            assert_eq!(eval_calls.load(Ordering::SeqCst), 1);

            // 2. Caller cancellation while waiting for confirmation aborts cleanly with NotSent/Preflight.
            let (task, token) = d.tasks.open("cancel web eval", "test", Some(UDID), Vec::new(), None).unwrap();
            let task_id = task.id().to_owned();
            let mut sub = task.subscribe().await;

            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
            let d_cancel = d.clone();
            let tok_cancel = token.clone();
            let cancel_task = tokio::task::spawn_local(async move {
                let req = Request::WebEval { target: "PID:90/1".into(), expression: "1".into(), timeout_ms: 5000 };
                let ctx = CallCtx { task: Some(tok_cancel), gone: Some(cancel_rx), ..Default::default() };
                d_cancel.handle(req, Instant::now(), ctx).await
            });
            let _ = recv_confirm_event(&mut sub).await;
            cancel_tx.send(()).unwrap();
            let resp = tokio::time::timeout(Duration::from_secs(2), cancel_task).await.unwrap().unwrap();
            assert_preflight_not_sent(&resp);
            assert_eq!(eval_calls.load(Ordering::SeqCst), 1, "cancelled WebEval must never invoke evaluate");

            // 3. User `say` sent while confirmation is pending stops round 2 at `preflight_task_check` before evaluate.
            let d_say = d.clone();
            let tok_say = token.clone();
            let say_task = tokio::task::spawn_local(async move {
                let req = Request::WebEval { target: "PID:90/1".into(), expression: "2".into(), timeout_ms: 5000 };
                let ctx = CallCtx { task: Some(tok_say), ..Default::default() };
                d_say.handle(req, Instant::now(), ctx).await
            });
            let _ = recv_confirm_event(&mut sub).await;
            let _ = d
                .handle(
                    Request::TaskControl {
                        id: task_id.clone(),
                        action: "say".into(),
                        step: None,
                        approve: false,
                        by: Some("tester".into()),
                        for_pid: None,
                        text: Some("hold on, do not run JS".into()),
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            let _ = d
                .handle(
                    Request::TaskControl {
                        id: task_id.clone(),
                        action: "confirm".into(),
                        step: None,
                        approve: true,
                        by: Some("tester".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            let resp = tokio::time::timeout(Duration::from_secs(2), say_task).await.unwrap().unwrap();
            assert_preflight_not_sent(&resp);
            assert_eq!(eval_calls.load(Ordering::SeqCst), 1, "round-2 preflight_task_check must block before evaluate");

            // 4. Supervisor (`Takeover`, no task token) runs directly without confirmation.
            let _ = d
                .handle(
                    Request::TaskControl {
                        id: task_id,
                        action: "takeover".into(),
                        step: None,
                        approve: false,
                        by: Some("tester".into()),
                        for_pid: None,
                        text: None,
                    },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            let sup_resp = d
                .handle(
                    Request::WebEval { target: "PID:90/1".into(), expression: "'ok'".into(), timeout_ms: 5000 },
                    Instant::now(),
                    CallCtx::default(),
                )
                .await;
            assert!(matches!(sup_resp, Response::Text { ref text, .. } if text == "\"ok\""), "{sup_resp:?}");
            assert_eq!(eval_calls.load(Ordering::SeqCst), 2);
        })
        .await;
}

/// B1-8(1): `Daemon::try_new` refuses startup when `state.json` fails with a non-`NotFound` I/O error, and
/// `Daemon::new` marks persisted state read-only (`save_blocked`) so subsequent saves can never overwrite the file.
#[tokio::test]
async fn daemon_try_new_refuses_unreadable_state_and_daemon_new_blocks_overwrite() {
    use ictl_fs::unixfs::PermissionsExt;

    // Case 1: directory at `state.json` guarantees a non-NotFound I/O error (EISDIR) even under root.
    let dir_eisdir = tempfile::tempdir().unwrap();
    let cfg_dir = Config::for_test(dir_eisdir.path());
    std::fs::create_dir_all(cfg_dir.state_file()).unwrap();
    let err = Daemon::try_new(cfg_dir.clone()).err().expect("try_new must fail on EISDIR");
    assert_ne!(err.kind(), std::io::ErrorKind::NotFound);

    let d_blocked = TestDaemon::from_parts(Daemon::new(cfg_dir), dir_eisdir);
    {
        let mut g = d_blocked.inner.lock().await;
        assert!(g.persisted.save_blocked);
        g.persisted.wda_bundle = Some("com.example.wda".into());
        assert!(g.persisted.try_save(&d_blocked.cfg.state_file()).is_err(), "save_blocked must reject writes");
    }

    // Case 2: chmod 000 regular file (when not running as root) proves the existing file is never clobbered.
    if cfg!(unix) && ictl_fs::unixfs::geteuid() != 0 {
        let dir_perm = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(dir_perm.path());
        let state_path = cfg.state_file();
        let original = br#"{"wda_bundle":"com.example.keepme"}"#;
        std::fs::write(&state_path, original).unwrap();
        std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        assert!(Daemon::try_new(cfg.clone()).is_err(), "try_new must refuse unreadable state.json");
        let d = TestDaemon::from_parts(Daemon::new(cfg), dir_perm);
        {
            let mut g = d.inner.lock().await;
            g.persisted.wda_bundle = Some("com.example.overwrite".into());
            assert!(g.persisted.try_save(&state_path).is_err());
        }
        std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&state_path).unwrap(), original, "unreadable state.json must remain untouched");
    }
}

/// B1-8(1): corrupt `state.json` is atomically backed up to `state.json.corrupt` during `Daemon::try_new` startup
/// before empty-state writes can proceed.
#[tokio::test]
async fn daemon_try_new_backs_up_corrupt_state_json_before_saving_empty_state() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::for_test(dir.path());
    let state_path = cfg.state_file();
    let corrupt_bytes = b"{not valid json at all";
    std::fs::write(&state_path, corrupt_bytes).unwrap();

    let d = TestDaemon::from_parts(
        Daemon::try_new(cfg).expect("corrupt state.json backs up and starts with empty state"),
        dir,
    );
    let backup = d.path().join("state.json.corrupt");
    assert_eq!(std::fs::read(&backup).unwrap(), corrupt_bytes);

    {
        let mut g = d.inner.lock().await;
        assert!(!g.persisted.save_blocked);
        g.persisted.selected_udid = Some("00008130-00NEW00000000001".into());
        g.persisted.try_save(&state_path).unwrap();
    }
    assert_eq!(Persisted::load(&state_path).selected_udid.as_deref(), Some("00008130-00NEW00000000001"));
    assert_eq!(std::fs::read(&backup).unwrap(), corrupt_bytes, "backup remains intact after new save");
}

/// B1-8(1): repeated corruptions never overwrite an earlier `.corrupt` backup; each corruption gets a distinct
/// backup filename beside `state.json`.
#[test]
fn backup_corrupt_file_preserves_previous_backups_on_repeated_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let state_path = dir.join("state.json");

    let mut backups = Vec::new();
    for (i, payload) in [b"{corrupt-first".as_slice(), b"{corrupt-second".as_slice(), b"{corrupt-third".as_slice()]
        .into_iter()
        .enumerate()
    {
        std::fs::write(&state_path, payload).unwrap();
        let b = crate::core::backup_corrupt_file(&state_path).unwrap();
        assert!(!state_path.exists(), "corruption #{i} must move original path away");
        assert!(!backups.contains(&b), "corruption #{i} reused existing backup path {b:?}");
        backups.push(b);
    }

    assert_eq!(backups[0], dir.join("state.json.corrupt"));
    assert_eq!(std::fs::read(&backups[0]).unwrap(), b"{corrupt-first");
    assert_eq!(std::fs::read(&backups[1]).unwrap(), b"{corrupt-second");
    assert_eq!(std::fs::read(&backups[2]).unwrap(), b"{corrupt-third");
}

#[tokio::test]
async fn list_apps_request_filters_hidden_system_services_from_text_and_data() {
    let d = test_daemon("list-apps-hidden-filter");
    {
        let mut g = d.inner.lock().await;
        let ep = Endpoint { udid: "PHONE-A".into(), device_id: 1, link: Link::Usb, network_address: None };
        g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
        g.conn.state = DeviceState::Ready;
        g.dev.insert_apps(
            false,
            vec![
                AppInfo {
                    name: "Dup".into(),
                    bundle_id: "com.example.hidden_dup".into(),
                    executable: "HiddenDup".into(),
                    path: "/var/containers/Bundle/Application/0/HiddenDup.app".into(),
                    schemes: Vec::new(),
                    hidden: true,
                },
                AppInfo {
                    name: "Dup".into(),
                    bundle_id: "com.example.visible_dup".into(),
                    executable: "VisibleDup".into(),
                    path: "/var/containers/Bundle/Application/1/VisibleDup.app".into(),
                    schemes: Vec::new(),
                    hidden: false,
                },
            ],
        );
        g.dev.insert_apps(
            true,
            vec![
                AppInfo {
                    name: "Settings".into(),
                    bundle_id: "com.apple.Preferences".into(),
                    executable: "Preferences".into(),
                    path: "/Applications/Preferences.app".into(),
                    schemes: Vec::new(),
                    hidden: false,
                },
                AppInfo {
                    name: "PDUIApp".into(),
                    bundle_id: "com.apple.PDUIApp".into(),
                    executable: "PDUIApp".into(),
                    path: "/Applications/PDUIApp.app".into(),
                    schemes: Vec::new(),
                    hidden: true,
                },
            ],
        );
    }

    let resp = d
        .handle(
            Request::ListApps { include_system: true },
            Instant::now(),
            CallCtx { expect_udid: Some("PHONE-A".into()), ..Default::default() },
        )
        .await;
    match resp {
        Response::Text { text, data: Some(crate::protocol::Data::Apps { apps }), .. } => {
            assert!(text.contains("com.apple.Preferences"), "visible system app must appear in text: {text}");
            assert!(!text.contains("com.apple.PDUIApp"), "hidden system service must be omitted from text: {text}");
            assert_eq!(apps.len(), 1, "only visible apps should be returned in Data::Apps: {apps:?}");
            assert_eq!(apps[0].bundle_id, "com.apple.Preferences");
        }
        other => panic!("unexpected ListApps response: {other:?}"),
    }

    // Internal cache retains the hidden service so process-to-bundle lookup still resolves it,
    // while `resolve_cached` skips hidden entries even in the user-apps fast path.
    {
        let mut g = d.inner.lock().await;
        let cached = g.dev.cached_apps(true).unwrap();
        assert_eq!(
            ictl_device::apps::bundle_of_process("/Applications/PDUIApp.app/PDUIApp", cached).as_deref(),
            Some("com.apple.PDUIApp")
        );
        assert_eq!(
            d.resolve_cached(&mut g, "Dup").await.unwrap().as_deref(),
            Some("com.example.visible_dup"),
            "resolve_cached must skip hidden entries on the user-apps fast path"
        );
        assert_eq!(d.resolve_cached(&mut g, "PDUIApp").await.unwrap(), None);
    }
}

#[tokio::test]
async fn hid_touch_rotation_prefers_springboard_for_hid_fallback_and_falls_back_to_screenshot() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_test(dir.path());
    cfg.ios_backend = crate::config::IosBackend::Wda;
    let d = TestDaemon::from_parts(Daemon::new(cfg), dir);

    let calls = Arc::new(AtomicUsize::new(0));
    let current = Arc::new(std::sync::Mutex::new(Some(Rotation::TopToLeft)));
    {
        let calls_c = calls.clone();
        let current_c = current.clone();
        *d.test_interface_rotation.lock().unwrap() = Some(Arc::new(move || {
            calls_c.fetch_add(1, Ordering::SeqCst);
            *current_c.lock().unwrap()
        }));
    }

    {
        let mut g = d.inner.lock().await;
        // iOS 27 configured for WDA, with WDA currently down -> Route::Hid (HID fallback).
        g.conn.info = Some(DeviceInfo {
            udid: "PHONE-A".into(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.2.1".into(),
        });
        g.conn.state = DeviceState::WdaStarting { last_error: None };
        assert!(matches!(d.route(&mut g), Route::Hid), "expected Route::Hid");
        assert!(g.dev.last_rotation().is_none(), "cold start after daemon restart has no cached rotation");

        // 1. Left-landscape query on Route::Hid uses SpringBoard directly and records last_rotation.
        let r1 = d.hid_touch_rotation(&mut g).await.expect("SpringBoard gives TopToLeft without screenshot");
        assert_eq!(r1, Rotation::TopToLeft);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(g.dev.last_rotation().map(|(_, r)| r), Some(Rotation::TopToLeft));

        // 2. Right-landscape query distinguishes TopToRight accurately without needing WDA.
        *current.lock().unwrap() = Some(Rotation::TopToRight);
        let r2 = d.hid_touch_rotation(&mut g).await.expect("SpringBoard gives TopToRight without screenshot");
        assert_eq!(r2, Rotation::TopToRight);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(g.dev.last_rotation().map(|(_, r)| r), Some(Rotation::TopToRight));

        // 3. When SpringBoard returns None (unavailable/Unknown), falls back to the screenshot path.
        *current.lock().unwrap() = None;
        let err = d.hid_touch_rotation(&mut g).await.unwrap_err().to_string();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(
            err.contains("核对 HID 方向失败") || err.contains("Checking the HID orientation failed"),
            "expected screenshot fallback error when SpringBoard returns None, got: {err}"
        );

        // 4. Below iOS 27 (Route::Unavailable) still rejects immediately without querying SpringBoard.
        g.conn.info.as_mut().unwrap().product_version = "26.7.3".into();
        assert!(matches!(d.route(&mut g), Route::Unavailable));
        let err_old = d.hid_touch_rotation(&mut g).await.unwrap_err().to_string();
        assert_eq!(calls.load(Ordering::SeqCst), 3, "Route::Unavailable must not call SpringBoard");
        assert!(err_old.contains("WDA"), "expected wda_down error, got: {err_old}");
    }
}

#[tokio::test]
async fn sensitive_action_guard_confirms_in_task_and_respects_rejection_and_toggle() {
    use crate::protocol::{Delivery, ElementSelector, FailureStage, TouchPhase};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let screen = ictl_ui::ScreenSize { width: 400.0, height: 800.0 };
            let pay_nested_tree = || {
                ictl_ui::parse_tree(
                    r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
                        <XCUIElementTypeButton type="XCUIElementTypeButton" label="极速支付" name="primaryAction" x="100" y="600" width="200" height="50">
                            <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="¥99" x="165" y="610" width="70" height="30"/>
                        </XCUIElementTypeButton>
                    </XCUIElementTypeApplication>"#,
                    screen,
                )
            };
            let multi_tree = || {
                ictl_ui::parse_tree(
                    r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
                        <XCUIElementTypeButton type="XCUIElementTypeButton" label="发送" x="20" y="100" width="120" height="50"/>
                        <XCUIElementTypeButton type="XCUIElementTypeButton" label="永久删除" x="200" y="100" width="120" height="50"/>
                        <XCUIElementTypeKey type="XCUIElementTypeKey" label="Delete" x="300" y="700" width="60" height="50"/>
                    </XCUIElementTypeApplication>"#,
                    screen,
                )
            };

            // 1. TapElement unit-level checks (partial text, id selector, and Keyboard Key Delete without selector.kind).
            {
                let tree = pay_nested_tree();
                let partial = ictl_ui::find_matching(&tree.elements, ictl_ui::Selector::text("极速"))[0];
                let ask = crate::tools::tap_element_sensitive_ask(&tree, partial, 200.0, 625.0, "极速", None)
                    .expect("partial match on 极速支付 must require confirmation");
                assert!(ask.action.contains("极速支付"), "{}", ask.action);

                let by_id = tree.find_matching(
                    ictl_ui::Selector { text: "", id: Some("primaryAction"), ..Default::default() },
                )[0];
                let ask = crate::tools::tap_element_sensitive_ask(&tree, by_id, 200.0, 625.0, "id=primaryAction", None)
                    .expect("id selector matching 极速支付 must require confirmation");
                assert!(ask.action.contains("极速支付"), "{}", ask.action);

                let mt = multi_tree();
                let del_key = ictl_ui::find_matching(&mt.elements, ictl_ui::Selector::text("Delete"))[0];
                assert!(
                    crate::tools::tap_element_sensitive_ask(&mt, del_key, 330.0, 725.0, "Delete", None).is_none(),
                    "Key 'Delete' without selector.kind must never trigger confirmation"
                );
            }

            // 2. Tap at child StaticText "¥99" inside parent Button "极速支付" still triggers confirmation.
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("sensitive-tap-nested");
                {
                    let mut g = d.inner.lock().await;
                    g.cache.elements = Some((Instant::now(), pay_nested_tree()));
                }
                let (task, token) =
                    d.tasks.open("嵌套按钮敏感测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let req = Request::Tap { x: 200.0, y: 625.0, count: 1 };
                let d2 = d.clone();
                let req2 = req.clone();
                let task_fut = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(req2, Instant::now(), ctx).await
                });
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), task_fut).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Error { .. }), "rejected nested tap must error: {resp:?}");
                assert_eq!(resp.delivery(&req), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                assert_eq!(task_state_of(&d, task.id()), "running");
            }

            // 3. LongPress, Touch::Down, and Swipe with hold > 0 starting on sensitive button are all rejected.
            for (tag, req) in [
                ("sensitive-long", Request::LongPress { x: 200.0, y: 625.0, seconds: 1.0 }),
                ("sensitive-down", Request::Touch { phase: TouchPhase::Down, x: 200.0, y: 625.0 }),
                (
                    "sensitive-swipe-hold",
                    Request::Swipe { from: (200.0, 625.0), to: (200.0, 200.0), seconds: 0.3, hold: 0.5 },
                ),
            ] {
                let (d, _ops, _ipa) = simulated_phone_daemon(tag);
                {
                    let mut g = d.inner.lock().await;
                    g.cache.elements = Some((Instant::now(), pay_nested_tree()));
                }
                let (task, token) = d.tasks.open(tag, "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let d2 = d.clone();
                let req2 = req.clone();
                let task_fut = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(req2, Instant::now(), ctx).await
                });
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), task_fut).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Error { .. }), "{tag} rejected must error: {resp:?}");
                assert_eq!(resp.delivery(&req), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
            }

            // 4. TapSequence hitting TWO sensitive buttons ("发送" and "永久删除") lists BOTH in confirmation prompt.
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("sensitive-seq-multi");
                {
                    let mut g = d.inner.lock().await;
                    g.cache.elements = Some((Instant::now(), multi_tree()));
                }
                let (task, token) =
                    d.tasks.open("多敏感连点测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let req = Request::TapSequence { points: vec![(80.0, 125.0), (260.0, 125.0)] };
                let d2 = d.clone();
                let req2 = req.clone();
                let task_fut = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(req2, Instant::now(), ctx).await
                });
                let deadline = Instant::now() + Duration::from_secs(2);
                while task_state_of(&d, task.id()) != "waiting" {
                    assert!(Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let events = task.subscribe().await.events;
                let confirm_json = events
                    .iter()
                    .find(|(_, e)| e.event == "confirm")
                    .map(|(_, e)| e.data.to_string())
                    .expect("confirm event must exist");
                assert!(
                    confirm_json.contains("发送") && confirm_json.contains("永久删除"),
                    "sequence prompt must list all sensitive targets, got: {confirm_json}"
                );
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), task_fut).await.unwrap().unwrap();
                assert_eq!(resp.delivery(&req), Delivery::NotSent);
            }

            // 5. TOCTOU: approving "发送" must NOT authorize clicking "永久删除" when the screen changes mid-wait.
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("sensitive-toctou");
                {
                    let mut g = d.inner.lock().await;
                    g.cache.elements = Some((Instant::now(), multi_tree()));
                }
                let (task, token) =
                    d.tasks.open("TOCTOU 测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let req = Request::Tap { x: 80.0, y: 125.0, count: 1 };
                let d2 = d.clone();
                let req2 = req.clone();
                let task_fut = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), ..Default::default() };
                    d2.handle(req2, Instant::now(), ctx).await
                });
                // Wait for first confirm ("发送"), swap tree at (80, 125) to "永久删除", then approve first confirm.
                let deadline = Instant::now() + Duration::from_secs(2);
                while task_state_of(&d, task.id()) != "waiting" {
                    assert!(Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                {
                    let mut g = d.inner.lock().await;
                    g.cache.elements = Some((
                        Instant::now(),
                        ictl_ui::parse_tree(
                            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
                                <XCUIElementTypeButton type="XCUIElementTypeButton" label="永久删除" x="20" y="100" width="120" height="50"/>
                            </XCUIElementTypeApplication>"#,
                            screen,
                        ),
                    ));
                }
                answer_pending_confirm(&d, task.id(), true).await;
                // Wait for the SECOND distinct confirm event ("永久删除") before answering it.
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    let events = task.subscribe().await.events;
                    if events.iter().filter(|(_, e)| e.event == "confirm").count() >= 2 {
                        break;
                    }
                    assert!(Instant::now() < deadline, "expected second confirmation prompt for 永久删除");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), task_fut).await.unwrap().unwrap();
                let msg = match resp {
                    Response::Error { message, .. } => message,
                    other => panic!("expected re-prompt rejection, got: {other:?}"),
                };
                assert!(msg.contains("永久删除"), "expected second confirmation for 永久删除, got: {msg}");
            }

            // 6. Stale `g.cache.elements` (before `acted_at`) and `g.cache.read` are never trusted as a safe bypass.
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("sensitive-stale-cache");
                {
                    let mut g = d.inner.lock().await;
                    let safe_tree = ictl_ui::parse_tree(
                        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
                            <XCUIElementTypeButton type="XCUIElementTypeButton" label="普通按钮" x="100" y="600" width="200" height="50"/>
                        </XCUIElementTypeApplication>"#,
                        screen,
                    );
                    g.cache.elements = Some((Instant::now() - Duration::from_secs(10), safe_tree.clone()));
                    g.cache.acted_at = Some(Instant::now());
                    g.cache.read = Some(crate::core::LastRead {
                        at: Instant::now(),
                        tree: safe_tree,
                        refs: Vec::new(),
                        pid: 1,
                    });
                }
                let mut g = d.inner.lock().await;
                let res = d.fresh_tree_for_guard(&mut g).await;
                assert!(
                    !matches!(res, Ok(Some(_))),
                    "stale cache.elements and cache.read must never be returned by fresh_tree_for_guard, got: {res:?}"
                );
            }

            // 7. Non-task call and guard_sensitive=false bypass the confirmation prompt.
            // Use `count: 0` on `Request::Tap` so once the guard is bypassed, `Daemon::tap` fails fast on its
            // preflight range check instead of trying to connect to usbmuxd (which stalls >2 s on Windows without
            // Apple Devices installed).
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("sensitive-non-task");
                {
                    let mut g = d.inner.lock().await;
                    g.cache.elements = Some((Instant::now(), pay_nested_tree()));
                }
                let resp = tokio::time::timeout(
                    Duration::from_secs(2),
                    d.handle(Request::Tap { x: 200.0, y: 625.0, count: 0 }, Instant::now(), CallCtx::default()),
                )
                .await
                .expect("non-task call must not wait for confirmation");
                let msg = match resp {
                    Response::Error { message, .. } => message,
                    Response::Text { text, .. } => text,
                    other => panic!("unexpected response: {other:?}"),
                };
                assert!(msg.contains("count"), "expected tap count preflight error, got: {msg}");
                assert!(!msg.contains("用户不同意") && !msg.contains("didn't allow"));

                let dir = tempfile::tempdir().unwrap();
                let mut cfg = Config::for_test(dir.path());
                cfg.guard_sensitive = false;
                let d_off = TestDaemon::from_parts(Daemon::new(cfg), dir);
                let (_task, token) =
                    d_off.tasks.open("关闭守卫测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let resp = tokio::time::timeout(
                    Duration::from_secs(2),
                    d_off.handle(
                        Request::TapElement {
                            text: "极速支付".into(),
                            index: 0,
                            max_age_ms: 0,
                            scroll: None,
                            selector: ElementSelector::default(),
                            method: Default::default(),
                        },
                        Instant::now(),
                        CallCtx { task: Some(token.clone()), ..Default::default() },
                    ),
                )
                .await
                .expect("guard_sensitive=false must not wait for confirmation");
                let msg = match resp {
                    Response::Error { message, .. } => message,
                    Response::Text { text, .. } => text,
                    other => panic!("unexpected response: {other:?}"),
                };
                assert!(!msg.contains("用户不同意") && !msg.contains("didn't allow"));

                let ep = Endpoint { udid: "SIM-PHONE".into(), device_id: 7, link: Link::Usb, network_address: None };
                {
                    let mut g = d_off.inner.lock().await;
                    g.conn.set_device_for_test(Some(Device::from_endpoint(&ep)));
                    g.conn.connected = vec![ep];
                    g.conn.state = DeviceState::Ready;
                    g.conn.missing = None;
                    g.cache.elements = Some((Instant::now(), pay_nested_tree()));
                }
                let resp = tokio::time::timeout(
                    Duration::from_secs(2),
                    d_off.handle(
                        Request::Tap { x: 200.0, y: 625.0, count: 0 },
                        Instant::now(),
                        CallCtx { task: Some(token), ..Default::default() },
                    ),
                )
                .await
                .expect("guard_sensitive=false coord tap must not wait for confirmation");
                let msg = match resp {
                    Response::Error { message, .. } => message,
                    Response::Text { text, .. } => text,
                    other => panic!("unexpected response: {other:?}"),
                };
                assert!(msg.contains("count"), "expected tap count preflight error, got: {msg}");
                assert!(!msg.contains("用户不同意") && !msg.contains("didn't allow"));
            }

            // 8. A background-flagged TapElement on a sensitive target must never bypass the guard.
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("sensitive-bg-tap-el");
                {
                    let mut g = d.inner.lock().await;
                    g.cache.unlocked_at = Some(Instant::now());
                    g.cache.elements = Some((Instant::now(), pay_nested_tree()));
                }
                let (task, token) =
                    d.tasks.open("后台标志敏感点击测试", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let req = Request::TapElement {
                    text: "极速支付".into(),
                    index: 0,
                    max_age_ms: 5000,
                    scroll: None,
                    selector: ElementSelector::default(),
                    method: Default::default(),
                };
                let d2 = d.clone();
                let req2 = req.clone();
                let task_fut = tokio::task::spawn_local(async move {
                    let ctx = CallCtx { task: Some(token), background: true, ..Default::default() };
                    d2.handle(req2, Instant::now(), ctx).await
                });
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(2), task_fut).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Error { .. }), "background TapElement must be blocked: {resp:?}");
                assert_eq!(resp.delivery(&req), Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(FailureStage::Preflight));
                assert_eq!(task_state_of(&d, task.id()), "running");
            }
        })
        .await;
}

/// A scroll search that settled for a partial match asks once: after the approval the target still on screen is tapped,
/// not searched for again (the list would scroll away and come back a few points off, and be asked about again)
#[tokio::test]
async fn an_approved_partial_match_is_not_scrolled_for_again() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tree = || {
                ictl_ui::parse_tree(
                    r#"<Application x="0" y="0" width="400" height="800">
                        <Button label="永久删除这张照片" x="100" y="600" width="200" height="50"/>
                    </Application>"#,
                    ictl_ui::ScreenSize { width: 400.0, height: 800.0 },
                )
            };
            let (d, _ops, _ipa) = simulated_phone_daemon("sensitive-approved-scroll");
            {
                let mut g = d.inner.lock().await;
                g.cache.unlocked_at = Some(Instant::now());
                g.cache.elements = Some((Instant::now(), tree()));
            }
            // the first search swipes once, sees nothing new and settles for the partial match
            d.test_search_scroll.lock().unwrap().push_back(Ok((tree(), None)));
            let (task, token) = d.tasks.open("批准后不再滚动", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
            let req = Request::TapElement {
                text: "永久删除".into(),
                index: 0,
                max_age_ms: 5000,
                scroll: Some(crate::protocol::ScrollSearch { down: true, max: 3 }),
                selector: Default::default(),
                method: Default::default(),
            };
            let d2 = d.clone();
            let call = tokio::task::spawn_local(async move {
                let ctx = CallCtx { task: Some(token), ..Default::default() };
                d2.handle(req, Instant::now(), ctx).await
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while task_state_of(&d, task.id()) != "waiting" {
                assert!(Instant::now() < deadline, "never asked");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(d.test_search_scroll.lock().unwrap().is_empty(), "the first search scrolls");
            d.inner.lock().await.cache.elements = Some((Instant::now(), tree()));
            d.test_search_scroll.lock().unwrap().push_back(Ok((tree(), None)));
            answer_pending_confirm(&d, task.id(), true).await;
            // no phone behind it: the tap itself fails, which is past the point checked here
            let _ = tokio::time::timeout(Duration::from_secs(5), call).await.expect("must not ask again").unwrap();
            assert_eq!(d.test_search_scroll.lock().unwrap().len(), 1, "scrolled again after the approval");
            let events = task.subscribe().await.events;
            assert_eq!(events.iter().filter(|(_, e)| e.event == "confirm").count(), 1);
        })
        .await;
}

/// 2A-1: real `Daemon::handle` wiring accumulates 6-stage `StepTimingsMs` across multi-request MCP steps
/// (`TapElement` observe/dispatch split + `Settle` + `Screenshot`), ignores `Lane::Snapshot`, flushes `auto_step`
/// pre-gate/human_wait/observe timings onto the auto-created step without double-counting nested `iphone_confirm`,
/// and records `admit`/`human_wait` even when a confirmation is rejected.
#[tokio::test]
async fn daemon_records_six_stage_step_timings_for_announced_and_auto_steps() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tree = || {
                ictl_ui::parse_tree(
                    r#"<Application x="0" y="0" width="400" height="800">
                        <Button label="永久删除这张照片" x="100" y="600" width="200" height="50"/>
                    </Application>"#,
                    ictl_ui::ScreenSize { width: 400.0, height: 800.0 },
                )
            };
            let (d, _ops, _ipa) = simulated_phone_daemon("step-timings-e2e");
            {
                let mut g = d.inner.lock().await;
                g.cache.unlocked_at = Some(Instant::now());
                g.cache.elements = Some((Instant::now(), tree()));
            }
            let (task, token) = d.tasks.open("timings", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();

            // 1. Announced step #1: ListElements (observe) + Settle (settle) + Daemon snapshot (skipped).
            let step_resp = d
                .handle(
                    Request::TaskStep { tool: "iphone_list_elements".into(), args: serde_json::json!({}), steer: true },
                    Instant::now(),
                    CallCtx { task: Some(token.clone()), ..Default::default() },
                )
                .await;
            let Response::Text { text, .. } = step_resp else { panic!("{step_resp:?}") };
            let step1 = crate::protocol::TaskStepGo::parse(&text).step;

            let _ = d
                .handle(
                    Request::ListElements { filter: String::new(), limit: 50, max_age_ms: 5000, keep_locked: false },
                    Instant::now(),
                    CallCtx { task: Some(token.clone()), task_step: Some(step1), ..Default::default() },
                )
                .await;
            let _ = d
                .handle(
                    Request::Settle { max_ms: 30 },
                    Instant::now(),
                    CallCtx { task: Some(token.clone()), task_step: Some(step1), ..Default::default() },
                )
                .await;
            // Snapshot request must not crash or pollute step timings.
            let _ = d
                .handle(
                    Request::Daemon,
                    Instant::now(),
                    CallCtx { task: Some(token.clone()), task_step: Some(step1), ..Default::default() },
                )
                .await;
            let _ = d
                .handle(
                    Request::TaskStepDone { step: step1, ok: true, ms: 40, text: "ok".into(), steer: true },
                    Instant::now(),
                    CallCtx { task: Some(token.clone()), ..Default::default() },
                )
                .await;

            // 2. Unannounced `auto_step` (TapElement hitting sensitive confirm, rejected after >=25ms wait):
            //    `auto_step` must set `ctx.task_step` so `admit` + `human_wait` flush into the auto_step (and mark
            //    status == "rejected"), while nested `iphone_confirm` omits `timings_ms`.
            let tap_req = Request::TapElement {
                text: "永久删除".into(),
                index: 0,
                max_age_ms: 5000,
                scroll: None,
                selector: Default::default(),
                method: Default::default(),
            };
            let d2 = d.clone();
            let tok2 = token.clone();
            let call = tokio::task::spawn_local(async move {
                d2.handle(tap_req, Instant::now(), CallCtx { task: Some(tok2), ..Default::default() }).await
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while task_state_of(&d, task.id()) != "waiting" {
                assert!(Instant::now() < deadline, "never asked");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            answer_pending_confirm(&d, task.id(), false).await;
            let resp = tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap();
            assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

            task.end(ictl_tasks::End::Completed, "done");
            let events: Vec<_> = task.subscribe().await.events.into_iter().map(|(_, e)| e).collect();
            let report = ictl_tasks::replay::TaskReplayReport::from_events(&events, None).unwrap();
            assert!(report.has_timings);

            let s1 = report.steps.iter().find(|s| s.id == step1).expect("step 1");
            let tm1 = s1.timings_ms.expect("step 1 timings_ms");
            assert!(tm1.total >= 40, "{tm1:?}");
            // Kills M10: `Request::Settle` (30 ms on unavailable route) must accrue to `settle`, never `dispatch`.
            assert!(tm1.settle >= 20, "Request::Settle must accrue to settle stage: {tm1:?}");
            assert_eq!(tm1.dispatch, 0, "ListElements + Settle must not accrue to dispatch: {tm1:?}");
            assert_eq!(tm1.human_wait, 0, "{tm1:?}");

            let auto = report.steps.iter().find(|s| s.tool == "tap_element").expect("auto_step tap_element");
            assert_eq!(auto.status, "rejected", "auto_step must record declined rejection: {auto:?}");
            let tm_auto = auto.timings_ms.expect("auto_step timings_ms");
            assert!(tm_auto.human_wait >= 20, "auto_step must capture human confirm wait: {tm_auto:?}");
            assert!(tm_auto.admit >= tm_auto.human_wait, "{tm_auto:?}");

            let nested = report
                .steps
                .iter()
                .find(|s| s.tool == "iphone_confirm" && s.parent_step == Some(auto.id))
                .expect("nested confirm for auto_step");
            assert!(nested.nested_confirm);
            assert!(nested.timings_ms.is_none(), "nested confirm must not duplicate timings_ms");
            assert_eq!(report.stats.human_wait_ms, tm_auto.human_wait, "no double-counting in ReplayStats");
        })
        .await;
}

/// Kills M08 (`Drop for StepTimingFlusher` on early `complete_gate` refusal) and verifies that an unannounced
/// `auto_step` (`ctx.task_step == None`) approved in `complete_gate` does NOT double-count standalone `iphone_confirm`
/// wait into `auto_step`'s `human_wait` or `total`.
#[tokio::test]
async fn daemon_complete_gate_flushes_on_early_reject_and_avoids_auto_step_confirm_double_count() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            // Part 1 (M08): announced step rejected in `complete_gate` returns `Err` before explicit `timing.flush()`.
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("timings-m08-early-reject");
                let (task, token) = d.tasks.open("early-reject", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();
                let step_resp = d
                    .handle(
                        Request::TaskStep {
                            tool: "iphone_uninstall_app".into(),
                            args: serde_json::json!({"app": "com.example.demo"}),
                            steer: true,
                        },
                        Instant::now(),
                        CallCtx { task: Some(token.clone()), ..Default::default() },
                    )
                    .await;
                let Response::Text { text, .. } = step_resp else { panic!("{step_resp:?}") };
                let step1 = crate::protocol::TaskStepGo::parse(&text).step;

                let d2 = d.clone();
                let tok2 = token.clone();
                let call = tokio::task::spawn_local(async move {
                    d2.handle(
                        Request::UninstallApp { app: "com.example.demo".into() },
                        Instant::now(),
                        CallCtx { task: Some(tok2), task_step: Some(step1), ..Default::default() },
                    )
                    .await
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while task_state_of(&d, task.id()) != "waiting" {
                    assert!(Instant::now() < deadline, "never asked");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
                answer_pending_confirm(&d, task.id(), false).await;
                let resp = tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

                let _ = d
                    .handle(
                        Request::TaskStepDone { step: step1, ok: false, ms: 35, text: "rejected".into(), steer: true },
                        Instant::now(),
                        CallCtx { task: Some(token.clone()), ..Default::default() },
                    )
                    .await;
                task.end(ictl_tasks::End::Completed, "done");
                let events: Vec<_> = task.subscribe().await.events.into_iter().map(|(_, e)| e).collect();
                let report = ictl_tasks::replay::TaskReplayReport::from_events(&events, None).unwrap();
                let s1 = report.steps.iter().find(|s| s.id == step1).expect("step 1");
                let tm1 = s1.timings_ms.expect("step 1 timings_ms");
                assert!(tm1.human_wait >= 20, "Drop flusher must flush complete_gate reject wait: {tm1:?}");
                assert!(tm1.admit >= tm1.human_wait, "{tm1:?}");
            }

            // Part 2 (Must-Fix #3): unannounced `auto_step` approved in `complete_gate` must NOT double-count wait.
            {
                let (d, _ops, _ipa) = simulated_phone_daemon("timings-auto-no-double-count");
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                release.notify_one();
                *d.test_uninstall_resolve.lock().unwrap() =
                    Some(UninstallResolveHook { entered, release, bundle_id: "com.example.demo".into() });
                let (task, token) = d.tasks.open("auto-approve", "test", Some("SIM-PHONE"), Vec::new(), None).unwrap();

                let d2 = d.clone();
                let tok2 = token.clone();
                let call = tokio::task::spawn_local(async move {
                    d2.handle(
                        Request::UninstallApp { app: "com.example.demo".into() },
                        Instant::now(),
                        CallCtx { task: Some(tok2), ..Default::default() },
                    )
                    .await
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while task_state_of(&d, task.id()) != "waiting" {
                    assert!(Instant::now() < deadline, "never asked");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
                answer_pending_confirm(&d, task.id(), true).await;
                let resp = tokio::time::timeout(Duration::from_secs(5), call).await.unwrap().unwrap();
                assert!(matches!(resp, Response::Text { .. }), "{resp:?}");

                task.end(ictl_tasks::End::Completed, "done");
                let events: Vec<_> = task.subscribe().await.events.into_iter().map(|(_, e)| e).collect();
                let report = ictl_tasks::replay::TaskReplayReport::from_events(&events, None).unwrap();

                let confirm_step =
                    report.steps.iter().find(|s| s.tool == "iphone_confirm").expect("standalone iphone_confirm step");
                assert_eq!(confirm_step.parent_step, None);
                assert!(!confirm_step.nested_confirm);
                let tm_confirm = confirm_step.timings_ms.expect("standalone confirm timings_ms");
                assert!(tm_confirm.human_wait >= 45, "standalone confirm must record >=45ms wait: {tm_confirm:?}");
                assert_eq!(tm_confirm.total, tm_confirm.human_wait);

                let auto_step =
                    report.steps.iter().find(|s| s.tool == "uninstall_app").expect("auto_step uninstall_app");
                let tm_auto = auto_step.timings_ms.expect("auto_step timings_ms");
                assert_eq!(
                    tm_auto.human_wait, 0,
                    "auto_step must not double-count standalone complete_gate confirm wait: {tm_auto:?}"
                );
                assert!(
                    tm_auto.total < tm_confirm.human_wait,
                    "auto_step total ({}ms) must exclude standalone confirm wait ({}ms)",
                    tm_auto.total,
                    tm_confirm.human_wait
                );
                assert_eq!(
                    report.stats.human_wait_ms, tm_confirm.human_wait,
                    "ReplayStats.human_wait_ms must count confirm wait exactly once"
                );
                assert_eq!(
                    report.stats.step_total_ms,
                    tm_confirm.total + tm_auto.total,
                    "ReplayStats.step_total_ms must not double-count confirm wait"
                );
            }
        })
        .await;
}
