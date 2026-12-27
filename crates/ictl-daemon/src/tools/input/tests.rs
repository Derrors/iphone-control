use std::sync::Mutex;

use super::super::*;
use super::search::*;
use super::text::*;

/// Settings' list with 「隐私与安全」 at `y` (its center), between two other rows
fn settings_at(y: f64) -> Tree {
    let row = |label: &str, y: f64| {
        format!(
            r#"<XCUIElementTypeButton type="XCUIElementTypeButton" name="{label}" label="{label}" x="20" y="{}" width="400" height="51"/>"#,
            y - 25.5
        )
    };
    let rows = [row("SOS紧急联络", y - 52.0), row("隐私与安全", y), row("钱包与Apple Pay", y + 86.0)].concat();
    let xml = format!(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="设置" label="设置" x="0" y="0" width="440" height="956"><XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="0" width="440" height="956">{rows}</XCUIElementTypeTable></XCUIElementTypeApplication>"#
    );
    elements::parse_tree(&xml, ScreenSize { width: 440.0, height: 956.0 })
}

/// What [`target_at_rest`] read (how many times) and where it left the target, the reads coming from `ys` (None:
/// a failed read)
async fn rest_from(first: f64, ys: &[Option<f64>]) -> (usize, Option<i64>) {
    let mut reads = ys.iter().copied();
    let mut n = 0;
    let pace = (Duration::from_millis(1), Duration::from_millis(200));
    let tree = target_at_rest(settings_at(first), (elements::Selector::text("隐私与安全"), 0), pace, async || {
        n += 1;
        reads.next().flatten().map(settings_at)
    })
    .await;
    (n, target_place(&tree, elements::Selector::text("隐私与安全"), 0).map(|(c, _)| c.1))
}

/// Found by scrolling, the row is tapped only once it is where it was a read before: a list still creeping by a
/// point or two counts as stopped for the scroll search, and a tap on it only stops it (Settings, iOS 27.2.1)
#[tokio::test]
async fn a_target_found_by_scrolling_is_tapped_at_rest() {
    // creeping 846 → 831, then still: tapped where it stopped
    let creeping = [846.0, 840.0, 836.0, 833.0, 831.0, 831.0].map(Some);
    assert_eq!(rest_from(850.0, &creeping).await, (6, Some(831)));
    // already at rest: one more read
    assert_eq!(rest_from(831.0, &[Some(831.0)]).await, (1, Some(831)));
    // a failed read: tapped where last seen
    assert_eq!(rest_from(840.0, &[Some(836.0), None]).await, (2, Some(836)));
    // gone from the screen (the list went on past it): no more waiting
    assert_eq!(rest_from(840.0, &[Some(-200.0), Some(-200.0)]).await, (1, None));
}

/// A list that never settles is waited for no longer than the limit
#[tokio::test]
async fn a_target_that_never_settles_is_waited_for_a_while_only() {
    let moving: Vec<_> = (0..10_000).map(|i| Some(800.0 - i as f64)).collect();
    let t0 = Instant::now();
    let (n, _) = rest_from(801.0, &moving).await;
    assert!((2..10_000).contains(&n), "{n}");
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
}

#[test]
fn target_context_drift_detects_foreground_orientation_and_bounds() {
    let portrait = Some(ScreenSize { width: 430.0, height: 932.0 });
    assert_eq!(target_context_drift(portrait, (215.0, 466.0), Some(false), Some(100), Some(100), None, None), None);
    // unknown live probes don't block taps
    assert_eq!(target_context_drift(portrait, (215.0, 466.0), None, Some(100), None, None, None), None);
    // foreground app switched between tree read and tap (native PID)
    assert_eq!(
        target_context_drift(portrait, (215.0, 466.0), Some(false), Some(100), Some(200), None, None),
        Some(TargetDrift::ForegroundChanged)
    );
    // foreground app switched between cached WDA tree read and tap (bundle ID)
    assert_eq!(
        target_context_drift(
            portrait,
            (215.0, 466.0),
            Some(false),
            None,
            None,
            Some("com.apple.Preferences"),
            Some("com.apple.Preferences"),
        ),
        None
    );
    assert_eq!(
        target_context_drift(
            portrait,
            (215.0, 466.0),
            Some(false),
            None,
            None,
            Some("com.apple.Preferences"),
            Some("com.apple.mobilesafari"),
        ),
        Some(TargetDrift::ForegroundChanged)
    );
    // phone rotated from portrait to landscape before tap
    assert_eq!(
        target_context_drift(portrait, (215.0, 466.0), Some(true), Some(100), Some(100), None, None),
        Some(TargetDrift::OrientationChanged)
    );
    // point outside screen bounds
    assert_eq!(
        target_context_drift(portrait, (500.0, 100.0), Some(false), Some(100), Some(100), None, None),
        Some(TargetDrift::OutOfBounds)
    );
    assert_eq!(
        target_context_drift(portrait, (f64::NAN, 100.0), Some(false), Some(100), Some(100), None, None),
        Some(TargetDrift::OutOfBounds)
    );
}

/// A WDA with one focused field
struct Fake(Mutex<Field>);

struct Field {
    keyboard: bool,
    kind: &'static str,
    placeholder: &'static str,
    value: String,
    /// characters the app drops from the end of the next keys
    drop_next: usize,
    /// what the app makes of typed text
    mangle: fn(&str) -> String,
    /// the field doesn't answer at all (WDA gone)
    gone: bool,
    /// its text is selected: the next keys replace it (a search field keeps its last search, selected)
    selected: bool,
    /// element id returned by `/element/active` (switches on the 2nd+ active check if `switch_active_to` is set)
    active_id: &'static str,
    switch_active_to: Option<&'static str>,
    active_checks: usize,
    /// scripted `/attribute/value` responses for testing unstable readbacks
    scripted_values: std::collections::VecDeque<String>,
    /// requests as `METHOD path`, and the text of every `/wda/keys`
    seen: Vec<String>,
    keys: Vec<String>,
}

impl Fake {
    fn new(kind: &'static str, value: &str) -> Self {
        Self(Mutex::new(Field {
            keyboard: true,
            kind,
            placeholder: "搜索",
            value: value.into(),
            drop_next: 0,
            mangle: str::to_owned,
            gone: false,
            selected: false,
            active_id: "F",
            switch_active_to: None,
            active_checks: 0,
            scripted_values: std::collections::VecDeque::new(),
            seen: vec![],
            keys: vec![],
        }))
    }
}

impl ictl_wda::http::Transport for &Fake {
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        _: Duration,
    ) -> std::io::Result<(u16, Vec<u8>)> {
        let mut f = self.0.lock().unwrap();
        if f.gone {
            return Err(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"));
        }
        f.seen.push(format!("{method} {path}"));
        let value = |v: serde_json::Value| Ok((200, serde_json::json!({ "value": v }).to_string().into_bytes()));
        let path = path.strip_prefix("/session/S").unwrap_or(path);
        match (method, path) {
            ("POST", "/session") => Ok((200, br#"{"sessionId":"S"}"#.to_vec())),
            ("POST", "/elements") => {
                value(if f.keyboard { serde_json::json!([{"ELEMENT": "K"}]) } else { serde_json::json!([]) })
            }
            ("GET", "/element/active") => {
                f.active_checks += 1;
                let id = if f.active_checks >= 2 { f.switch_active_to.unwrap_or(f.active_id) } else { f.active_id };
                value(serde_json::json!({"ELEMENT": id}))
            }
            ("GET", "/element/F/attribute/type") => value(format!("XCUIElementType{}", f.kind).into()),
            ("GET", "/element/F/attribute/placeholderValue") => value(f.placeholder.into()),
            // an empty field reads its placeholder
            ("GET", "/element/F/attribute/value") => {
                let current = f.scripted_values.pop_front().unwrap_or_else(|| f.value.clone());
                value(if current.is_empty() { f.placeholder.into() } else { current.into() })
            }
            ("POST", "/element/F/clear") => {
                f.value.clear();
                value(serde_json::Value::Null)
            }
            ("POST", "/wda/keys") => {
                let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
                let typed: String = body["value"].as_array().unwrap().iter().map(|c| c.as_str().unwrap()).collect();
                f.keys.push(typed.clone());
                if typed != "\n" {
                    if std::mem::take(&mut f.selected) {
                        f.value.clear();
                    }
                    let keep = typed.chars().count().saturating_sub(std::mem::take(&mut f.drop_next));
                    let typed: String = typed.chars().take(keep).collect();
                    let typed = (f.mangle)(&typed);
                    f.value.push_str(&typed);
                }
                value(serde_json::Value::Null)
            }
            _ => Ok((404, br#"{"value":{"error":"unknown command","message":"no route"}}"#.to_vec())),
        }
    }
}

async fn replace(f: &Fake, text: &str, submit: bool) -> Result<String, String> {
    let mut w = WdaClient::new(f);
    wda_replace(&mut w, text, submit).await.map(|(message, _)| message).map_err(|e| match e {
        WdaReplace::Untouched(e) => format!("untouched: {e}"),
        WdaReplace::Failed(e) => e.to_string(),
    })
}

#[tokio::test]
async fn a_single_line_field_never_receives_a_second_return_during_repair() {
    // a newline dropped, or turned into a space (Spotlight does that with pasted text)
    let mangles: [fn(&str) -> String; 2] = [|s| s.trim_end().to_owned(), |s| s.replace('\n', " ")];
    for mangle in mangles {
        let f = Fake::new("TextField", "");
        f.0.lock().unwrap().mangle = mangle;
        let mut w = WdaClient::new(&f);
        let before = readable_focus(&mut w).await.unwrap();
        w.keys("hi\n").await.unwrap();
        assert_eq!(verify_typed(&mut w, Some(&before), "hi\n").await, Typed::Unknown);
        assert_eq!(f.0.lock().unwrap().keys, ["hi\n"]);
    }

    let f = Fake::new("TextField", "");
    f.0.lock().unwrap().mangle = |s| s.trim_end().to_owned();
    assert!(replace(&f, "hi\n", false).await.is_err());
    assert_eq!(f.0.lock().unwrap().keys, ["hi\n"]);
}

/// Typing over a selection can't be told apart from the text having been there, and reading again can't tell
/// either: one reread of the field already known (which element has focus, its value) answers, with no wait and no
/// second read (they made typing into Spotlight about 1.8 s slower through WDA on an iPad mini 5)
#[tokio::test]
async fn typing_over_a_selection_is_judged_after_one_reread() {
    for (old, text) in [("设置", "设置"), ("wifi", "设置")] {
        let f = Fake::new("SearchField", old);
        f.0.lock().unwrap().selected = true;
        let mut w = WdaClient::new(&f);
        let before = readable_focus(&mut w).await.unwrap();
        w.keys(text).await.unwrap();
        let asked = f.0.lock().unwrap().seen.len();
        assert_eq!(verify_typed(&mut w, Some(&before), text).await, Typed::Unknown);
        let field = f.0.into_inner().unwrap();
        assert_eq!(field.value, text);
        assert_eq!(field.seen[asked..], ["GET /session/S/element/active", "GET /session/S/element/F/attribute/value"]);
    }
}

#[tokio::test]
async fn mismatch_message_explains_non_empty_field_without_contradicting_itself() {
    ictl_l10n::with_lang(ictl_l10n::Lang::En, || {
        let non_empty = mismatch_message(Some("wi"), "wifi", "wifi", false);
        assert!(non_empty.contains("from “wi” to “wifi” instead of adding “wifi”"), "{non_empty}");
        assert!(!non_empty.contains("doesn't match “wifi”"), "{non_empty}");
        assert!(!non_empty.contains("Return not pressed"), "{non_empty}");

        let with_submit = mismatch_message(Some("wi"), "wifi", "wifi", true);
        assert!(with_submit.contains("Return not pressed"), "{with_submit}");

        let empty_before = mismatch_message(Some(""), "wif", "wifi", false);
        assert!(empty_before.contains("now contains “wif”, which doesn't match “wifi”"), "{empty_before}");
        let none_before = mismatch_message(None, "wif", "wifi", true);
        assert!(none_before.contains("now contains “wif”, which doesn't match “wifi”"), "{none_before}");
        assert!(none_before.contains("Return not pressed"), "{none_before}");
    });
    ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || {
        let non_empty = mismatch_message(Some("wi"), "wifi", "wifi", false);
        assert!(non_empty.contains("从「wi」变成了「wifi」,不是在原内容里追加「wifi」"), "{non_empty}");
        let empty_before = mismatch_message(Some(""), "wif", "wifi", true);
        assert!(empty_before.contains("现在是「wif」,和要输入的「wifi」对不上"), "{empty_before}");
        assert!(empty_before.contains("没有按回车"), "{empty_before}");
    });

    // End-to-end call site check through `finish_wda_type`: selected "wi" replaced by "wifi" hits `Typed::Mismatch`
    // and passes `before = Some("wi")` into `mismatch_message` instead of blaming "wifi" for not matching "wifi".
    let f = Fake::new("SearchField", "wi");
    f.0.lock().unwrap().selected = true;
    let mut w = WdaClient::new(&f);
    let before = readable_focus(&mut w).await.unwrap();
    w.keys("wifi").await.unwrap();
    let mut verified = Some(false);
    let err =
        ictl_l10n::scope(ictl_l10n::Lang::En, finish_wda_type(&mut w, Some(&before), "wifi", false, &mut verified))
            .await
            .unwrap_err();
    assert_eq!(verified, Some(false));
    let msg = err.to_string();
    assert!(msg.contains("from “wi” to “wifi” instead of adding “wifi”"), "{msg}");
    assert!(!msg.contains("doesn't match “wifi”"), "{msg}");
}

#[tokio::test]
async fn replaces_the_focused_field_then_presses_return() {
    let f = Fake::new("SearchField", "wifi");
    let r = ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "蓝牙", true)).await.unwrap();
    assert_eq!(r, "已替换为 2 个字符，并按了回车");
    let f = f.0.into_inner().unwrap();
    assert_eq!(f.value, "蓝牙");
    assert_eq!(f.keys, ["蓝牙", "\n"]);
    assert!(f.seen.contains(&"POST /session/S/element/F/clear".to_owned()), "{:?}", f.seen);
}

#[tokio::test]
async fn empty_text_empties_the_field() {
    let f = Fake::new("TextField", "wifi");
    let r = ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "", false)).await.unwrap();
    assert_eq!(r, "已清空输入框");
    let f = f.0.into_inner().unwrap();
    assert_eq!((f.value.as_str(), f.keys.len()), ("", 0));
}

#[tokio::test]
async fn replacement_reports_noop_and_field_mismatch_separately() {
    let f = Fake::new("TextField", "same");
    let mut w = WdaClient::new(&f);
    for (text, submit, expected) in
        [("same", false, Delivery::NotSent), ("same", true, Delivery::Sent), ("", false, Delivery::Sent)]
    {
        let Ok((_, delivery)) = wda_replace(&mut w, text, submit).await else { panic!("replacement failed") };
        assert_eq!(delivery, expected);
    }
    f.0.lock().unwrap().mangle = |s| s.to_uppercase();
    let Err(WdaReplace::Failed(e)) = wda_replace(&mut w, "mismatch", true).await else {
        panic!("expected a verification failure")
    };
    let response = e.response();
    let req = crate::protocol::Request::ReplaceText { text: "mismatch".into(), submit: true };
    assert_eq!(response.delivery(&req), Delivery::Sent);
    assert_eq!(response.field_readback(&req), Some("failed"));
}

/// The field already holds the text (or, emptying, reads its placeholder): nothing is cleared or typed
#[tokio::test]
async fn a_field_holding_the_text_is_left_alone() {
    for (value, text) in [("wifi", "wifi"), ("", "")] {
        let f = Fake::new("SearchField", value);
        replace(&f, text, true).await.unwrap();
        let f = f.0.into_inner().unwrap();
        assert!(!f.seen.iter().any(|s| s.ends_with("/clear")), "{:?}", f.seen);
        assert_eq!(f.keys, ["\n"]);
    }
}

#[tokio::test]
async fn dropped_last_characters_are_typed_again() {
    let f = Fake::new("TextField", "old");
    f.0.lock().unwrap().drop_next = 2;
    let r = ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "故宫博物院", false)).await.unwrap();
    assert!(r.contains("2 个字没输进去"), "{r}");
    assert_eq!(f.0.into_inner().unwrap().value, "故宫博物院");
}

/// A field that doesn't read back as the text: Return isn't pressed, and the old text is said to be gone
#[tokio::test]
async fn a_mismatch_is_refused_without_return() {
    let f = Fake::new("TextField", "wifi");
    f.0.lock().unwrap().mangle = |s| s.to_uppercase();
    let e = ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "bluetooth", true)).await.unwrap_err();
    assert!(e.contains("原来的文字已经删掉了") && e.contains("BLUETOOTH") && e.contains("没有按回车"), "{e}");
    assert!(!f.0.into_inner().unwrap().keys.contains(&"\n".to_owned()));
}

#[tokio::test]
async fn password_fields_and_missing_keyboards_are_refused_untouched() {
    let f = Fake::new("SecureTextField", "secret");
    assert!(ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "x", true)).await.unwrap_err().contains("密码框"));
    let f = f.0.into_inner().unwrap();
    assert_eq!((f.value.as_str(), f.keys.len()), ("secret", 0));

    let f = Fake::new("TextField", "wifi");
    f.0.lock().unwrap().keyboard = false;
    assert!(
        ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "x", false)).await.unwrap_err().starts_with("屏幕上没有键盘")
    );
    assert!(!f.0.into_inner().unwrap().seen.iter().any(|s| s.contains("/element/active")));
}

/// WDA unreachable before anything was done: another way may still replace the text
#[tokio::test]
async fn an_unreachable_wda_leaves_the_field_untouched() {
    let f = Fake::new("TextField", "wifi");
    f.0.lock().unwrap().gone = true;
    assert!(replace(&f, "x", false).await.unwrap_err().starts_with("untouched"));
}

#[tokio::test]
async fn wda_replace_refuses_repair_when_field_still_changing_or_focus_moved() {
    // 1. Field still changing on the final readback -> must not inject duplicate suffix keys
    let f = Fake::new("TextField", "old");
    {
        let mut guard = f.0.lock().unwrap();
        guard.drop_next = 2;
        // 1st value read is `old`, followed by 5 readbacks where the last two differ ("故宫" -> "故宫博")
        guard.scripted_values = ["old", "故", "故", "故宫", "故宫", "故宫博"].into_iter().map(str::to_owned).collect();
    }
    let e = ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "故宫博物院", true)).await.unwrap_err();
    assert!(e.contains("故宫博") && e.contains("没有按回车"), "{e}");
    assert_eq!(f.0.into_inner().unwrap().keys, ["故宫博物院"]);

    // 2. Focus moved away from the original element before suffix repair -> refuse without sending repair keys
    let f = Fake::new("TextField", "old");
    {
        let mut guard = f.0.lock().unwrap();
        guard.drop_next = 2;
        guard.switch_active_to = Some("OTHER");
    }
    let e = ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "故宫博物院", true)).await.unwrap_err();
    assert!(e.contains("焦点已改变") && e.contains("没有按回车"), "{e}");
    assert_eq!(f.0.into_inner().unwrap().keys, ["故宫博物院"]);
}

#[tokio::test]
async fn wda_replace_empty_field_mismatch_does_not_claim_old_text_was_deleted() {
    let f = Fake::new("TextField", "");
    f.0.lock().unwrap().mangle = |s| s.to_uppercase();
    let e = ictl_l10n::scope(ictl_l10n::Lang::Zh, replace(&f, "abc", true)).await.unwrap_err();
    assert!(e.contains("输入框原本是空的") && !e.contains("原来的文字已经删掉了"), "{e}");
}

/// A screen of text fields 100 by 30 points, each with its label and its centre's height
fn fields_at(fields: &[(&str, i64)]) -> Tree {
    let rows: String = fields
        .iter()
        .map(|(label, y)| {
            format!(
                r#"<XCUIElementTypeTextField type="XCUIElementTypeTextField" name="{label}" label="{label}" x="10" y="{}" width="100" height="30"/>"#,
                y - 15
            )
        })
        .collect();
    let xml = format!(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="App" label="App" x="0" y="0" width="440" height="956">{rows}</XCUIElementTypeApplication>"#
    );
    elements::parse_tree(&xml, ScreenSize { width: 440.0, height: 956.0 })
}

/// A read's text field `id`; `y`: its centre's height if the place it gives is the screen's (the app's own)
fn field_ref(label: &str, y: Option<i64>, id: u64) -> ictl_ax::node::ElementRef {
    ictl_ax::node::ElementRef {
        object: ictl_ax::ObjectRef { pid: 7, id, is_app: false },
        kind: "TextField",
        label: label.into(),
        value: String::new(),
        size: Some((100, 30)),
        center: y.map(|y| (60, y)),
        frame: Some((0.0, 0.0, 100.0, 30.0)),
    }
}

#[test]
fn a_tree_element_is_found_among_the_reads_elements() {
    let tree = fields_at(&[("Name", 100), ("Zip", 200), ("Zip", 300), ("Code", 400), ("Code", 500)]);
    let fields: Vec<_> = tree.elements.iter().filter(|e| e.kind == "TextField").collect();
    assert_eq!(fields.len(), 5);
    // the last two are a page's (another process): no place of their own, told apart by their order
    let refs = [
        field_ref("Name", Some(100), 1),
        field_ref("Zip", Some(300), 3),
        field_ref("Zip", Some(200), 2),
        field_ref("Code", None, 4),
        field_ref("Code", None, 5),
    ];
    let id = |at: usize, refs: &[ictl_ax::node::ElementRef]| ref_of(&tree, fields[at], refs).map(|r| r.object.id);
    assert_eq!([0, 1, 2, 3, 4].map(|at| id(at, &refs)), [Some(1), Some(2), Some(3), Some(4), Some(5)]);
    // one of those alike isn't in the read: the order no longer tells which is which
    assert_eq!((id(3, &refs[..4]), id(4, &refs[..4])), (None, None));
    // another text than the read had: none
    let mut other = fields[0].clone();
    other.value = "typed".into();
    assert_eq!(ref_of(&tree, &other, &refs), None);
}

type TestAxRow<'a> = (i64, u64, &'a str, Option<(f64, f64, f64, f64)>);

fn ax_screen_with_rows(app_pid: i64, rows: &[TestAxRow<'_>]) -> ictl_device::ax::AxScreen {
    let mut app = vec![ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: app_pid, id: 1, is_app: true }),
        parent: None,
        label: "设置".into(),
        frame: Some((0.0, 0.0, 440.0, 956.0)),
        xc_type: 2,
        is_element: true,
        enabled: true,
        visible: true,
        ..Default::default()
    }];
    for &(pid, id, label, frame) in rows {
        app.push(ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid, id, is_app: false }),
            parent: Some(0),
            label: label.into(),
            frame,
            xc_type: 9,
            is_element: true,
            enabled: true,
            visible: true,
            ..Default::default()
        });
    }
    ictl_device::ax::AxScreen {
        app,
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid,
        springboard_front: false,
        at: Instant::now(),
    }
}

#[test]
fn single_rest_target_requires_same_pid_and_frame_and_picks_indexed_match() {
    let tree = settings_at(831.0);
    let sel = elements::Selector::text("隐私与安全");

    // 1. Same-PID app element with matching frame resolves cleanly.
    let screen = ax_screen_with_rows(
        50,
        &[
            (50, 10, "SOS紧急联络", Some((20.0, 753.5, 400.0, 51.0))),
            (50, 11, "隐私与安全", Some((20.0, 805.5, 400.0, 51.0))),
            (50, 12, "钱包与Apple Pay", Some((20.0, 891.5, 400.0, 51.0))),
        ],
    );
    let (k, name) = single_rest_target(&tree, &screen, sel, 0).expect("same-PID target must resolve");
    assert_eq!(k.object, ictl_ax::ObjectRef { pid: 50, id: 11, is_app: false });
    assert_eq!(name, "隐私与安全");

    // 2. Foreign-PID element (e.g. remote-hosted widget whose frame is relative to its host) MUST return None.
    let foreign = ax_screen_with_rows(50, &[(99, 11, "隐私与安全", Some((20.0, 805.5, 400.0, 51.0)))]);
    assert!(
        single_rest_target(&tree, &foreign, sel, 0).is_none(),
        "foreign-PID element must fall back to full tree reads"
    );

    // 3. Element with missing frame or unmatched text returns None.
    let no_frame = ax_screen_with_rows(50, &[(50, 11, "隐私与安全", None)]);
    assert!(single_rest_target(&tree, &no_frame, sel, 0).is_none());
    assert!(single_rest_target(&tree, &screen, elements::Selector::text("不存在"), 0).is_none());

    // 4. Duplicate labels at distinct centers resolve exact index's ObjectRef.
    let dup_tree = fields_at(&[("Zip", 200), ("Zip", 300)]);
    let mut dup_screen = ax_screen_with_rows(50, &[]);
    for (id, y) in [(21, 185.0), (22, 285.0)] {
        dup_screen.app.push(ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 50, id, is_app: false }),
            parent: Some(0),
            label: "Zip".into(),
            frame: Some((10.0, y, 100.0, 30.0)),
            xc_type: 49,
            is_element: true,
            enabled: true,
            visible: true,
            ..Default::default()
        });
    }
    let (k0, _) = single_rest_target(&dup_tree, &dup_screen, elements::Selector::text("Zip"), 0).unwrap();
    let (k1, _) = single_rest_target(&dup_tree, &dup_screen, elements::Selector::text("Zip"), 1).unwrap();
    assert_eq!((k0.object.id, k1.object.id), (21, 22));
}

struct MockScrollSettleOps {
    probe_result: SingleProbe,
    overlay_result: Option<Tree>,
    full_reads: std::collections::VecDeque<Option<Tree>>,
    events: Vec<&'static str>,
}

impl ScrollSettleOps for MockScrollSettleOps {
    async fn probe_single(&mut self) -> SingleProbe {
        self.events.push("probe_single");
        self.probe_result
    }

    async fn attach_overlays(&mut self, tree: Tree) -> Option<Tree> {
        self.events.push("attach_overlays");
        self.overlay_result.take().or(Some(tree))
    }

    async fn read_full_tree(&mut self) -> Option<Tree> {
        self.events.push("read_full_tree");
        self.full_reads.pop_front().flatten()
    }
}

struct FailingOverlayOps {
    probe_result: SingleProbe,
    full_reads: std::collections::VecDeque<Option<Tree>>,
    events: Vec<&'static str>,
}

impl ScrollSettleOps for FailingOverlayOps {
    async fn probe_single(&mut self) -> SingleProbe {
        self.events.push("probe_single");
        self.probe_result
    }

    async fn attach_overlays(&mut self, _tree: Tree) -> Option<Tree> {
        self.events.push("attach_overlays_none");
        None
    }

    async fn read_full_tree(&mut self) -> Option<Tree> {
        self.events.push("read_full_tree");
        self.full_reads.pop_front().flatten()
    }
}

fn settings_covered_by_alert(y: f64) -> Tree {
    let row = format!(
        r#"<XCUIElementTypeButton type="XCUIElementTypeButton" name="隐私与安全" label="隐私与安全" x="20" y="{}" width="400" height="51"/>"#,
        y - 25.5
    );
    let alert = format!(
        r#"<XCUIElementTypeAlert type="XCUIElementTypeAlert" name="允许通知" label="允许通知" x="10" y="{}" width="420" height="160"><XCUIElementTypeButton type="XCUIElementTypeButton" name="允许" label="允许" x="220" y="{}" width="120" height="44"/></XCUIElementTypeAlert>"#,
        y - 80.0,
        y + 10.0
    );
    let xml = format!(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="设置" label="设置" x="0" y="0" width="440" height="956"><XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="0" width="440" height="956">{row}</XCUIElementTypeTable>{alert}</XCUIElementTypeApplication>"#
    );
    elements::parse_tree(&xml, ScreenSize { width: 440.0, height: 956.0 })
}

#[tokio::test]
async fn settle_scrolled_target_fast_path_attaches_mandatory_overlays_and_falls_back_on_mismatch() {
    let sel = elements::Selector::text("隐私与安全");
    let pace = (Duration::from_millis(1), Duration::from_millis(300));

    // 1. Native fast path (AtRest + alert appeared over target): 0 full reads, MUST run `attach_overlays` after
    //    `probe_single`, returning the alert-covered tree so `tap_point` refuses to tap underneath the alert!
    {
        let mut ops = MockScrollSettleOps {
            probe_result: SingleProbe::AtRest,
            overlay_result: Some(settings_covered_by_alert(831.0)),
            full_reads: Default::default(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(831.0), false, true, (sel, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(out.verify_foreground, "fast path must ask check_tap_target_context to verify frontmost PID");
        assert_eq!(ops.events, vec!["probe_single", "attach_overlays"]);
        let target = elements::find_matching(&out.tree.elements, sel)[0];
        assert!(
            matches!(out.tree.tap_point(target), TapPoint::Covered { .. }),
            "mandatory overlay check must surface covering alert"
        );
    }

    // 2. Native single-probe Fallback (creeping list 850 -> 846 -> 831 -> 831): falls back immediately to full tree
    //    reads (which include overlays), continues until settled, and skips redundant `attach_overlays`.
    {
        let mut ops = MockScrollSettleOps {
            probe_result: SingleProbe::Fallback,
            overlay_result: None,
            full_reads: [Some(settings_at(846.0)), Some(settings_at(831.0)), Some(settings_at(831.0))].into(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(850.0), false, true, (sel, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(!out.verify_foreground, "fresh full tree already confirmed foreground");
        assert_eq!(ops.events, vec!["probe_single", "read_full_tree", "read_full_tree", "read_full_tree"]);
        assert_eq!(target_place(&out.tree, sel, 0).map(|(c, _)| c.1), Some(831));
    }

    // 3. Native single-probe Fallback when target actually hadn't moved (e.g. transient ax_element timeout):
    //    single immediate full read sees 831 == 831 and settles in 1 read, 0 `attach_overlays`.
    {
        let mut ops = MockScrollSettleOps {
            probe_result: SingleProbe::Fallback,
            overlay_result: None,
            full_reads: [Some(settings_at(831.0)), Some(settings_at(999.0))].into(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(831.0), false, true, (sel, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(!out.verify_foreground);
        assert_eq!(ops.events, vec!["probe_single", "read_full_tree"]);
        assert_eq!(target_place(&out.tree, sel, 0).map(|(c, _)| c.1), Some(831));
    }

    // 4. Native single-probe Fallback where first `read_full_tree` fails (`None`), then `attach_overlays` succeeds:
    //    still attaches overlays and keeps `verify_foreground = true`.
    {
        let mut ops = MockScrollSettleOps {
            probe_result: SingleProbe::Fallback,
            overlay_result: Some(settings_covered_by_alert(831.0)),
            full_reads: [None].into(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(831.0), false, true, (sel, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(out.verify_foreground);
        assert_eq!(ops.events, vec!["probe_single", "read_full_tree", "attach_overlays"]);
    }

    // 5. Native target NOT found after scroll (`target_place == None`): skips rest sleep/probe, still runs mandatory
    //    `attach_overlays` so alerts and cache stay accurate.
    {
        let missing = elements::Selector::text("不存在");
        let mut ops = MockScrollSettleOps {
            probe_result: SingleProbe::AtRest,
            overlay_result: Some(settings_covered_by_alert(831.0)),
            full_reads: Default::default(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(831.0), false, true, (missing, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(out.verify_foreground);
        assert_eq!(ops.events, vec!["attach_overlays"]);
    }

    // 6. Native `attach_overlays` fails (`None`): falls back to `read_full_tree`; if BOTH fail, `has_overlays == false`.
    {
        let mut ops = FailingOverlayOps {
            probe_result: SingleProbe::AtRest,
            full_reads: [Some(settings_at(831.0))].into(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(831.0), false, true, (sel, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(!out.verify_foreground);
        assert_eq!(ops.events, vec!["probe_single", "attach_overlays_none", "read_full_tree"]);

        let mut both_fail =
            FailingOverlayOps { probe_result: SingleProbe::AtRest, full_reads: [None].into(), events: Vec::new() };
        let out2 = settle_scrolled_target(settings_at(831.0), false, true, (sel, 0), pace, &mut both_fail).await;
        assert!(!out2.has_overlays, "must report has_overlays=false when both overlay attachment and full tree fail");
        assert_eq!(both_fail.events, vec!["probe_single", "attach_overlays_none", "read_full_tree"]);
    }

    // 7. Native without `can_probe_single` (e.g. foreign PID / ambiguous ref): uses full `target_at_rest`, skips
    //    duplicate `attach_overlays` once a full read succeeds; falls back to `attach_overlays` if first read fails.
    {
        let mut ops = MockScrollSettleOps {
            probe_result: SingleProbe::AtRest,
            overlay_result: None,
            full_reads: [Some(settings_at(831.0))].into(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(831.0), false, false, (sel, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(!out.verify_foreground);
        assert_eq!(ops.events, vec!["read_full_tree"]);

        let mut fail_first = MockScrollSettleOps {
            probe_result: SingleProbe::AtRest,
            overlay_result: Some(settings_covered_by_alert(831.0)),
            full_reads: [None].into(),
            events: Vec::new(),
        };
        let out_fail = settle_scrolled_target(settings_at(831.0), false, false, (sel, 0), pace, &mut fail_first).await;
        assert!(out_fail.has_overlays);
        assert!(out_fail.verify_foreground);
        assert_eq!(fail_first.events, vec!["read_full_tree", "attach_overlays"]);
    }

    // 8. WDA path (`has_overlays = true, can_probe_single = false`): 0 single probes, 0 `attach_overlays`, exact
    //    existing `target_at_rest` full-tree reads.
    {
        let mut ops = MockScrollSettleOps {
            probe_result: SingleProbe::AtRest,
            overlay_result: None,
            full_reads: [Some(settings_at(840.0)), Some(settings_at(840.0))].into(),
            events: Vec::new(),
        };
        let out = settle_scrolled_target(settings_at(850.0), true, false, (sel, 0), pace, &mut ops).await;
        assert!(out.has_overlays);
        assert!(!out.verify_foreground);
        assert_eq!(ops.events, vec!["read_full_tree", "read_full_tree"]);
        assert_eq!(target_place(&out.tree, sel, 0).map(|(c, _)| c.1), Some(840));
    }
}

#[tokio::test]
async fn join_native_context_runs_tunnel_pid_and_lockdown_rotation_concurrently() {
    // 1. `check_pid = true`: a 2-way Barrier proves both futures execute concurrently (sequential would deadlock).
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let b1 = barrier.clone();
    let b2 = barrier.clone();
    let (pid, rot) = tokio::time::timeout(
        Duration::from_secs(2),
        join_native_context(
            true,
            async move {
                b1.wait().await;
                Some(4242)
            },
            async move {
                b2.wait().await;
                Some(Rotation::TopToLeft)
            },
        ),
    )
    .await
    .expect("tunnel ax_frontmost_pid and lockdown interface_rotation must run concurrently");
    assert_eq!((pid, rot), (Some(4242), Some(Rotation::TopToLeft)));

    // 2. `check_pid = false`: `pid_fut` must never be polled while `rot_fut` still completes.
    let (pid2, rot2) =
        join_native_context(false, async { panic!("pid_fut must not be polled when check_pid is false") }, async {
            Some(Rotation::Portrait)
        })
        .await;
    assert_eq!((pid2, rot2), (None, Some(Rotation::Portrait)));
}
