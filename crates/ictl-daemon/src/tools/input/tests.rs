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
    .await
    .unwrap();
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

#[test]
fn describe_selector_and_reachable_support_within_and_within_kind() {
    let sel = crate::protocol::ElementSelector {
        kind: Some("Button".into()),
        within: Some("Alice".into()),
        within_kind: Some("Cell".into()),
        ..Default::default()
    };
    assert_eq!(describe_selector("Delete", &sel), "\"Delete\", kind=Button, within=\"Alice\", within_kind=Cell");
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
        <XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="100" width="430" height="600">
            <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="100" width="430" height="60">
                <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Bob" x="20" y="120" width="100" height="20"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" x="340" y="110" width="70" height="40"/>
            </XCUIElementTypeCell>
        </XCUIElementTypeTable>
    </XCUIElementTypeApplication>"#;
    let tree = elements::parse_tree(xml, ScreenSize { width: 430.0, height: 932.0 });
    // Bob's row does not satisfy within="Alice", so scroll search keeps scrolling instead of stopping on Bob
    assert!(!reachable(&tree, ui_selector("Delete", &sel), 0));
    assert!(!reachable_exact(&tree, ui_selector("Delete", &sel), 0));
    let bob_sel = crate::protocol::ElementSelector { within: Some("Bob".into()), ..Default::default() };
    assert!(reachable(&tree, ui_selector("Delete", &bob_sel), 0));
    assert!(reachable_exact(&tree, ui_selector("Delete", &bob_sel), 0));
}

fn scoped_delete_tree(kind: &str, title: &str) -> Tree {
    let xml = format!(
        r#"<Application x="0" y="0" width="430" height="932">
        <{kind} x="20" y="200" width="390" height="80">
            <StaticText label="{title}" x="40" y="215" width="180" height="30"/>
            <Button label="永久删除" x="300" y="210" width="90" height="40"/>
        </{kind}>
    </Application>"#
    );
    elements::parse_tree(&xml, ScreenSize { width: 430.0, height: 932.0 })
}

#[test]
fn scroll_continues_past_partial_scope_even_with_an_exact_button_or_kind_only() {
    for text in ["永久删除", ""] {
        let sel = elements::Selector { text, kind: Some("Button"), within: Some("Alice"), ..Default::default() };
        let partial = scoped_delete_tree("Cell", "Alice Chen");
        assert!(reachable(&partial, sel, 0));
        assert!(!reachable_exact(&partial, sel, 0));
        assert!(reachable_exact(&scoped_delete_tree("Cell", "Alice"), sel, 0));
        assert!(!reachable(&partial, elements::Selector { mode: elements::MatchMode::Exact, ..sel }, 0));
    }
}

#[test]
fn sensitive_approval_is_bound_to_the_actual_row_or_dialog() {
    for kind in ["Cell", "Alert"] {
        let ask = |title: &str| {
            let tree = scoped_delete_tree(kind, title);
            let sel = elements::Selector { text: "永久删除", within_kind: Some(kind), ..Default::default() };
            let e = tree.find_matching(sel)[0];
            let scope = tree.matched_scope(sel, e).unwrap();
            tap_element_sensitive_ask(&tree, e, 345.0, 230.0, "永久删除", Some(&scope)).unwrap()
        };
        let before = ask("Alice");
        assert!(before.detail.contains("Alice"));
        assert_eq!(before.fingerprint, ask("Alice").fingerprint);
        assert_ne!(before.fingerprint, ask("Bob").fingerprint);
    }
}

#[tokio::test]
async fn scoped_rest_requires_a_fresh_read_of_the_same_row() {
    let sel = elements::Selector { text: "永久删除", within_kind: Some("Cell"), ..Default::default() };
    let pace = (Duration::ZERO, Duration::from_secs(1));
    for title in [None, Some("Bob"), Some("Alice")] {
        let tree = target_at_rest(scoped_delete_tree("Cell", "Alice"), (sel, 0), pace, async || {
            title.map(|t| scoped_delete_tree("Cell", t))
        })
        .await;
        assert_eq!(tree.is_some(), title == Some("Alice"));
    }
}
