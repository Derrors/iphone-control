use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use super::*;

const PAD: [(i64, i64); 10] = [
    (215, 700), // 0
    (100, 400), // 1
    (215, 400), // 2
    (330, 400), // 3
    (100, 500), // 4
    (215, 500), // 5
    (330, 500), // 6
    (100, 600), // 7
    (215, 600), // 8
    (330, 600), // 9
];
const DELETE_KEY: (i64, i64) = (330, 700);
/// The keypad of a foldable iPhone held sideways as the daemon logged it (iPhone19,4, iOS 27.2.1), in the panel's
/// portrait points: 1 2 3 up a column, 0 right of 8. A screen that hands it over unturned must get no key pressed
const SIDEWAYS_UNTURNED_PAD: [(i64, i64); 10] = [
    (526, 476),
    (238, 578),
    (238, 476),
    (238, 374),
    (334, 578),
    (334, 476),
    (334, 374),
    (430, 578),
    (430, 476),
    (430, 374),
];
const USE_PASSCODE_KEY: (i64, i64) = (215, 520);

fn step_err(msg: &'static str) -> ScreenError {
    ScreenError::Step(Box::new(io::Error::other(msg)))
}

fn other_err(msg: &'static str) -> ScreenError {
    ScreenError::Other(Box::new(io::Error::other(msg)))
}

fn unavailable_err(msg: &'static str) -> ScreenError {
    ScreenError::Unavailable(Box::new(io::Error::other(msg)))
}

struct TempCfg {
    dir: tempfile::TempDir,
    shadow: PathBuf,
    cfg: UnlockConfig,
}

impl TempCfg {
    fn new(passcode: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let passcode_file = dir.path().join("passcode");
        if let Some(code) = passcode {
            std::fs::write(&passcode_file, code).unwrap();
        }
        let shadow = dir.path().join("logs/UNLOCK-DISABLED");
        let store = DisableStore::new(dir.path().join("secrets/unlock-disabled"), &shadow);
        let cfg = UnlockConfig {
            passcode_file,
            disabled: store.device("TEST-DEV"),
            timing: Timing {
                wake_settle: Duration::ZERO,
                swipe_settle: Duration::ZERO,
                key_press_ms: 80,
                // the Windows timer ticks every 15.6 ms
                key_confirm: Duration::from_millis(if cfg!(windows) { 150 } else { 15 }),
                unlock_confirm: Duration::from_millis(if cfg!(windows) { 150 } else { 15 }),
                poll: Duration::from_millis(1),
                merged_key_gap: Duration::ZERO,
                merged_same_key_gap: Duration::ZERO,
            },
        };
        Self { dir, shadow, cfg }
    }

    fn device_record(&self) -> PathBuf {
        self.dir.path().join("secrets/unlock-disabled/TEST-DEV")
    }
}

fn elem(kind: &str, label: impl Into<String>, value: impl Into<String>, center: (i64, i64)) -> elements::Element {
    let mut e = elements::Element::default();
    e.kind = kind.into();
    e.label = label.into();
    e.value = value.into();
    e.center = center;
    e
}

fn keypad_elements(
    pad: &[(i64, i64); 10],
    total: u32,
    entered: u32,
    with_delete: bool,
    with_field: bool,
) -> Vec<elements::Element> {
    let mut els: Vec<elements::Element> = (0..10).map(|d| elem("Key", d.to_string(), "", pad[d])).collect();
    if with_delete {
        els.push(elem("Button", "删除", "", DELETE_KEY));
    }
    if with_field {
        els.push(elem("SecureTextField", "", format!("共{total}位数，已输入{entered}位"), (215, 260)));
    }
    els
}

fn keypad_source(total: u32, entered: u32, with_keypad: bool) -> elements::Source {
    let mut children = Vec::new();
    if with_keypad {
        for (d, (cx, cy)) in PAD.iter().enumerate() {
            children.push(elements::Node {
                kind: "Key".into(),
                label: d.to_string(),
                frame: elements::Rect { x: (*cx - 30) as f64, y: (*cy - 30) as f64, w: 60.0, h: 60.0 },
                ..Default::default()
            });
        }
    }
    children.push(elements::Node {
        kind: "SecureTextField".into(),
        value: format!("共{total}位数，已输入{entered}位"),
        frame: elements::Rect { x: 100.0, y: 245.0, w: 230.0, h: 30.0 },
        ..Default::default()
    });
    elements::Source {
        roots: vec![elements::Node {
            kind: "Application".into(),
            name: "SpringBoard".into(),
            frame: elements::Rect { x: 0.0, y: 0.0, w: 430.0, h: 932.0 },
            children,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn touch_id_elements() -> Vec<elements::Element> {
    vec![elem("Button", "使用密码", "", USE_PASSCODE_KEY), elem("Button", "取消", "", (215, 620))]
}

fn invalid_layout_keypad(total: u32) -> Vec<elements::Element> {
    // 1..3 arranged vertically instead of horizontally (unrotated landscape coordinates)
    let mut els: Vec<elements::Element> =
        (0..10).map(|d| elem("Key", d.to_string(), "", (100, 100 + d as i64 * 50))).collect();
    els.push(elem("SecureTextField", "", format!("共{total}位数，已输入0位"), (215, 260)));
    els
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TapTarget {
    Digit(u8),
    Delete,
    UsePasscode,
    Other(i64, i64),
}

fn classify_tap(pad: &[(i64, i64); 10], x: f64, y: f64) -> TapTarget {
    let pt = (x.round() as i64, y.round() as i64);
    if pt == DELETE_KEY {
        return TapTarget::Delete;
    }
    if pt == USE_PASSCODE_KEY {
        return TapTarget::UsePasscode;
    }
    for (d, p) in pad.iter().enumerate() {
        if *p == pt {
            return TapTarget::Digit(d as u8);
        }
    }
    TapTarget::Other(pt.0, pt.1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TapRecord {
    target: TapTarget,
    press_ms: u64,
    disabled_at_tap: bool,
}

#[derive(Clone, Copy)]
enum DigitFault {
    Swallow,
    DoubleRegister,
    ResetFieldToZero,
    VanishField,
    TapStepErr,
    TapOtherErr,
    FieldOtherErr,
}

struct MockScreen {
    locked: bool,
    /// When set, `reports_locked()` returns this instead of `self.locked` (e.g. stale WDA reporting false)
    reported_locked: Option<bool>,
    reports_locked_err: Option<&'static str>,
    trusted: bool,
    reads_cheaply: bool,
    merges_leading_digits: bool,
    expected: String,
    entered: Vec<u8>,
    field_total: u32,
    field_visible: bool,
    with_delete: bool,
    with_field_in_elements: bool,
    /// When > 0, omits `SecureTextField` from the first N `elements()` calls (keypad present, field missing).
    elements_without_field_calls: usize,
    touch_id_prompt: bool,
    /// A Home-button iPhone on iOS 27: the swipe opens Notification Center, only a keyboard Space shows the keypad
    home_button: bool,
    /// Minimum round on which `swipe()` brings up the keypad (for testing round >= 1 where keypad is already visible)
    keypad_from_round: u32,
    spaces: usize,
    /// Queue of explicit `key_space` responses before falling back to live state
    space_results: VecDeque<ScreenResult<bool>>,
    /// Timestamp of the last `key_space` call, consumed by the next `elements()` to verify `swipe_settle` wait
    last_key_space_at: Option<std::time::Instant>,
    post_space_waits: Vec<Duration>,
    /// When true, `elements()` returns only a `SecureTextField` with no keypad (testing field-present guard)
    field_only_in_elements: bool,
    invalid_layout: bool,
    /// Where the keypad's digit keys are ([`PAD`] unless a test sets another layout)
    pad: [(i64, i64); 10],
    keypad_visible: bool,
    /// When set, `elements()` hides keypad for the first N calls (for `reads_cheaply` polling)
    elements_until_keypad: usize,
    /// Observed via `DeviceFlag::is_disabled()` at the moment every `tap` runs
    flag: Option<DeviceFlag>,
    /// Per-1-indexed digit tap fault (matched against `digit_tap_count`, incremented on every digit tap)
    digit_faults: Vec<(usize, DigitFault)>,
    /// Per-1-indexed delete tap: `true` means delete is swallowed
    swallow_delete_on_round: Vec<u32>,
    /// Round-indexed overrides for omitting the delete key
    hide_delete_on_round: Vec<u32>,
    /// Queue of explicit `passcode_field()` responses before falling back to live state
    field_queue: VecDeque<ScreenResult<Option<(u32, u32)>>>,
    /// Queue of explicit `check_lock` responses before falling back to live state
    check_lock_queue: VecDeque<ScreenResult<LockCheck>>,
    /// When set, `check_lock` returns this error indefinitely once `check_lock_queue` is empty
    check_lock_fallback_err: Option<&'static str>,
    /// Queue of explicit `press_home` errors (one per call; `Ok(())` when empty)
    home_results: VecDeque<ScreenResult<()>>,
    /// Queue of explicit `swipe` errors (one per call; `Ok(())` when empty)
    swipe_results: VecDeque<ScreenResult<()>>,
    /// Optional error returned by `restore_waits`
    restore_waits_err: bool,
    /// When `field_override` is set, `passcode_field()` returns it until cleared
    field_override: Option<Option<(u32, u32)>>,
    /// Recorded calls for assertions
    home_rounds: Vec<u32>,
    swipes: usize,
    elements_calls: usize,
    passcode_field_calls: usize,
    /// Value of `digit_tap_count` observed at each `passcode_field()` call
    field_calls_on_digit_tap: Vec<usize>,
    /// Timestamps of each digit tap
    digit_tap_times: Vec<std::time::Instant>,
    check_lock_calls: Vec<(Option<bool>, bool)>,
    quick_waits_calls: usize,
    restored_waits: Vec<u32>,
    taps: Vec<TapRecord>,
    digit_tap_count: usize,
    current_round: u32,
    /// When true, `passcode_field()` reports `len - 1` even after a non-final early break
    force_field_len_minus_one_after_break: bool,
    /// When set, tapping digit 1 places a regular file at this path so `DisableStore::disable` fails before digit 2
    block_disable_dir_on_digit_1: Option<PathBuf>,
    /// When set, on the given 1-indexed digit tap, replaces the disable record file with a non-empty directory so
    /// `DisableStore::clear` fails portably (even as root).
    corrupt_disable_record_on_tap: Option<(usize, PathBuf)>,
}

impl MockScreen {
    fn new(expected: &str, flag: DeviceFlag) -> Self {
        let field_total = expected.len() as u32;
        Self {
            locked: true,
            reported_locked: None,
            reports_locked_err: None,
            trusted: true,
            reads_cheaply: false,
            merges_leading_digits: false,
            expected: expected.to_owned(),
            entered: Vec::new(),
            field_total,
            field_visible: true,
            with_delete: true,
            with_field_in_elements: true,
            elements_without_field_calls: 0,
            touch_id_prompt: false,
            home_button: false,
            keypad_from_round: 0,
            spaces: 0,
            space_results: VecDeque::new(),
            last_key_space_at: None,
            post_space_waits: Vec::new(),
            field_only_in_elements: false,
            invalid_layout: false,
            pad: PAD,
            keypad_visible: false,
            elements_until_keypad: 0,
            flag: Some(flag),
            digit_faults: Vec::new(),
            swallow_delete_on_round: Vec::new(),
            hide_delete_on_round: Vec::new(),
            field_queue: VecDeque::new(),
            check_lock_queue: VecDeque::new(),
            check_lock_fallback_err: None,
            home_results: VecDeque::new(),
            swipe_results: VecDeque::new(),
            restore_waits_err: false,
            field_override: None,
            home_rounds: Vec::new(),
            swipes: 0,
            elements_calls: 0,
            passcode_field_calls: 0,
            field_calls_on_digit_tap: Vec::new(),
            digit_tap_times: Vec::new(),
            check_lock_calls: Vec::new(),
            quick_waits_calls: 0,
            restored_waits: Vec::new(),
            taps: Vec::new(),
            digit_tap_count: 0,
            current_round: 0,
            force_field_len_minus_one_after_break: false,
            block_disable_dir_on_digit_1: None,
            corrupt_disable_record_on_tap: None,
        }
    }

    fn digit_taps(&self) -> Vec<u8> {
        self.taps
            .iter()
            .filter_map(|t| match t.target {
                TapTarget::Digit(d) => Some(d),
                _ => None,
            })
            .collect()
    }

    fn live_field(&self) -> Option<(u32, u32)> {
        if let Some(ov) = self.field_override {
            return ov;
        }
        if !self.field_visible || !self.locked || self.touch_id_prompt || (self.home_button && !self.keypad_visible) {
            return None;
        }
        Some((self.field_total, self.entered.len() as u32))
    }

    fn submit_if_full(&mut self) {
        if self.entered.len() as u32 >= self.field_total {
            let typed: String = self.entered.iter().map(|d| (b'0' + *d) as char).collect();
            if typed == self.expected {
                self.locked = false;
                self.keypad_visible = false;
            }
            self.entered.clear();
        }
    }
}

impl Screen for MockScreen {
    type Waits = u32;

    async fn reports_locked(&mut self) -> ScreenResult<bool> {
        if let Some(msg) = self.reports_locked_err {
            return Err(unavailable_err(msg));
        }
        Ok(self.reported_locked.unwrap_or(self.locked))
    }

    fn lock_state_trusted(&self) -> bool {
        self.trusted
    }

    async fn check_lock(&mut self, reported: Option<bool>, strict: bool) -> ScreenResult<LockCheck> {
        self.check_lock_calls.push((reported, strict));
        if let Some(res) = self.check_lock_queue.pop_front() {
            return res;
        }
        if let Some(msg) = self.check_lock_fallback_err {
            return Err(other_err(msg));
        }
        Ok(LockCheck { locked: reported.unwrap_or(self.locked), uncertain: false, tree: None, view: None })
    }

    async fn quick_waits(&mut self) -> ScreenResult<Option<u32>> {
        self.quick_waits_calls += 1;
        Ok(Some(42))
    }

    async fn restore_waits(&mut self, to: u32) -> ScreenResult<()> {
        self.restored_waits.push(to);
        if self.restore_waits_err {
            return Err(step_err("restore failed"));
        }
        Ok(())
    }

    async fn press_home(&mut self, round: u32) -> ScreenResult<()> {
        self.current_round = round;
        self.home_rounds.push(round);
        self.keypad_visible = false;
        self.field_override = None;
        self.field_visible = true;
        if let Some(res) = self.home_results.pop_front() {
            return res;
        }
        Ok(())
    }

    async fn view(&mut self) -> ScreenResult<elements::View> {
        Ok(elements::View { screen: elements::ScreenSize { width: 430.0, height: 932.0 }, rotation: None })
    }

    async fn swipe(&mut self, _from: (f64, f64), _to: (f64, f64), _ms: u64) -> ScreenResult<()> {
        self.swipes += 1;
        if let Some(res) = self.swipe_results.pop_front() {
            return res;
        }
        if !self.touch_id_prompt && !self.home_button && self.current_round >= self.keypad_from_round {
            self.keypad_visible = true;
        }
        Ok(())
    }

    async fn key_space(&mut self) -> ScreenResult<bool> {
        self.spaces += 1;
        self.last_key_space_at = Some(std::time::Instant::now());
        if let Some(res) = self.space_results.pop_front() {
            return res;
        }
        if self.home_button {
            self.keypad_visible = true;
        }
        Ok(true)
    }

    async fn tap(&mut self, x: f64, y: f64, press_ms: u64) -> ScreenResult<()> {
        let target = classify_tap(&self.pad, x, y);
        let disabled_at_tap = self.flag.as_ref().is_some_and(DeviceFlag::is_disabled);
        self.taps.push(TapRecord { target: target.clone(), press_ms, disabled_at_tap });

        match target {
            TapTarget::UsePasscode => {
                self.touch_id_prompt = false;
                self.keypad_visible = true;
                Ok(())
            }
            TapTarget::Delete => {
                if !self.swallow_delete_on_round.contains(&self.current_round) {
                    self.entered.pop();
                }
                Ok(())
            }
            TapTarget::Digit(d) => {
                self.digit_tap_count += 1;
                self.digit_tap_times.push(std::time::Instant::now());
                let idx = self.digit_tap_count;
                if idx == 1
                    && let Some(blocker) = &self.block_disable_dir_on_digit_1
                {
                    if let Some(parent) = blocker.parent() {
                        std::fs::create_dir_all(parent).unwrap();
                    }
                    std::fs::write(blocker, "blocker").unwrap();
                }
                if let Some((at, rec)) = &self.corrupt_disable_record_on_tap
                    && idx == *at
                {
                    let _ = std::fs::remove_file(rec);
                    std::fs::create_dir_all(rec).unwrap();
                    std::fs::write(rec.join("keep"), "x").unwrap();
                }
                let fault = self.digit_faults.iter().find(|(i, _)| *i == idx).map(|(_, f)| *f);
                match fault {
                    Some(DigitFault::TapStepErr) => return Err(step_err("tap failed")),
                    Some(DigitFault::TapOtherErr) => return Err(other_err("hid send failed")),
                    Some(DigitFault::FieldOtherErr) => {
                        self.entered.push(d);
                        self.field_queue.push_back(Err(other_err("passcode_field failed")));
                    }
                    Some(DigitFault::Swallow) => {
                        // Do not append digit; field stays at previous count
                    }
                    Some(DigitFault::DoubleRegister) => {
                        self.entered.push(d);
                        self.entered.push(d);
                        self.submit_if_full();
                    }
                    Some(DigitFault::ResetFieldToZero) => {
                        self.entered.clear();
                        if self.force_field_len_minus_one_after_break {
                            // First return 0 so `enter_rest` breaks with `last_pressed = false`,
                            // then return `len - 1` for the post-deadline check.
                            self.field_queue.push_back(Ok(Some((self.field_total, 0))));
                            self.field_override = Some(Some((self.field_total, self.field_total - 1)));
                        }
                    }
                    Some(DigitFault::VanishField) => {
                        self.field_visible = false;
                    }
                    None => {
                        self.entered.push(d);
                        self.submit_if_full();
                    }
                }
                Ok(())
            }
            TapTarget::Other(_, _) => Ok(()),
        }
    }

    async fn elements(&mut self) -> ScreenResult<Vec<elements::Element>> {
        self.elements_calls += 1;
        if let Some(at) = self.last_key_space_at.take() {
            self.post_space_waits.push(at.elapsed());
        }
        if self.elements_until_keypad > 0 {
            self.elements_until_keypad -= 1;
            return Ok(Vec::new());
        }
        if self.touch_id_prompt {
            return Ok(touch_id_elements());
        }
        if self.field_only_in_elements {
            return Ok(vec![elem(
                "SecureTextField",
                "",
                format!("共{}位数，已输入{}位", self.field_total, self.entered.len()),
                (215, 260),
            )]);
        }
        if !self.keypad_visible {
            return Ok(Vec::new());
        }
        if self.invalid_layout {
            return Ok(invalid_layout_keypad(self.field_total));
        }
        let with_delete = self.with_delete && !self.hide_delete_on_round.contains(&self.current_round);
        let with_field = if self.elements_without_field_calls > 0 {
            self.elements_without_field_calls -= 1;
            false
        } else {
            self.with_field_in_elements
        };
        Ok(keypad_elements(&self.pad, self.field_total, self.entered.len() as u32, with_delete, with_field))
    }

    async fn passcode_field(&mut self) -> ScreenResult<Option<(u32, u32)>> {
        self.passcode_field_calls += 1;
        self.field_calls_on_digit_tap.push(self.digit_tap_count);
        if let Some(res) = self.field_queue.pop_front() {
            return res;
        }
        Ok(self.live_field())
    }

    fn reads_cheaply(&self) -> bool {
        self.reads_cheaply
    }

    fn merges_leading_digits(&self) -> bool {
        self.merges_leading_digits
    }
}

// Required by docs/dev/regression-cases.md (#316) — keep exact name and assertions intact.
#[tokio::test]
async fn pure_screen_mock_short_circuits_when_unlocked_or_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let store = DisableStore::new(dir.join("secrets/unlock-disabled"), dir.join("logs/UNLOCK-DISABLED"));
    let cfg = UnlockConfig {
        passcode_file: dir.join("passcode"),
        disabled: store.device("PURE-DEV"),
        timing: Timing {
            wake_settle: Duration::ZERO,
            swipe_settle: Duration::ZERO,
            key_press_ms: 10,
            key_confirm: Duration::from_millis(5),
            unlock_confirm: Duration::from_millis(5),
            poll: Duration::from_millis(1),
            merged_key_gap: Duration::ZERO,
            merged_same_key_gap: Duration::ZERO,
        },
    };
    let mut unlocked = MockScreen::new("123456", cfg.disabled.clone());
    unlocked.locked = false;
    assert_eq!(ensure_unlocked(&mut unlocked, &cfg).await.unwrap(), Outcome::NotLocked);
    assert_eq!(unlocked.swipes, 0);

    std::fs::write(&cfg.passcode_file, "123456").unwrap();
    cfg.disabled.disable("test").unwrap();
    let mut locked = MockScreen::new("123456", cfg.disabled.clone());
    assert!(matches!(ensure_unlocked(&mut locked, &cfg).await, Err(UnlockError::Disabled)));
    assert_eq!(locked.swipes, 0);
}

#[tokio::test]
async fn full_4_and_6_digit_unlock_writes_disable_before_digit_2_and_clears_on_unlock() {
    for code in ["0429", "819037"] {
        let env = TempCfg::new(Some(code));
        let mut screen = MockScreen::new(code, env.cfg.disabled.clone());

        let outcome = ensure_unlocked(&mut screen, &env.cfg).await.unwrap();
        assert_eq!(outcome, Outcome::Unlocked, "code={code}");

        let expected_digits: Vec<u8> = code.bytes().map(|b| b - b'0').collect();
        assert_eq!(screen.digit_taps(), expected_digits);
        assert_eq!(screen.taps.len(), code.len());
        assert!(screen.taps.iter().all(|t| t.press_ms == env.cfg.timing.key_press_ms));

        // Critical safety invariant: DisableStore is NOT written before digit 1, IS written on disk
        // strictly before digit 2 is tapped, and remains written through the final digit.
        assert!(!screen.taps[0].disabled_at_tap, "digit 1 must be tapped before writing DisableStore");
        for (idx, tap) in screen.taps.iter().enumerate().skip(1) {
            assert!(tap.disabled_at_tap, "digit {} must observe DisableStore on disk before tap", idx + 1);
        }

        // Cleared cleanly after Outcome::Unlocked
        assert!(!env.cfg.disabled_by_failure());
        assert!(!env.device_record().exists());
        assert!(!env.shadow.exists());

        // Waits acquired and restored; final confirmation check used strict=true
        assert_eq!(screen.quick_waits_calls, 1);
        assert_eq!(screen.restored_waits, vec![42]);
        assert!(screen.check_lock_calls.contains(&(None, true)));
    }
}

#[tokio::test]
async fn disable_store_write_failure_aborts_before_digit_2() {
    // 1. Pre-existing unreadable/corrupt DisableStore path fails closed before touching the screen.
    {
        let env = TempCfg::new(Some("123456"));
        std::fs::create_dir_all(env.dir.path().join("secrets")).unwrap();
        std::fs::write(env.dir.path().join("secrets/unlock-disabled"), "blocker").unwrap();

        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Disabled), "expected UnlockError::Disabled, got {err:?}");
        assert!(screen.taps.is_empty());
    }

    // 2. DisableStore fails to persist right before digit 2: aborts with UnlockError::Io and never taps digit 2.
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.block_disable_dir_on_digit_1 = Some(env.dir.path().join("secrets/unlock-disabled"));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Io(_)), "expected UnlockError::Io, got {err:?}");
        assert_eq!(screen.digit_taps(), vec![1]);
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn length_mismatch_presses_zero_digits_and_leaves_disable_clean() {
    for (phone_code, configured) in [("123456", "1234"), ("1234", "123456")] {
        let env = TempCfg::new(Some(configured));
        let mut screen = MockScreen::new(phone_code, env.cfg.disabled.clone());

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(
            matches!(
                err,
                UnlockError::LengthMismatch { expected, configured: cfg_len }
                if expected == phone_code.len() as u32 && cfg_len == configured.len() as u32
            ),
            "unexpected error: {err:?}"
        );
        assert!(screen.taps.is_empty());
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn residual_digits_cleared_before_entering_passcode() {
    let env = TempCfg::new(Some("123456"));
    let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
    screen.entered = vec![9, 8];

    assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
    assert_eq!(screen.taps.len(), 8);
    assert_eq!(screen.taps[0].target, TapTarget::Delete);
    assert_eq!(screen.taps[1].target, TapTarget::Delete);
    assert!(!screen.taps[0].disabled_at_tap);
    assert!(!screen.taps[1].disabled_at_tap);
    assert!(!screen.taps[2].disabled_at_tap);
    assert!(screen.taps[3..].iter().all(|t| t.disabled_at_tap));
    assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 6]);
    assert!(!env.cfg.disabled_by_failure());
}

#[tokio::test]
async fn residual_clear_failure_retries_next_round_without_entering_digits() {
    // Missing delete key in round 0, present in round 1
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.entered = vec![7];
        screen.hide_delete_on_round = vec![0];

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1]);
        assert_eq!(screen.taps[0].target, TapTarget::Delete);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // Delete tap swallowed in round 0, succeeds in round 1
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.entered = vec![7, 8];
        screen.swallow_delete_on_round = vec![0];

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1]);
        // Round 0 pressed Delete once (swallowed -> aborted round without pressing any digit);
        // Round 1 pressed Delete twice (2 -> 1 -> 0), then 4 digits.
        let deletes = screen.taps.iter().filter(|t| t.target == TapTarget::Delete).count();
        assert_eq!(deletes, 3);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // Delete fails on all FIRST_DIGIT_ROUNDS -> NoKeypad, 0 digits, DisableStore untouched
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.entered = vec![7];
        screen.swallow_delete_on_round = vec![0, 1, 2];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert!(screen.digit_taps().is_empty());
        assert!(!env.cfg.disabled_by_failure());
    }
}

#[tokio::test]
async fn first_digit_not_registered_retries_and_exhausts_to_no_keypad() {
    // Round 0 swallowed (0), round 1 vanished (-1), round 2 succeeds
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.digit_faults = vec![(1, DigitFault::Swallow), (2, DigitFault::VanishField)];

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.digit_taps(), vec![1, 1, 1, 2, 3, 4]);
        // First 3 taps are digit-1 attempts across rounds 0..2: none may see DisableStore set
        assert!(screen.taps[..3].iter().all(|t| !t.disabled_at_tap));
        assert!(screen.taps[3..].iter().all(|t| t.disabled_at_tap));
        assert!(!env.cfg.disabled_by_failure());
    }

    // Exhausting all 3 rounds returns NoKeypad and leaves DisableStore clean
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.digit_faults = vec![(1, DigitFault::Swallow), (2, DigitFault::Swallow), (3, DigitFault::VanishField)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.digit_taps(), vec![1, 1, 1]);
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn first_digit_double_registered_stops_with_incomplete_1_without_disabling() {
    let env = TempCfg::new(Some("123456"));
    let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
    screen.digit_faults = vec![(1, DigitFault::DoubleRegister)];

    let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
    assert!(matches!(err, UnlockError::Incomplete(1)), "{err:?}");
    assert_eq!(screen.home_rounds, vec![0]);
    assert_eq!(screen.digit_taps(), vec![1]);
    assert!(!env.cfg.disabled_by_failure());
    assert_eq!(screen.restored_waits, vec![42]);
}

#[tokio::test]
async fn touch_id_use_passcode_button_opens_keypad_and_unlocks() {
    let env = TempCfg::new(Some("246810"));
    let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
    screen.touch_id_prompt = true;

    assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
    assert_eq!(screen.taps[0].target, TapTarget::UsePasscode);
    assert!(!screen.taps[0].disabled_at_tap);
    assert!(!screen.taps[1].disabled_at_tap);
    assert!(screen.taps[2..].iter().all(|t| t.disabled_at_tap));
    assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8, 1, 0]);
    assert!(!env.cfg.disabled_by_failure());
}

#[tokio::test]
async fn home_button_keyboard_space_opens_keypad_and_unlocks() {
    // Space runs from round 1 on, waits `swipe_settle` before re-reading elements, and unlocks
    {
        let mut env = TempCfg::new(Some("246810"));
        env.cfg.timing.swipe_settle = Duration::from_millis(50);
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        // Not in the first round, where a Home press of the next round is enough on a clean lock screen
        assert_eq!(screen.home_rounds, vec![0, 1]);
        assert_eq!(screen.spaces, 1);
        assert_eq!(screen.post_space_waits.len(), 1);
        assert!(
            screen.post_space_waits[0] >= Duration::from_millis(40),
            "expected swipe_settle after key_space, got {:?}",
            screen.post_space_waits[0]
        );
        assert!(!screen.taps[0].disabled_at_tap);
        assert!(screen.taps[1..].iter().all(|t| t.disabled_at_tap));
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8, 1, 0]);
        assert!(!env.cfg.disabled_by_failure());
    }

    // Post-space `elements()` omits SecureTextField -> falls back to `passcode_field()` and unlocks
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;
        screen.with_field_in_elements = false;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1]);
        assert_eq!(screen.spaces, 1);
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8, 1, 0]);
        assert!(!env.cfg.disabled_by_failure());
    }
}

#[tokio::test]
async fn passcode_field_without_keypad_sends_no_keyboard_space() {
    // Passcode field already present in `elements()` (keypad missing) -> never press Space
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;
        screen.field_only_in_elements = true;

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.spaces, 0);
        assert!(screen.taps.is_empty());
        assert!(!env.cfg.disabled_by_failure());
    }

    // Passcode field omitted from `elements()` but reported by `passcode_field()` -> never press Space
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;
        screen.field_queue = VecDeque::from([Ok(Some((6, 2))), Ok(Some((6, 2))), Ok(Some((6, 2)))]);

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.spaces, 0);
        assert!(screen.field_queue.is_empty());
        assert!(screen.taps.is_empty());
        assert!(!env.cfg.disabled_by_failure());
    }
}

#[tokio::test]
async fn keypad_after_swipe_sends_no_keyboard_space() {
    // Round 0 swipe opens the keypad (Face ID iPhone) -> no Space
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0]);
        assert_eq!(screen.spaces, 0);
    }

    // Round 0 finds no keypad, round 1 opens it without Space (clean Home-button lock screen) -> no Space
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.keypad_from_round = 1;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1]);
        assert_eq!(screen.spaces, 0);
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8, 1, 0]);
    }

    // Round 1 shows Touch ID "Use Passcode" prompt -> tapping it opens the keypad before key_space runs -> no Space
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.touch_id_prompt = true;
        screen.swipe_results.push_back(Err(step_err("wake retry")));

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1]);
        assert_eq!(screen.taps[0].target, TapTarget::UsePasscode);
        assert_eq!(screen.spaces, 0);
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8, 1, 0]);
    }

    // Round 1 already has the keypad on screen even though the passcode field is temporarily unread -> no Space
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.keypad_from_round = 1;
        screen.with_field_in_elements = false;
        screen.field_queue = VecDeque::from([Ok(None), Ok(None)]);

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.spaces, 0);
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8, 1, 0]);
    }
}

#[tokio::test]
async fn noop_key_space_skips_extra_wait_and_element_read() {
    /// Delegates every [`Screen`] method except `key_space`, exercising the trait's default `Ok(false)` (WDA path)
    struct DefaultKeySpace<'a> {
        inner: &'a mut MockScreen,
        after_field: Option<std::time::Instant>,
        noop_space_gaps: Vec<Duration>,
    }
    impl Screen for DefaultKeySpace<'_> {
        type Waits = u32;
        async fn reports_locked(&mut self) -> ScreenResult<bool> {
            self.inner.reports_locked().await
        }
        fn lock_state_trusted(&self) -> bool {
            self.inner.lock_state_trusted()
        }
        async fn check_lock(&mut self, reported: Option<bool>, strict: bool) -> ScreenResult<LockCheck> {
            self.inner.check_lock(reported, strict).await
        }
        async fn quick_waits(&mut self) -> ScreenResult<Option<u32>> {
            self.inner.quick_waits().await
        }
        async fn restore_waits(&mut self, to: u32) -> ScreenResult<()> {
            self.inner.restore_waits(to).await
        }
        async fn press_home(&mut self, round: u32) -> ScreenResult<()> {
            if let Some(at) = self.after_field.take() {
                self.noop_space_gaps.push(at.elapsed());
            }
            self.inner.press_home(round).await
        }
        async fn view(&mut self) -> ScreenResult<elements::View> {
            self.inner.view().await
        }
        async fn swipe(&mut self, from: (f64, f64), to: (f64, f64), ms: u64) -> ScreenResult<()> {
            self.inner.swipe(from, to, ms).await
        }
        async fn tap(&mut self, x: f64, y: f64, press_ms: u64) -> ScreenResult<()> {
            self.inner.tap(x, y, press_ms).await
        }
        async fn elements(&mut self) -> ScreenResult<Vec<elements::Element>> {
            self.inner.elements().await
        }
        async fn passcode_field(&mut self) -> ScreenResult<Option<(u32, u32)>> {
            let res = self.inner.passcode_field().await;
            if self.inner.current_round > 0 {
                self.after_field = Some(std::time::Instant::now());
            }
            res
        }
    }

    // Trait default `Ok(false)`: 3 rounds -> exactly 3 `elements()` reads and no `swipe_settle` wait after `key_space`
    {
        let mut env = TempCfg::new(Some("246810"));
        env.cfg.timing.swipe_settle = Duration::from_millis(200);
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;

        let mut wrapped = DefaultKeySpace { inner: &mut screen, after_field: None, noop_space_gaps: Vec::new() };
        let err = ensure_unlocked(&mut wrapped, &env.cfg).await.unwrap_err();
        if let Some(at) = wrapped.after_field.take() {
            wrapped.noop_space_gaps.push(at.elapsed());
        }
        let gaps = wrapped.noop_space_gaps;
        assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
        assert_eq!(gaps.len(), 2);
        assert!(
            gaps.iter().all(|d| *d < Duration::from_millis(100)),
            "no-op key_space must not sleep swipe_settle: {gaps:?}"
        );
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.elements_calls, 3);
        assert!(!env.cfg.disabled_by_failure());
    }

    // Contrast: `key_space` returning `Ok(true)` (without revealing a keypad) re-reads `elements()` on rounds 1 and 2
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;
        screen.space_results = VecDeque::from([Ok(true), Ok(true)]);

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.spaces, 2);
        assert_eq!(screen.elements_calls, 5);
        assert!(!env.cfg.disabled_by_failure());
    }
}

#[tokio::test]
async fn key_space_step_error_retries_and_other_error_aborts() {
    // Transient Step error on round 1 key_space -> retries round 2 and unlocks
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;
        screen.space_results.push_back(Err(step_err("hid reopen failed")));

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert_eq!(screen.spaces, 2);
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8, 1, 0]);
        assert!(!env.cfg.disabled_by_failure());
    }

    // Non-Step error on round 1 key_space -> aborts immediately, restores waits, leaves DisableStore clean
    {
        let env = TempCfg::new(Some("246810"));
        let mut screen = MockScreen::new("246810", env.cfg.disabled.clone());
        screen.home_button = true;
        screen.space_results.push_back(Err(other_err("fatal hid error")));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Screen(ScreenError::Other(_))), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 1]);
        assert_eq!(screen.spaces, 1);
        assert!(screen.taps.is_empty());
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn swallowed_digit_retries_once_after_clearing_residual_and_rewrites_disable_before_digit_2() {
    // Digit 2 swallowed once (field stays at 1): clears DisableStore, deletes 1 residual digit,
    // retries from digit 1 with DisableStore re-written strictly before retry's digit 2, and unlocks.
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(2, DigitFault::Swallow)];

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 0]);
        let expected_targets = vec![
            (TapTarget::Digit(1), false),
            (TapTarget::Digit(2), true),
            (TapTarget::Delete, false),
            (TapTarget::Digit(1), false),
            (TapTarget::Digit(2), true),
            (TapTarget::Digit(3), true),
            (TapTarget::Digit(4), true),
            (TapTarget::Digit(5), true),
            (TapTarget::Digit(6), true),
        ];
        let actual: Vec<_> = screen.taps.iter().map(|t| (t.target.clone(), t.disabled_at_tap)).collect();
        assert_eq!(actual, expected_targets);
        assert!(!env.cfg.disabled_by_failure());
        assert!(!env.device_record().exists());
        assert_eq!(screen.quick_waits_calls, 1);
        assert_eq!(screen.restored_waits, vec![42]);
    }

    // Final digit 6 swallowed once (field stays at 5): deletes all 5 residual digits, retries once, unlocks.
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(6, DigitFault::Swallow)];

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 0]);
        let deletes: Vec<_> = screen.taps.iter().filter(|t| t.target == TapTarget::Delete).collect();
        assert_eq!(deletes.len(), 5);
        assert!(deletes.iter().all(|t| !t.disabled_at_tap), "DisableStore must be cleared before deleting residual");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 6]);
        // Retry's digit 1 is tap index 6 (attempt 0 digits) + 5 (deletes) = 11
        assert!(!screen.taps[11].disabled_at_tap, "retry digit 1 must run before writing DisableStore");
        assert!(screen.taps[12..].iter().all(|t| t.disabled_at_tap), "retry digits 2..=6 must observe DisableStore");
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn mid_entry_swallowed_or_partial_double_register_returns_incomplete_and_clears_disable() {
    // Digit 3 swallowed on both attempt 0 and the single retry -> stops with Incomplete(3), clears DisableStore
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(3, DigitFault::Swallow), (6, DigitFault::Swallow)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Incomplete(3)), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 0]);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 1, 2, 3]);
        assert_eq!(screen.taps.iter().filter(|t| t.target == TapTarget::Delete).count(), 2);
        assert!(screen.taps[1].disabled_at_tap && screen.taps[2].disabled_at_tap);
        assert!(!env.cfg.disabled_by_failure());
        assert!(!env.device_record().exists());
        assert_eq!(screen.restored_waits, vec![42]);
    }

    // Digit 2 double-registered (field jumps 1 -> 3 < 6): NEVER retries; stops immediately and clears DisableStore
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(2, DigitFault::DoubleRegister)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Incomplete(2)), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0]);
        assert_eq!(screen.digit_taps(), vec![1, 2]);
        assert!(screen.taps[1].disabled_at_tap);
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.restored_waits, vec![42]);
    }

    // Swallowed digit when DisableStore::clear() fails -> MUST NOT retry
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(2, DigitFault::Swallow)];
        screen.corrupt_disable_record_on_tap = Some((2, env.device_record()));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Incomplete(2)), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0]);
        assert_eq!(screen.digit_taps(), vec![1, 2]);
        assert_eq!(screen.restored_waits, vec![42]);
    }

    // Retry attempt encounters a tap error after digit 2 -> returns Uncertain and keeps DisableStore disabled
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        // Attempt 0: digit 2 swallowed (tap #2); Attempt 1: digit 3 errors (tap #5 = 2 + 3)
        screen.digit_faults = vec![(2, DigitFault::Swallow), (5, DigitFault::TapStepErr)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Uncertain(_)), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0, 0]);
        assert!(env.cfg.disabled_by_failure());
        assert!(env.device_record().exists());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn mid_entry_field_reset_or_missing_is_treated_as_possible_submission() {
    // Field resets to 0 on digit 4, still locked -> WrongPasscode + keep DisableStore, even if field later reads len-1
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(4, DigitFault::ResetFieldToZero)];
        screen.force_field_len_minus_one_after_break = true;

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        // Must NOT press digits 5 or 6 once early break triggers (`last_pressed = false`)
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
        assert!(env.cfg.disabled_by_failure());
        assert!(env.device_record().exists());
        assert_eq!(screen.restored_waits, vec![42]);
    }

    // Field vanishes (-1) on digit 3, still locked -> WrongPasscode + keep DisableStore
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(3, DigitFault::VanishField)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3]);
        assert!(env.cfg.disabled_by_failure());
    }

    // Field vanishes (-1) on digit 3, but phone actually unlocked -> Outcome::Unlocked + clear DisableStore
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(3, DigitFault::VanishField)];
        // First check_lock is post-swipe (still locked), second is confirmation (unlocked)
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: true, uncertain: false, tree: None, view: None }));
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: false, uncertain: false, tree: None, view: None }));

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3]);
        assert!(!env.cfg.disabled_by_failure());
    }

    // Digit 5 double-registered fills a 6-digit passcode (wrong: 123455 != 123456) -> WrongPasscode + keep DisableStore
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(5, DigitFault::DoubleRegister)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5]);
        assert!(env.cfg.disabled_by_failure());
    }

    // Digit 5 double-registered fills a 6-digit passcode (matches 123455) -> Unlocked + clear DisableStore
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123455", env.cfg.disabled.clone());
        screen.digit_faults = vec![(5, DigitFault::DoubleRegister)];

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5]);
        assert!(!env.cfg.disabled_by_failure());
    }
}

#[tokio::test]
async fn mid_entry_screen_error_returns_uncertain_and_keeps_disable() {
    for (fault_digit, fault) in
        [(3, DigitFault::TapStepErr), (2, DigitFault::FieldOtherErr), (6, DigitFault::TapStepErr)]
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.digit_faults = vec![(fault_digit, fault)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Uncertain(_)), "digit={fault_digit}, err={err:?}");
        assert!(env.cfg.disabled_by_failure());
        assert!(env.device_record().exists());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn final_digit_swallowed_returns_incomplete_and_clears_disable() {
    let env = TempCfg::new(Some("123456"));
    let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
    // Final digit swallowed on both attempt 0 (tap #6) and the single retry (tap #12) -> Incomplete(6)
    screen.digit_faults = vec![(6, DigitFault::Swallow), (12, DigitFault::Swallow)];

    let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
    assert!(matches!(err, UnlockError::Incomplete(6)), "{err:?}");
    assert_eq!(screen.home_rounds, vec![0, 0]);
    assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 6]);
    assert_eq!(screen.taps.iter().filter(|t| t.target == TapTarget::Delete).count(), 5);
    assert!(screen.taps[5].disabled_at_tap);
    assert!(!env.cfg.disabled_by_failure());
    assert!(!env.device_record().exists());
    assert_eq!(screen.restored_waits, vec![42]);
}

#[tokio::test]
async fn wrong_passcode_keeps_disable_and_blocks_subsequent_attempt() {
    let env = TempCfg::new(Some("654321"));
    let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());

    let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
    assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
    assert_eq!(screen.digit_taps(), vec![6, 5, 4, 3, 2, 1]);
    assert!(env.cfg.disabled_by_failure());
    assert_eq!(screen.restored_waits, vec![42]);

    // Reason file on disk was updated from the in-progress sentinel to the wrong-passcode reason.
    let record = std::fs::read_to_string(env.device_record()).unwrap();
    assert!(
        record.contains("整串密码输完仍是锁屏状态")
            || record.contains("still locked after entering the whole passcode"),
        "unexpected disable record text: {record}"
    );

    // Subsequent call short-circuits immediately with Disabled and does not touch the screen.
    let prev_swipes = screen.swipes;
    let prev_taps = screen.taps.len();
    let err2 = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
    assert!(matches!(err2, UnlockError::Disabled), "{err2:?}");
    assert_eq!(screen.swipes, prev_swipes);
    assert_eq!(screen.taps.len(), prev_taps);
}

#[tokio::test]
async fn confirm_lock_check_errors_are_treated_as_still_locked() {
    // Transient errors during confirmation poll, then unlocked before deadline -> Unlocked
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: true, uncertain: false, tree: None, view: None }));
        screen.check_lock_queue.push_back(Err(step_err("transient 1")));
        screen.check_lock_queue.push_back(Err(other_err("transient 2")));
        // Next poll falls through to live state (unlocked).

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure());
    }

    // Persistent errors throughout unlock_confirm -> WrongPasscode + keep DisableStore
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: true, uncertain: false, tree: None, view: None }));
        // Return errors indefinitely rather than queueing a fixed count (150 ms / 1 ms poll on Windows can exceed 100).
        screen.check_lock_fallback_err = Some("lock check failed");

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure());
    }
}

#[tokio::test]
async fn delayed_passcode_field_registration_succeeds_across_polls() {
    let env = TempCfg::new(Some("1234"));
    let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
    // After tapping digit 1: stale (0), animation blip (None), then live (1)
    screen.field_queue.push_back(Ok(Some((4, 0))));
    screen.field_queue.push_back(Ok(None));

    assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
    assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    assert!(!env.cfg.disabled_by_failure());
}

#[tokio::test]
async fn wake_step_error_retries_but_other_error_aborts_immediately() {
    // Step error on round 0 swipe -> retries round 1 and succeeds
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.swipe_results.push_back(Err(step_err("point.x != INFINITY")));

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.home_rounds, vec![0, 1]);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // Other error on round 0 press_home -> aborts immediately without retry, restores waits, DisableStore clean
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.home_results.push_back(Err(other_err("fatal transport")));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Screen(ScreenError::Other(_))), "{err:?}");
        assert_eq!(screen.home_rounds, vec![0]);
        assert!(screen.taps.is_empty());
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn ensure_unlocked_gating_unavailable_untrusted_uncertain_and_dismissed_cover_sheet() {
    // reports_locked Unavailable -> NotLocked; non-Unavailable error propagates
    {
        let env = TempCfg::new(Some("1234"));
        assert!(env.cfg.enabled());
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reports_locked_err = Some("wda down");
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::NotLocked);
        assert_eq!(screen.quick_waits_calls, 0);
    }

    // reports_locked=false + untrusted + check_lock non-Unavailable error propagates
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.locked = false;
        screen.trusted = false;
        screen.check_lock_queue.push_back(Err(other_err("unexpected lock check failure")));
        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Screen(ScreenError::Other(_))), "{err:?}");
        assert_eq!(screen.quick_waits_calls, 0);
    }

    // reports_locked=false + untrusted + check_lock confirms unlocked -> NotLocked
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.locked = false;
        screen.trusted = false;
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::NotLocked);
        assert_eq!(screen.check_lock_calls, vec![(Some(false), false)]);
        assert_eq!(screen.quick_waits_calls, 0);
    }

    // reports_locked=false + untrusted + check_lock uncertain:
    // without passcode -> NotLocked (do not false-alarm Notification Center)
    {
        let env = TempCfg::new(None);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.locked = false;
        screen.trusted = false;
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: false, uncertain: true, tree: None, view: None }));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::NotLocked);
        assert_eq!(screen.quick_waits_calls, 0);
    }

    // reports_locked=false + untrusted + check_lock uncertain + valid passcode -> enters unlock and succeeds
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reported_locked = Some(false);
        screen.trusted = false;
        // Pre-unlock check_lock(Some(false), false) returns uncertain; post-swipe check_lock(None, false) also
        // returns uncertain (must NOT short-circuit to Unlocked without entering passcode).
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: false, uncertain: true, tree: None, view: None }));
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: false, uncertain: true, tree: None, view: None }));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.check_lock_calls[0], (Some(false), false));
        assert_eq!(screen.check_lock_calls[1], (None, false));
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // reports_locked=false + untrusted + check_lock Unavailable -> NotLocked
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.locked = false;
        screen.trusted = false;
        screen.check_lock_queue.push_back(Err(unavailable_err("gone")));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::NotLocked);
        assert_eq!(screen.quick_waits_calls, 0);
    }

    // Home dismissed Notification Center: post-swipe check_lock returns unlocked+certain -> Unlocked with 0 digit taps
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: false, uncertain: false, tree: None, view: None }));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(screen.taps.is_empty());
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.restored_waits, vec![42]);
    }
}

#[tokio::test]
async fn check_tree_reuse_fallback_refetch_invalid_layout_and_reads_cheaply() {
    // Full keypad + field in check.tree -> unlocks without calling elements()
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.check_lock_queue.push_back(Ok(LockCheck {
            locked: true,
            uncertain: false,
            tree: Some(keypad_source(4, 0, true)),
            view: None,
        }));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.elements_calls, 0);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // Partial check.tree (missing keypad) -> falls back to elements() once in round 0 and unlocks
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.check_lock_queue.push_back(Ok(LockCheck {
            locked: true,
            uncertain: false,
            tree: Some(keypad_source(4, 0, false)),
            view: None,
        }));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(
            screen.home_rounds,
            vec![0],
            "incomplete check.tree must re-read in round 0, not burn another round"
        );
        assert_eq!(screen.elements_calls, 1);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // elements() omits SecureTextField -> falls back to Screen::passcode_field() and unlocks
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.with_field_in_elements = false;
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // Non-phone-grid keypad layout -> 0 digits pressed across all 3 rounds -> NoKeypad
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.invalid_layout = true;
        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
        assert!(screen.taps.is_empty());
        assert!(!env.cfg.disabled_by_failure());
    }

    // reads_cheaply polls elements() and returns promptly without waiting out a long swipe_settle
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.swipe_settle = Duration::from_secs(5);
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.elements_until_keypad = 2;

        let started = std::time::Instant::now();
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        // the bound is the settle itself: a loaded CI machine needs more than a second for the rest
        let elapsed = started.elapsed();
        assert!(elapsed < env.cfg.timing.swipe_settle, "reads_cheaply waited too long: {elapsed:?}");
        assert!(screen.elements_calls >= 3);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }
}

#[tokio::test]
async fn restore_waits_error_does_not_mask_outcome_and_passcode_validation() {
    // restore_waits error logs a warning but preserves Ok(Outcome::Unlocked)
    {
        let env = TempCfg::new(Some("  0429 \n"));
        let mut screen = MockScreen::new("0429", env.cfg.disabled.clone());
        screen.restore_waits_err = true;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.restored_waits, vec![42]);
        assert_eq!(screen.digit_taps(), vec![0, 4, 2, 9]);
    }

    // Missing passcode file -> NoPasscode
    {
        let env = TempCfg::new(None);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        assert!(matches!(ensure_unlocked(&mut screen, &env.cfg).await, Err(UnlockError::NoPasscode)));
    }

    // Too short or non-digit passcode -> NotDigits
    for bad in ["123", "", "12a4", "12 34"] {
        let env = TempCfg::new(Some(bad));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        assert!(matches!(ensure_unlocked(&mut screen, &env.cfg).await, Err(UnlockError::NotDigits)), "bad={bad:?}");
    }
}

/// The sideways keypad left in the panel's portrait points (the screen didn't turn it) is no phone keypad: no round
/// presses any key, and nothing counts against the passcode
#[tokio::test]
async fn sideways_keypad_left_unturned_types_nothing() {
    let env = TempCfg::new(Some("123456"));
    let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
    screen.pad = SIDEWAYS_UNTURNED_PAD;
    let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
    assert!(matches!(err, UnlockError::NoKeypad), "{err:?}");
    assert!(screen.taps.is_empty(), "{:?}", screen.taps);
    assert!(!env.cfg.disabled_by_failure());
}

/// When the phone turned after `view()` (stale portrait `430x932`), `check_lock()` carries the rotated read's
/// `view` (`932x430`) so `Tree::of` does not clip keys/buttons past x=430.
#[tokio::test]
async fn check_lock_view_overrides_stale_round_view_for_tree_clipping() {
    // Landscape keypad on a 932x430 screen: columns 2 & 3 (and 0) lie at x > 430, which a stale 430x932 view clips.
    let landscape_pad: [(i64, i64); 10] = [
        (466, 360), // 0
        (366, 150), // 1
        (466, 150), // 2
        (566, 150), // 3
        (366, 220), // 4
        (466, 220), // 5
        (566, 220), // 6
        (366, 290), // 7
        (466, 290), // 8
        (566, 290), // 9
    ];
    let landscape_size = elements::ScreenSize { width: 932.0, height: 430.0 };
    let build_source = || {
        let mut children: Vec<elements::Node> = landscape_pad
            .iter()
            .enumerate()
            .map(|(d, (cx, cy))| elements::Node {
                kind: "Key".into(),
                label: d.to_string(),
                frame: elements::Rect { x: (*cx - 30) as f64, y: (*cy - 30) as f64, w: 60.0, h: 60.0 },
                ..Default::default()
            })
            .collect();
        children.push(elements::Node {
            kind: "SecureTextField".into(),
            value: "共4位数，已输入0位".into(),
            frame: elements::Rect { x: 350.0, y: 80.0, w: 230.0, h: 30.0 },
            ..Default::default()
        });
        elements::Source {
            roots: vec![elements::Node {
                kind: "Application".into(),
                name: "SpringBoard".into(),
                frame: elements::Rect { x: 0.0, y: 0.0, w: landscape_size.width, h: landscape_size.height },
                children,
                ..Default::default()
            }],
            ..Default::default()
        }
    };

    // With `view: Some(landscape_size)`, `check.tree` is parsed in the landscape view: 0 extra `elements()` reads.
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.pad = landscape_pad;
        screen.check_lock_queue.push_back(Ok(LockCheck {
            locked: true,
            uncertain: false,
            tree: Some(build_source()),
            view: Some(elements::View::from(landscape_size)),
        }));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.elements_calls, 0);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // Without `check.view` (`None`), stale portrait `view()` clips the right columns (x > 430), forcing a re-read.
    {
        let env = TempCfg::new(Some("1234"));
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.pad = landscape_pad;
        screen.check_lock_queue.push_back(Ok(LockCheck {
            locked: true,
            uncertain: false,
            tree: Some(build_source()),
            view: None,
        }));
        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.elements_calls, 1);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }
}

/// Batch 2 sub-item A: `reads_cheaply()` reuses the complete `keypad + passcode_field` elements read during the
/// swipe-settle loop once `check_lock(None, false)` confirms the phone is still locked (0 redundant `elements()`),
/// still exits with 0 digit taps if `check_lock(None, false)` reports unlocked, and falls back to `elements()` when
/// the `reads_cheaply()` loop timed out without a complete keypad + field.
#[tokio::test]
async fn reads_cheaply_reuses_complete_elements_after_lock_check_and_respects_unlocked_or_incomplete() {
    // 1. Complete keypad + field found on poll #3 -> reused directly after `check_lock(None, false)` (exact 3 reads,
    //    NOT 4).
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.swipe_settle = Duration::from_secs(5);
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.elements_until_keypad = 2;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(
            screen.elements_calls, 3,
            "must reuse elements from reads_cheaply loop after check_lock confirms locked"
        );
        assert!(screen.check_lock_calls.contains(&(None, false)));
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // 2. Complete keypad + field read in loop, then `check_lock(None, false)` confirms unlocked -> returns Unlocked
    //    with 0 digit taps (never skips lock confirmation!).
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.swipe_settle = Duration::from_secs(5);
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: false, uncertain: false, tree: None, view: None }));

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.elements_calls, 1);
        assert!(screen.taps.is_empty(), "unlocked check_lock must return immediately without tapping any digit");
    }

    // 3. `reads_cheaply` loop times out with incomplete elements (no keypad yet) -> falls back to `elements()` in
    //    round 0 after `check_lock(None, false)` confirms locked (NOT burning round 1) and unlocks cleanly.
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.swipe_settle = Duration::ZERO;
        env.cfg.timing.poll = Duration::from_millis(1);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        // Poll 1 (inside reads_cheaply loop) returns empty; poll 2 (post-check_lock fallback) returns full keypad!
        screen.elements_until_keypad = 1;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(
            screen.elements_calls, 2,
            "incomplete cheap_els must fall back to a fresh elements() read after check_lock"
        );
        assert_eq!(screen.home_rounds, vec![0], "fallback must happen in round 0, not burn another round");
        assert_eq!(screen.swipes, 1);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // 4. `reads_cheaply` loop sees keypad WITHOUT `passcode_field`: poll must NOT stop early nor reuse
    //    keypad-only elements without re-reading once both keypad and field are present (round 0 only).
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.swipe_settle = Duration::ZERO;
        env.cfg.timing.poll = Duration::from_millis(1);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.elements_without_field_calls = 1;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.elements_calls, 2, "keypad-only cheap_els must trigger a fallback elements() read");
        assert_eq!(screen.home_rounds, vec![0]);
        assert_eq!(screen.swipes, 1);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }

    // 5. `reads_cheaply` with a long swipe_settle keeps polling past a keypad-only read until `passcode_field`
    //    appears too, then reuses that complete read without an extra post-check_lock `elements()`.
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.swipe_settle = Duration::from_secs(5);
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.elements_without_field_calls = 1;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(
            screen.elements_calls, 2,
            "reads_cheaply poll must wait for passcode_field in addition to keypad, then reuse the complete read"
        );
        assert_eq!(screen.home_rounds, vec![0]);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
    }
}

/// Batch 2 sub-item B: bounded final-field retry at `enter_rest` handles transient `Ok(None)` right after closing HID,
/// catches late unlock during `Ok(None)` retries via `check_lock(None, true)`, and strictly preserves anti-false-retry
/// red lines (wrong passcode `Some((_, 0))` stops immediately, `Err(_)` disables without retry, persistent `None`
/// disables, early break never retries).
#[tokio::test]
async fn enter_rest_final_field_retry_recovers_transient_none_and_late_unlock_without_weakening_safety() {
    // 1. Final digit swallowed, and the first 2 post-close-HID `passcode_field()` reads transiently return `Ok(None)`
    //    before the 3rd returns `Some((4, 3))` -> classifies as `Swallowed(4)`, clears DisableStore, retries once, and
    //    unlocks!
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.key_confirm = Duration::from_millis(500);
        env.cfg.timing.unlock_confirm = Duration::ZERO;
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        // Swallow digit 4 on attempt 1 (4th digit tap overall).
        screen.digit_faults = vec![(4, DigitFault::Swallow)];
        // Queue exact responses for digits 1..3 (1, 2, 3) followed by 2 transient `None`s on final check, then live `Some((4, 3))`.
        screen.field_queue.push_back(Ok(Some((4, 1))));
        screen.field_queue.push_back(Ok(Some((4, 2))));
        screen.field_queue.push_back(Ok(Some((4, 3))));
        screen.field_queue.push_back(Ok(None));
        screen.field_queue.push_back(Ok(None));

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure(), "transient None before confirmed Swallowed(4) must not leave disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 1, 2, 3, 4]);
    }

    // 2. Late unlock: `unlock_confirm` expires while still locked, then `passcode_field()` returns `Ok(None)` because
    //    the lock screen just dismissed; the strict `check_lock(None, true)` inside the retry sees `locked=false` ->
    //    returns `Outcome::Unlocked` and clears `DisableStore` (no false `WrongPasscode`!), and MUST pass `strict=true`.
    {
        let mut env = TempCfg::new(Some("1234"));
        env.cfg.timing.key_confirm = Duration::from_millis(500);
        // Zero confirm window makes the post-final-digit loop poll `check_lock` deterministically once regardless of
        // OS timer granularity (e.g. Windows ~15.6 ms ticks).
        env.cfg.timing.unlock_confirm = Duration::ZERO;
        env.cfg.timing.poll = Duration::from_millis(3);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        // Post-swipe check_lock(None, false) -> locked; single unlock_confirm poll -> locked; then late unlock!
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: true, uncertain: false, tree: None, view: None }));
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: true, uncertain: false, tree: None, view: None }));
        // Force entering final `Ok(None)` check with a queued `Ok(None)` so the retry `check_lock` is guaranteed to run.
        screen.field_queue.push_back(Ok(Some((4, 1))));
        screen.field_queue.push_back(Ok(Some((4, 2))));
        screen.field_queue.push_back(Ok(Some((4, 3))));
        screen.field_queue.push_back(Ok(None));

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure(), "late unlock during final field retry must clear DisableStore");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4]);
        assert_eq!(screen.passcode_field_calls, 4, "must have reached the final Ok(None) field check");
        assert_eq!(screen.check_lock_calls[0], (None, false));
        assert!(
            screen.check_lock_calls[1..].iter().all(|&c| c == (None, true)),
            "every post-final-digit check_lock (including Ok(None) late-unlock retry) must use strict=true: {:?}",
            screen.check_lock_calls
        );
    }

    // 3. Wrong passcode: `passcode_field()` returns `Some((4, 0))` -> stops immediately on the first read (no extra
    //    polling until timeout), returns `WrongPasscode`, and keeps `DisableStore` disabled (never retries!).
    {
        let mut env = TempCfg::new(Some("9999"));
        env.cfg.timing.key_confirm = Duration::from_millis(500);
        env.cfg.timing.unlock_confirm = Duration::ZERO;
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "wrong passcode must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![9, 9, 9, 9], "must never retry after wrong submission");
        assert_eq!(
            screen.passcode_field_calls, 4,
            "3 reads for digits 1..3 + exactly 1 final read returning 0 (must break immediately without retrying)"
        );
    }

    // 4. Persistent `Ok(None)` until `key_confirm` expires while strict `check_lock` errors or stays locked ->
    //    returns `WrongPasscode`, keeps `DisableStore` disabled, and every retry check uses `strict=true`.
    {
        let mut env = TempCfg::new(Some("9999"));
        env.cfg.timing.key_confirm = Duration::ZERO;
        env.cfg.timing.unlock_confirm = Duration::ZERO;
        env.cfg.timing.poll = Duration::from_millis(3);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.field_queue.push_back(Ok(Some((4, 1))));
        screen.field_queue.push_back(Ok(Some((4, 2))));
        screen.field_queue.push_back(Ok(Some((4, 3))));
        screen.field_queue.push_back(Ok(None));
        // First check_lock is post-swipe (locked); subsequent strict checks error -> treated as still locked!
        screen.check_lock_queue.push_back(Ok(LockCheck { locked: true, uncertain: false, tree: None, view: None }));
        screen.check_lock_queue.push_back(Err(other_err("lockdown transient error")));
        screen.check_lock_queue.push_back(Err(other_err("lockdown transient error")));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "persistent None + check_lock errors must stay disabled");
        assert_eq!(screen.digit_taps(), vec![9, 9, 9, 9]);
        assert_eq!(screen.check_lock_calls.len(), 3);
        assert!(screen.check_lock_calls[1..].iter().all(|&c| c == (None, true)));
    }

    // 5. `#472` safety gap 1: final `passcode_field()` returns `Err(_)` after `unlock_confirm` expires ->
    //    MUST return `WrongPasscode`, keep `DisableStore` disabled, and NEVER treat `Err(_)` as `Swallowed(len)`.
    {
        let mut env = TempCfg::new(Some("9999"));
        env.cfg.timing.key_confirm = Duration::from_millis(500);
        env.cfg.timing.unlock_confirm = Duration::ZERO;
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("1234", env.cfg.disabled.clone());
        screen.field_queue.push_back(Ok(Some((4, 1))));
        screen.field_queue.push_back(Ok(Some((4, 2))));
        screen.field_queue.push_back(Ok(Some((4, 3))));
        screen.field_queue.push_back(Err(step_err("ax read failed on final check")));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "final field Err must yield WrongPasscode, got {err:?}");
        assert!(env.cfg.disabled_by_failure(), "final field Err must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![9, 9, 9, 9], "final field Err must never retry");
        assert_eq!(screen.passcode_field_calls, 4, "must stop immediately on Err without polling");
    }
}

/// Batch 2b (E-1): happy path for 6-digit passcode (merges `d2..d5` into 1 confirmation read, keeping `d1` and `d6`
/// individual), slow UI settling (`1 -> 3 -> 4 -> 5`) without premature exit, wider gap on adjacent identical digits
/// (`merged_same_key_gap`), and switch-off reverting to 5 individual confirmation reads.
#[tokio::test]
async fn merged_leading_digits_happy_path_slow_settle_same_key_gap_and_switch_off() {
    // 1. 6-digit all registered with merged middle digits: only 2 `passcode_field()` reads total (after d1 and d5).
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.merges_leading_digits = true;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 6]);
        // DisableStore must still be unset on digit 1 and set on digits 2..6!
        assert!(!screen.taps[0].disabled_at_tap, "d1 runs before DisableStore is written");
        assert!(screen.taps[1..].iter().all(|t| t.disabled_at_tap), "d2..d6 must run after DisableStore is written");
        assert_eq!(
            screen.field_calls_on_digit_tap,
            vec![1, 5],
            "must confirm only after d1 and once after merged batch d2..d5"
        );
    }

    // 2. Slow UI settling during merged batch confirmation (`1 -> 3 -> 4 -> 5`): must NOT exit early on `3` or `4`!
    {
        let mut env = TempCfg::new(Some("123456"));
        env.cfg.timing.key_confirm = Duration::from_millis(500);
        env.cfg.timing.poll = Duration::from_millis(2);
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.field_queue.push_back(Ok(Some((6, 1)))); // d1 confirm
        screen.field_queue.push_back(Ok(Some((6, 3)))); // transient during batch settle
        screen.field_queue.push_back(Ok(Some((6, 4)))); // transient 4 (must NOT misclassify as single-miss!)
        screen.field_queue.push_back(Ok(Some((6, 5)))); // settled at expected_after = 5

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 6], "slow settling must not trigger spurious retry");
        assert_eq!(screen.field_calls_on_digit_tap, vec![1, 5, 5, 5]);
    }

    // 3. Adjacent identical digits inside the merged batch (`122345`: `d2 == d3 == 2`) use `merged_same_key_gap`,
    //    while distinct consecutive digits (`d3 -> d4`, `d4 -> d5`) use `merged_key_gap`.
    {
        let mut env = TempCfg::new(Some("122345"));
        // Wide separation keeps the assertion reliable even with Windows ~15.6 ms timer granularity and CI jitter.
        env.cfg.timing.merged_key_gap = Duration::from_millis(5);
        env.cfg.timing.merged_same_key_gap = Duration::from_millis(120);
        let mut screen = MockScreen::new("122345", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.digit_taps(), vec![1, 2, 2, 3, 4, 5]);
        let gap_2_3 = screen.digit_tap_times[2].duration_since(screen.digit_tap_times[1]);
        let gap_3_4 = screen.digit_tap_times[3].duration_since(screen.digit_tap_times[2]);
        let gap_4_5 = screen.digit_tap_times[4].duration_since(screen.digit_tap_times[3]);
        assert!(
            gap_2_3 >= Duration::from_millis(100),
            "identical adjacent digits d2->d3 must wait merged_same_key_gap (120ms), got {gap_2_3:?}"
        );
        assert!(
            gap_3_4 < Duration::from_millis(90) && gap_4_5 < Duration::from_millis(90),
            "distinct adjacent digits should use shorter merged_key_gap (5ms): d3->d4={gap_3_4:?}, d4->d5={gap_4_5:?}"
        );
    }

    // 4. Switch disabled (`merges_leading_digits == false`, matching WDA or `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS=0`):
    //    confirms every digit d1..d5 individually (`[1, 2, 3, 4, 5]`).
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = false;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(screen.field_calls_on_digit_tap, vec![1, 2, 3, 4, 5]);
    }
}

/// Batch 2b (E-1): single-digit miss (`got == expected_after - 1`) clears `DisableStore`, deletes residual digits,
/// and retries STRICTLY digit-by-digit (`retried = true`, never merging again); a second drop on the retry stops with
/// `UnlockError::Incomplete` (keeping `DisableStore` cleared, no third attempt).
#[tokio::test]
async fn merged_leading_digits_single_miss_falls_back_to_digit_by_digit_and_second_miss_stops() {
    // 1. Attempt 1 drops 1 key in `d2..d5` (`got == 4 == expected - 1`) -> clears DisableStore, clears 4 residual
    //    digits, retries strictly digit-by-digit (every digit confirmed individually) and unlocks!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.merges_leading_digits = true;
        screen.digit_faults = vec![(3, DigitFault::Swallow)]; // d3 dropped during merged batch -> got = 4

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure());
        // Attempt 1 tapped d1..d5 (5 digits, stopped before d6), then cleared 4 residual digits, then attempt 2 tapped d1..d6.
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 1, 2, 3, 4, 5, 6]);
        let deletes = screen.taps.iter().filter(|t| t.target == TapTarget::Delete).count();
        assert_eq!(deletes, 4, "must clear all 4 residual digits before digit-by-digit retry");
        // Verify attempt 2 confirmed EVERY digit individually (after digit taps 6, 7, 8, 9, 10 — never merged again!).
        for digit_idx in [6usize, 7, 8, 9, 10] {
            assert!(
                screen.field_calls_on_digit_tap.contains(&digit_idx),
                "retry attempt must confirm every digit individually (missing confirm after digit tap #{digit_idx}): {:?}",
                screen.field_calls_on_digit_tap
            );
        }
    }

    // 2. Fallback retry also drops a digit (attempt 1 merged drops d4 -> got 4; attempt 2 digit-by-digit drops d3) ->
    //    returns `UnlockError::Incomplete(3)`, clears DisableStore, and does NOT attempt a 3rd time.
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.merges_leading_digits = true;
        // Tap #4 = d4 on attempt 1 (merged); taps 6, 7, 8 = d1, d2, d3 on attempt 2 (digit-by-digit).
        screen.digit_faults = vec![(4, DigitFault::Swallow), (8, DigitFault::Swallow)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Incomplete(3)), "expected Incomplete(3), got {err:?}");
        assert!(!env.cfg.disabled_by_failure(), "confirmed non-submission drop on retry must clear DisableStore");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 1, 2, 3]);
    }
}

/// Batch 2b (E-1) strict safety mathematical boundary:
/// - 2 missing (`got == 3`), whole-batch dropped / double-register-submit-plus-1 (`got == 1`), reset (`got == 0`),
///   1 extra (`got == 6`), 1-swallow+1-double (`got == 5` wrong content -> max 1 submission), unreadable (`Ok(None)`),
///   and `passcode_field()` `Err` MUST NEVER clear `DisableStore` or retry (unless strict `check_lock` confirms unlocked).
#[tokio::test]
async fn merged_leading_digits_unsafe_counts_and_errors_keep_disabled_without_retry() {
    // 1. 2 digits dropped in batch (`got == 3 == expected - 2`) -> NO d6, WrongPasscode, KEEP DisableStore disabled!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.digit_faults = vec![(2, DigitFault::Swallow), (4, DigitFault::Swallow)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "2 dropped digits must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5], "must NOT press d6 or retry");
    }

    // 2. Whole batch dropped (`got == 1`) -> NO d6, WrongPasscode, KEEP DisableStore disabled!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.digit_faults = vec![
            (2, DigitFault::Swallow),
            (3, DigitFault::Swallow),
            (4, DigitFault::Swallow),
            (5, DigitFault::Swallow),
        ];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "whole-batch drop (got=1) must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5]);
    }

    // 3. Double-register x2 triggers submission (6 digits -> reset to 0) then trailing d5 adds 1 -> `got == 1`!
    //    Mathematically indistinguishable from whole-batch drop: MUST keep DisableStore disabled and NEVER retry!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        // d1(1) + d2(2->3) + d3(2->5) + d4(1->6 submit wrong & clear to 0) + d5(1->1) => live_field == 1!
        screen.digit_faults = vec![(2, DigitFault::DoubleRegister), (3, DigitFault::DoubleRegister)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "double-register submit leaving got=1 must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5], "must NOT press d6 or retry after submission");
    }

    // 4. 1 extra digit (`got == 6 == len`, e.g. d5 double-registered -> submitted wrong and reset to 0, or mocked `6`):
    //    (a) still locked -> NO d6, WrongPasscode, KEEP DisableStore disabled.
    {
        let mut env = TempCfg::new(Some("123456"));
        env.cfg.timing.key_confirm = Duration::ZERO;
        env.cfg.timing.unlock_confirm = Duration::ZERO;
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.field_queue.push_back(Ok(Some((6, 1))));
        screen.field_queue.push_back(Ok(Some((6, 6))));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "got==len while locked must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5], "must NOT press d6 when got==len");
    }

    //    (b) 1 extra digit caused early submission that actually UNLOCKED (e.g. passcode `122345` where d2 double-registered) ->
    //        NO d6, `unlock_confirm` sees unlocked, returns `Outcome::Unlocked` and clears DisableStore.
    {
        let env = TempCfg::new(Some("122345"));
        let mut screen = MockScreen::new("122345", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        // d1=1, d2=2(double -> 1,2,2), d3=2 -> wrong; better: expected="122234", code="122345":
        // Simulate d5 causing unlock by queueing field=None (locked=false) after d2..d5!
        screen.digit_faults = vec![(5, DigitFault::DoubleRegister)];
        // Override expected so `1,2,2,3,4,4` matches!
        screen.expected = "122344".into();

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.digit_taps(), vec![1, 2, 2, 3, 4], "already unlocked on batch must NOT press d6");
    }

    // 5. 1 swallow + 1 double-register coincides at `got == 5 == expected_after` (wrong content):
    //    d6 pressed once -> wrong submission -> WrongPasscode, KEEP DisableStore disabled, NEVER submits twice!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        // d2 swallowed, d3 double-registered -> entered = [1, 3, 3, 4, 5] (len 5 == expected_after!).
        screen.digit_faults = vec![(2, DigitFault::Swallow), (3, DigitFault::DoubleRegister)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "wrong submission after swallow+double must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5, 6], "hard ceiling: at most 1 submission, never retried");
    }

    // 6. Unreadable passcode field (`Ok(None)` until `key_confirm` expires):
    //    (a) still locked -> NO d6, WrongPasscode, KEEP DisableStore disabled.
    {
        let mut env = TempCfg::new(Some("123456"));
        env.cfg.timing.key_confirm = Duration::ZERO;
        env.cfg.timing.unlock_confirm = Duration::ZERO;
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.field_queue.push_back(Ok(Some((6, 1))));
        screen.field_queue.push_back(Ok(None));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "unreadable field after batch must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5]);
    }

    // 7. `passcode_field()` returns `Err(...)` after merged batch -> NO d6, `Uncertain`, KEEP DisableStore disabled!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.field_queue.push_back(Ok(Some((6, 1))));
        screen.field_queue.push_back(Err(other_err("ax read failed after batch")));

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Uncertain(_)), "field Err must return Uncertain, got {err:?}");
        assert!(env.cfg.disabled_by_failure(), "field Err after batch must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4, 5], "must NOT press d6 after field Err");
    }
}

/// Batch 2b (E-1): mid-batch rotation change (`TapStepErr`, matching `NativeScreen::tap`'s `RotationPin::for_tap`
/// error) or HID send failure (`TapOtherErr`) aborts the batch immediately without sending remaining keys and keeps
/// `DisableStore` disabled.
#[tokio::test]
async fn merged_leading_digits_mid_batch_rotation_or_send_error_aborts_immediately() {
    // 1. Mid-batch rotation change on d3 (`TapStepErr`): aborts before d4, d5, d6!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.digit_faults = vec![(3, DigitFault::TapStepErr)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Uncertain(_)), "mid-batch rotation error must yield Uncertain, got {err:?}");
        assert!(env.cfg.disabled_by_failure(), "mid-batch rotation error must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3], "must stop immediately on d3 error without sending d4..d6");
    }

    // 2. Mid-batch HID transport send error on d4 (`TapOtherErr`): aborts before d5, d6!
    {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.digit_faults = vec![(4, DigitFault::TapOtherErr)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::Uncertain(_)), "mid-batch send error must yield Uncertain, got {err:?}");
        assert!(env.cfg.disabled_by_failure(), "mid-batch send error must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![1, 2, 3, 4], "must stop immediately on d4 error without sending d5..d6");
    }
}

/// Batch 2b (E-1): 4-digit passcode (middle batch has 2 digits `d2, d3`, `expected_after = 3`) covers happy path,
/// single-digit miss (`got == 2`) fallback to digit-by-digit retry, and 2-digit / whole-batch miss (`got == 1`)
/// keeping `DisableStore` disabled.
#[tokio::test]
async fn merged_leading_digits_four_digit_passcode_covers_all_outcomes() {
    // 1. 4-digit all registered -> 2 `passcode_field()` reads (`[1, 3]`), unlocks!
    {
        let env = TempCfg::new(Some("2468"));
        let mut screen = MockScreen::new("2468", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.merges_leading_digits = true;

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 8]);
        assert_eq!(screen.field_calls_on_digit_tap, vec![1, 3]);
    }

    // 2. 4-digit single miss (`got == 2 == expected - 1`) -> clears DisableStore, clears 2 residual digits,
    //    retries digit-by-digit (`d1, d2, d3` each confirmed) -> unlocks!
    {
        let env = TempCfg::new(Some("2468"));
        let mut screen = MockScreen::new("2468", env.cfg.disabled.clone());
        screen.reads_cheaply = true;
        screen.merges_leading_digits = true;
        screen.digit_faults = vec![(2, DigitFault::Swallow)];

        assert_eq!(ensure_unlocked(&mut screen, &env.cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!env.cfg.disabled_by_failure());
        assert_eq!(screen.digit_taps(), vec![2, 4, 6, 2, 4, 6, 8]);
        let deletes = screen.taps.iter().filter(|t| t.target == TapTarget::Delete).count();
        assert_eq!(deletes, 2);
        for digit_idx in [4usize, 5, 6] {
            assert!(
                screen.field_calls_on_digit_tap.contains(&digit_idx),
                "4-digit retry must confirm every digit individually: {:?}",
                screen.field_calls_on_digit_tap
            );
        }
    }

    // 3. 4-digit whole-batch miss (`got == 1 == expected - 2`) -> NO d4, WrongPasscode, KEEP DisableStore disabled!
    {
        let env = TempCfg::new(Some("2468"));
        let mut screen = MockScreen::new("2468", env.cfg.disabled.clone());
        screen.merges_leading_digits = true;
        screen.digit_faults = vec![(2, DigitFault::Swallow), (3, DigitFault::Swallow)];

        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::WrongPasscode), "{err:?}");
        assert!(env.cfg.disabled_by_failure(), "4-digit got==1 must keep DisableStore disabled");
        assert_eq!(screen.digit_taps(), vec![2, 4, 6]);
    }
}

/// #471: a keypad whose passcode field isn't recognized (a language not known yet) is not «couldn't bring up the
/// keypad», whose StandBy hint sends the user the wrong way. Nothing is typed, nothing counts against the passcode
#[tokio::test]
async fn keypad_with_an_unrecognized_field_has_its_own_error() {
    for cheap in [false, true] {
        let env = TempCfg::new(Some("123456"));
        let mut screen = MockScreen::new("123456", env.cfg.disabled.clone());
        screen.reads_cheaply = cheap;
        screen.with_field_in_elements = false;
        screen.field_queue = (0..3).map(|_| Ok(None)).collect();
        let err = ensure_unlocked(&mut screen, &env.cfg).await.unwrap_err();
        assert!(matches!(err, UnlockError::NoPasscodeField), "cheap={cheap}: {err:?}");
        assert_eq!(screen.home_rounds, vec![0, 1, 2]);
        assert!(screen.taps.is_empty(), "{:?}", screen.taps);
        assert!(!env.cfg.disabled_by_failure());
        for lang in [ictl_l10n::Lang::Zh, ictl_l10n::Lang::En] {
            let text = ictl_l10n::with_lang(lang, || err.to_string());
            assert!(!text.contains("StandBy") && !text.contains("待机显示"), "{text}");
        }
    }
}
