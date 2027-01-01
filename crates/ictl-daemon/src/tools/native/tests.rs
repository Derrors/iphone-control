use super::app::*;
use super::ax::*;
use super::hid::*;
use super::unlock::*;
use super::*;

/// A field that can't be read (a password, a web page's) is done with once the paste prompt was answered and
/// had a moment, not looked at until the time is up; before the answer the paste hasn't gone in yet. When never asked
/// and overlays were NOT read in full, an unreadable field reports `OverlaysUnreadable` instead of success.
#[test]
fn an_unreadable_field_is_done_once_the_prompt_was_answered() {
    let ms = Duration::from_millis;
    assert_eq!(paste_outcome(Pasted::Unreadable, None, true, false), None, "not asked yet");
    assert_eq!(paste_outcome(Pasted::Unreadable, Some(ms(300)), true, false), None, "just answered");
    assert_eq!(paste_outcome(Pasted::Unreadable, Some(PASTE_SAME_SETTLE), true, false), Some(Pasted::Unreadable));
    assert_eq!(
        paste_outcome(Pasted::Unreadable, Some(PASTE_SAME_SETTLE), false, false),
        Some(Pasted::Unreadable),
        "already answered prompt: still done even if later overlays were incomplete"
    );
    assert_eq!(
        paste_outcome(Pasted::Unreadable, Some(ms(300)), false, true),
        Some(Pasted::Unreadable),
        "just answered (< PASTE_SAME_SETTLE) at deadline with incomplete overlays: still Unreadable, not OverlaysUnreadable"
    );
    assert_eq!(
        paste_outcome(Pasted::Unreadable, None, true, true),
        Some(Pasted::Unreadable),
        "never asked, overlays complete (game / custom field): unverified ok at deadline"
    );
    assert_eq!(
        paste_outcome(Pasted::Unreadable, None, false, false),
        None,
        "never asked, overlays incomplete, before deadline: keep polling"
    );
    assert_eq!(
        paste_outcome(Pasted::Unreadable, None, false, true),
        Some(Pasted::OverlaysUnreadable),
        "never asked, overlays incomplete at deadline: must not report typed"
    );
    assert_eq!(paste_outcome(Pasted::Unchanged, None, true, true), Some(Pasted::Missing));
    assert_eq!(paste_outcome(Pasted::Unchanged, Some(PASTE_SAME_SETTLE), true, false), Some(Pasted::Unchanged));
    assert_eq!(paste_outcome(Pasted::Typed, None, false, false), Some(Pasted::Typed));
    assert_eq!(paste_outcome(Pasted::Missing, Some(PASTE_SAME_SETTLE), true, false), None, "keeps looking");
    assert_eq!(paste_outcome(Pasted::Missing, Some(PASTE_SAME_SETTLE), true, true), Some(Pasted::Missing));
}

/// Only a timeout or closed userspace tunnel drops it; the accessibility daemon's is restarted instead, and
/// single-stream peer resets leave the tunnel intact.
#[test]
fn a_stuck_tunnel_is_dropped_not_the_accessibility_daemon() {
    use ictl_device::DeviceError;
    assert!(tunnel_needs_rebuild::<()>(&Err(DeviceError::Timeout("connect".into())), true));
    assert!(!tunnel_needs_rebuild::<()>(&Err(DeviceError::Timeout("connect".into())), false));
    assert!(tunnel_needs_rebuild::<()>(&Err(DeviceError::TunnelClosed("adapter closed".into())), false));
    assert!(tunnel_needs_rebuild::<()>(
        &Err(DeviceError::Io(std::io::Error::new(
            std::io::ErrorKind::NetworkUnreachable,
            ictl_device::AdapterClosedError::new("adapter closed"),
        ))),
        true
    ));
    assert!(tunnel_needs_rebuild::<()>(
        &Err(DeviceError::Io(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            ictl_device::AdapterClosedError::new("transport closed"),
        ))),
        true
    ));
    // Bare-string BrokenPipe / NetworkUnreachable without AdapterClosedError must NOT trigger tunnel rebuild.
    assert!(!tunnel_needs_rebuild::<()>(
        &Err(DeviceError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "adapter closed"))),
        true
    ));
    assert!(!tunnel_needs_rebuild::<()>(
        &Err(DeviceError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "channel closed"))),
        true
    ));
    assert!(!tunnel_needs_rebuild::<()>(
        &Err(DeviceError::Io(std::io::Error::new(std::io::ErrorKind::NetworkUnreachable, "adapter closed"))),
        true
    ));
    assert!(!tunnel_needs_rebuild::<()>(
        &Err(DeviceError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "peer reset"))),
        true
    ));
    assert!(!tunnel_needs_rebuild::<()>(
        &Err(DeviceError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stream closed"))),
        true
    ));
    assert!(!tunnel_needs_rebuild::<()>(
        &Err(DeviceError::AxUnanswered { why: "request".into(), handshake: false }),
        true
    ));
    assert!(!tunnel_needs_rebuild::<()>(
        &Err(DeviceError::AxUnanswered { why: "handshake".into(), handshake: true }),
        true
    ));
    assert!(!tunnel_needs_rebuild::<()>(&Err(DeviceError::AxEmpty("no screen elements read".into())), true));
    assert!(!tunnel_needs_rebuild::<()>(&Err(DeviceError::InvalidInput("x".into())), true));
    assert!(!tunnel_needs_rebuild(&Ok(()), true));
}

#[test]
fn only_a_recognisable_unlocked_springboard_can_confirm_absence() {
    let screen = |springboard_front| ictl_device::ax::AxScreen {
        app: Vec::new(),
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 1,
        springboard_front,
        at: Instant::now(),
    };
    let cover = |markers: &str, springboard_front| {
        let xml = format!(r#"<App>{markers}</App>"#);
        let src = elements::Source::from_xml(&xml);
        let tree = Tree::of(&src, ScreenSize { width: 390.0, height: 844.0 });
        native_cover(&src, &screen(springboard_front), &tree)
    };
    let icon = r#"<XCUIElementTypeIcon type="Icon" label="Clock" x="10" y="10" width="54" height="54"/>"#;
    // the home screen
    assert_eq!(cover(icon, true), Cover::None);
    // the lock screen by its marks, in front or not
    assert_eq!(cover(r#"<Other name="proud-lock"/>"#, true), Cover::Locked);
    assert_eq!(cover(r#"<Other name="proud-lock"/>"#, false), Cover::Locked);
    // notification center pulled over an app
    assert_eq!(cover(&format!(r#"{icon}<Other name="lockscreen-date-view"/>"#), false), Cover::Other);
    // the lock screen as read natively: no marks, SpringBoard in front, no icons
    let lock = r#"<XCUIElementTypeStaticText label="22:53" x="120" y="120" width="200" height="90"/>
<XCUIElementTypeButton label="手电筒" x="40" y="860" width="50" height="50"/>"#;
    assert_eq!(cover(lock, true), Cover::Other);
    // an app in front: its own screen, whatever is on it
    assert_eq!(cover(lock, false), Cover::None);
    // the sleep lock screen: another process in front, SpringBoard's flashlight and camera over it
    let sleep = r#"<XCUIElementTypeButton label="无闹钟" name="UIA.SleepLockScreen.Alarm.Button" x="100" y="300" width="200" height="50"/>
<XCUIElementTypeStaticText label="00:04" x="120" y="120" width="200" height="90"/>
<XCUIElementTypeButton label="手电筒" name="flashlight-orb-button" x="40" y="760" width="50" height="50"/>
<XCUIElementTypeButton label="相机" name="system-orb-button-com.apple.camera.deeplink.button" x="350" y="760" width="50" height="50"/>"#;
    assert_eq!(cover(sleep, false), Cover::Other);
    let orb =
        r#"<XCUIElementTypeButton label="手电筒" name="flashlight-orb-button" x="40" y="760" width="50" height="50"/>"#;
    assert_eq!(cover(orb, false), Cover::Other);
}

#[test]
fn apply_ax_completeness_records_app_and_overlay_cutoffs() {
    let make = |app_cutoff: Option<ictl_ax::WalkCutoff>, overlays_cutoff: Option<ictl_ax::WalkCutoff>| {
        ictl_device::ax::AxScreen {
            app: Vec::new(),
            app_complete: app_cutoff.is_none(),
            app_cutoff,
            overlays: Vec::new(),
            overlays_complete: overlays_cutoff.is_none(),
            overlays_cutoff,
            app_pid: 1,
            springboard_front: false,
            at: Instant::now(),
        }
    };
    let mut tree = Tree::default();
    apply_ax_completeness(&mut tree, &make(None, None));
    assert!(!tree.incomplete);
    assert_eq!(tree.incomplete_reason, None);

    let mut tree = Tree::default();
    apply_ax_completeness(
        &mut tree,
        &make(Some(ictl_ax::WalkCutoff::ElementLimit), Some(ictl_ax::WalkCutoff::Timeout)),
    );
    assert!(tree.incomplete);
    assert_eq!(tree.incomplete_reason, Some(elements::IncompleteReason::ElementLimit));

    let mut tree = Tree::default();
    apply_ax_completeness(&mut tree, &make(None, Some(ictl_ax::WalkCutoff::Unreadable)));
    assert!(tree.incomplete);
    assert_eq!(tree.incomplete_reason, Some(elements::IncompleteReason::OverlaysIncomplete));
}

#[test]
fn replacing_text_requires_one_readable_focused_field() {
    let mut screen = ictl_device::ax::AxScreen {
        app: vec![
            ictl_ax::Element { xc_type: 49, value: "old".into(), visible: true, enabled: true, ..Default::default() },
            ictl_ax::Element {
                xc_type: 49,
                value: " 蓝牙 ".into(),
                focused: true,
                visible: true,
                enabled: true,
                ..Default::default()
            },
        ],
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 1,
        springboard_front: false,
        at: Instant::now(),
    };
    assert_eq!(focused_text_field(&screen).map(|f| f.value.as_str()), Some(" 蓝牙 "));
    let target = ictl_ax::ObjectRef { pid: 1, id: 2, is_app: false };
    screen.app[1].object = Some(target);
    screen.app[1].value = "wifi".into();
    screen.app[0].value = "wi".into();
    screen.app_complete = false;
    assert_eq!(replacement_seen(&screen, target, "wi"), Pasted::Missing);
    screen.app[1].value = "wi".into();
    assert_eq!(replacement_seen(&screen, target, "wi"), Pasted::Typed);
    assert_eq!(replacement_seen(&screen, ictl_ax::ObjectRef { id: 3, ..target }, "wi"), Pasted::Missing);
    // emptied: the field reads its placeholder as its value
    screen.app[1].placeholder = "搜索".into();
    screen.app[1].value = "搜索".into();
    assert_eq!(replacement_seen(&screen, target, ""), Pasted::Typed);
    screen.app[1].value = "搜索结果".into();
    assert_eq!(replacement_seen(&screen, target, ""), Pasted::Missing);
    screen.app[1].value = "wi".into();
    screen.app[1].placeholder = String::new();
    screen.app[0].focused = true;
    assert_eq!(focused_text_field(&screen).map(|f| f.value.as_str()), None);
    screen.app[0].focused = false;
    screen.app[1].value = "••••".into();
    assert_eq!(focused_text_field(&screen).map(|f| f.value.as_str()), Some("••••"));
    screen.app[1].xc_type = 50; // SecureTextField
    assert_eq!(focused_text_field(&screen).map(|f| f.value.as_str()), None);
}

/// `g1.7`: when the keys of a replacement moved the focus on to another field, the paste fallback must not select all
/// and paste into that field: the original field is only confirmed as the paste's target while it still has the
/// focus of the app in front
#[test]
fn a_key_replacement_falls_back_to_paste_only_while_the_original_field_keeps_focus() {
    let field = |id: u64, value: &str, focused: bool| ictl_ax::Element {
        xc_type: 49,
        object: Some(ictl_ax::ObjectRef { pid: 1, id, is_app: false }),
        value: value.into(),
        focused,
        visible: true,
        enabled: true,
        ..Default::default()
    };
    let app = ictl_ax::ObjectRef { pid: 1, id: 1, is_app: true };
    let (a, b) = (field(2, "123", true), field(3, "", false));
    let (target_a, target_b) = (a.object.unwrap(), b.object.unwrap());
    let mut screen = ictl_device::ax::AxScreen {
        app: vec![a, b],
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 1,
        springboard_front: false,
        at: Instant::now(),
    };
    assert!(replacement_target_focused(&screen, app, target_a), "A still has the focus");
    // the last key advanced the focus to B: no further input may go out on A's behalf
    screen.app = vec![field(2, "123", false), field(3, "", true)];
    assert!(!replacement_target_focused(&screen, app, target_a));
    assert!(replacement_target_focused(&screen, app, target_b), "the focus really is on B now");
    // another app in front: the original field's focus can't be confirmed
    screen.app_pid = 2;
    assert!(!replacement_target_focused(&screen, app, target_b));
}

/// The HID session isn't closed right after a touch (the phone takes the touch back): the rest of
/// `TOUCH_LANDS` is waited out first, and nothing when no touch was sent or it was long enough ago
#[test]
fn the_hid_session_stays_open_until_the_last_touch_has_landed() {
    let ms = Duration::from_millis;
    assert_eq!(touch_lands_in(Some(ms(0))), Some(TOUCH_LANDS));
    assert_eq!(touch_lands_in(Some(ms(100))), Some(TOUCH_LANDS - ms(100)));
    assert_eq!(touch_lands_in(Some(TOUCH_LANDS)), None);
    assert_eq!(touch_lands_in(Some(ms(5000))), None);
    assert_eq!(touch_lands_in(None), None);
}

#[test]
fn sparse_react_wait_skips_after_swipe_and_shortens_tap() {
    let t0 = Instant::now();
    let ms = Duration::from_millis;
    // Normal UI app always waits full 300 ms REACT
    assert_eq!(react_wait(Some(t0), false, false, t0 + ms(50)), Some(ms(250)));
    assert_eq!(react_wait(Some(t0), true, false, t0 + ms(50)), Some(ms(250)));
    assert_eq!(react_wait(Some(t0), false, false, t0 + ms(300)), None);
    // Known-sparse game/map: swipe (`has_seed=true`) already waited out drag + scroll read -> 0 ms
    assert_eq!(react_wait(Some(t0), true, true, t0 + ms(10)), None);
    // Known-sparse game/map tap (`has_seed=false`): shorter 100 ms reaction pause
    assert_eq!(react_wait(Some(t0), false, true, t0 + ms(40)), Some(ms(60)));
    assert_eq!(react_wait(Some(t0), false, true, t0 + ms(100)), None);
    assert_eq!(react_wait(None, false, false, t0), None);
}

#[test]
fn overlay_only_system_alert_screen_reports_springboard_alert_without_app_elements() {
    let overlay_alert = vec![
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 99, id: 1, is_app: false }),
            xc_type: 7, // Alert
            label: "电量不足".into(),
            frame: Some((40.0, 300.0, 350.0, 180.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 99, id: 2, is_app: false }),
            parent: Some(0),
            xc_type: 9, // Button
            label: "关闭".into(),
            frame: Some((120.0, 420.0, 190.0, 44.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
    ];
    let src = ictl_ax::node::to_node(&[], &overlay_alert, 430.0, 932.0, &std::collections::HashSet::new(), false);
    let tree = Tree::of(&src, ScreenSize { width: 430.0, height: 932.0 });
    assert_eq!(tree.alert().map(|a| a.label.as_str()), Some("电量不足"));
}

/// Frames as an iPad mini 6 gave them (iPadOS 27.3, in Spanish), turned sideways: in the panel's portrait points
#[test]
fn an_ipads_paste_prompt_without_an_alert_is_answered_sideways() {
    let part = |id, label: &str, xc_type, frame| ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: 36, id, is_app: false }),
        label: label.into(),
        xc_type,
        frame: Some(frame),
        enabled: true,
        visible: true,
        ..Default::default()
    };
    let over = [
        part(1, "Spotlight quiere pegar desde dtpasteboardd", 48, (419.0, 436.5, 42.5, 260.0)),
        part(2, "¿Quieres permitirlo?", 48, (394.0, 436.5, 18.0, 260.0)),
        part(3, "No permitir pegar", 9, (269.5, 422.5, 48.0, 288.0)),
        part(4, "Permitir pegar", 9, (325.5, 422.5, 48.0, 288.0)),
    ];
    let screen = ScreenSize { width: 1133.0, height: 744.0 };
    let app = ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: 10, id: 1, is_app: true }),
        frame: Some((0.0, 0.0, 1133.0, 744.0)),
        ..Default::default()
    };
    let answers = [Rotation::TopToLeft, Rotation::TopToRight].map(|rot| {
        let turned = super::ax::turn_overlay_elements(&over, rot, screen);
        let src =
            ictl_ax::node::to_node(std::slice::from_ref(&app), &turned, 1133.0, 744.0, &Default::default(), false);
        paste_allow(&Tree::of(&src, screen))
    });
    // the way the title is above the buttons, "Permitir pegar" is the upper one
    assert!(answers.iter().flatten().any(|(x, y)| (x - 566.5).abs() <= 1.0 && (y - 394.5).abs() <= 1.0), "{answers:?}");
}

fn info(version: &str) -> DeviceInfo {
    DeviceInfo {
        udid: "u".into(),
        name: "n".into(),
        product_type: "iPhone16,2".into(),
        product_version: version.into(),
    }
}

#[test]
fn ios_27_and_later_are_native_unless_wda_is_asked_for() {
    assert!(native_for(IosBackend::Auto, Some(&info("27.2.1"))));
    assert!(native_for(IosBackend::Native, Some(&info("28.0"))));
    assert!(!native_for(IosBackend::Wda, Some(&info("27.2.1"))));
    // no HID below 27
    assert!(!native_for(IosBackend::Native, Some(&info("26.7.3"))));
    assert!(!native_for(IosBackend::Auto, None));
}

#[test]
fn the_paste_prompt_is_answered_only_for_our_paste() {
    let xml = |alert: &str| {
        format!(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="备忘录" x="0" y="0" width="430" height="932"><XCUIElementTypeAlert type="XCUIElementTypeAlert" label="{alert}" x="55" y="390" width="320" height="175"><XCUIElementTypeButton type="XCUIElementTypeButton" label="允许粘贴" x="71" y="501" width="140" height="49"/><XCUIElementTypeButton type="XCUIElementTypeButton" label="不允许粘贴" x="219" y="501" width="140" height="49"/></XCUIElementTypeAlert></XCUIElementTypeApplication>"#
        )
    };
    let screen = ScreenSize { width: 430.0, height: 932.0 };
    let ours = elements::parse_tree(&xml("“备忘录”想从“dtpasteboardd”粘贴"), screen);
    assert_eq!(paste_allow(&ours), Some((141.0, 526.0)));
    let other = elements::parse_tree(&xml("“备忘录”想从“微信”粘贴"), screen);
    assert_eq!(paste_allow(&other), None);
}

/// In a language whose button text isn't known, "Allow Paste" is the first of the prompt's two buttons: on the
/// left side by side, on top stacked; never a button of the app under it, and nothing with more buttons
#[test]
fn the_paste_prompt_is_answered_in_any_language() {
    let button = |label: &str, (x, y, w, h): (i32, i32, i32, i32)| {
        format!(
            r#"<XCUIElementTypeButton type="XCUIElementTypeButton" label="{label}" x="{x}" y="{y}" width="{w}" height="{h}"/>"#
        )
    };
    let xml = |app: &str, buttons: &str| {
        format!(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="Notizen" x="0" y="0" width="430" height="932">{app}<XCUIElementTypeAlert type="XCUIElementTypeAlert" label="„Notizen“ möchte aus „dtpasteboardd“ einsetzen" x="55" y="390" width="320" height="175">{buttons}</XCUIElementTypeAlert></XCUIElementTypeApplication>"#
        )
    };
    let screen = ScreenSize { width: 430.0, height: 932.0 };
    let app = button("Fertig", (340, 60, 80, 40));
    let side = button("Einsetzen erlauben", (71, 501, 140, 49)) + &button("Nicht erlauben", (219, 501, 140, 49));
    assert_eq!(paste_allow(&elements::parse_tree(&xml(&app, &side), screen)), Some((141.0, 526.0)));
    let stacked = button("Einsetzen erlauben", (71, 470, 288, 44)) + &button("Nicht erlauben", (71, 514, 288, 44));
    assert_eq!(paste_allow(&elements::parse_tree(&xml(&app, &stacked), screen)), Some((215.0, 492.0)));
    let three = side.clone() + &button("Mehr", (71, 450, 288, 40));
    assert_eq!(paste_allow(&elements::parse_tree(&xml(&app, &three), screen)), None);
}

#[test]
fn a_paste_that_replaced_the_same_text_is_told_apart_from_one_that_missed() {
    let mut f = ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { id: 1, pid: 2, is_app: false }),
        value: "设置".into(),
        ..Default::default()
    };
    let original = f.object.unwrap();
    assert_eq!(append_seen(Some(&f), original, "", "设置"), Pasted::Typed);
    f.object.as_mut().unwrap().id += 1;
    assert_eq!(append_seen(Some(&f), original, "", "设置"), Pasted::Missing);
    assert_eq!(paste_seen(Some("设置"), "", "设置"), Pasted::Typed);
    assert_eq!(paste_seen(Some("设置设置"), "设置", "设置"), Pasted::Typed);
    assert_eq!(paste_seen(Some("设置"), "设置", "设置"), Pasted::Unchanged);
    assert_eq!(paste_seen(Some("时钟"), "时钟", "设置"), Pasted::Missing);
    assert_eq!(paste_seen(Some("11"), "1", "11"), Pasted::Missing);
    assert_eq!(paste_seen(None, "", "设置"), Pasted::Unreadable);
    assert_eq!(paste_seen(Some("北京"), "", "北京\n"), Pasted::Trimmed);
    assert_eq!(paste_seen(Some("北京"), "", " 北京 "), Pasted::Trimmed);
    // what Spotlight's single-line field makes of a pasted newline (iPhone 15 Pro Max, iOS 27.2.1): a space
    assert_eq!(paste_seen(Some("北京 "), "", "北京\n"), Pasted::Trimmed);
    assert_eq!(paste_seen(Some("北京 上海"), "", "北京\n上海"), Pasted::Trimmed);
    assert_eq!(paste_seen(Some("abc def "), "abc", " def\n"), Pasted::Trimmed);
    assert_eq!(paste_seen(Some("北京 "), "设置", "北京\n"), Pasted::Unreadable);
    assert_eq!(paste_seen(Some("北京"), "北京", "北京 "), Pasted::Unchanged);
    assert_eq!(paste_seen(Some(""), "", " "), Pasted::Missing);
}

/// The Touch ID prompt on the lock screen of an iPad Air (iPad15,3, iPadOS 27.2.1), as the accessibility service
/// gives it: SpringBoard's elements in the panel's portrait coordinates (`portrait` is the panel's size), the
/// application element in screen points
fn touch_id_prompt(screen: ScreenSize, buttons: [(f64, f64, f64, f64); 3]) -> elements::Source {
    let spring = |label: &str, xc_type: i64, frame: (f64, f64, f64, f64)| ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: 36, id: 1, is_app: false }),
        parent: Some(0),
        depth: 1,
        label: label.into(),
        frame: Some(frame),
        xc_type,
        is_element: true,
        enabled: true,
        visible: true,
        ..Default::default()
    };
    let app = ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: 36, id: 0, is_app: true }),
        frame: Some((0.0, 0.0, screen.width, screen.height)),
        xc_type: 1,
        is_element: true,
        visible: true,
        ..Default::default()
    };
    let els = [
        app,
        spring("Touch ID", 48, buttons[0]),
        spring("Use Passcode", 9, buttons[1]),
        spring("Cancel", 9, buttons[2]),
    ];
    ictl_ax::node::to_node(&els, &[], screen.width, screen.height, &std::collections::HashSet::new(), true)
}

/// A landscape iPad's lock screen showed the prompt in the panel's portrait coordinates, so the tap on "Use Passcode"
/// landed beside the sheet and closed it: the keypad never came up and auto-unlock gave up (iPad Air, iPadOS 27.2.1)
#[test]
fn use_passcode_is_found_where_it_is_on_a_landscape_ipad() {
    let screen = ScreenSize { width: 1373.0, height: 954.0 };
    let prompt = [(433.5, 651.0, 21.5, 71.0), (490.0, 635.0, 32.0, 103.0), (572.5, 661.5, 32.0, 50.0)];
    let at = |src: &elements::Source| elements::use_passcode_button(&Tree::of(src, screen).elements);
    let mut src = touch_id_prompt(screen, prompt);
    let (x, y) = at(&src).expect("the button is in the tree");
    assert!((x - 506).abs() <= 1 && (y - 686).abs() <= 1, "unturned, it is where the panel has it: {x},{y}");
    turn_springboard(&mut src, Rotation::TopToRight, screen);
    let (x, y) = at(&src).expect("the button is in the tree");
    assert!((x - 686).abs() <= 1 && (y - 506).abs() <= 1, "on the screen: {x},{y}");
}

/// Held upside down, the same prompt is the panel's portrait turned half a circle: the title above the buttons
#[test]
fn the_prompt_is_the_right_way_up_on_an_upside_down_ipad() {
    let screen = ScreenSize { width: 954.0, height: 1373.0 };
    let prompt = [(441.5, 750.5, 71.0, 21.5), (425.5, 683.5, 103.0, 32.0), (452.0, 517.0, 50.0, 32.0)];
    let mut src = touch_id_prompt(screen, prompt);
    turn_springboard(&mut src, Rotation::UpsideDown, screen);
    let els = Tree::of(&src, screen).elements;
    // the prompt as a whole is an Alert named after its title: look at the title's own text
    let y = |label: &str| els.iter().find(|e| e.label == label && e.kind != "Alert").unwrap().center.1;
    assert!(
        y("Touch ID") < y("Use Passcode") && y("Use Passcode") < y("Cancel"),
        "title, then Use Passcode, then Cancel"
    );
    let (x, y) = elements::use_passcode_button(&els).unwrap();
    assert!((x - 477).abs() <= 1 && (y - 674).abs() <= 1, "{x},{y}");
}

/// What the screen shows is what `Rotation::to_portrait` takes back to the panel, in every direction; an upright
/// iPad and the application element are left alone
#[test]
fn turning_springboard_is_the_inverse_of_to_portrait() {
    let prompt = [(433.5, 651.0, 21.5, 71.0), (490.0, 635.0, 32.0, 103.0), (572.5, 661.5, 32.0, 50.0)];
    for rot in [Rotation::TopToRight, Rotation::TopToLeft, Rotation::UpsideDown, Rotation::Portrait] {
        let panel = ScreenSize { width: 954.0, height: 1373.0 };
        let screen = rot.orient(panel);
        let mut src = touch_id_prompt(screen, prompt);
        turn_springboard(&mut src, rot, screen);
        let root = &src.roots[0];
        assert_eq!((root.frame.w, root.frame.h), (screen.width, screen.height), "{rot:?}: the application element");
        let labels = ["Touch ID", "Use Passcode", "Cancel"];
        for (label, was) in labels.into_iter().zip(prompt) {
            // the prompt as a whole is an Alert named after its title: the title's own text is the StaticText
            let node = src.nodes().find(|n| n.label == label && n.kind != "Alert").unwrap();
            let f = node.frame;
            let back = rot.to_portrait((f.x + f.w / 2.0, f.y + f.h / 2.0), panel);
            let (cx, cy) = (was.0 + was.2 / 2.0, was.1 + was.3 / 2.0);
            assert!((back.0 - cx).abs() < 1.0 && (back.1 - cy).abs() < 1.0, "{rot:?} {}: {back:?}", node.label);
            // frames are in whole points; only a landscape direction swaps width and height
            let (w, h) = if rot.is_landscape() { (was.3, was.2) } else { (was.2, was.3) };
            assert!((f.w - w).abs() <= 1.0 && (f.h - h).abs() <= 1.0, "{rot:?} {label}: size {}x{}", f.w, f.h);
        }
    }
}

#[test]
fn a_recorded_rotation_is_used_only_while_recent_and_the_same_shape_as_the_screen() {
    let ago = |ms| Duration::from_millis(ms);
    let landscape = Rotation::TopToRight;
    // recent and agreeing: used, as it is with no app frame to compare with
    assert_eq!(recorded_rotation(Some((ago(100), landscape)), Some(true)), Some(landscape));
    assert_eq!(recorded_rotation(Some((ago(100), landscape)), None), Some(landscape));
    assert_eq!(recorded_rotation(Some((ago(100), Rotation::UpsideDown)), Some(false)), Some(Rotation::UpsideDown));
    // recorded in a landscape-only app, the home screen now upright: read again
    assert_eq!(recorded_rotation(Some((ago(100), landscape)), Some(false)), None);
    assert_eq!(recorded_rotation(Some((ago(100), Rotation::Portrait)), Some(true)), None);
    // too old, or never recorded
    assert_eq!(recorded_rotation(Some((ago(1500), landscape)), Some(true)), None);
    assert_eq!(recorded_rotation(None, Some(true)), None);
}

#[tokio::test]
async fn with_ax_retry_rebuilds_tunnel_on_write_stall_and_restarts_ax_only_on_stuck() {
    use std::collections::VecDeque;

    struct FakeAxOps<Out> {
        outcomes: VecDeque<std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError>>,
        attempts: Vec<bool>,
        drops: usize,
        restarts: Vec<(ictl_device::AxStuckKind, String)>,
        restart_ok: bool,
        allow_confirm: bool,
        successes: usize,
    }

    impl<Out> AxRetryOps<Out> for &mut FakeAxOps<Out> {
        async fn attempt(
            &mut self,
            confirming: bool,
        ) -> std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError> {
            self.attempts.push(confirming);
            self.outcomes.pop_front().expect("unexpected extra attempt")
        }

        fn record_ax_success(&mut self) {
            self.successes += 1;
        }

        async fn drop_tunnel(&mut self) {
            self.drops += 1;
        }

        fn may_confirm_unanswered(&self) -> bool {
            self.allow_confirm
        }

        async fn restart_stuck_ax(&mut self, kind: ictl_device::AxStuckKind, why: &str) -> bool {
            self.restarts.push((kind, why.to_owned()));
            self.restart_ok
        }
    }

    // 1. Real write stall from `ictl_ax::Session::connect` on a backpressured stream:
    //    `DeviceError::from` maps it to `DeviceError::Timeout` -> drops/rebuilds tunnel once, NEVER restarts axauditd.
    let (ours, _theirs) = tokio::io::duplex(64);
    let ax_write_err = match ictl_ax::Session::connect(ours, Duration::from_millis(60)).await {
        Ok(_) => panic!("expected write stall"),
        Err(e) => e,
    };
    let write_dev_err = ictl_device::DeviceError::from(ax_write_err);
    assert!(matches!(write_dev_err, ictl_device::DeviceError::Timeout(_)), "{write_dev_err:?}");

    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(write_dev_err)), Ok(Ok(42u32))]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let out = run_ax_retry(true, &mut ops).await.expect("retry after tunnel rebuild succeeds");
    assert_eq!(out, 42);
    assert_eq!(ops.attempts, vec![false, false]);
    assert_eq!(ops.drops, 1, "write stall must drop and rebuild the tunnel");
    assert!(ops.restarts.is_empty(), "write stall must never restart axauditd: {:?}", ops.restarts);
    assert_eq!(ops.successes, 1, "successful retry must record exactly one AX success");

    // 2. Repeated write stall stops after rebuilding the tunnel once and still never restarts axauditd.
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([
            Ok(Err(ictl_device::DeviceError::Timeout("remoteAXService: writing frontmost_app [phase=write]".into()))),
            Ok(Err(ictl_device::DeviceError::Timeout("remoteAXService: writing frontmost_app [phase=write]".into()))),
        ]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let err = run_ax_retry::<u32, _>(true, &mut ops).await.unwrap_err();
    assert!(matches!(err, AxRetryErr::Op(ictl_device::DeviceError::Timeout(_))), "{err:?}");
    assert_eq!(ops.drops, 2, "each timed-out attempt drops the tunnel, stopping after one rebuild retry");
    assert!(ops.restarts.is_empty(), "repeated write stall must never restart axauditd");
    assert_eq!(ops.successes, 0, "failed call must not record AX success");

    // 3. Real unanswered reply from `ictl_ax::Session::connect` -> `DeviceError::AxUnanswered { handshake: true }`:
    //    restarts axauditd immediately with HandshakeUnanswered and structured diagnostic reason, never drops the tunnel.
    let (ours, _theirs) = tokio::io::duplex(1 << 20);
    let ax_reply_err = match ictl_ax::Session::connect(ours, Duration::from_millis(60)).await {
        Ok(_) => panic!("expected reply timeout"),
        Err(e) => e,
    };
    let reply_dev_err = ictl_device::DeviceError::from(ax_reply_err);
    assert!(
        matches!(reply_dev_err, ictl_device::DeviceError::AxUnanswered { handshake: true, .. }),
        "{reply_dev_err:?}"
    );

    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(reply_dev_err)), Ok(Ok(99u32))]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let out = run_ax_retry(true, &mut ops).await.expect("retry after axauditd restart succeeds");
    assert_eq!(out, 99);
    assert_eq!(ops.attempts, vec![false, false], "full handshake timeout must not waste another confirm retry");
    assert_eq!(ops.drops, 0, "AxUnanswered must not drop the tunnel");
    assert_eq!(ops.restarts.len(), 1);
    assert_eq!(ops.successes, 1, "successful read after axauditd restart must record AX success");
    let (kind, why) = &ops.restarts[0];
    assert_eq!(*kind, ictl_device::AxStuckKind::HandshakeUnanswered);
    assert!(why.contains("remoteAXService: deviceAPIVersion [phase=reply,"), "{why}");
    assert!(why.contains("waited="), "{why}");
    assert!(why.contains("session="), "{why}");
    assert!(why.contains("last_frame=none"), "{why}");
    let log_line = ax_restart_log_message(why);
    assert!(log_line.contains(why), "event log must carry structured timeout diagnostic: {log_line}");
    assert!(log_line.contains("axauditd"), "{log_line}");

    // 4. Structured `frontmost_app` timeout with `restart_stuck: false` (paste polling mode) does not auto-restart or confirm.
    let frontmost_detail = ictl_ax::TimeoutDetail {
        op: ictl_ax::TimeoutOp::FrontmostApp,
        phase: ictl_ax::TimeoutPhase::Reply,
        waited: Duration::from_millis(4000),
        budget: Duration::from_millis(4000),
        skipped_replies: 2,
        session_age: Duration::from_millis(5000),
        since_last_frame: Some(Duration::from_millis(4000)),
    };
    let frontmost_err = ictl_device::DeviceError::from(ictl_ax::AxError::Timeout(frontmost_detail));
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(frontmost_err))]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let err = run_ax_retry::<u32, _>(false, &mut ops).await.unwrap_err();
    let (kind, why) = err.ax_stuck().expect("must preserve AxUnanswered detail");
    assert_eq!(kind, ictl_device::AxStuckKind::Unanswered);
    assert!(why.contains("remoteAXService: frontmost_app [phase=reply, waited=4000ms/4000ms, skipped=2,"), "{why}");
    assert_eq!(ops.attempts, vec![false]);
    assert_eq!(ops.drops, 0);
    assert!(ops.restarts.is_empty());
    assert_eq!(ops.successes, 0);

    // 5. Repeated AxUnanswered with `restart_ok: true` confirms once, restarts axauditd at most ONCE, then returns the error.
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([
            Ok(Err(ictl_device::DeviceError::AxUnanswered {
                why: "remoteAXService: frontmost_app [phase=reply]".into(),
                handshake: false,
            })),
            Ok(Err(ictl_device::DeviceError::AxUnanswered {
                why: "remoteAXService: deviceAPIVersion [phase=reply]".into(),
                handshake: true,
            })),
            Ok(Err(ictl_device::DeviceError::AxUnanswered {
                why: "remoteAXService: frontmost_app [phase=reply]".into(),
                handshake: false,
            })),
        ]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let err = run_ax_retry::<u32, _>(true, &mut ops).await.unwrap_err();
    assert!(matches!(err, AxRetryErr::Op(ictl_device::DeviceError::AxUnanswered { .. })), "{err:?}");
    assert_eq!(ops.attempts, vec![false, true, false]);
    assert_eq!(ops.restarts.len(), 1, "consecutive AxUnanswered must restart axauditd only once");
    assert_eq!(ops.drops, 0);
    assert_eq!(ops.successes, 0);

    // 6. Empty-tree error (`DeviceError::AxEmpty`) restarts directly with typed `AxStuckKind::EmptyTree` (not Unanswered).
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([
            Ok(Err(ictl_device::DeviceError::AxEmpty("no screen elements read".into()))),
            Ok(Ok(7u32)),
        ]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let out = run_ax_retry(true, &mut ops).await.expect("retry after empty-tree restart succeeds");
    assert_eq!(out, 7);
    assert_eq!(ops.attempts, vec![false, false]);
    assert_eq!(ops.restarts, vec![(ictl_device::AxStuckKind::EmptyTree, "no screen elements read".into())]);
    assert_eq!(ops.drops, 0);
    assert_eq!(ops.successes, 1);

    // 7. Protocol/Idevice errors and tunnel-open failures return immediately without recording success.
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(ictl_device::DeviceError::from(ictl_ax::AxError::Protocol(
            "no frontmost app".into(),
        ))))]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let err = run_ax_retry::<u32, _>(true, &mut ops).await.unwrap_err();
    assert!(err.ax_stuck().is_none());
    assert_eq!(ops.drops, 0);
    assert!(ops.restarts.is_empty());
    assert_eq!(ops.successes, 0);

    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Err(ictl_device::DeviceError::Timeout("open tunnel".into()))]),
        attempts: Vec::new(),
        drops: 0,
        restarts: Vec::new(),
        restart_ok: true,
        allow_confirm: true,
        successes: 0,
    };
    let err = run_ax_retry::<u32, _>(true, &mut ops).await.unwrap_err();
    assert!(matches!(err, AxRetryErr::Tunnel(_)), "{err:?}");
    assert_eq!(ops.successes, 0);
}

#[tokio::test]
async fn with_ax_retry_confirms_request_timeout_before_restarting_axauditd() {
    use std::collections::VecDeque;

    struct FakeAxOps<Out> {
        outcomes: VecDeque<std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError>>,
        attempts: Vec<bool>,
        restarts: Vec<(ictl_device::AxStuckKind, String)>,
        allow_confirm: bool,
        restart_ok: bool,
        successes: usize,
    }

    impl<Out> AxRetryOps<Out> for &mut FakeAxOps<Out> {
        async fn attempt(
            &mut self,
            confirming: bool,
        ) -> std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError> {
            self.attempts.push(confirming);
            self.outcomes.pop_front().expect("unexpected extra attempt")
        }

        fn record_ax_success(&mut self) {
            self.successes += 1;
        }

        async fn drop_tunnel(&mut self) {}

        fn may_confirm_unanswered(&self) -> bool {
            self.allow_confirm
        }

        async fn restart_stuck_ax(&mut self, kind: ictl_device::AxStuckKind, why: &str) -> bool {
            self.restarts.push((kind, why.to_owned()));
            self.restart_ok
        }
    }

    let req_timeout = || ictl_device::DeviceError::AxUnanswered {
        why: "remoteAXService: frontmost_app [phase=reply, waited=4001ms/4000ms]".into(),
        handshake: false,
    };
    let hs_timeout = || ictl_device::DeviceError::AxUnanswered {
        why: "remoteAXService: deviceAPIVersion [phase=reply, waited=4001ms/4000ms]".into(),
        handshake: true,
    };

    // 1. Busy app stalls past one request timeout, then answers on the fresh-session confirm retry:
    //    must recover with ZERO axauditd restarts (#416).
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(req_timeout())), Ok(Ok(123u32))]),
        attempts: Vec::new(),
        restarts: Vec::new(),
        allow_confirm: true,
        restart_ok: true,
        successes: 0,
    };
    let out = run_ax_retry(true, &mut ops).await.expect("confirm retry recovers busy app");
    assert_eq!(out, 123);
    assert_eq!(ops.attempts, vec![false, true]);
    assert!(ops.restarts.is_empty(), "busy app recovered on confirm retry must never kill axauditd");
    assert_eq!(ops.successes, 1);

    // 2. Truly deadlocked axauditd on a warm session: request timeout -> confirm retry hits handshake timeout ->
    //    restarts axauditd once -> normal retry succeeds.
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(req_timeout())), Ok(Err(hs_timeout())), Ok(Ok(456u32))]),
        attempts: Vec::new(),
        restarts: Vec::new(),
        allow_confirm: true,
        restart_ok: true,
        successes: 0,
    };
    let out = run_ax_retry(true, &mut ops).await.expect("deadlocked axauditd recovers after confirm + restart");
    assert_eq!(out, 456);
    assert_eq!(ops.attempts, vec![false, true, false]);
    assert_eq!(ops.restarts.len(), 1);
    assert_eq!(ops.restarts[0].0, ictl_device::AxStuckKind::HandshakeUnanswered);
    assert_eq!(ops.successes, 1);

    // 3. Background poll (`may_confirm_unanswered == false`) skips confirm retry and does not restart axauditd.
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(req_timeout()))]),
        attempts: Vec::new(),
        restarts: Vec::new(),
        allow_confirm: false,
        restart_ok: false,
        successes: 0,
    };
    let err = run_ax_retry::<u32, _>(true, &mut ops).await.unwrap_err();
    assert!(matches!(err, AxRetryErr::Op(ictl_device::DeviceError::AxUnanswered { handshake: false, .. })));
    assert_eq!(ops.attempts, vec![false]);
    assert_eq!(ops.restarts.len(), 1, "delegates to restart_stuck_ax which returns false in background");
    assert_eq!(ops.successes, 0);
}

#[test]
fn paste_frontmost_retry_filter_and_ax_retry_err_classify_correctly() {
    use ictl_device::{AxStuckKind, DeviceError};

    // 1. AxUnanswered and AxEmpty preserve typed AxStuckKind and diagnostic `why`.
    let reason =
        "remoteAXService: frontmost_app [phase=reply, waited=1000ms/1000ms, session=4000ms, last_frame=1000ms]";
    let ax_err = AxRetryErr::Op(DeviceError::AxUnanswered { why: reason.into(), handshake: false });
    assert_eq!(ax_err.ax_stuck(), Some((AxStuckKind::Unanswered, reason.into())));
    assert!(ax_err.into_read_error().to_string().contains(reason));

    let empty_err = AxRetryErr::Op(DeviceError::AxEmpty("no screen elements read".into()));
    assert_eq!(empty_err.ax_stuck(), Some((AxStuckKind::EmptyTree, "no screen elements read".into())));

    let from_front = frontmost_retry_to_paste_err(AxRetryErr::Op(DeviceError::AxUnanswered {
        why: reason.into(),
        handshake: false,
    }))
    .expect("AxUnanswered must surface to paste loop");
    assert_eq!(from_front.ax_stuck(), Some((AxStuckKind::Unanswered, reason.into())));
    assert!(from_front.into_read_error().to_string().contains(reason));

    // 2. Tunnel/write Timeout must NEVER trigger axauditd restart.
    let write_timeout =
        "remoteAXService: writing frontmost_app [phase=write, waited=80ms/80ms, session=200ms, last_frame=20ms]";
    let to_err = AxRetryErr::Op(DeviceError::Timeout(write_timeout.into()));
    assert_eq!(to_err.ax_stuck(), None);
    let from_front_to = frontmost_retry_to_paste_err(to_err).expect("tunnel timeout surfaces as non-restart error");
    assert_eq!(from_front_to.ax_stuck(), None);

    // 3. Tunnel open failure must NEVER trigger axauditd restart.
    let tun_err = AxRetryErr::Tunnel(DeviceError::Timeout("open tunnel".into()));
    assert_eq!(tun_err.ax_stuck(), None);
    let from_front_tun = frontmost_retry_to_paste_err(tun_err).expect("tunnel open error surfaces as non-restart");
    assert_eq!(from_front_tun.ax_stuck(), None);

    // 4. Protocol/Idevice error and NotConnected never restart axauditd, and frontmost lookup returns None (keep polling).
    let proto_err = AxRetryErr::Op(DeviceError::Idevice("no frontmost app".into()));
    assert_eq!(proto_err.ax_stuck(), None);
    assert!(frontmost_retry_to_paste_err(proto_err).is_none());

    assert_eq!(AxRetryErr::NotConnected.ax_stuck(), None);
    assert!(frontmost_retry_to_paste_err(AxRetryErr::NotConnected).is_none());
    let not_conn_msg = AxRetryErr::NotConnected.into_read_error().to_string();
    assert!(not_conn_msg == "手机未连接" || not_conn_msg == "Phone not connected", "{not_conn_msg}");
}

#[tokio::test]
async fn drop_tunnel_preserves_pending_paste_for_restore() {
    let daemon = crate::core::tests::test_daemon("drop-tunnel-paste");
    {
        let mut g = daemon.inner.lock().await;
        g.dev.pending_paste = Some((Instant::now(), ictl_device::PendingRestore::for_test("saved clipboard")));
        daemon.drop_tunnel(&mut g).await;
        assert!(g.dev.pending_paste.is_some(), "drop_tunnel during paste must not discard pending_paste");
        daemon.restore_pasteboard(&mut g, false).await;
        assert!(g.dev.pending_paste.is_none(), "restore_pasteboard must still take pending_paste after drop_tunnel");
    }
}

#[test]
fn ax_restart_cooldown_allows_re_restart_after_unanswered_and_success() {
    use ictl_device::AxStuckKind;
    let mut cd = crate::core::AxRestartCooldown::default();
    let t0 = Instant::now();
    assert!(cd.try_restart(AxStuckKind::Unanswered, t0, AX_RESTART_EVERY));
    // An intervening AX read succeeded -> axauditd recovered, so a fresh unanswered timeout within 60 s may restart.
    cd.record_success();
    assert!(cd.try_restart(AxStuckKind::HandshakeUnanswered, t0 + Duration::from_secs(10), AX_RESTART_EVERY));
    // The second restart atomically cleared `answered_since_restart` until another read succeeds.
    assert!(!cd.try_restart(AxStuckKind::Unanswered, t0 + Duration::from_secs(15), AX_RESTART_EVERY));
    assert!(!cd.try_restart(AxStuckKind::HandshakeUnanswered, t0 + Duration::from_secs(16), AX_RESTART_EVERY));
}

#[test]
fn ax_restart_cooldown_blocks_consecutive_unanswered_without_success() {
    use ictl_device::AxStuckKind;
    let mut cd = crate::core::AxRestartCooldown::default();
    let t0 = Instant::now();
    assert!(cd.try_restart(AxStuckKind::Unanswered, t0, AX_RESTART_EVERY));
    assert!(!cd.try_restart(AxStuckKind::Unanswered, t0 + Duration::from_secs(1), AX_RESTART_EVERY));
    assert!(!cd.try_restart(AxStuckKind::Unanswered, t0 + Duration::from_secs(59), AX_RESTART_EVERY));
}

#[test]
fn ax_restart_cooldown_keeps_60s_limit_for_empty_tree_even_after_success() {
    use ictl_device::AxStuckKind;
    let mut cd = crate::core::AxRestartCooldown::default();
    let t0 = Instant::now();
    assert!(cd.try_restart(AxStuckKind::EmptyTree, t0, AX_RESTART_EVERY));
    // SpringBoard / frontmost_app reads still succeed between empty-tree reads in iOS's empty-app failure mode:
    // recording success must NOT clear the 60 s cooldown for EmptyTree.
    cd.record_success();
    assert!(!cd.try_restart(AxStuckKind::EmptyTree, t0 + Duration::from_secs(5), AX_RESTART_EVERY));
    assert!(!cd.try_restart(AxStuckKind::EmptyTree, t0 + Duration::from_secs(59), AX_RESTART_EVERY));
}

#[test]
fn ax_restart_cooldown_allows_both_kinds_once_60s_elapsed() {
    use ictl_device::AxStuckKind;
    let mut cd = crate::core::AxRestartCooldown::default();
    let t0 = Instant::now();
    assert!(cd.try_restart(AxStuckKind::Unanswered, t0, AX_RESTART_EVERY));
    // Without intervening success, Unanswered is allowed again once cooldown expires (and records the new timestamp).
    assert!(cd.try_restart(AxStuckKind::Unanswered, t0 + AX_RESTART_EVERY, AX_RESTART_EVERY));
    // EmptyTree is also allowed again once the new cooldown expires (with or without intervening success).
    cd.record_success();
    assert!(!cd.try_restart(AxStuckKind::EmptyTree, t0 + AX_RESTART_EVERY + Duration::from_secs(59), AX_RESTART_EVERY));
    assert!(cd.try_restart(AxStuckKind::EmptyTree, t0 + AX_RESTART_EVERY * 2, AX_RESTART_EVERY));
}

#[test]
fn ax_restart_cooldown_cross_kind_interactions() {
    use ictl_device::AxStuckKind;
    let mut cd = crate::core::AxRestartCooldown::default();
    let t0 = Instant::now();
    // After an Unanswered restart + success, an EmptyTree within 60 s is still throttled (axauditd was just restarted).
    assert!(cd.try_restart(AxStuckKind::Unanswered, t0, AX_RESTART_EVERY));
    cd.record_success();
    assert!(!cd.try_restart(AxStuckKind::EmptyTree, t0 + Duration::from_secs(10), AX_RESTART_EVERY));
    // After an EmptyTree restart with NO intervening success, Unanswered within 60 s is also blocked.
    assert!(cd.try_restart(AxStuckKind::EmptyTree, t0 + AX_RESTART_EVERY, AX_RESTART_EVERY));
    assert!(!cd.try_restart(
        AxStuckKind::Unanswered,
        t0 + AX_RESTART_EVERY + Duration::from_secs(10),
        AX_RESTART_EVERY
    ));
}

#[tokio::test]
async fn native_home_closes_ax_and_waits_home_animation_before_polling() {
    use std::collections::VecDeque;

    #[derive(Debug, PartialEq, Eq)]
    enum Ev {
        Alert,
        OpenHid,
        CloseAx,
        PressHome,
        SwipeUp,
        Sleep(Duration),
        ReachedHome(Duration),
        Foreground,
    }

    struct FakeHomeOps {
        elapsed: Duration,
        alert: Option<String>,
        press_dur: Duration,
        swipe_dur: Duration,
        reached: VecDeque<bool>,
        events: Vec<Ev>,
    }

    impl super::LeaveOps for &mut FakeHomeOps {
        async fn close_ax(&mut self) {
            self.events.push(Ev::CloseAx);
        }

        async fn sleep(&mut self, dur: Duration) {
            self.events.push(Ev::Sleep(dur));
            self.elapsed += dur;
        }
    }

    impl NativeHomeOps for &mut FakeHomeOps {
        async fn alert(&mut self) -> crate::error::Result<Option<String>> {
            self.events.push(Ev::Alert);
            Ok(self.alert.clone())
        }

        async fn open_hid(&mut self) -> crate::error::Result<()> {
            self.events.push(Ev::OpenHid);
            // Opening an idle HID session takes ~600 ms; must happen BEFORE Home press so it does not eat HOME_ANIMATION.
            self.elapsed += Duration::from_millis(600);
            Ok(())
        }

        async fn press_home(&mut self) -> crate::error::Result<()> {
            self.events.push(Ev::PressHome);
            self.elapsed += self.press_dur;
            Ok(())
        }

        async fn swipe_up(&mut self) -> crate::error::Result<()> {
            self.events.push(Ev::SwipeUp);
            self.elapsed += self.swipe_dur;
            Ok(())
        }

        async fn reached_home(&mut self) -> bool {
            self.events.push(Ev::ReachedHome(self.elapsed));
            self.reached.pop_front().unwrap_or(false)
        }

        async fn foreground(&mut self) -> String {
            self.events.push(Ev::Foreground);
            "com.apple.Preferences".into()
        }
    }

    // 1. Standard (unwatched) Home: alert -> open_hid -> close_ax -> press_home -> wait full HOME_ANIMATION -> reached_home.
    let mut ops = FakeHomeOps {
        elapsed: Duration::ZERO,
        alert: None,
        press_dur: Duration::from_millis(80),
        swipe_dur: Duration::from_millis(250),
        reached: VecDeque::from([true]),
        events: Vec::new(),
    };
    let (_, alert_reported) = run_native_home(false, &mut ops).await.unwrap();
    assert!(!alert_reported);
    assert_eq!(
        ops.events,
        vec![
            Ev::Alert,
            Ev::OpenHid,
            Ev::CloseAx,
            Ev::PressHome,
            Ev::Sleep(HOME_ANIMATION),
            // ReachedHome starts strictly after open_hid (600 ms) + press_home (80 ms) + full HOME_ANIMATION (600 ms).
            Ev::ReachedHome(Duration::from_millis(680) + HOME_ANIMATION),
        ]
    );

    // 2. Watched Home (control page button): skips pre-press alert, still closes AX and waits full HOME_ANIMATION.
    let mut ops = FakeHomeOps {
        elapsed: Duration::ZERO,
        alert: None,
        press_dur: Duration::from_millis(80),
        swipe_dur: Duration::from_millis(250),
        reached: VecDeque::from([true]),
        events: Vec::new(),
    };
    let (_, alert_reported) = run_native_home(true, &mut ops).await.unwrap();
    assert!(!alert_reported);
    assert_eq!(
        ops.events,
        vec![
            Ev::OpenHid,
            Ev::CloseAx,
            Ev::PressHome,
            Ev::Sleep(HOME_ANIMATION),
            Ev::ReachedHome(Duration::from_millis(680) + HOME_ANIMATION),
        ]
    );

    // 3. Blocking system alert before press: exits immediately without closing AX or pressing Home.
    let mut ops = FakeHomeOps {
        elapsed: Duration::ZERO,
        alert: Some("Allow Notifications".into()),
        press_dur: Duration::from_millis(80),
        swipe_dur: Duration::from_millis(250),
        reached: VecDeque::new(),
        events: Vec::new(),
    };
    let (_, alert_reported) = run_native_home(false, &mut ops).await.unwrap();
    assert!(alert_reported);
    assert_eq!(ops.events, vec![Ev::Alert]);

    // 4. Swipe-up fallback (first reached_home returns false): closes AX again before swipe_up and waits full
    //    HOME_ANIMATION after swipe_up returns before the second reached_home poll.
    let mut ops = FakeHomeOps {
        elapsed: Duration::ZERO,
        alert: None,
        press_dur: Duration::from_millis(80),
        swipe_dur: Duration::from_millis(250),
        reached: VecDeque::from([false, true]),
        events: Vec::new(),
    };
    let (_, alert_reported) = run_native_home(false, &mut ops).await.unwrap();
    assert!(!alert_reported);
    assert_eq!(
        ops.events,
        vec![
            Ev::Alert,
            Ev::OpenHid,
            Ev::CloseAx,
            Ev::PressHome,
            Ev::Sleep(HOME_ANIMATION),
            Ev::ReachedHome(Duration::from_millis(680) + HOME_ANIMATION),
            Ev::CloseAx,
            Ev::SwipeUp,
            Ev::Sleep(HOME_ANIMATION),
            Ev::ReachedHome(Duration::from_millis(930) + HOME_ANIMATION * 2),
        ]
    );
}

#[tokio::test]
async fn native_launch_closes_ax_and_waits_launch_quiet_before_polling() {
    use std::collections::VecDeque;

    #[derive(Debug, PartialEq, Eq)]
    enum Ev {
        CloseAx,
        LaunchForeground,
        Sleep(Duration),
        FrontmostPid(Duration),
        RecordBundlePid(i64, String),
        BundleOfPid(i64),
        Alert,
    }

    struct FakeLaunchOps {
        base: Instant,
        elapsed: Duration,
        launch_dur: Duration,
        launched_pid: u64,
        front_pids: VecDeque<i64>,
        bundles: Vec<(i64, String)>,
        alert: crate::error::Result<AlertProbe>,
        events: Vec<Ev>,
    }

    impl super::LeaveOps for &mut FakeLaunchOps {
        async fn close_ax(&mut self) {
            self.events.push(Ev::CloseAx);
        }

        async fn sleep(&mut self, dur: Duration) {
            self.events.push(Ev::Sleep(dur));
            self.elapsed += dur;
        }
    }

    impl NativeLaunchOps for &mut FakeLaunchOps {
        async fn launch_foreground(&mut self) -> crate::error::Result<u64> {
            self.events.push(Ev::LaunchForeground);
            self.elapsed += self.launch_dur;
            Ok(self.launched_pid)
        }

        async fn frontmost_pid(&mut self) -> crate::error::Result<i64> {
            self.events.push(Ev::FrontmostPid(self.elapsed));
            Ok(self.front_pids.pop_front().unwrap_or(0))
        }

        fn record_bundle_pid(&mut self, pid: i64, bundle_id: &str) {
            self.events.push(Ev::RecordBundlePid(pid, bundle_id.to_owned()));
        }

        async fn bundle_of_pid(&mut self, pid: i64) -> Option<String> {
            self.events.push(Ev::BundleOfPid(pid));
            self.bundles.iter().find(|(p, _)| *p == pid).map(|(_, b)| b.clone())
        }

        async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
            self.events.push(Ev::Alert);
            match &self.alert {
                Ok(p) => Ok(p.clone()),
                Err(e) => Err(e.to_string().into()),
            }
        }

        fn now(&self) -> Instant {
            self.base + self.elapsed
        }
    }

    // 1. Target app reaches foreground on first poll with matching `launched_pid`:
    //    close_ax -> launch_foreground -> sleep full LAUNCH_QUIET -> frontmost_pid -> record_bundle_pid
    //    (ZERO bundle_of_pid / process-list / app-list lookups!) -> alert -> Foreground + alert_checked=true.
    assert_eq!(HOME_ANIMATION, Duration::from_millis(600));
    assert_eq!(LAUNCH_QUIET, Duration::from_millis(860));
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(45),
        launched_pid: 512,
        front_pids: VecDeque::from([512]),
        bundles: Vec::new(),
        alert: Ok(AlertProbe { alert: None, complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Foreground, alert_checked: true });
    assert_eq!(
        ops.events,
        vec![
            Ev::CloseAx,
            Ev::LaunchForeground,
            Ev::Sleep(LAUNCH_QUIET),
            Ev::FrontmostPid(Duration::from_millis(45) + LAUNCH_QUIET),
            Ev::RecordBundlePid(512, "com.apple.mobiletimer".into()),
            Ev::Alert,
        ]
    );

    // 2. Outgoing app is still frontmost on first poll after LAUNCH_QUIET: falls back to `bundle_of_pid` on the
    //    mismatch, sleeps LAUNCH_POLL, then hits the `launched_pid` fast path on the second poll.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(50),
        launched_pid: 512,
        front_pids: VecDeque::from([100, 512]),
        bundles: vec![(100, "com.apple.Preferences".into())],
        alert: Ok(AlertProbe { alert: None, complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Foreground, alert_checked: true });
    assert_eq!(
        ops.events,
        vec![
            Ev::CloseAx,
            Ev::LaunchForeground,
            Ev::Sleep(LAUNCH_QUIET),
            Ev::FrontmostPid(Duration::from_millis(50) + LAUNCH_QUIET),
            Ev::BundleOfPid(100),
            Ev::Sleep(LAUNCH_POLL),
            Ev::FrontmostPid(Duration::from_millis(50) + LAUNCH_QUIET + LAUNCH_POLL),
            Ev::RecordBundlePid(512, "com.apple.mobiletimer".into()),
            Ev::Alert,
        ]
    );

    // 3. Slow launch_foreground (1000 ms) must STILL wait full LAUNCH_QUIET after returning.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(1000),
        launched_pid: 512,
        front_pids: VecDeque::from([512]),
        bundles: Vec::new(),
        alert: Ok(AlertProbe { alert: None, complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Foreground, alert_checked: true });
    assert_eq!(
        ops.events,
        vec![
            Ev::CloseAx,
            Ev::LaunchForeground,
            Ev::Sleep(LAUNCH_QUIET),
            Ev::FrontmostPid(Duration::from_millis(1000) + LAUNCH_QUIET),
            Ev::RecordBundlePid(512, "com.apple.mobiletimer".into()),
            Ev::Alert,
        ]
    );

    // 4. Alert query error on foreground MUST NOT set `alert_checked: true` so MCP still runs AlertCheck.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(40),
        launched_pid: 512,
        front_pids: VecDeque::from([512]),
        bundles: Vec::new(),
        alert: Err("AX timeout".into()),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Foreground, alert_checked: false });

    // 5. Incomplete overlay read (`complete: false`) MUST NOT set `alert_checked: true`.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(40),
        launched_pid: 512,
        front_pids: VecDeque::from([512]),
        bundles: Vec::new(),
        alert: Ok(AlertProbe { alert: None, complete: false }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Foreground, alert_checked: false });

    // 6. Blocking alert sets `Launch::Blocked` and `alert_checked: false` (`alert_reported` handles skipping).
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(40),
        launched_pid: 512,
        front_pids: VecDeque::from([512]),
        bundles: Vec::new(),
        alert: Ok(AlertProbe { alert: Some("Allow Notifications?".into()), complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(
        r,
        LaunchOutcome { launch: ictl_wda::Launch::Blocked("Allow Notifications?".into()), alert_checked: false }
    );

    // 7. Non-matching PID resolving to PRIVACY_SHEET reports Blocked and does NOT mis-cache `launched_pid`.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(40),
        launched_pid: 512,
        front_pids: VecDeque::from([999]),
        bundles: vec![(999, ictl_wda::client::PRIVACY_SHEET.into())],
        alert: Ok(AlertProbe { alert: None, complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobilesafari", &mut ops).await.unwrap();
    assert!(matches!(r.launch, ictl_wda::Launch::Blocked(_)));
    assert!(!r.alert_checked);
    assert!(
        !ops.events.iter().any(|e| matches!(e, Ev::RecordBundlePid(..))),
        "non-matching PID must not be cached under target bundle_id"
    );

    // 8. Non-matching PID resolving to the target bundle_id (case-insensitive) succeeds via fallback without caching
    //    the mismatched PID twice, and `LAUNCH_WAIT` timeout probes alert once without double-checking.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(40),
        launched_pid: 0,
        front_pids: VecDeque::from([600]),
        bundles: vec![(600, "com.apple.MobileSlideshow".into())],
        alert: Ok(AlertProbe { alert: None, complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobileslideshow", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Foreground, alert_checked: true });
    assert_eq!(ops.events.iter().filter(|e| matches!(e, Ev::BundleOfPid(600))).count(), 1);

    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_secs(8),
        launched_pid: 512,
        front_pids: VecDeque::from([100]),
        bundles: vec![(100, "com.apple.Preferences".into())],
        alert: Ok(AlertProbe { alert: None, complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Slow, alert_checked: true });
    assert_eq!(ops.events.iter().filter(|e| matches!(e, Ev::Alert)).count(), 1, "timeout must probe alert only once");

    // 9. After 1 s while still waiting on another app, a blocking system alert is detected and stops polling.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(200),
        launched_pid: 512,
        front_pids: VecDeque::from([100]),
        bundles: vec![(100, "com.apple.Preferences".into())],
        alert: Ok(AlertProbe { alert: Some("Open in App?".into()), complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Blocked("Open in App?".into()), alert_checked: false });

    // 10. `#468` gap (d): `launched_pid == 0` with `front_pid == 0` must NOT hit the `launched_pid` fast path;
    //     it must fall through to `bundle_of_pid(0)` and never cache PID 0 under `bundle_id`.
    let mut ops = FakeLaunchOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        launch_dur: Duration::from_millis(40),
        launched_pid: 0,
        front_pids: VecDeque::from([0, 777]),
        bundles: vec![(777, "com.apple.mobiletimer".into())],
        alert: Ok(AlertProbe { alert: None, complete: true }),
        events: Vec::new(),
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Foreground, alert_checked: true });
    assert!(
        ops.events.iter().any(|e| matches!(e, Ev::BundleOfPid(0))),
        "launched_pid=0 && front_pid=0 must fall through to bundle_of_pid(0): {:?}",
        ops.events
    );
    assert!(
        !ops.events.iter().any(|e| matches!(e, Ev::RecordBundlePid(0, _))),
        "PID 0 must never be recorded as bundle_id: {:?}",
        ops.events
    );
}

/// Case #329 regression: `with_overlays_or` (`native_settle` and `scroll_collect`'s overlay exit path) and
/// `AxScreen::apply_overlays` must update `springboard_front` from the refreshed SpringBoard PID, clear `sparse_pid`
/// when SpringBoard becomes frontmost, and re-render instead of reusing `prev` whenever `springboard_front` flipped.
#[tokio::test]
async fn with_overlays_or_rerenders_and_clears_sparse_when_springboard_becomes_front() {
    use ictl_device::ax::AxOverlays;

    let make_screen = |app_pid, springboard_front| ictl_device::ax::AxScreen {
        app: Vec::new(),
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid,
        springboard_front,
        at: Instant::now(),
    };

    struct FakeOverlaysOr {
        fetched: Option<AxOverlays>,
        sparse_cleared: usize,
        rendered_with_sb: Vec<bool>,
    }

    impl OverlaysOrOps for &mut FakeOverlaysOr {
        async fn fetch_overlays(&mut self, _app_pid: i64) -> Option<AxOverlays> {
            self.fetched.take()
        }

        fn clear_sparse_pid(&mut self) {
            self.sparse_cleared += 1;
        }

        async fn render_tree(&mut self, s: &ictl_device::ax::AxScreen) -> crate::error::Result<Tree> {
            self.rendered_with_sb.push(s.springboard_front);
            let mut t = Tree::default();
            t.app_pid = Some(s.app_pid);
            apply_ax_completeness(&mut t, s);
            Ok(t)
        }
    }

    // 1. Stale SpringBoard PID caused `overlays = false` read to set `springboard_front = false`; `ax_overlays_report`
    //    refreshed SpringBoard PID to 20 == app_pid and returned empty overlays -> MUST re-render with `springboard_front = true`
    //    and clear `sparse_pid`.
    let mut ops = FakeOverlaysOr {
        fetched: Some(AxOverlays { elements: Vec::new(), cutoff: None, springboard_pid: Some(20) }),
        sparse_cleared: 0,
        rendered_with_sb: Vec::new(),
    };
    let out = run_with_overlays_or(make_screen(20, false), Tree::default(), &mut ops).await.unwrap();
    assert_eq!(ops.sparse_cleared, 1, "must clear sparse_pid when SpringBoard is discovered frontmost");
    assert_eq!(ops.rendered_with_sb, vec![true], "must re-render instead of returning stale prev");
    assert!(!out.incomplete);

    // 2. Same non-SpringBoard app, status-bar-only overlays, no flip -> reuses `prev` without re-rendering.
    let status = ictl_ax::Element { traits: ictl_ax::tree::trait_bit::STATUS_BAR, ..Default::default() };
    let mut ops = FakeOverlaysOr {
        fetched: Some(AxOverlays { elements: vec![status], cutoff: None, springboard_pid: Some(20) }),
        sparse_cleared: 0,
        rendered_with_sb: Vec::new(),
    };
    let out = run_with_overlays_or(make_screen(99, false), Tree::default(), &mut ops).await.unwrap();
    assert_eq!(ops.sparse_cleared, 0);
    assert!(ops.rendered_with_sb.is_empty(), "must reuse prev when neither overlays nor springboard_front changed");
    assert!(!out.incomplete);

    // 3. Same non-SpringBoard app, unreadable overlay cutoff, no flip -> reuses `prev` and marks OverlaysIncomplete.
    let mut ops = FakeOverlaysOr {
        fetched: Some(AxOverlays {
            elements: Vec::new(),
            cutoff: Some(ictl_ax::WalkCutoff::Unreadable),
            springboard_pid: Some(20),
        }),
        sparse_cleared: 0,
        rendered_with_sb: Vec::new(),
    };
    let out = run_with_overlays_or(make_screen(99, false), Tree::default(), &mut ops).await.unwrap();
    assert!(ops.rendered_with_sb.is_empty());
    assert!(out.incomplete);
    assert_eq!(out.incomplete_reason, Some(elements::IncompleteReason::OverlaysIncomplete));

    // 4. Non-status-bar overlay present -> re-renders even without a `springboard_front` flip.
    let alert = ictl_ax::Element { label: "Alert".into(), ..Default::default() };
    let mut ops = FakeOverlaysOr {
        fetched: Some(AxOverlays { elements: vec![alert], cutoff: None, springboard_pid: Some(20) }),
        sparse_cleared: 0,
        rendered_with_sb: Vec::new(),
    };
    run_with_overlays_or(make_screen(99, false), Tree::default(), &mut ops).await.unwrap();
    assert_eq!(ops.rendered_with_sb, vec![false], "non-status-bar overlay must trigger re-render");
    assert_eq!(ops.sparse_cleared, 0);
}

/// Case #329 regression: `run_paste_prompt` propagates `overlays_complete` and refreshes `springboard_front` on the
/// same-PID overlay path while reading overlays on the different-PID path (e.g. Safari -> SpringBoard paste alert).
#[tokio::test]
async fn paste_prompt_tracks_overlay_completeness_and_refreshes_springboard_front() {
    use ictl_device::ax::AxOverlays;
    use std::collections::HashSet;

    let make_screen = |app_pid, springboard_front, app_complete, overlays_complete| ictl_device::ax::AxScreen {
        app: Vec::new(),
        app_complete,
        app_cutoff: (!app_complete).then_some(ictl_ax::WalkCutoff::Unreadable),
        overlays: Vec::new(),
        overlays_complete,
        overlays_cutoff: (!overlays_complete).then_some(ictl_ax::WalkCutoff::Unreadable),
        app_pid,
        springboard_front,
        at: Instant::now(),
    };

    // Synthetic SpringBoard "Allow Paste" dialog elements (only wrapped as `Alert` when `springboard_front == true`).
    let dialog_els = vec![
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 20, id: 1, is_app: true }),
            label: " ".into(),
            xc_type: 2,
            frame: Some((0.0, 0.0, 430.0, 932.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 20, id: 2, is_app: false }),
            parent: Some(0),
            label: "“Safari”想从“dtpasteboardd”粘贴".into(),
            xc_type: 48, // StaticText
            frame: Some((60.0, 380.0, 310.0, 40.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 20, id: 3, is_app: false }),
            parent: Some(0),
            label: "允许粘贴".into(),
            xc_type: 9, // Button
            frame: Some((60.0, 450.0, 140.0, 44.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 20, id: 4, is_app: false }),
            parent: Some(0),
            label: "不允许粘贴".into(),
            xc_type: 9, // Button
            frame: Some((230.0, 450.0, 140.0, 44.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
    ];

    struct FakePromptOps {
        front: std::result::Result<i64, AxRetryErr>,
        other_app: Option<std::result::Result<ictl_device::ax::AxScreen, AxRetryErr>>,
        overlays: Option<AxOverlays>,
        fail_tree: bool,
        used_other_app_with_overlays: bool,
        seen_sb_front: Option<bool>,
    }

    impl PastePromptOps for &mut FakePromptOps {
        async fn frontmost_pid(&mut self) -> std::result::Result<i64, AxRetryErr> {
            match &self.front {
                Ok(p) => Ok(*p),
                Err(AxRetryErr::NotConnected) => Err(AxRetryErr::NotConnected),
                Err(AxRetryErr::Op(ictl_device::DeviceError::Idevice(m))) => {
                    Err(AxRetryErr::Op(ictl_device::DeviceError::Idevice(m.clone())))
                }
                Err(_) => unreachable!(),
            }
        }

        async fn snapshot_app_with_overlays(&mut self) -> std::result::Result<ictl_device::ax::AxScreen, AxRetryErr> {
            self.used_other_app_with_overlays = true;
            self.other_app.take().expect("snapshot_app_with_overlays")
        }

        async fn fetch_overlays(&mut self, _app_pid: i64) -> Option<AxOverlays> {
            self.overlays.take()
        }

        async fn snapshot_tree(&mut self, s: &ictl_device::ax::AxScreen) -> Option<Tree> {
            self.seen_sb_front = Some(s.springboard_front);
            if self.fail_tree {
                return None;
            }
            let src = ictl_ax::node::to_node(&s.app, &s.overlays, 430.0, 932.0, &HashSet::new(), s.springboard_front);
            Some(Tree::of(&src, ScreenSize { width: 430.0, height: 932.0 }))
        }
    }

    // 1. Same PID, overlays unreadable -> checked=true, overlays_complete=false, allow=None.
    let before = make_screen(99, false, true, true);
    let mut ops = FakePromptOps {
        front: Ok(99),
        other_app: None,
        overlays: Some(AxOverlays {
            elements: Vec::new(),
            cutoff: Some(ictl_ax::WalkCutoff::Unreadable),
            springboard_pid: Some(20),
        }),
        fail_tree: false,
        used_other_app_with_overlays: false,
        seen_sb_front: None,
    };
    let check = run_paste_prompt(&before, &mut ops).await.unwrap();
    assert_eq!(check, PastePromptCheck { allow: None, checked: true, overlays_complete: false });

    // 2. Same PID == restarted SpringBoard (20), before had stale `springboard_front = false`, `fetch_overlays`
    //    refreshes `sb` to `Some(20)` -> `s.springboard_front` flips to `true`, dialog wraps as `Alert`, allow found!
    let mut before_sb = make_screen(20, false, true, true);
    before_sb.app = dialog_els.clone();
    let mut ops = FakePromptOps {
        front: Ok(20),
        other_app: None,
        overlays: Some(AxOverlays { elements: Vec::new(), cutoff: None, springboard_pid: Some(20) }),
        fail_tree: false,
        used_other_app_with_overlays: false,
        seen_sb_front: None,
    };
    let check = run_paste_prompt(&before_sb, &mut ops).await.unwrap();
    assert_eq!(ops.seen_sb_front, Some(true), "must update springboard_front from refreshed SpringBoard PID");
    assert!(check.allow.is_some(), "must detect Allow Paste once springboard_front is corrected: {check:?}");
    assert!(check.checked && check.overlays_complete);

    // 3. Different PID (Safari 99 -> SpringBoard 20): takes `snapshot_app_with_overlays` (which passes overlays=true),
    //    detects Allow Paste and reports overlays_complete=true.
    let mut sb_snap = make_screen(20, true, true, true);
    sb_snap.app = dialog_els;
    let mut ops = FakePromptOps {
        front: Ok(20),
        other_app: Some(Ok(sb_snap)),
        overlays: None,
        fail_tree: false,
        used_other_app_with_overlays: false,
        seen_sb_front: None,
    };
    let check = run_paste_prompt(&before, &mut ops).await.unwrap();
    assert!(ops.used_other_app_with_overlays);
    assert!(check.allow.is_some());
    assert!(check.checked && check.overlays_complete);

    // 4. Transient "no frontmost app" protocol error -> checked=false, overlays_complete=false (caller can re-check).
    let mut ops = FakePromptOps {
        front: Err(AxRetryErr::Op(ictl_device::DeviceError::Idevice("no frontmost app".into()))),
        other_app: None,
        overlays: None,
        fail_tree: false,
        used_other_app_with_overlays: false,
        seen_sb_front: None,
    };
    let check = run_paste_prompt(&before, &mut ops).await.unwrap();
    assert_eq!(check, PastePromptCheck { allow: None, checked: false, overlays_complete: false });

    // 5. Overlays were read in full, but `snapshot_tree` failed -> `overlays_complete` must be false.
    let mut ops = FakePromptOps {
        front: Ok(99),
        other_app: None,
        overlays: Some(AxOverlays { elements: Vec::new(), cutoff: None, springboard_pid: Some(20) }),
        fail_tree: true,
        used_other_app_with_overlays: false,
        seen_sb_front: None,
    };
    let check = run_paste_prompt(&before, &mut ops).await.unwrap();
    assert_eq!(check, PastePromptCheck { allow: None, checked: true, overlays_complete: false });
}

/// Case #329 regression: pins the actual `run_native_type` + `run_native_paste` call site so that:
/// 1. Unanswered prompt + unreadable field + incomplete overlays returns `Error::readback` and NEVER presses Return
///    (both when no field was readable before pasting AND when focus was lost after pasting).
/// 2. Unanswered prompt + unreadable field + complete overlays (games / custom-drawn fields) still returns `Ok` with
///    the unverified note and DOES press Return.
/// 3. Answered paste prompt + unreadable field still returns `Ok` and presses Return even if later overlays fail.
/// 4. Verified field (`Pasted::Typed`) succeeds and sets `field_verified = Some(true)` even if overlays were incomplete.
/// 5. Overlay completeness is judged from the latest check (complete -> incomplete fails; incomplete -> complete passes).
/// 6. When `paste_prompt` returns `checked: false`, `snapshot_screen` is invoked with `overlays: true`.
#[tokio::test]
async fn native_type_errors_without_return_when_field_and_overlays_are_unreadable() {
    let kb_tree = || {
        let src = elements::Source::from_xml(
            r#"<App><XCUIElementTypeKeyboard label="Keyboard" x="0" y="600" width="430" height="300"/></App>"#,
        );
        let t = Tree::of(&src, ScreenSize { width: 430.0, height: 932.0 });
        assert!(t.elements.iter().any(|e| e.kind == "Keyboard"), "fixture must keep Keyboard");
        t
    };
    fn empty_screen(overlays_complete: bool) -> ictl_device::ax::AxScreen {
        ictl_device::ax::AxScreen {
            app: Vec::new(),
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete,
            overlays_cutoff: (!overlays_complete).then_some(ictl_ax::WalkCutoff::Unreadable),
            app_pid: 99,
            springboard_front: false,
            at: Instant::now(),
        }
    }
    fn field_screen(value: &str, focused: bool, overlays_complete: bool) -> ictl_device::ax::AxScreen {
        let mut s = empty_screen(overlays_complete);
        s.app.push(ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 99, id: 7, is_app: false }),
            xc_type: 45, // SearchField
            value: value.into(),
            focused,
            enabled: true,
            visible: true,
            ..Default::default()
        });
        s
    }

    struct FakeTypeOps {
        base: Instant,
        elapsed: Duration,
        before: ictl_device::ax::AxScreen,
        before_tree: Tree,
        prompt_fn: Box<dyn FnMut(Duration) -> PastePromptCheck>,
        snap_fn: Box<dyn FnMut(Duration, bool) -> (ictl_device::ax::AxScreen, Tree)>,
        snapshot_overlay_args: Vec<bool>,
        prompt_taps: usize,
        return_pressed: usize,
        restores: usize,
    }

    impl NativePasteOps for &mut FakeTypeOps {
        async fn restore_pasteboard(&mut self) {
            self.restores += 1;
        }

        async fn send_paste(&mut self, _text: &str) -> crate::error::Result<()> {
            Ok(())
        }

        async fn paste_prompt(
            &mut self,
            _before: &ictl_device::ax::AxScreen,
        ) -> std::result::Result<PastePromptCheck, AxRetryErr> {
            Ok((self.prompt_fn)(self.elapsed))
        }

        async fn snapshot_screen(
            &mut self,
            overlays: bool,
        ) -> crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), AxRetryErr>> {
            self.snapshot_overlay_args.push(overlays);
            Ok(Ok((self.snap_fn)(self.elapsed, overlays)))
        }

        async fn unstick_ax(&mut self, _renewed: &mut bool, _err: &AxRetryErr) -> bool {
            false
        }

        async fn tap_prompt(&mut self, _x: f64, _y: f64) -> crate::error::Result<()> {
            self.prompt_taps += 1;
            Ok(())
        }

        fn now(&self) -> Instant {
            self.base + self.elapsed
        }

        async fn sleep(&mut self, dur: Duration) {
            self.elapsed += dur;
        }
    }

    impl NativeTypeOps for &mut FakeTypeOps {
        async fn preflight_screen(&mut self) -> crate::error::Result<(ictl_device::ax::AxScreen, Tree)> {
            Ok((self.before.clone(), self.before_tree.clone()))
        }

        async fn press_return(&mut self) -> crate::error::Result<()> {
            self.return_pressed += 1;
            Ok(())
        }
    }

    // 1a. No readable field before paste (`Append(None)`), never answered, overlays incomplete, submit=true:
    //     MUST error at FailureStage::Readback with Delivery::Sent, mention no Return, and NOT press Return.
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(false),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|_| PastePromptCheck { allow: None, checked: true, overlays_complete: false }),
        snap_fn: Box::new(move |_, _| (empty_screen(false), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    let err = run_native_type("设置", true, &mut verified, &mut ops).await.unwrap_err();
    let msg = err.to_string();
    let resp = err.response();
    assert_eq!(resp.failure_stage(), Some(FailureStage::Readback));
    assert_eq!(
        resp.delivery(&crate::protocol::Request::TypeText { text: "设置".into(), submit: true }),
        Delivery::Sent
    );
    assert_eq!(ops.return_pressed, 0, "must NEVER press Return when overlays and field are both unreadable");
    assert_eq!(ops.restores, 2, "must restore pasteboard on pre-paste and exit");
    assert_eq!(verified, None);
    assert!(msg.contains("Return not pressed") || msg.contains("没有按回车"), "must state Return not pressed: {msg}");

    // 1b. Readable field before paste, then focus lost (`focused = false`, e.g. unseen modal alert), overlays incomplete:
    //     `append_seen` yields `Pasted::Unreadable` -> MUST ALSO error at Readback without pressing Return.
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: field_screen("", true, true),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|_| PastePromptCheck { allow: None, checked: true, overlays_complete: false }),
        snap_fn: Box::new(move |_, _| (field_screen("", false, false), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    let err = run_native_type("设置", true, &mut verified, &mut ops).await.unwrap_err();
    assert_eq!(err.response().failure_stage(), Some(FailureStage::Readback));
    assert_eq!(ops.return_pressed, 0);

    // 2. Game / custom-drawn field: unreadable field, never answered, overlays COMPLETE, submit=true:
    //    MUST preserve existing behavior (Ok with unverified note, Return pressed).
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(true),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|_| PastePromptCheck { allow: None, checked: true, overlays_complete: true }),
        snap_fn: Box::new(move |_, _| (empty_screen(true), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    let ok = run_native_type("设置", true, &mut verified, &mut ops).await.unwrap();
    assert!(ok.contains("could not be verified") || ok.contains("无法核对"), "{ok}");
    assert_eq!(ops.return_pressed, 1, "complete overlays with unreadable field must still press Return");
    assert_eq!(verified, None);

    // 3. Prompt WAS answered, field stays unreadable, later overlays become incomplete -> still Ok & presses Return.
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(true),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|t| {
            if t < Duration::from_secs(1) {
                PastePromptCheck { allow: Some((130.0, 472.0)), checked: true, overlays_complete: true }
            } else {
                PastePromptCheck { allow: None, checked: true, overlays_complete: false }
            }
        }),
        snap_fn: Box::new(move |_, _| (empty_screen(false), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    let ok = run_native_type("设置", true, &mut verified, &mut ops).await.unwrap();
    assert_eq!(ops.prompt_taps, 1);
    assert_eq!(ops.return_pressed, 1);
    assert!(ok.contains("Allow Paste") || ok.contains("允许粘贴"), "{ok}");

    // 4. Readable field shows typed text (`Pasted::Typed`) even while overlays are incomplete -> Ok, verified=true.
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: field_screen("", true, true),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|_| PastePromptCheck { allow: None, checked: true, overlays_complete: false }),
        snap_fn: Box::new(move |_, _| (field_screen("设置", true, false), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    let ok = run_native_type("设置", true, &mut verified, &mut ops).await.unwrap();
    assert_eq!(verified, Some(true));
    assert_eq!(ops.return_pressed, 1);
    assert!(ok.contains("2"), "{ok}");

    // 5a. Overlays were complete early (during PROMPT_GRACE) then broke before deadline -> MUST fail (latest governs).
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(true),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|t| PastePromptCheck {
            allow: None,
            checked: true,
            overlays_complete: t < Duration::from_secs(2),
        }),
        snap_fn: Box::new(move |_, _| (empty_screen(false), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    let err = run_native_type("设置", true, &mut verified, &mut ops).await.unwrap_err();
    assert_eq!(err.response().failure_stage(), Some(FailureStage::Readback));
    assert_eq!(ops.return_pressed, 0);

    // 5b. Overlays were incomplete early then recovered before deadline -> succeeds and presses Return.
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(false),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|t| PastePromptCheck {
            allow: None,
            checked: true,
            overlays_complete: t >= Duration::from_secs(4),
        }),
        snap_fn: Box::new(move |_, _| (empty_screen(true), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    run_native_type("设置", true, &mut verified, &mut ops).await.unwrap();
    assert_eq!(ops.return_pressed, 1);

    // 6. When `paste_prompt` could not check overlays (`checked: false`), `snapshot_screen` receives `overlays = true`
    //    and its own `overlays_complete` governs the readback outcome.
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(true),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|_| PastePromptCheck { allow: None, checked: false, overlays_complete: false }),
        snap_fn: Box::new(move |_, overlays| (empty_screen(overlays), Tree::default())),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    run_native_type("设置", true, &mut verified, &mut ops).await.unwrap();
    assert!(!ops.snapshot_overlay_args.is_empty());
    assert!(
        ops.snapshot_overlay_args.iter().all(|&o| o),
        "unchecked prompt must ask snapshot_screen for overlays=true"
    );
    assert_eq!(ops.return_pressed, 1);

    // 7. SpringBoard itself is frontmost (`springboard_front == true`): the fresh snapshot's `app_complete` governs
    //    completeness (recovering from stale `before.app_complete == false`, and failing if fresh `app_complete == false`).
    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(false),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|_| PastePromptCheck { allow: None, checked: true, overlays_complete: false }),
        snap_fn: Box::new(|_, _| {
            let mut s = empty_screen(true);
            s.springboard_front = true;
            s.app_complete = true;
            (s, Tree::default())
        }),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    run_native_type("设置", true, &mut verified, &mut ops).await.unwrap();
    assert_eq!(ops.return_pressed, 1);

    let mut ops = FakeTypeOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        before: empty_screen(true),
        before_tree: kb_tree(),
        prompt_fn: Box::new(|_| PastePromptCheck { allow: None, checked: true, overlays_complete: true }),
        snap_fn: Box::new(|_, _| {
            let mut s = empty_screen(true);
            s.springboard_front = true;
            s.app_complete = false;
            (s, Tree::default())
        }),
        snapshot_overlay_args: Vec::new(),
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
    };
    let mut verified = None;
    let err = run_native_type("设置", false, &mut verified, &mut ops).await.unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.response().failure_stage(), Some(FailureStage::Readback));
    assert!(!msg.contains("Return not pressed") && !msg.contains("没有按回车"));
    assert_eq!(ops.return_pressed, 0);
}

/// B1-15 / PR-3C: `run_ax_retry` drops and rebuilds a dead userspace tunnel (`DeviceError::TunnelClosed` or an I/O
/// error carrying `jktcp::AdapterClosedError`) at most once without restarting `axauditd`, while leaving single-stream
/// peer resets untouched (no tunnel teardown, no `axauditd` restart).
#[tokio::test]
async fn run_ax_retry_rebuilds_tunnel_once_on_tunnel_closed_and_ignores_single_stream_reset() {
    use std::collections::VecDeque;

    struct FakeAxOps<Out> {
        outcomes: VecDeque<std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError>>,
        drops: usize,
        restarts: Vec<(ictl_device::AxStuckKind, String)>,
        successes: usize,
    }

    impl<Out> AxRetryOps<Out> for &mut FakeAxOps<Out> {
        async fn attempt(
            &mut self,
            _confirming: bool,
        ) -> std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError> {
            self.outcomes.pop_front().expect("unexpected extra attempt")
        }

        fn record_ax_success(&mut self) {
            self.successes += 1;
        }

        async fn drop_tunnel(&mut self) {
            self.drops += 1;
        }

        async fn restart_stuck_ax(&mut self, kind: ictl_device::AxStuckKind, why: &str) -> bool {
            self.restarts.push((kind, why.to_owned()));
            true
        }
    }

    // 1. Dead userspace adapter (`AdapterClosedError` from `jktcp` via `AxError::Io`) rebuilds tunnel once and succeeds.
    let dead_ax = ictl_device::DeviceError::from(ictl_ax::AxError::Io(std::io::Error::new(
        std::io::ErrorKind::NetworkUnreachable,
        ictl_device::AdapterClosedError::new("adapter closed"),
    )));
    assert!(dead_ax.is_tunnel_closed(), "{dead_ax:?}");
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([Ok(Err(dead_ax)), Ok(Ok(77u32))]),
        drops: 0,
        restarts: Vec::new(),
        successes: 0,
    };
    assert_eq!(run_ax_retry(true, &mut ops).await.unwrap(), 77);
    assert_eq!(ops.drops, 1, "dead tunnel must be dropped and rebuilt once");
    assert!(ops.restarts.is_empty(), "dead tunnel must never restart axauditd");
    assert_eq!(ops.successes, 1);

    // 2. Repeated dead tunnel stops after one rebuild retry.
    let mut ops = FakeAxOps {
        outcomes: VecDeque::from([
            Ok(Err(ictl_device::DeviceError::TunnelClosed("adapter closed".into()))),
            Ok(Err(ictl_device::DeviceError::TunnelClosed("adapter closed".into()))),
        ]),
        drops: 0,
        restarts: Vec::new(),
        successes: 0,
    };
    let err = run_ax_retry::<u32, _>(true, &mut ops).await.unwrap_err();
    assert!(matches!(err, AxRetryErr::Op(ictl_device::DeviceError::TunnelClosed(_))), "{err:?}");
    assert_eq!(ops.drops, 2);
    assert!(ops.restarts.is_empty());
    assert_eq!(ops.successes, 0);

    // 3. Single-stream peer reset (e.g. axauditd closed one TCP stream) must NOT drop the tunnel or restart axauditd.
    let peer_rst = ictl_device::DeviceError::from(ictl_ax::AxError::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "connection reset by peer",
    )));
    assert!(!peer_rst.is_tunnel_closed());
    let mut ops =
        FakeAxOps { outcomes: VecDeque::from([Ok(Err(peer_rst))]), drops: 0, restarts: Vec::new(), successes: 0 };
    let err = run_ax_retry::<u32, _>(true, &mut ops).await.unwrap_err();
    assert!(matches!(err, AxRetryErr::Op(ictl_device::DeviceError::Idevice(_))), "{err:?}");
    assert_eq!(ops.drops, 0, "single-stream RST must not tear down the CoreDevice tunnel");
    assert!(ops.restarts.is_empty());
    assert_eq!(ops.successes, 0);
}

/// B1-15: `run_tunnel_retry` (used by `processes`, `launch_foreground`, `signal`) rebuilds once on a dead userspace
/// tunnel for both read and write calls, drops stalled timeouts always, and only retries timeouts when `retry_timeout`
/// is true (read-only queries).
#[tokio::test]
async fn run_tunnel_retry_rebuilds_once_on_tunnel_closed_and_gates_timeout_retry() {
    use std::collections::VecDeque;

    struct FakeTunnelOps<Out> {
        outcomes: VecDeque<std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError>>,
        drops: usize,
        attempts: usize,
    }

    impl<Out> TunnelRetryOps<Out> for &mut FakeTunnelOps<Out> {
        async fn attempt(&mut self) -> std::result::Result<ictl_device::Result<Out>, ictl_device::DeviceError> {
            self.attempts += 1;
            self.outcomes.pop_front().expect("unexpected extra attempt")
        }

        async fn drop_tunnel(&mut self) {
            self.drops += 1;
        }
    }

    // 1. Read-only (`retry_timeout = true`): dead tunnel rebuilds once and succeeds.
    let mut ops = FakeTunnelOps {
        outcomes: VecDeque::from([
            Ok(Err(ictl_device::DeviceError::TunnelClosed("adapter closed".into()))),
            Ok(Ok(vec![(10u64, "/Applications/Preferences.app/Preferences".to_owned())])),
        ]),
        drops: 0,
        attempts: 0,
    };
    let procs = run_tunnel_retry(true, &mut ops).await.unwrap();
    assert_eq!(procs.len(), 1);
    assert_eq!(ops.attempts, 2);
    assert_eq!(ops.drops, 1);

    // 2. Read-only (`retry_timeout = true`): timeout drops and retries once.
    let mut ops = FakeTunnelOps {
        outcomes: VecDeque::from([Ok(Err(ictl_device::DeviceError::Timeout("list processes".into()))), Ok(Ok(123u32))]),
        drops: 0,
        attempts: 0,
    };
    assert_eq!(run_tunnel_retry(true, &mut ops).await.unwrap(), 123);
    assert_eq!(ops.attempts, 2);
    assert_eq!(ops.drops, 1);

    // 3. Mutating (`retry_timeout = false`, e.g. launch_foreground/signal): dead tunnel rebuilds once and succeeds.
    let mut ops = FakeTunnelOps {
        outcomes: VecDeque::from([
            Ok(Err(ictl_device::DeviceError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                ictl_device::AdapterClosedError::new("transport closed"),
            )))),
            Ok(Ok(456u64)),
        ]),
        drops: 0,
        attempts: 0,
    };
    assert_eq!(run_tunnel_retry(false, &mut ops).await.unwrap(), 456);
    assert_eq!(ops.attempts, 2);
    assert_eq!(ops.drops, 1);

    // 4. Mutating (`retry_timeout = false`): timeout drops the stalled tunnel so later calls start fresh,
    //    but NEVER replays the mutating request.
    let mut ops = FakeTunnelOps {
        outcomes: VecDeque::from([Ok(Err(ictl_device::DeviceError::Timeout("launch".into())))]),
        drops: 0,
        attempts: 0,
    };
    let err = run_tunnel_retry::<u64, _>(false, &mut ops).await.unwrap_err();
    assert!(matches!(err, ictl_device::DeviceError::Timeout(_)), "{err:?}");
    assert_eq!(ops.attempts, 1, "mutating call must not replay on timeout");
    assert_eq!(ops.drops, 1, "timed-out tunnel must still be dropped");

    // 5. Device refusal or single-stream reset never drops the tunnel.
    let mut ops = FakeTunnelOps {
        outcomes: VecDeque::from([Ok(Err(ictl_device::DeviceError::LaunchRefused("locked".into())))]),
        drops: 0,
        attempts: 0,
    };
    let err = run_tunnel_retry::<u64, _>(false, &mut ops).await.unwrap_err();
    assert!(matches!(err, ictl_device::DeviceError::LaunchRefused(_)), "{err:?}");
    assert_eq!(ops.attempts, 1);
    assert_eq!(ops.drops, 0);

    // 6. Tunnel-open failure (`Err(e)` from `ensure_tunnel`) returns directly without dropping or retrying.
    let mut ops = FakeTunnelOps {
        outcomes: VecDeque::from([Err(ictl_device::DeviceError::Timeout("open tunnel".into()))]),
        drops: 0,
        attempts: 0,
    };
    let err = run_tunnel_retry::<u64, _>(true, &mut ops).await.unwrap_err();
    assert!(matches!(err, ictl_device::DeviceError::Timeout(_)), "{err:?}");
    assert_eq!(ops.attempts, 1);
    assert_eq!(ops.drops, 0);
}

/// B1-16: `resolve_bundle_for_exe` matches hidden system services (`com.apple.PDUIApp`) on the first hit without
/// clearing caches, throttles cache refreshes for unlisted processes (`CoreAuthUI`) via `AppsRefreshCooldown`, and
/// picks up newly installed apps immediately after `dev.invalidate_apps()` or within at most
/// `AppsRefreshCooldown::REFRESH_COOLDOWN` (30 s) without invalidation.
#[tokio::test]
async fn resolve_bundle_for_exe_matches_hidden_pduiapp_and_throttles_unlisted_coreauthui() {
    use crate::core::AppsRefreshCooldown;
    use ictl_device::AppInfo;

    let app = |name: &str, bid: &str, exe: &str, path: &str, hidden: bool| AppInfo {
        name: name.into(),
        bundle_id: bid.into(),
        executable: exe.into(),
        path: path.into(),
        schemes: Vec::new(),
        hidden,
    };

    let mut user_server =
        vec![app("Demo", "com.example.demo", "Demo", "/var/containers/Bundle/Application/1111/Demo.app", false)];
    let system_server = vec![
        app("Settings", "com.apple.Preferences", "Preferences", "/Applications/Preferences.app", false),
        app("PDUIApp", "com.apple.PDUIApp", "PDUIApp", "/Applications/PDUIApp.app", true),
    ];

    let mut dev = crate::core::PerDevice::default();
    dev.insert_apps(false, user_server.clone());
    dev.insert_apps(true, system_server.clone());

    let t0 = Instant::now();
    let mut fetches = 0usize;

    // 1. Hidden system service PDUIApp resolves immediately from cached lists with 0 installation_proxy fetches.
    let b = resolve_bundle_for_exe(&mut dev, 101, "/Applications/PDUIApp.app/PDUIApp", t0, async |sys| {
        fetches += 1;
        Ok(if sys { system_server.clone() } else { user_server.clone() })
    })
    .await
    .expect("hidden system service PDUIApp must resolve to its bundle ID");
    assert_eq!(b, "com.apple.PDUIApp");
    assert_eq!(fetches, 0, "cached hidden system service must not trigger installation_proxy");
    assert_eq!(dev.bundles.get(101).map(String::as_str), Some("com.apple.PDUIApp"));

    // 2. Unlisted system UI process (CoreAuthUI) refreshes the populated cache at most ONCE (User + System = 2 fetches),
    //    then `REFRESH_COOLDOWN` blocks further fetches across repeated polls while keeping cached apps intact.
    let core_auth = "/System/Library/Frameworks/LocalAuthentication.framework/Support/coreauthd.app/CoreAuthUI";
    assert!(
        resolve_bundle_for_exe(&mut dev, 202, core_auth, t0, async |sys| {
            fetches += 1;
            Ok(if sys { system_server.clone() } else { user_server.clone() })
        })
        .await
        .is_err()
    );
    assert_eq!(fetches, 2, "first miss against cached lists refreshes User + System once");
    assert_eq!(dev.cached_app_buckets(), 2, "refreshed app cache must stay populated");

    for dt in [1, 5, 29] {
        assert!(
            resolve_bundle_for_exe(&mut dev, 202, core_auth, t0 + Duration::from_secs(dt), async |sys| {
                fetches += 1;
                Ok(if sys { system_server.clone() } else { user_server.clone() })
            })
            .await
            .is_err()
        );
    }
    assert_eq!(fetches, 2, "refresh cooldown must block repeated fetches during REFRESH_COOLDOWN");

    // 3. A DIFFERENT unlisted process within `REFRESH_COOLDOWN` must NOT clear cached apps or hit installation_proxy.
    assert!(
        resolve_bundle_for_exe(
            &mut dev,
            203,
            "/System/Library/CoreServices/OtherUI.app/OtherUI",
            t0 + Duration::from_secs(2),
            async |sys| {
                fetches += 1;
                Ok(if sys { system_server.clone() } else { user_server.clone() })
            }
        )
        .await
        .is_err()
    );
    assert_eq!(fetches, 2, "refresh cooldown must block repeated refresh storms across processes");
    assert_eq!(dev.cached_app_buckets(), 2);

    // 4. App installed via `iphone_install_app` calls `dev.invalidate_apps()` -> recognized immediately, ignoring cooldown.
    //    User-first lazy loading resolves `Fresh` from the User bucket alone without fetching System apps.
    user_server.push(app(
        "Fresh",
        "com.example.fresh",
        "Fresh",
        "/var/containers/Bundle/Application/2222/Fresh.app",
        false,
    ));
    dev.invalidate_apps();
    let fresh = resolve_bundle_for_exe(
        &mut dev,
        300,
        "/var/containers/Bundle/Application/2222/Fresh.app/Fresh",
        t0 + Duration::from_secs(3),
        async |sys| {
            fetches += 1;
            Ok(if sys { system_server.clone() } else { user_server.clone() })
        },
    )
    .await
    .expect("invalidate_apps must allow newly installed app to resolve immediately");
    assert_eq!(fresh, "com.example.fresh");
    assert_eq!(fetches, 3, "invalidate_apps + User app must fetch only User bucket (not System)");
    assert_eq!(dev.cached_app_buckets(), 1);

    // 5. App installed externally (without `invalidate_apps`) while refresh cooldown is active is picked up
    //    within at most `REFRESH_COOLDOWN` (30 s, never compounded by a second negative-cache TTL).
    let t1 = t0 + Duration::from_secs(10);
    // Trip the refresh cooldown at t1 via CoreAuthUI while User bucket is cached and System bucket is cold:
    // fetches fresh System (+1), refreshes ONLY stale User (+1), never double-fetches System!
    assert!(
        resolve_bundle_for_exe(&mut dev, 202, core_auth, t1, async |sys| {
            fetches += 1;
            Ok(if sys { system_server.clone() } else { user_server.clone() })
        })
        .await
        .is_err()
    );
    assert_eq!(fetches, 5, "partial-cache miss fetches cold System once and refreshes only stale User");
    assert_eq!(dev.cached_app_buckets(), 2);

    // External install happens at t1 + 5 s (not in cached apps yet; cooldown blocks immediate refresh).
    user_server.push(app(
        "External",
        "com.example.external",
        "External",
        "/var/containers/Bundle/Application/3333/External.app",
        false,
    ));
    let ext_exe = "/var/containers/Bundle/Application/3333/External.app/External";
    assert!(
        resolve_bundle_for_exe(&mut dev, 400, ext_exe, t1 + Duration::from_secs(5), async |sys| {
            fetches += 1;
            Ok(if sys { system_server.clone() } else { user_server.clone() })
        })
        .await
        .is_err()
    );
    assert_eq!(fetches, 5, "cooldown blocks clearing before REFRESH_COOLDOWN");

    // At exactly `t1 + REFRESH_COOLDOWN` (30 s after cooldown started, only 25 s after the miss at t1 + 5 s),
    // the cooldown has expired and the external User app resolves in 1 User fetch (without re-fetching System).
    let ext = resolve_bundle_for_exe(&mut dev, 400, ext_exe, t1 + AppsRefreshCooldown::REFRESH_COOLDOWN, async |sys| {
        fetches += 1;
        Ok(if sys { system_server.clone() } else { user_server.clone() })
    })
    .await
    .expect("externally installed app must resolve within at most REFRESH_COOLDOWN");
    assert_eq!(ext, "com.example.external");
    assert_eq!(fetches, 6, "expired cooldown refreshes User once and matches external User app without System fetch");

    // 6. Cold-start miss (empty app cache) must NOT double-fetch User + System in the same call.
    let mut cold = crate::core::PerDevice::default();
    let mut cold_fetches = 0usize;
    assert!(
        resolve_bundle_for_exe(&mut cold, 500, core_auth, t1, async |sys| {
            cold_fetches += 1;
            Ok(if sys { system_server.clone() } else { user_server.clone() })
        })
        .await
        .is_err()
    );
    assert_eq!(cold_fetches, 2, "cold cache fetch must not immediately clear and re-fetch in the same call");

    // 7. SpringBoard zero-RPC fast path (plain, `file://`, and `/private` forms) resolves and caches PID with 0 fetches.
    let mut sb_dev = crate::core::PerDevice::default();
    let mut sb_fetches = 0usize;
    for (idx, exe) in [
        ictl_device::apps::SPRINGBOARD_EXECUTABLE,
        "file:///System/Library/CoreServices/SpringBoard.app/SpringBoard",
        "/private/System/Library/CoreServices/SpringBoard.app/SpringBoard",
    ]
    .into_iter()
    .enumerate()
    {
        let pid = 600 + idx as i64;
        let b = resolve_bundle_for_exe(&mut sb_dev, pid, exe, t1, async |_| {
            sb_fetches += 1;
            Ok(Vec::new())
        })
        .await
        .unwrap();
        assert_eq!(b, "com.apple.springboard");
        assert_eq!(sb_dev.bundles.get(pid).map(String::as_str), Some("com.apple.springboard"));
    }
    assert_eq!(sb_fetches, 0, "SpringBoard must resolve with zero installation_proxy fetches");
}

/// A field for [`take_back`]: what it reads after each Backspace (the last one stays), and for how many reads after
/// a Backspace it still reads as before
struct FakeField {
    shown: Vec<Option<&'static str>>,
    lag: usize,
    backspaces: usize,
    reads_since: usize,
}

impl FakeField {
    fn new(shown: &[Option<&'static str>], lag: usize) -> Self {
        Self { shown: shown.to_vec(), lag, backspaces: 0, reads_since: 0 }
    }
}

impl TakeBackOps for FakeField {
    async fn field_text(&mut self) -> Option<String> {
        let at = if self.backspaces > 0 && self.reads_since < self.lag { self.backspaces - 1 } else { self.backspaces };
        self.reads_since += 1;
        let i = at.min(self.shown.len() - 1);
        self.shown[i].map(str::to_owned)
    }

    async fn backspace(&mut self) -> crate::error::Result<()> {
        self.backspaces += 1;
        self.reads_since = 0;
        Ok(())
    }

    async fn sleep(&mut self, _: Duration) {}
}

/// Keys that didn't read back as typed are taken back one Backspace at a time, following the field, never into what
/// it held before: a field slow to show a Backspace gets no second one meanwhile, an input method that composes
/// (marked letters with spaces, or several keys committed as fewer characters) is followed, and anything that doesn't
/// start with the old text, can't be read or doesn't show a Backspace stops it
#[tokio::test]
async fn typed_keys_are_taken_back_without_touching_the_old_text() {
    let run = |shown: &[Option<&'static str>], lag: usize, old: &'static str, keys: usize| {
        let mut f = FakeField::new(shown, lag);
        async move {
            let restored = take_back(old, keys, &mut f).await;
            (restored, f.backspaces)
        }
    };
    let plain = [Some("abxyz"), Some("abxy"), Some("abx"), Some("ab")];
    assert_eq!(run(&plain, 0, "ab", 3).await, (true, 3));
    // the field shows each Backspace two reads late: still exactly three
    assert_eq!(run(&plain, 2, "ab", 3).await, (true, 3));
    // pinyin, marked: «w i f i» after the old text, one letter (and its space) a Backspace
    let marked = [Some("abw i f i"), Some("abw i f"), Some("abw i"), Some("abw"), Some("ab")];
    assert_eq!(run(&marked, 0, "ab", 4).await, (true, 4));
    // seven keys committed as two characters: two Backspaces
    assert_eq!(run(&[Some("a你好"), Some("a你"), Some("a")], 0, "a", 7).await, (true, 2));
    // auto-correction changed the old text: nothing is deleted
    assert_eq!(run(&[Some("the cat")], 0, "teh", 4).await, (false, 0));
    // the field can't be read: nothing is deleted
    assert_eq!(run(&[None], 0, "ab", 3).await, (false, 0));
    // a Backspace that doesn't show: no second one
    assert_eq!(run(&[Some("abc")], 0, "a", 3).await, (false, 1));
    // never more Backspaces than keys sent
    assert_eq!(run(&[Some("xyz"), Some("xy"), Some("x"), Some("")], 0, "", 2).await, (false, 2));
    // a Backspace that took more than the typed text: stops there, the next would go into the old text
    assert_eq!(run(&[Some("abc"), Some("a")], 0, "ab", 3).await, (false, 1));
    // nothing arrived: nothing to take back
    assert_eq!(run(&[Some("ab")], 0, "ab", 3).await, (true, 0));
}

/// An app that selects the whole field on a validation failure must not have the original text deleted: a Backspace
/// goes out only while the live selection or caret deletes nothing but the keys just typed
#[tokio::test]
async fn a_selection_the_app_moved_over_the_old_text_refuses_the_take_back() {
    let fs = |t: &str, sel: Option<(usize, usize)>| Some(FieldState { text: t.into(), selected_range: sel });
    let before = FieldState { text: "abc".into(), selected_range: Some((3, 0)) };
    let kb_en = kb_keys("空格键", &["space"], Some("search"));

    // the app normalized the typed "x" to "X" and selected the whole field: Backspace would delete the original "abc"
    let mut all = FakeVerify::new(vec![fs("abcX", Some((0, 4)))], vec![fs("abc", Some((3, 0)))], kb_en.clone());
    assert_eq!(verify_typed_keys(&before, "x", 1, &kb_en, &mut all).await, KeyVerifyOutcome::Unrestored);
    assert_eq!(all.backspaces, 0, "a selection over the old text must not be deleted");

    // a caret inside the original text would delete one of its characters too
    let mut caret = FakeVerify::new(vec![fs("abcX", Some((1, 0)))], vec![fs("abc", Some((3, 0)))], kb_en.clone());
    assert_eq!(verify_typed_keys(&before, "x", 1, &kb_en, &mut caret).await, KeyVerifyOutcome::Unrestored);
    assert_eq!(caret.backspaces, 0, "a caret before the typed text must not delete the old text");

    // a selection of only the typed text (the app selected its new suffix) is safe to delete
    let mut suffix = FakeVerify::new(vec![fs("abcX", Some((3, 1)))], vec![fs("abc", Some((3, 0)))], kb_en.clone());
    assert_eq!(verify_typed_keys(&before, "x", 1, &kb_en, &mut suffix).await, KeyVerifyOutcome::FallbackPaste);
    assert_eq!(suffix.backspaces, 1);
}

fn kb_keys(space_label: &str, space_uils: &[&str], submit_label: Option<&str>) -> ictl_ax::KeyboardKeys {
    ictl_ax::KeyboardKeys {
        space: Some(ictl_ax::KeyboardKey {
            label: space_label.into(),
            user_input_labels: space_uils.iter().map(|s| (*s).to_owned()).collect(),
        }),
        submit: submit_label.map(|l| ictl_ax::KeyboardKey { label: l.into(), user_input_labels: Vec::new() }),
    }
}

#[test]
fn composing_keyboard_and_marked_text_are_detected() {
    // English (US) on a Chinese-locale phone: UI label is Chinese, userInputLabels is English
    let en_on_zh = kb_keys("空格键", &["space"], Some("search"));
    assert_eq!(keyboard_composes(&en_on_zh), None);
    assert!(!keyboard_has_marked_text(&en_on_zh, Some(&en_on_zh)));

    // German keyboard: Latin userInputLabels allowed
    let de = kb_keys("Leerzeichen", &["Leerzeichen"], Some("Suchen"));
    assert_eq!(keyboard_composes(&de), None);
    assert!(!keyboard_has_marked_text(&de, Some(&de)));

    // Simplified Pinyin, Traditional Chinese, Japanese, Korean: caught before sending any keys
    for (label, uil) in [
        ("空格键", "空格键"),
        ("空白鍵", "空白鍵"),
        ("空白", "空白"),
        ("スペース", "スペース"),
        ("스페이스", "스페이스"),
    ] {
        let kb = kb_keys(label, &[uil], Some("搜索"));
        assert!(keyboard_composes(&kb).is_some(), "expected composing for {uil:?}");
    }

    // Committed digits under Pinyin shift spacebar from 空格键 -> 空格, which is NOT marked text
    let py_empty = kb_keys("空格键", &["空格键"], Some("搜索"));
    let py_digits = kb_keys("空格", &["空格键"], Some("搜索"));
    assert!(!keyboard_has_marked_text(&py_digits, Some(&py_empty)));

    // Marked pinyin text switches spacebar to 选定 and Search to 确认
    let py_marked = kb_keys("选定", &["空格键"], Some("确认"));
    assert!(keyboard_composes(&py_marked).is_some());
    assert!(keyboard_has_marked_text(&py_marked, Some(&py_empty)));
    assert!(keyboard_has_marked_text(&py_marked, None));

    // English UI with marked composition
    let en_marked = kb_keys("next candidate", &["space"], Some("confirm"));
    assert!(keyboard_has_marked_text(&en_marked, Some(&en_on_zh)));

    // Unseen locale fallback: spacebar label switches away from spacebar word
    let unseen_marked = kb_keys("kandidat", &["space"], Some("return"));
    assert!(keyboard_has_marked_text(&unseen_marked, Some(&kb_keys("space", &["space"], Some("return")))));
}

struct FakeVerify {
    states: Vec<Option<FieldState>>,
    after_bs: Vec<Option<FieldState>>,
    kb: ictl_ax::KeyboardKeys,
    polls: usize,
    backspaces: usize,
    now: Instant,
}

impl FakeVerify {
    fn new(states: Vec<Option<FieldState>>, after_bs: Vec<Option<FieldState>>, kb: ictl_ax::KeyboardKeys) -> Self {
        Self { states, after_bs, kb, polls: 0, backspaces: 0, now: Instant::now() }
    }
}

impl TakeBackOps for FakeVerify {
    async fn field_text(&mut self) -> Option<String> {
        TakeBackOps::field_state(self).await.map(|s| s.text)
    }

    async fn field_state(&mut self) -> Option<FieldState> {
        if self.backspaces > 0 {
            let idx = (self.backspaces - 1).min(self.after_bs.len().saturating_sub(1));
            return self.after_bs.get(idx).cloned().flatten();
        }
        let idx = self.polls.min(self.states.len().saturating_sub(1));
        self.polls += 1;
        self.states.get(idx).cloned().flatten()
    }

    async fn backspace(&mut self) -> crate::error::Result<()> {
        self.backspaces += 1;
        Ok(())
    }

    async fn sleep(&mut self, d: Duration) {
        self.now += d;
    }
}

impl KeyVerifyOps for FakeVerify {
    async fn keyboard_keys(&mut self) -> ictl_ax::KeyboardKeys {
        self.kb.clone()
    }

    fn now(&self) -> Instant {
        self.now
    }
}

/// Regression for #398 review: when Simplified Pinyin reads back `"wifi"` without spaces while the letters are still
/// underlined marked text (spacebar `"选定"` / Search `"确认"`), read-back must NOT accept it as typed; it takes the
/// keys back and falls back to paste (and `verify_replaced_keys` rejects it too).
#[tokio::test]
async fn marked_text_matching_typed_letters_is_rejected_and_taken_back() {
    let fs = |t: &str, sel: Option<(usize, usize)>| Some(FieldState { text: t.into(), selected_range: sel });
    let empty = FieldState { text: String::new(), selected_range: Some((0, 0)) };
    let kb_before = kb_keys("空格键", &["space"], Some("搜索"));
    let kb_marked = kb_keys("选定", &["空格键"], Some("确认"));

    let mut ops = FakeVerify::new(
        vec![fs("wifi", Some((4, 0)))],
        vec![fs("wif", None), fs("wi", None), fs("w", None), fs("", Some((0, 0)))],
        kb_marked.clone(),
    );
    let outcome = verify_typed_keys(&empty, "wifi", 4, &kb_before, &mut ops).await;
    assert_eq!(outcome, KeyVerifyOutcome::FallbackPaste);
    assert_eq!(ops.backspaces, 4);

    // Replace path also rejects marked text that happens to read back identically
    let mut rops = FakeVerify::new(vec![fs("abc", Some((3, 0)))], vec![], kb_marked);
    assert!(!verify_replaced_keys("abc", &kb_before, &mut rops).await);

    // Committed text on English US keyboard passes immediately with zero backspaces
    let kb_en = kb_keys("空格键", &["space"], Some("search"));
    let mut ok_ops = FakeVerify::new(vec![fs("wifi", Some((4, 0)))], vec![], kb_en.clone());
    assert_eq!(verify_typed_keys(&empty, "wifi", 4, &kb_en, &mut ok_ops).await, KeyVerifyOutcome::Verified);
    assert_eq!(ok_ops.backspaces, 0);
}

#[tokio::test]
async fn typing_over_selected_text_verifies_the_replacement() {
    let fs = |t: &str, sel: Option<(usize, usize)>| FieldState { text: t.into(), selected_range: sel };
    let kb_en = kb_keys("空格键", &["space"], Some("search"));

    // Spotlight keeping "hello" selected, typing "wifi" -> field reads "wifi"
    let before_hello = fs("hello", Some((0, 5)));
    assert_eq!(expected_for_selection(&before_hello, "wifi").as_deref(), Some("wifi"));
    assert!(keys_match(&before_hello, &fs("wifi", Some((4, 0))), "wifi"));

    // Spotlight keeping "wifi" selected, typing "wifi" again -> waits until selection collapses from (0,4) to (4,0)
    let before_wifi = fs("wifi", Some((0, 4)));
    assert!(!keys_match(&before_wifi, &fs("wifi", Some((0, 4))), "wifi"));
    assert!(keys_match(&before_wifi, &fs("wifi", Some((4, 0))), "wifi"));
    let mut same_ops =
        FakeVerify::new(vec![Some(fs("wifi", Some((0, 4)))), Some(fs("wifi", Some((4, 0))))], vec![], kb_en.clone());
    assert_eq!(verify_typed_keys(&before_wifi, "wifi", 4, &kb_en, &mut same_ops).await, KeyVerifyOutcome::Verified);

    // UTF-16 surrogate pair before selection: "😀hello" -> "😀" is 2 UTF-16 code units, "hello" is (2, 5)
    let before_emoji = fs("😀hello", Some((2, 5)));
    assert_eq!(expected_for_selection(&before_emoji, "wifi").as_deref(), Some("😀wifi"));

    // Selection overwritten by wrong keys -> Unrestored without blind Backspaces
    let mut wrong_ops = FakeVerify::new(vec![Some(fs("w i f i", Some((7, 0))))], vec![], kb_en.clone());
    assert_eq!(verify_typed_keys(&before_hello, "wifi", 4, &kb_en, &mut wrong_ops).await, KeyVerifyOutcome::Unrestored);
    assert_eq!(wrong_ops.backspaces, 0);

    // Selection untouched (no keys landed) -> safe FallbackPaste
    let mut untouched_ops = FakeVerify::new(vec![Some(before_hello.clone())], vec![], kb_en.clone());
    assert_eq!(
        verify_typed_keys(&before_hello, "wifi", 4, &kb_en, &mut untouched_ops).await,
        KeyVerifyOutcome::FallbackPaste
    );
    assert_eq!(untouched_ops.backspaces, 0);
}

#[tokio::test]
async fn key_misses_are_per_device_and_errors_after_keys_sent_never_claim_not_sent() {
    let d1 = crate::core::tests::test_daemon("key-misses-a");
    let d2 = crate::core::tests::test_daemon("key-misses-b");
    {
        let mut g1 = d1.inner.lock().await;
        for _ in 0..KEY_MISSES_MAX {
            record_key_miss(&mut g1);
        }
        assert_eq!(g1.dev.key_misses, KEY_MISSES_MAX);
    }
    {
        let g2 = d2.inner.lock().await;
        assert_eq!(g2.dev.key_misses, 0, "misses on one device must not affect another");
    }

    let upgraded = error_after_keys_sent(Error::preflight("ax snapshot failed"));
    match upgraded {
        Error::Action { delivery, .. } => assert_eq!(delivery, Delivery::Sent),
        other => panic!("expected Action error, got {other:?}"),
    }
    let unknown = error_after_keys_sent(Error::action(Delivery::Unknown, FailureStage::Send, "hid dropped"));
    match unknown {
        Error::Action { delivery, .. } => assert_eq!(delivery, Delivery::Unknown),
        other => panic!("expected Action error, got {other:?}"),
    }
}

/// The passcode keypad on a foldable iPhone's lock screen (iPhone19,4 inner display, 669x951 points upright, iOS
/// 27.2.1), as the accessibility service gives it: SpringBoard's elements in the panel's portrait points, the
/// application element in screen points. `keys` are the centres of 0..9; held sideways on 2026-12-14 the daemon
/// logged [`SIDEWAYS_KEYS`]
fn iphone_keypad(screen: ScreenSize, keys: [(f64, f64); 10]) -> elements::Source {
    let spring = |label: String, xc_type: i64, frame: (f64, f64, f64, f64)| ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: 36, id: 1, is_app: false }),
        parent: Some(0),
        depth: 1,
        label,
        frame: Some(frame),
        xc_type,
        is_element: true,
        enabled: true,
        visible: true,
        ..Default::default()
    };
    let app = ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: 36, id: 0, is_app: true }),
        frame: Some((0.0, 0.0, screen.width, screen.height)),
        xc_type: 2,
        is_element: true,
        visible: true,
        ..Default::default()
    };
    let mut els = vec![app];
    // Key (xc_type 20), 80 points square round its centre
    els.extend(keys.iter().enumerate().map(|(d, c)| spring(d.to_string(), 20, (c.0 - 40.0, c.1 - 40.0, 80.0, 80.0))));
    ictl_ax::node::to_node(&els, &[], screen.width, screen.height, &std::collections::HashSet::new(), true)
}

/// Key centres 0..9 of the sideways foldable's lock screen keypad, as the daemon logged them (panel portrait points)
const SIDEWAYS_KEYS: [(f64, f64); 10] = [
    (526.0, 476.0),
    (238.0, 578.0),
    (238.0, 476.0),
    (238.0, 374.0),
    (334.0, 578.0),
    (334.0, 476.0),
    (334.0, 374.0),
    (430.0, 578.0),
    (430.0, 476.0),
    (430.0, 374.0),
];
const FOLDABLE_PANEL: ScreenSize = ScreenSize { width: 669.0, height: 951.0 };

/// Held sideways either way, the lock screen keypad is turned to the screen and is a phone keypad there, and every
/// key's tap goes back to the key that has its digit: the place the phone gave for it. Top edge to the right is the
/// read the daemon logged ([`SIDEWAYS_KEYS`])
#[test]
fn a_sideways_iphone_lock_screen_keypad_is_turned_to_the_screen() {
    // the keypad as the screen shows it, held sideways (951x669)
    let on_screen: [(i64, i64); 10] = [
        (475, 526),
        (373, 238),
        (475, 238),
        (577, 238),
        (373, 334),
        (475, 334),
        (577, 334),
        (373, 430),
        (475, 430),
        (577, 430),
    ];
    for rot in [Rotation::TopToRight, Rotation::TopToLeft] {
        let panel: [(f64, f64); 10] =
            std::array::from_fn(|d| rot.to_portrait((on_screen[d].0 as f64, on_screen[d].1 as f64), FOLDABLE_PANEL));
        if rot == Rotation::TopToRight {
            assert_eq!(panel, SIDEWAYS_KEYS, "the logged read is this keypad with the top edge to the right");
        }
        for size in [FOLDABLE_PANEL, rot.orient(FOLDABLE_PANEL)] {
            let mut src = iphone_keypad(size, panel);
            let screen = lock_screen_on_screen(&mut src, size, rot, false, true);
            assert_eq!((screen.width, screen.height), (951.0, 669.0), "{rot:?}: the app element's size either way");
            let pad = elements::keypad(&Tree::of(&src, screen).elements).expect("a phone keypad on the screen");
            assert_eq!(pad, on_screen, "{rot:?}");
            for (d, at) in pad.iter().enumerate() {
                let back = rot.to_portrait((at.0 as f64, at.1 as f64), FOLDABLE_PANEL);
                let want = panel[d];
                assert!((back.0 - want.0).abs() <= 1.0 && (back.1 - want.1).abs() <= 1.0, "{rot:?} {d}: {back:?}");
            }
        }
    }
}

/// Turned the wrong way, or not turned, the same keypad is no phone keypad: no key is pressed
#[test]
fn a_sideways_keypad_turned_wrongly_is_refused() {
    let screen = Rotation::TopToRight.orient(FOLDABLE_PANEL);
    for rot in [Rotation::TopToLeft, Rotation::UpsideDown] {
        let mut src = iphone_keypad(screen, SIDEWAYS_KEYS);
        let s = lock_screen_on_screen(&mut src, screen, rot, false, true);
        assert!(elements::keypad(&Tree::of(&src, s).elements).is_none(), "{rot:?}");
    }
    let src = iphone_keypad(screen, SIDEWAYS_KEYS);
    assert!(elements::keypad(&Tree::of(&src, screen).elements).is_none(), "unturned");
}

/// A keypad in no known layout (here 0 before 1 2 3, where no key is on a phone keypad) is refused turned or not
#[test]
fn an_unknown_keypad_layout_is_refused() {
    let mut keys = SIDEWAYS_KEYS;
    keys[0] = (142.0, 476.0);
    let mut src = iphone_keypad(FOLDABLE_PANEL, keys);
    let s = lock_screen_on_screen(&mut src, FOLDABLE_PANEL, Rotation::TopToRight, false, true);
    assert!(elements::keypad(&Tree::of(&src, s).elements).is_none());
}

/// Upright, on an iPad (turned in `ax_render` already), or with an app in front (screen points), the read is left
/// as it is
#[test]
fn only_an_iphone_springboard_turned_sideways_is_turned_here() {
    let upright: [(f64, f64); 10] = std::array::from_fn(|d| {
        // inside 669 points both ways, so no key is off either screen
        if d == 0 {
            (334.0, 556.0)
        } else {
            (((d - 1) % 3) as f64 * 96.0 + 238.0, ((d - 1) / 3) as f64 * 102.0 + 250.0)
        }
    });
    let cases = [
        (FOLDABLE_PANEL, Rotation::Portrait, false, true),
        (Rotation::TopToRight.orient(FOLDABLE_PANEL), Rotation::TopToRight, true, true),
        (Rotation::TopToRight.orient(FOLDABLE_PANEL), Rotation::TopToRight, false, false),
    ];
    for (size, rot, ipad, springboard) in cases {
        let mut src = iphone_keypad(size, upright);
        let s = lock_screen_on_screen(&mut src, size, rot, ipad, springboard);
        assert_eq!((s.width, s.height), (size.width, size.height));
        let pad = elements::keypad(&Tree::of(&src, s).elements).expect("left as a phone keypad");
        assert_eq!(pad[0], (334, 556), "{rot:?} ipad {ipad} springboard {springboard}");
    }
}

/// A tap goes by the rotation the keypad was read in; once the screen has turned (or can't be read) none goes out
#[test]
fn a_tap_goes_by_the_rotation_the_keypad_was_read_in() {
    use Rotation::*;
    let pinned = |r| {
        let mut p = RotationPin::default();
        p.keys_read(r);
        p
    };
    assert_eq!(pinned(Some(TopToRight)).for_tap(Some(TopToRight)), Ok(Some(TopToRight)));
    assert_eq!(pinned(Some(Portrait)).for_tap(Some(Portrait)), Ok(Some(Portrait)));
    assert!(pinned(Some(TopToRight)).for_tap(Some(Portrait)).is_err());
    assert!(pinned(Some(Portrait)).for_tap(Some(TopToLeft)).is_err());
    assert!(pinned(Some(TopToRight)).for_tap(None).is_err());
    // unturned read (rotation unreadable at read time): only Portrait matches the unturned coordinates; non-Portrait
    // or still-unreadable rotation is refused so portrait points are never transformed as landscape
    assert_eq!(pinned(None).for_tap(Some(Portrait)), Ok(Some(Portrait)));
    assert!(pinned(None).for_tap(Some(TopToLeft)).is_err());
    assert!(pinned(None).for_tap(Some(TopToRight)).is_err());
    assert!(pinned(None).for_tap(Some(UpsideDown)).is_err());
    assert!(pinned(None).for_tap(None).is_err());
    // no keypad read yet (Unset): passes through whatever rotation is measured
    assert_eq!(RotationPin::default().for_tap(Some(TopToLeft)), Ok(Some(TopToLeft)));
    assert_eq!(RotationPin::default().for_tap(None), Ok(None));
}

/// Unlocking: keypad read sideways, digit 1 tapped, phone turned upright, the field read (in portrait), digit 2: the
/// pin still says sideways, so digit 2's sideways point isn't sent as a portrait one (it could hit another key)
#[test]
fn a_turn_between_two_digits_stops_the_next_tap() {
    let mut pin = RotationPin::default();
    pin.keys_read(Some(Rotation::TopToRight));
    assert!(pin.for_tap(Some(Rotation::TopToRight)).is_ok(), "digit 1");
    // the passcode field read between the digits doesn't pin (NativeScreen::passcode_field uses read_turned, which
    // has no access to the pin; only read_keys sets it)
    assert!(pin.for_tap(Some(Rotation::Portrait)).is_err(), "digit 2 after the turn");
    // turned back as it was read: the keys are where the read had them again
    assert_eq!(pin.for_tap(Some(Rotation::TopToRight)), Ok(Some(Rotation::TopToRight)));
}

/// A foldable unfolded with SpringBoard in front (Home Screen, a system prompt): SpringBoard's application element
/// kept the cover display's frame, 466x678, while the inner display (669x951) was lit, so the read's screen and the
/// size touches were mapped with were the cover's and taps missed (iPhone19,4, iOS 27.3, #392). A frame that is
/// another display's size is replaced, by the display in use turned like the frame; a frame of another shape (a
/// floating window) gives no size; a frame of the display's shape is kept
#[test]
fn a_foldable_read_takes_the_size_of_the_display_in_use() {
    let size = |w, h| ScreenSize { width: w, height: h };
    let (cover, inner) = (size(466.0, 678.0), size(669.0, 951.0));
    let both = [cover, inner];
    let unfolded = |root| read_screen_size(Some(root), Some(inner), &both);
    assert_eq!(unfolded(cover), Some(inner), "SpringBoard with the cover's frame");
    assert_eq!(unfolded(size(678.0, 466.0)), Some(size(951.0, 669.0)), "turned");
    assert_eq!(unfolded(inner), Some(inner), "an app in front");
    assert_eq!(unfolded(size(951.0, 669.0)), Some(size(951.0, 669.0)));
    // a frame of the display's shape that is no display's size (a zoomed display) is kept
    assert_eq!(unfolded(size(600.0, 853.0)), Some(size(600.0, 853.0)));
    assert_eq!(unfolded(size(853.0, 600.0)), Some(size(853.0, 600.0)), "zoomed, turned");
    // a window of another shape is no screen: the caller keeps the size recorded before. Spotlight ("Siri AI")
    // floats at 550.67x351.67 over the inner display held sideways, its keyboard's keys below y = 352
    assert_eq!(unfolded(size(550.666_666_666_666_6, 351.666_666_666_666_7)), None, "Spotlight's window");
    assert_eq!(unfolded(size(600.0, 900.0)), None, "a window not filling the screen");
    // just inside and just outside the shape margin (2%) of the inner display's 951/669
    assert_eq!(unfolded(size(669.0, 951.0 * 1.019)), Some(size(669.0, 951.0 * 1.019)));
    assert_eq!(unfolded(size(669.0, 951.0 * 1.021)), None);
    // folded, a floating window over the cover display
    assert_eq!(read_screen_size(Some(size(551.0, 352.0)), Some(cover), &both), None, "folded, floating");
    // folded: the inner frame left by an app would be replaced by the cover's
    assert_eq!(read_screen_size(Some(inner), Some(cover), &both), Some(cover));
    // one display (no display chosen, no sizes): the frame, as before
    assert_eq!(read_screen_size(Some(size(430.0, 932.0)), None, &[]), Some(size(430.0, 932.0)));
    assert_eq!(read_screen_size(Some(size(932.0, 430.0)), None, &[]), Some(size(932.0, 430.0)));
    // no usable frame: the caller falls back to the size recorded for the phone
    assert_eq!(read_screen_size(None, Some(inner), &both), None);
    assert_eq!(read_screen_size(Some(size(0.0, 0.0)), Some(inner), &both), None);
}

/// After a fold or unfold the display in use is recorded at once, so the first screenshot and touch use its size; a
/// recorded size that is no display's (a frame the read kept) is left alone, or the two would overwrite each other
#[test]
fn a_fold_records_the_new_display_size_once() {
    let size = |w, h| ScreenSize { width: w, height: h };
    let (cover, inner) = (size(466.0, 678.0), size(669.0, 951.0));
    let both = [cover, inner];
    assert_eq!(display_size_to_record(Some(cover), inner, &both), Some(inner), "unfolded");
    assert_eq!(display_size_to_record(Some(size(951.0, 669.0)), cover, &both), Some(cover), "folded, recorded turned");
    assert_eq!(display_size_to_record(Some(inner), inner, &both), None, "already recorded");
    assert_eq!(display_size_to_record(None, inner, &both), Some(inner), "nothing recorded yet");
    assert_eq!(display_size_to_record(Some(size(600.0, 900.0)), inner, &both), None, "a size the read kept");
}

/// On a foldable's inner display (the largest of several displays), SpringBoard gives its elements in the panel's
/// upright points, as an iPad does: `ax_render` turns them there too, reads SpringBoard's rotation from the phone
/// while SpringBoard or a floating window is in front, and turns the screen size with them. Measured on iPhone19,4,
/// iOS 27.3, unfolded: the home screen's Phone icon at (284,48) in the panel's points lands at (903,284) held top to
/// the right and (221,884) held upside down
#[test]
fn a_foldable_inner_display_turns_springboard_like_an_ipad() {
    let size = |w, h| ScreenSize { width: w, height: h };
    let (cover, inner) = (size(466.0, 678.0), size(669.0, 951.0));
    let both = [cover, inner];
    assert!(turns_like_an_ipad(Some(inner), &both), "unfolded");
    assert!(!turns_like_an_ipad(Some(cover), &both), "folded: the cover gives screen points");
    assert!(!turns_like_an_ipad(Some(inner), &[inner]), "one display");
    assert!(!turns_like_an_ipad(None, &both), "no display known");

    // which reads turn SpringBoard, and how they find its rotation
    assert!(turns_springboard(false, true, true, false), "inner display, home screen");
    assert!(turns_springboard(false, true, false, true), "inner display, SpringBoard over an app");
    assert!(!turns_springboard(false, true, false, false), "inner display, an app alone: screen points");
    assert!(!turns_springboard(false, false, true, true), "cover display or one display");
    assert!(turns_springboard(true, false, true, false), "iPad as before");
    assert_eq!(rotation_check(true, true, Some(false)), None, "inner home screen: read from the phone");
    assert_eq!(rotation_check(true, false, None), None, "inner floating window with overlay: read from the phone");
    assert_eq!(rotation_check(true, false, Some(true)), Some(Some(true)), "over a full-screen app: its frame confirms");
    assert_eq!(rotation_check(false, true, Some(true)), Some(Some(true)), "iPad as before");

    // the read's size is the inner display upright (the cover's frame replaced): turned with SpringBoard
    assert_eq!(springboard_screen(inner, Some(Rotation::TopToRight), true), size(951.0, 669.0));
    assert_eq!(springboard_screen(inner, Some(Rotation::UpsideDown), true), inner);
    assert_eq!(springboard_screen(inner, None, true), inner, "rotation not known");
    let ipad = size(1133.0, 744.0);
    assert_eq!(springboard_screen(ipad, Some(Rotation::TopToRight), false), ipad, "an iPad's frame is turned already");

    let centre = |r: ictl_ui::Rect| (r.x + r.w / 2.0, r.y + r.h / 2.0);
    let phone = |x, y| ictl_ui::Rect { x, y, w: 64.0, h: 64.0 };
    let landscape = springboard_screen(inner, Some(Rotation::TopToRight), true);
    assert_eq!(centre(Rotation::TopToRight.screen_rect(phone(252.0, 16.0), landscape)), (903.0, 284.0));
    let upside_down = springboard_screen(inner, Some(Rotation::UpsideDown), true);
    assert_eq!(centre(Rotation::UpsideDown.screen_rect(phone(416.0, 35.0), upside_down)), (221.0, 884.0));
}

/// Regression for #405 review items:
/// 1) A landscape-shaped floating window (Spotlight "Siri AI", 551x352) over a portrait foldable inner display with a
///    SpringBoard overlay ("Allow Paste") must NOT confirm a stale landscape `last_rotation`; `ax_render` filters the
///    floating frame first, reads live `Portrait` rotation, keeps portrait screen size 669x951, and leaves the portrait
///    overlay unrotated.
/// 2) Unlock (`SpringBoardRotation::Measured`) on the inner display makes zero duplicate `native_rotation` calls inside
///    `ax_render_with_rotation`, turns SpringBoard once, and `turned_in_render == true` skips a second turn.
#[tokio::test]
async fn foldable_inner_floating_window_with_overlay_reads_live_rotation_and_skips_double_turn_on_unlock() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let d = crate::core::tests::test_daemon("foldable-inner-render");
    let rotation_calls = Arc::new(AtomicUsize::new(0));
    let live_rot = Arc::new(std::sync::Mutex::new(Some(Rotation::Portrait)));
    {
        let calls = rotation_calls.clone();
        let rot = live_rot.clone();
        *d.test_interface_rotation.lock().unwrap() = Some(Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            *rot.lock().unwrap()
        }));
    }

    let ep = ictl_device::Endpoint {
        udid: "TEST-FOLDABLE-INNER".into(),
        device_id: 12,
        link: ictl_device::Link::Usb,
        network_address: None,
    };
    let cover_size = ScreenSize { width: 466.0, height: 678.0 };
    let inner_size = ScreenSize { width: 669.0, height: 951.0 };
    let displays = [
        ictl_device::display::DeviceDisplay {
            id: 1,
            unique_id: "987-654-321".into(),
            active: false,
            primary: true,
            name: Some("Cover".into()),
            integrated: Some(true),
            points: Some(cover_size),
        },
        ictl_device::display::DeviceDisplay {
            id: 2,
            unique_id: "123-456-789".into(),
            active: true,
            primary: false,
            name: Some("Inner".into()),
            integrated: Some(true),
            points: Some(inner_size),
        },
    ];

    let (mut tunnel, _peer) = ictl_device::Tunnel::for_test_duplex();
    tunnel.seed_displays_for_test(&displays);

    let mut g = d.inner.lock().await;
    g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
    g.conn.info = Some(ictl_device::DeviceInfo {
        udid: ep.udid.clone(),
        name: "Foldable".into(),
        product_type: "iPhone19,4".into(),
        product_version: "27.3".into(),
    });
    g.conn.state = crate::machine::DeviceState::Ready;
    g.persisted.record_screen(&ep.udid, inner_size);
    g.session.tunnel = Some(tunnel);

    // 1) Stale landscape rotation (< 1 s ago) while inner display is now Portrait with a landscape-shaped floating
    //    window (551x352) and an "Allow Paste" SpringBoard overlay: must read live Portrait and NOT rotate the overlay.
    d.observe_rotation(&mut g, Rotation::TopToRight, crate::core::RotationSource::SpringBoard).await;
    let floating = ictl_device::ax::AxScreen {
        app: vec![ictl_ax::Element {
            xc_type: 2,
            frame: Some((0.0, 0.0, 551.0, 352.0)),
            visible: true,
            enabled: true,
            ..Default::default()
        }],
        app_complete: true,
        app_cutoff: None,
        overlays: vec![ictl_ax::Element {
            xc_type: 9,
            label: "Allow Paste".into(),
            frame: Some((200.0, 400.0, 120.0, 44.0)),
            visible: true,
            enabled: true,
            ..Default::default()
        }],
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 500,
        springboard_front: false,
        at: Instant::now(),
    };
    let (src, size, _) = d.ax_render(&mut g, &floating).await.unwrap();
    assert_eq!(rotation_calls.load(Ordering::SeqCst), 1, "floating window must trigger live rotation check");
    assert_eq!(size, inner_size, "portrait inner display size restored from live Portrait rotation");
    let allow = src.nodes().find(|n| n.label == "Allow Paste").expect("overlay present");
    assert_eq!(
        (allow.frame.x, allow.frame.y, allow.frame.w, allow.frame.h),
        (200.0, 400.0, 120.0, 44.0),
        "portrait overlay must not be rotated as landscape"
    );

    // 2) Unlock path passes SpringBoardRotation::Measured(Some(TopToRight)): zero duplicate rotation calls in
    //    ax_render_with_rotation, SpringBoard element is turned once to (903, 284), and turned_in_render skips a 2nd turn.
    let home = ictl_device::ax::AxScreen {
        app: vec![
            ictl_ax::Element {
                xc_type: 2,
                frame: Some((0.0, 0.0, cover_size.width, cover_size.height)),
                visible: true,
                enabled: true,
                ..Default::default()
            },
            ictl_ax::Element {
                parent: Some(0),
                depth: 1,
                xc_type: 44,
                label: "Phone".into(),
                frame: Some((252.0, 16.0, 64.0, 64.0)),
                visible: true,
                enabled: true,
                ..Default::default()
            },
        ],
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 100,
        springboard_front: true,
        at: Instant::now(),
    };
    let (mut src, size, _) = d
        .ax_render_with_rotation(&mut g, &home, SpringBoardRotation::Measured(Some(Rotation::TopToRight)))
        .await
        .unwrap();
    assert_eq!(rotation_calls.load(Ordering::SeqCst), 1, "Measured rotation must not query lockdown again");
    assert_eq!(size, ScreenSize { width: 951.0, height: 669.0 });
    let turned_in_render = g
        .session
        .tunnel
        .as_ref()
        .is_some_and(|t| turns_like_an_ipad(t.current_display().and_then(|d| d.points), t.display_sizes()));
    assert!(turned_in_render);
    let final_size = lock_screen_on_screen(&mut src, size, Rotation::TopToRight, turned_in_render, true);
    assert_eq!(final_size, ScreenSize { width: 951.0, height: 669.0 });
    let phone = src.nodes().find(|n| n.label == "Phone").expect("Phone icon present");
    assert_eq!((phone.frame.x + phone.frame.w / 2.0, phone.frame.y + phone.frame.h / 2.0), (903.0, 284.0));
}

/// `#468` gap (a): `alert_check_result` (`native_alert_report`'s completeness predicate) sets `complete = true`
/// ONLY when both `screen.overlays_complete` and `!tree.incomplete` hold.
#[test]
fn alert_check_result_requires_complete_overlays_and_complete_tree() {
    let make_screen = |overlays_complete: bool| ictl_device::ax::AxScreen {
        app: Vec::new(),
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete,
        overlays_cutoff: (!overlays_complete).then_some(ictl_ax::WalkCutoff::Unreadable),
        app_pid: 99,
        springboard_front: false,
        at: Instant::now(),
    };
    let make_tree = |incomplete: bool, alert_label: Option<&str>| {
        let xml = match alert_label {
            Some(lbl) => format!(
                r#"<XCUIElementTypeApplication x="0" y="0" width="430" height="932"><XCUIElementTypeAlert label="{lbl}" x="40" y="300" width="350" height="200"/></XCUIElementTypeApplication>"#
            ),
            None => r#"<XCUIElementTypeApplication x="0" y="0" width="430" height="932"/>"#.to_owned(),
        };
        let src = elements::Source::from_xml(&xml);
        let mut tree = Tree::of(&src, ScreenSize { width: 430.0, height: 932.0 });
        tree.incomplete = incomplete;
        tree
    };

    for (overlays_complete, tree_incomplete, expect_complete) in
        [(true, false, true), (false, false, false), (true, true, false), (false, true, false)]
    {
        let res = alert_check_result(&make_screen(overlays_complete), &make_tree(tree_incomplete, None));
        assert_eq!(
            res.complete, expect_complete,
            "overlays_complete={overlays_complete}, tree.incomplete={tree_incomplete} -> {res:?}"
        );
        assert_eq!(res.alert, None);
        assert!(res.text.is_empty());
    }

    // Non-empty alert label populates `alert` and `text`; empty alert label is treated as no alert.
    let with_alert = alert_check_result(&make_screen(true), &make_tree(false, Some("Allow Tracking?")));
    assert!(with_alert.complete);
    assert_eq!(with_alert.alert.as_deref(), Some("Allow Tracking?"));
    assert!(with_alert.text.contains("Allow Tracking?"), "{:?}", with_alert.text);

    let empty_alert = alert_check_result(&make_screen(true), &make_tree(false, Some("")));
    assert!(empty_alert.complete);
    assert_eq!(empty_alert.alert, None);
    assert!(empty_alert.text.is_empty());
}

/// P1-3 #5: `run_paste_prompt` on the same non-SpringBoard app skips cloning/rendering the full `before.app` tree,
/// keeping only the root element for screen framing while still detecting the "Allow Paste" overlay button.
#[tokio::test]
async fn paste_prompt_skips_cloning_non_springboard_app_children() {
    use ictl_device::ax::AxOverlays;
    use std::collections::HashSet;

    let mut before_app = vec![ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid: 99, id: 1, is_app: true }),
        label: "Notes".into(),
        xc_type: 2, // Application
        frame: Some((0.0, 0.0, 430.0, 932.0)),
        enabled: true,
        visible: true,
        ..Default::default()
    }];
    for i in 0..200u64 {
        before_app.push(ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 99, id: i + 10, is_app: false }),
            parent: Some(0),
            label: format!("Row {i}"),
            xc_type: 48, // StaticText
            frame: Some((0.0, (i as f64) * 20.0, 430.0, 20.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        });
    }
    let before = ictl_device::ax::AxScreen {
        app: before_app,
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 99,
        springboard_front: false,
        at: Instant::now(),
    };

    let overlay_prompt = vec![
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 20, id: 10, is_app: false }),
            label: "“Notes” would like to paste from “dtpasteboardd”".into(),
            xc_type: 48, // StaticText
            frame: Some((60.0, 380.0, 310.0, 40.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 20, id: 11, is_app: false }),
            label: "Allow Paste".into(),
            xc_type: 9, // Button
            frame: Some((60.0, 450.0, 140.0, 44.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
        ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 20, id: 12, is_app: false }),
            label: "Don't Allow Paste".into(),
            xc_type: 9, // Button
            frame: Some((230.0, 450.0, 140.0, 44.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        },
    ];

    struct RecordingPromptOps {
        overlays: Option<AxOverlays>,
        rendered_app_len: Option<usize>,
        rendered_root_frame: Option<(f64, f64, f64, f64)>,
    }

    impl PastePromptOps for &mut RecordingPromptOps {
        async fn frontmost_pid(&mut self) -> std::result::Result<i64, AxRetryErr> {
            Ok(99)
        }

        async fn snapshot_app_with_overlays(&mut self) -> std::result::Result<ictl_device::ax::AxScreen, AxRetryErr> {
            unreachable!("same PID takes overlay path")
        }

        async fn fetch_overlays(&mut self, _app_pid: i64) -> Option<AxOverlays> {
            self.overlays.take()
        }

        async fn snapshot_tree(&mut self, s: &ictl_device::ax::AxScreen) -> Option<Tree> {
            self.rendered_app_len = Some(s.app.len());
            self.rendered_root_frame = s.app.first().and_then(|e| e.frame);
            let src = ictl_ax::node::to_node(&s.app, &s.overlays, 430.0, 932.0, &HashSet::new(), s.springboard_front);
            Some(Tree::of(&src, ScreenSize { width: 430.0, height: 932.0 }))
        }
    }

    let mut ops = RecordingPromptOps {
        overlays: Some(AxOverlays { elements: overlay_prompt, cutoff: None, springboard_pid: Some(20) }),
        rendered_app_len: None,
        rendered_root_frame: None,
    };
    let check = run_paste_prompt(&before, &mut ops).await.unwrap();
    assert_eq!(ops.rendered_app_len, Some(1), "must keep only the root element instead of cloning 200+ app children");
    assert_eq!(ops.rendered_root_frame, Some((0.0, 0.0, 430.0, 932.0)), "must preserve root frame for screen sizing");
    assert_eq!(check.allow, Some((130.0, 472.0)));
    assert!(check.checked && check.overlays_complete);
}

/// P1-3 #5: `run_native_paste` sleeps the full remaining `PROMPT_SHOWN` (800 ms) in one wait instead of 5-6 redundant
/// 150 ms polls, re-reads the prompt after waking before tapping (picking up moved coordinates or skipping a dismissed
/// prompt), and clamps the wait to `deadline` when the prompt appears late.
#[tokio::test]
async fn native_paste_sleeps_prompt_shown_once_and_rereads_before_tapping() {
    let field_obj = ictl_ax::ObjectRef { pid: 99, id: 7, is_app: false };
    let make_field_screen = move |value: &str| ictl_device::ax::AxScreen {
        app: vec![ictl_ax::Element {
            object: Some(field_obj),
            xc_type: 45, // SearchField
            value: value.into(),
            focused: true,
            enabled: true,
            visible: true,
            ..Default::default()
        }],
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 99,
        springboard_front: false,
        at: Instant::now(),
    };

    struct FakePasteOps {
        base: Instant,
        elapsed: Duration,
        sleeps: Vec<Duration>,
        prompt_calls: usize,
        taps: Vec<(f64, f64)>,
        prompt_fn: Box<dyn FnMut(Duration, usize) -> PastePromptCheck>,
        snap_fn: Box<dyn FnMut(Duration, usize) -> (ictl_device::ax::AxScreen, Tree)>,
    }

    impl NativePasteOps for FakePasteOps {
        async fn restore_pasteboard(&mut self) {}
        async fn send_paste(&mut self, _text: &str) -> crate::error::Result<()> {
            Ok(())
        }
        async fn paste_prompt(
            &mut self,
            _before: &ictl_device::ax::AxScreen,
        ) -> std::result::Result<PastePromptCheck, AxRetryErr> {
            self.prompt_calls += 1;
            Ok((self.prompt_fn)(self.elapsed, self.taps.len()))
        }
        async fn snapshot_screen(
            &mut self,
            _overlays: bool,
        ) -> crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), AxRetryErr>> {
            Ok(Ok((self.snap_fn)(self.elapsed, self.taps.len())))
        }
        async fn unstick_ax(&mut self, _renewed: &mut bool, _err: &AxRetryErr) -> bool {
            false
        }
        async fn tap_prompt(&mut self, x: f64, y: f64) -> crate::error::Result<()> {
            self.taps.push((x, y));
            Ok(())
        }
        fn now(&self) -> Instant {
            self.base + self.elapsed
        }
        async fn sleep(&mut self, dur: Duration) {
            self.sleeps.push(dur);
            self.elapsed += dur;
        }
    }

    let before = make_field_screen("");

    // 1. Prompt appears immediately at (100, 400), shifts to (140, 460) after 800 ms:
    //    must sleep PROMPT_SHOWN in ONE sleep, re-read once, and tap the refreshed (140, 460) coordinates.
    let mut ops = FakePasteOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        sleeps: Vec::new(),
        prompt_calls: 0,
        taps: Vec::new(),
        prompt_fn: Box::new(|t, taps| {
            if taps > 0 {
                PastePromptCheck { allow: None, checked: true, overlays_complete: true }
            } else if t < PROMPT_SHOWN {
                PastePromptCheck { allow: Some((100.0, 400.0)), checked: true, overlays_complete: true }
            } else {
                PastePromptCheck { allow: Some((140.0, 460.0)), checked: true, overlays_complete: true }
            }
        }),
        snap_fn: Box::new(move |_, taps| {
            let val = if taps > 0 { "hello" } else { "" };
            (make_field_screen(val), Tree::default())
        }),
    };
    let (pasted, answered) =
        run_native_paste("hello", &before, PasteTarget::Append(Some((field_obj, ""))), &mut ops).await.unwrap();
    assert_eq!(pasted, Pasted::Typed);
    assert!(answered);
    assert_eq!(
        ops.sleeps.first().copied(),
        Some(PROMPT_SHOWN),
        "must sleep full PROMPT_SHOWN in one shot: {:?}",
        ops.sleeps
    );
    assert_eq!(ops.taps, vec![(140.0, 460.0)], "must re-read prompt after sleeping and tap updated coordinates");
    assert_eq!(ops.prompt_calls, 3, "1 initial read + 1 post-sleep re-read + 1 post-tap read (not 6-7 polls)");

    // 2. Prompt disappears while sleeping PROMPT_SHOWN (e.g. dismissed by user): re-read sees None, 0 taps!
    let mut ops = FakePasteOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        sleeps: Vec::new(),
        prompt_calls: 0,
        taps: Vec::new(),
        prompt_fn: Box::new(|t, _| {
            if t < PROMPT_SHOWN {
                PastePromptCheck { allow: Some((100.0, 400.0)), checked: true, overlays_complete: true }
            } else {
                PastePromptCheck { allow: None, checked: true, overlays_complete: true }
            }
        }),
        snap_fn: Box::new(move |_, _| (make_field_screen("hello"), Tree::default())),
    };
    let (pasted, answered) =
        run_native_paste("hello", &before, PasteTarget::Append(Some((field_obj, ""))), &mut ops).await.unwrap();
    assert_eq!(pasted, Pasted::Typed);
    assert!(!answered);
    assert!(ops.taps.is_empty(), "disappeared prompt after PROMPT_SHOWN sleep must not be tapped");
    assert_eq!(ops.sleeps.first().copied(), Some(PROMPT_SHOWN));

    // 3. Prompt first appears 300 ms before PASTE_WAIT deadline (at t = 4700 ms):
    //    wait must clamp to remaining deadline (300 ms), NOT sleep 800 ms past deadline.
    let mut ops = FakePasteOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        sleeps: Vec::new(),
        prompt_calls: 0,
        taps: Vec::new(),
        prompt_fn: Box::new(|t, taps| {
            if taps == 0 && t >= Duration::from_millis(4700) {
                PastePromptCheck { allow: Some((120.0, 450.0)), checked: true, overlays_complete: true }
            } else {
                PastePromptCheck { allow: None, checked: true, overlays_complete: true }
            }
        }),
        snap_fn: Box::new(move |_, taps| {
            let val = if taps > 0 { "hello" } else { "" };
            (make_field_screen(val), Tree::default())
        }),
    };
    let (pasted, answered) =
        run_native_paste("hello", &before, PasteTarget::Append(Some((field_obj, ""))), &mut ops).await.unwrap();
    assert_eq!(pasted, Pasted::Typed);
    assert!(answered);
    assert_eq!(ops.taps, vec![(120.0, 450.0)]);
    assert!(
        ops.sleeps.iter().all(|&d| d < PROMPT_SHOWN),
        "late prompt sleep must be clamped to remaining deadline, not full 800ms: {:?}",
        ops.sleeps
    );
}

/// Batch 2 sub-items A & B: `NativeScreen::check_lock` queries lockdown's `PasswordProtected` only (both `strict=false`
/// and `strict=true`), returning `tree: None, view: None` without calling `read_keys()`, touching `RotationPin`, or
/// closing HID (`hid.closed_at` stays untouched).
#[tokio::test]
async fn native_screen_check_lock_queries_lockdown_only_without_closing_hid_or_reading_ax() {
    use ictl_unlock::Screen;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let d = crate::core::tests::test_daemon("native-check-lock-only");
    let ep = ictl_device::Endpoint {
        udid: "00008130-00AA00AA00AA00AA".into(),
        device_id: 21,
        link: ictl_device::Link::Usb,
        network_address: None,
    };
    let device = ictl_device::Device::from_endpoint(&ep);
    let mut peer = device.seed_kept_lockdown_for_test();
    let locked_flag = Arc::new(AtomicBool::new(true));
    let queries = Arc::new(AtomicUsize::new(0));
    let lockdown_task = {
        let locked_flag = locked_flag.clone();
        let queries = queries.clone();
        tokio::spawn(async move {
            while let Ok(len) = peer.read_u32().await {
                let mut req = vec![0u8; len as usize];
                if peer.read_exact(&mut req).await.is_err() {
                    break;
                }
                let req_str = std::str::from_utf8(&req).unwrap_or("");
                assert!(req_str.contains("PasswordProtected"), "unexpected lockdown request: {req_str}");
                queries.fetch_add(1, Ordering::SeqCst);
                let val_tag = if locked_flag.load(Ordering::SeqCst) { "<true/>" } else { "<false/>" };
                let reply = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict><key>Value</key>{val_tag}</dict></plist>"#
                );
                if peer.write_u32(reply.len() as u32).await.is_err()
                    || peer.write_all(reply.as_bytes()).await.is_err()
                    || peer.flush().await.is_err()
                {
                    break;
                }
            }
        })
    };

    let mut g = d.inner.lock().await;
    g.conn.set_device_for_test(Some(device));
    // Seed an active HID touch rotation: `read_keys() -> read_turned() -> close_hid()` unconditionally clears
    // `g.session.hid.touch_rotation` via `HidState::clear_active()` even when no tunnel is open, so both
    // `read_keys_calls` and `touch_rotation` catch any swallowed `let _ = self.read_keys().await;`.
    g.session.hid.touch_rotation = Some(Rotation::Portrait);
    assert!(g.session.hid.closed_at.is_none());

    let mut screen = NativeScreen {
        d: &d,
        g: &mut g,
        pin: RotationPin::Pinned(Rotation::Portrait),
        merge_digits: true,
        read_keys_calls: 0,
    };
    assert!(screen.merges_leading_digits(), "NativeScreen must honor merge_digits=true");
    screen.merge_digits = false;
    assert!(!screen.merges_leading_digits(), "NativeScreen must honor merge_digits=false");

    for strict in [false, true] {
        let c = screen.check_lock(None, strict).await.unwrap();
        assert!(c.locked, "strict={strict} must report locked=true from PasswordProtected");
        assert!(!c.uncertain);
        assert!(c.tree.is_none(), "strict={strict} must not call read_keys()");
        assert!(c.view.is_none());
    }
    locked_flag.store(false, Ordering::SeqCst);
    let c = screen.check_lock(None, true).await.unwrap();
    assert!(!c.locked, "strict=true must report locked=false once unlocked");
    assert!(!c.uncertain && c.tree.is_none() && c.view.is_none());
    assert_eq!(screen.read_keys_calls, 0, "check_lock must never invoke read_keys() even with swallowed errors");
    assert_eq!(screen.pin, RotationPin::Pinned(Rotation::Portrait), "check_lock must not alter RotationPin");
    assert_eq!(
        screen.g.session.hid.touch_rotation,
        Some(Rotation::Portrait),
        "check_lock must not invoke close_hid()/clear_active()"
    );
    assert!(screen.g.session.hid.closed_at.is_none(), "check_lock must not close HID or update closed_at");
    assert_eq!(queries.load(Ordering::SeqCst), 3);

    lockdown_task.abort();
}

/// Regression for #512 review: `run_native_settle` wakes immediately on `bg.cancel()` across `react_wait`,
/// the sparse `REACT` top-up, the 150 ms sparse confirmation pause, and the rich-app `sparse_hint` `REACT` top-up,
/// and never issues a second `ax_snapshot` or SpringBoard overlay RPC once shutting down.
#[tokio::test]
async fn native_settle_interrupts_react_and_sparse_sleeps_and_skips_second_snapshot_on_shutdown() {
    use std::collections::VecDeque;
    use tokio_util::sync::CancellationToken;

    let make_snap = |pid: i64| ictl_device::ax::AxScreen {
        app: Vec::new(),
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: pid,
        springboard_front: false,
        at: Instant::now(),
    };
    let make_tree = |count: usize| {
        let buttons: String = (0..count)
            .map(|i| format!(r#"<Button label="B{i}" x="10" y="{}" width="80" height="40"/>"#, 10 + i * 50))
            .collect();
        let xml = format!(r#"<Application x="0" y="0" width="390" height="844">{buttons}</Application>"#);
        let src = elements::Source::from_xml(&xml);
        Tree::of(&src, ScreenSize { width: 390.0, height: 844.0 })
    };

    struct FakeSettleOps {
        token: CancellationToken,
        acted_at: Option<Instant>,
        sparse_pid: Option<(Instant, i64)>,
        snaps: VecDeque<(ictl_device::ax::AxScreen, Tree)>,
        snapshot_calls: usize,
        overlay_calls: usize,
        sleep_calls: Vec<Duration>,
        cancel_after_first_snapshot: bool,
        cancel_on_sleep_ms: Option<u64>,
    }

    impl FakeSettleOps {
        fn new(token: CancellationToken, acted_at: Option<Instant>, sparse_pid: Option<(Instant, i64)>) -> Self {
            Self {
                token,
                acted_at,
                sparse_pid,
                snaps: VecDeque::new(),
                snapshot_calls: 0,
                overlay_calls: 0,
                sleep_calls: Vec::new(),
                cancel_after_first_snapshot: false,
                cancel_on_sleep_ms: None,
            }
        }
    }

    impl NativeSettleOps for FakeSettleOps {
        async fn ax_snapshot(&mut self) -> crate::error::Result<ictl_device::ax::AxScreen> {
            self.snapshot_calls += 1;
            let (s, t) = self.snaps.pop_front().expect("unexpected extra ax_snapshot");
            self.snaps.push_front((s.clone(), t));
            Ok(s)
        }

        async fn snapshot_tree(&mut self, _snap: &ictl_device::ax::AxScreen) -> crate::error::Result<Tree> {
            let (_, t) = self.snaps.pop_front().expect("missing paired tree");
            if self.cancel_after_first_snapshot {
                self.cancel_after_first_snapshot = false;
                self.token.cancel();
            }
            Ok(t)
        }

        async fn with_overlays_or(
            &mut self,
            _snap: ictl_device::ax::AxScreen,
            prev: Tree,
        ) -> crate::error::Result<Tree> {
            self.overlay_calls += 1;
            Ok(prev)
        }

        async fn sleep(&mut self, dur: Duration) {
            self.sleep_calls.push(dur);
            if let Some(delay_ms) = self.cancel_on_sleep_ms.take() {
                let tok = self.token.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    tok.cancel();
                });
            }
            if dur.is_zero() || self.token.is_cancelled() {
                return;
            }
            tokio::select! {
                biased;
                () = self.token.cancelled() => {}
                () = tokio::time::sleep(dur) => {}
            }
        }

        fn shutting_down(&self) -> bool {
            self.token.is_cancelled()
        }

        fn acted_at(&self) -> Option<Instant> {
            self.acted_at
        }

        fn sparse_pid(&self) -> Option<(Instant, i64)> {
            self.sparse_pid
        }

        fn set_sparse_pid(&mut self, val: Option<(Instant, i64)>) {
            self.sparse_pid = val;
        }

        fn now(&self) -> Instant {
            Instant::now()
        }
    }

    // 1. Shutdown during initial `react_wait` (300 ms): wakes promptly with 0 AX snapshots and empty tree.
    {
        let tok = CancellationToken::new();
        let mut ops = FakeSettleOps::new(tok.clone(), Some(Instant::now()), None);
        ops.cancel_on_sleep_ms = Some(20);
        let t0 = Instant::now();
        let (msg, settled, tree) =
            run_native_settle(&mut ops, Duration::from_secs(3), None, &mut || !tok.is_cancelled()).await.unwrap();
        assert!(t0.elapsed() < Duration::from_millis(150), "react_wait must interrupt on shutdown: {:?}", t0.elapsed());
        assert!(!settled);
        assert!(msg.contains("not settled") || msg.contains("还没稳定"), "{msg}");
        assert!(tree.elements.is_empty());
        assert_eq!(ops.snapshot_calls, 0);
        assert_eq!(ops.overlay_calls, 0);
    }

    // 2. Shutdown arrives during the first sparse `snapshot_tree`: returns immediately with 1 snapshot, 0 sleeps,
    //    no second sparse confirmation `ax_snapshot`, and 0 overlay RPCs.
    {
        let tok = CancellationToken::new();
        let mut ops = FakeSettleOps::new(tok.clone(), None, None);
        ops.snaps.push_back((make_snap(77), make_tree(1)));
        ops.cancel_after_first_snapshot = true;
        let (msg, settled, tree) =
            run_native_settle(&mut ops, Duration::from_secs(3), None, &mut || !tok.is_cancelled()).await.unwrap();
        assert!(!settled);
        assert!(msg.contains("not settled") || msg.contains("还没稳定"), "{msg}");
        assert_eq!(tree.elements.len(), 1);
        assert_eq!(ops.snapshot_calls, 1, "must not issue second sparse confirmation ax_snapshot");
        assert!(ops.sleep_calls.is_empty(), "must not sleep once already shutting down");
        assert_eq!(ops.overlay_calls, 0, "shutting down must skip extra SpringBoard overlay RPC");
    }

    // 3. Unknown-sparse app enters the 150 ms sparse confirmation sleep (`REACT` already elapsed): shutdown mid-sleep
    //    wakes promptly and skips the second `ax_snapshot` + overlay RPC.
    {
        let tok = CancellationToken::new();
        let mut ops = FakeSettleOps::new(tok.clone(), None, None);
        ops.snaps.push_back((make_snap(88), make_tree(2)));
        ops.cancel_on_sleep_ms = Some(15);
        let t0 = Instant::now();
        let (msg, settled, tree) =
            run_native_settle(&mut ops, Duration::from_secs(3), None, &mut || !tok.is_cancelled()).await.unwrap();
        assert!(t0.elapsed() < Duration::from_millis(100), "150 ms sparse sleep must interrupt: {:?}", t0.elapsed());
        assert!(!settled);
        assert!(msg.contains("not settled") || msg.contains("还没稳定"), "{msg}");
        assert_eq!(tree.elements.len(), 2);
        assert_eq!(ops.snapshot_calls, 1, "must not run second ax_snapshot after interrupted 150 ms pause");
        assert_eq!(ops.overlay_calls, 0);
    }

    // 4. Sparse-hint shortened `REACT` to 100 ms, then switched to a different sparse app (needs `REACT` top-up):
    //    shutdown during the `REACT` top-up wakes promptly and skips the 150 ms sleep + second `ax_snapshot`.
    {
        let tok = CancellationToken::new();
        let acted = Instant::now() - Duration::from_millis(110);
        let mut ops = FakeSettleOps::new(tok.clone(), Some(acted), Some((Instant::now(), 55)));
        ops.snaps.push_back((make_snap(89), make_tree(1)));
        ops.cancel_on_sleep_ms = Some(15);
        let t0 = Instant::now();
        let (msg, settled, _) =
            run_native_settle(&mut ops, Duration::from_secs(3), None, &mut || !tok.is_cancelled()).await.unwrap();
        assert!(t0.elapsed() < Duration::from_millis(120), "sparse REACT top-up must interrupt: {:?}", t0.elapsed());
        assert!(!settled);
        assert!(msg.contains("not settled") || msg.contains("还没稳定"), "{msg}");
        assert_eq!(ops.snapshot_calls, 1);
        assert_eq!(ops.sleep_calls.len(), 1, "must stop after interrupted REACT top-up without entering 150 ms sleep");
        assert_eq!(ops.overlay_calls, 0);
    }

    // 5. Sparse-hint tap switched into a rich UIKit app (`>= VISUAL_SETTLE_BELOW`) needing the `else` branch `REACT`
    //    top-up: shutdown during top-up wakes promptly without a confirming `ax_snapshot`.
    {
        let tok = CancellationToken::new();
        let acted = Instant::now() - Duration::from_millis(110);
        let mut ops = FakeSettleOps::new(tok.clone(), Some(acted), Some((Instant::now(), 55)));
        ops.snaps.push_back((make_snap(90), make_tree(14)));
        ops.cancel_on_sleep_ms = Some(15);
        let t0 = Instant::now();
        let (msg, settled, tree) =
            run_native_settle(&mut ops, Duration::from_secs(3), None, &mut || !tok.is_cancelled()).await.unwrap();
        assert!(t0.elapsed() < Duration::from_millis(120), "rich REACT top-up must interrupt: {:?}", t0.elapsed());
        assert!(!settled);
        assert!(msg.contains("not settled") || msg.contains("还没稳定"), "{msg}");
        assert_eq!(tree.elements.len(), 14);
        assert_eq!(ops.snapshot_calls, 1, "must not run confirming ax_snapshot after interrupted rich top-up");
        assert_eq!(ops.overlay_calls, 0);
    }

    // 6. Control (no shutdown): unknown-sparse app completes the 150 ms pause + second `ax_snapshot`, caches
    //    `sparse_pid`, attaches overlays, and returns empty `msg` to hand off to visual settle.
    {
        let tok = CancellationToken::new();
        let mut ops = FakeSettleOps::new(tok.clone(), None, None);
        ops.snaps.push_back((make_snap(91), make_tree(2)));
        ops.snaps.push_back((make_snap(91), make_tree(2)));
        let (msg, settled, _) =
            run_native_settle(&mut ops, Duration::from_secs(3), None, &mut || !tok.is_cancelled()).await.unwrap();
        assert!(msg.is_empty(), "confirmed sparse screen must hand off to visual settle: {msg:?}");
        assert!(!settled);
        assert_eq!(ops.snapshot_calls, 2);
        assert_eq!(ops.overlay_calls, 1);
        assert_eq!(ops.sparse_pid.map(|(_, pid)| pid), Some(91));
    }
}

#[tokio::test]
async fn skip_keyboard_check_skips_pre_paste_ax_and_goes_straight_to_blind_paste() {
    fn empty_screen(overlays_complete: bool) -> ictl_device::ax::AxScreen {
        ictl_device::ax::AxScreen {
            app: Vec::new(),
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete,
            overlays_cutoff: (!overlays_complete).then_some(ictl_ax::WalkCutoff::Unreadable),
            app_pid: 99,
            springboard_front: false,
            at: Instant::now(),
        }
    }

    struct FakeSkipOps {
        base: Instant,
        elapsed: Duration,
        preflight: Option<crate::error::Result<(ictl_device::ax::AxScreen, Tree)>>,
        blind_prompt_fn: Box<dyn FnMut(Duration) -> std::result::Result<PastePromptCheck, AxRetryErr>>,
        send_paste_err: Option<&'static str>,
        preflight_calls: usize,
        pasted_texts: Vec<String>,
        snapshot_calls: usize,
        unstick_calls: usize,
        prompt_taps: usize,
        return_pressed: usize,
        restores: usize,
        select_all_calls: usize,
        delete_backward_calls: usize,
    }

    impl NativePasteOps for &mut FakeSkipOps {
        async fn restore_pasteboard(&mut self) {
            self.restores += 1;
        }

        async fn send_paste(&mut self, text: &str) -> crate::error::Result<()> {
            self.pasted_texts.push(text.to_owned());
            if let Some(msg) = self.send_paste_err {
                return Err(Error::action(Delivery::Unknown, FailureStage::Send, msg));
            }
            Ok(())
        }

        async fn paste_prompt(
            &mut self,
            _before: &ictl_device::ax::AxScreen,
        ) -> std::result::Result<PastePromptCheck, AxRetryErr> {
            Ok(PastePromptCheck { allow: None, checked: true, overlays_complete: false })
        }

        async fn paste_prompt_blind(&mut self) -> std::result::Result<PastePromptCheck, AxRetryErr> {
            (self.blind_prompt_fn)(self.elapsed)
        }

        async fn snapshot_screen(
            &mut self,
            _overlays: bool,
        ) -> crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), AxRetryErr>> {
            self.snapshot_calls += 1;
            Ok(Err(AxRetryErr::Op(ictl_device::DeviceError::AxUnanswered {
                why: "stalled custom-rendered tree".into(),
                handshake: false,
            })))
        }

        async fn unstick_ax(&mut self, _renewed: &mut bool, _err: &AxRetryErr) -> bool {
            self.unstick_calls += 1;
            false
        }

        async fn tap_prompt(&mut self, _x: f64, _y: f64) -> crate::error::Result<()> {
            self.prompt_taps += 1;
            Ok(())
        }

        fn now(&self) -> Instant {
            self.base + self.elapsed
        }

        async fn sleep(&mut self, dur: Duration) {
            self.elapsed += dur;
        }
    }

    impl NativeTypeOps for &mut FakeSkipOps {
        async fn preflight_screen(&mut self) -> crate::error::Result<(ictl_device::ax::AxScreen, Tree)> {
            self.preflight_calls += 1;
            self.preflight.take().expect("preflight called once")
        }

        async fn press_return(&mut self) -> crate::error::Result<()> {
            self.return_pressed += 1;
            Ok(())
        }
    }

    impl NativeReplaceBlindOps for &mut FakeSkipOps {
        async fn select_all(&mut self) -> crate::error::Result<()> {
            self.select_all_calls += 1;
            Ok(())
        }

        async fn delete_backward(&mut self) -> crate::error::Result<()> {
            self.delete_backward_calls += 1;
            Ok(())
        }

        async fn press_return(&mut self) -> crate::error::Result<()> {
            self.return_pressed += 1;
            Ok(())
        }
    }

    let make_ops = |preflight| FakeSkipOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        preflight: Some(preflight),
        blind_prompt_fn: Box::new(|_| Ok(PastePromptCheck { allow: None, checked: true, overlays_complete: false })),
        send_paste_err: None,
        preflight_calls: 0,
        pasted_texts: Vec::new(),
        snapshot_calls: 0,
        unstick_calls: 0,
        prompt_taps: 0,
        return_pressed: 0,
        restores: 0,
        select_all_calls: 0,
        delete_backward_calls: 0,
    };

    // 1. Default (`skip_keyboard_check = false`) STILL calls preflight_screen and rejects missing keyboard or preflight
    //    failures (upstream behavior unchanged).
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    let mut outcome = crate::protocol::Outcome::default();
    let err = run_native_type_with("测试", true, false, &mut outcome, &mut ops).await.unwrap_err();
    assert_eq!(ops.preflight_calls, 1);
    assert_eq!(err.response().failure_stage(), Some(FailureStage::Preflight));
    assert!(!outcome.paste_prompt_unconfirmed);
    assert!(ops.pasted_texts.is_empty());
    assert_eq!(ops.return_pressed, 0);

    let mut ops = make_ops(Err(Error::preflight("axauditd timeout")));
    let mut outcome = crate::protocol::Outcome::default();
    let err = run_native_type_with("测试", true, false, &mut outcome, &mut ops).await.unwrap_err();
    assert_eq!(ops.preflight_calls, 1);
    assert_eq!(err.response().failure_stage(), Some(FailureStage::Preflight));
    assert!(!outcome.paste_prompt_unconfirmed);
    assert!(ops.pasted_texts.is_empty());

    // 2. Opt-in (`skip_keyboard_check = true`): ZERO `preflight_screen()` calls even when preflight would succeed,
    //    goes straight to `run_native_paste_blind`.
    //    2a. SpringBoard alert check sees & taps "Allow Paste" -> restores pasteboard and presses Return.
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn = Box::new(|t| {
        if t < Duration::from_secs(1) {
            Ok(PastePromptCheck { allow: Some((140.0, 520.0)), checked: true, overlays_complete: true })
        } else {
            Ok(PastePromptCheck { allow: None, checked: true, overlays_complete: true })
        }
    });
    let mut outcome = crate::protocol::Outcome::default();
    let ok = run_native_type_with("心愿单A", true, true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(ops.preflight_calls, 0, "skip_keyboard_check must make ZERO pre-paste AX preflight calls");
    assert_eq!(ops.pasted_texts, vec!["心愿单A"]);
    assert_eq!(ops.prompt_taps, 1);
    assert_eq!(ops.snapshot_calls, 0);
    assert_eq!(ops.unstick_calls, 0);
    assert_eq!(ops.restores, 2, "must restore pasteboard before and after confirmed paste");
    assert_eq!(ops.return_pressed, 1);
    assert_eq!(outcome.field_verified, Some(false));
    assert!(!outcome.paste_prompt_unconfirmed, "confirmed paste must not set paste_prompt_unconfirmed");
    assert!(ok.contains("Allow Paste") || ok.contains("允许粘贴"), "{ok}");
    assert!(!ok.contains("[paste_prompt_unconfirmed]"), "human text must not embed raw tag: {ok}");

    //    2b. AX alert check fails / stalls -> ZERO preflight calls, finishes fast at `BLIND_PROMPT_WAIT`, preserves
    //        clipboard (`restores == 1`, pre-paste only), omits Return, and sets `outcome.paste_prompt_unconfirmed`.
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn = Box::new(|_| {
        Err(AxRetryErr::Op(ictl_device::DeviceError::AxUnanswered { why: "axauditd dead".into(), handshake: true }))
    });
    let mut outcome = crate::protocol::Outcome::default();
    let ok = run_native_type_with("心愿单A", true, true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(ops.preflight_calls, 0);
    assert_eq!(ops.pasted_texts, vec!["心愿单A"]);
    assert_eq!(ops.elapsed, BLIND_PROMPT_WAIT);
    assert_eq!(ops.unstick_calls, 0);
    assert_eq!(ops.snapshot_calls, 0);
    assert_eq!(ops.prompt_taps, 0);
    assert_eq!(ops.restores, 1, "unconfirmed blind paste must NOT restore/wipe pending_paste");
    assert_eq!(ops.return_pressed, 0, "unconfirmed blind paste must NOT press Return");
    assert_eq!(outcome.field_verified, Some(false));
    assert!(outcome.paste_prompt_unconfirmed, "unconfirmed blind paste must set Outcome::paste_prompt_unconfirmed");
    assert!(!ok.contains("[paste_prompt_unconfirmed]"), "human text must not embed raw tag: {ok}");
    assert!(!ok.contains("pressed Return") && !ok.contains("并按了回车"), "{ok}");
    assert!(ok.contains("could not be verified") || ok.contains("无法核对"), "{ok}");

    //    2c. AX alert check returns no alert (`allow: None`) -> ZERO preflight calls, finishes at `BLIND_PROMPT_WAIT`,
    //        preserves clipboard, omits Return, and sets `outcome.paste_prompt_unconfirmed`.
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn = Box::new(|_| Ok(PastePromptCheck { allow: None, checked: true, overlays_complete: false }));
    let mut outcome = crate::protocol::Outcome { field_verified: Some(false), ..Default::default() };
    let ok = run_native_type_with("心愿单A", true, true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(ops.preflight_calls, 0);
    assert_eq!(ops.elapsed, BLIND_PROMPT_WAIT);
    assert_eq!(ops.snapshot_calls, 0);
    assert_eq!(ops.restores, 1);
    assert_eq!(ops.return_pressed, 0);
    assert!(outcome.paste_prompt_unconfirmed);
    assert!(!ok.contains("[paste_prompt_unconfirmed]"), "{ok}");

    //    2d. Late-arriving "Allow Paste" (at 1.4 s, near `BLIND_PROMPT_WAIT`) -> extends deadline to satisfy
    //        `PROMPT_SHOWN`, taps once, observes complete cleared overlays, restores pasteboard, and presses Return.
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn = Box::new(|t| {
        if t >= Duration::from_millis(1400) && t <= Duration::from_millis(2300) {
            Ok(PastePromptCheck { allow: Some((140.0, 520.0)), checked: true, overlays_complete: true })
        } else {
            Ok(PastePromptCheck { allow: None, checked: true, overlays_complete: true })
        }
    });
    let mut outcome = crate::protocol::Outcome { field_verified: Some(false), ..Default::default() };
    let ok = run_native_type_with("晚到弹窗", true, true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(ops.preflight_calls, 0);
    assert_eq!(ops.prompt_taps, 1);
    assert_eq!(ops.restores, 2);
    assert_eq!(ops.return_pressed, 1);
    assert!(!outcome.paste_prompt_unconfirmed);
    assert!(!ok.contains("[paste_prompt_unconfirmed]"), "{ok}");

    //    2e. Empty text with `submit = true` under `skip_keyboard_check = true` -> ZERO pre-paste AX, presses Return
    //        directly without touching pasteboard.
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    let mut outcome = crate::protocol::Outcome::default();
    let ok = run_native_type_with("", true, true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(ops.preflight_calls, 0);
    assert!(ops.pasted_texts.is_empty());
    assert_eq!(ops.restores, 0);
    assert_eq!(ops.return_pressed, 1);
    assert_eq!(outcome.field_verified, None);
    assert!(!outcome.paste_prompt_unconfirmed);
    assert!(ok.contains("pressed Return") || ok.contains("并按了回车"), "{ok}");

    //    2f. HID `send_paste` failure is still propagated (never swallowed).
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.send_paste_err = Some("HID paste failed");
    let mut outcome = crate::protocol::Outcome { field_verified: Some(false), ..Default::default() };
    let err = run_native_type_with("音乐", true, true, &mut outcome, &mut ops).await.unwrap_err();
    assert_eq!(ops.preflight_calls, 0);
    assert!(err.to_string().contains("HID paste failed"), "{err}");
    assert_eq!(ops.return_pressed, 0);

    //    2g. Persistent "Allow Paste" prompt that never clears despite taps stops at the hard cap rather than looping
    //        forever, preserving the clipboard and marking `outcome.paste_prompt_unconfirmed`.
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn =
        Box::new(|_| Ok(PastePromptCheck { allow: Some((140.0, 520.0)), checked: true, overlays_complete: true }));
    let mut outcome = crate::protocol::Outcome::default();
    let ok = run_native_type_with("卡住弹窗", true, true, &mut outcome, &mut ops).await.unwrap();
    assert!(ops.prompt_taps >= 1);
    assert!(ops.elapsed >= PASTE_WAIT + PASTE_AFTER_ANSWER);
    assert_eq!(ops.restores, 1, "unconfirmed stuck prompt must keep clipboard intact");
    assert_eq!(ops.return_pressed, 0);
    assert!(outcome.paste_prompt_unconfirmed);
    assert!(!ok.contains("[paste_prompt_unconfirmed]"), "{ok}");

    //    2h. After tapping "Allow Paste", AX fails (`Err`) before confirming the prompt cleared -> must NOT treat the
    //        tap as confirmed (keep clipboard intact, omit Return, set `paste_prompt_unconfirmed`).
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn = Box::new(|t| {
        if t <= PROMPT_SHOWN {
            Ok(PastePromptCheck { allow: Some((140.0, 520.0)), checked: true, overlays_complete: true })
        } else {
            Err(AxRetryErr::Op(ictl_device::DeviceError::AxUnanswered {
                why: "axauditd stalled after tap".into(),
                handshake: false,
            }))
        }
    });
    let mut outcome = crate::protocol::Outcome::default();
    let ok = run_native_type_with("点后失联", true, true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(ops.prompt_taps, 1);
    assert_eq!(ops.restores, 1, "post-tap AX error must not restore/wipe clipboard");
    assert_eq!(ops.return_pressed, 0, "post-tap AX error must not press Return");
    assert!(outcome.paste_prompt_unconfirmed, "post-tap AX error must report paste_prompt_unconfirmed");
    assert!(!ok.contains("pressed Return") && !ok.contains("并按了回车"), "{ok}");

    //    2i. After tapping "Allow Paste", overlays read incomplete (`overlays_complete: false`, `allow: None`) -> must
    //        NOT treat the tap as confirmed (an unseen prompt may still be up).
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn = Box::new(|t| {
        if t <= PROMPT_SHOWN {
            Ok(PastePromptCheck { allow: Some((140.0, 520.0)), checked: true, overlays_complete: true })
        } else {
            Ok(PastePromptCheck { allow: None, checked: true, overlays_complete: false })
        }
    });
    let mut outcome = crate::protocol::Outcome::default();
    let ok = run_native_type_with("覆盖层不全", true, true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(ops.prompt_taps, 1);
    assert_eq!(ops.restores, 1, "post-tap incomplete overlays must not restore/wipe clipboard");
    assert_eq!(ops.return_pressed, 0, "post-tap incomplete overlays must not press Return");
    assert!(outcome.paste_prompt_unconfirmed, "post-tap incomplete overlays must report paste_prompt_unconfirmed");
    assert!(!ok.contains("pressed Return") && !ok.contains("并按了回车"), "{ok}");

    //    2j. Persistent prompt up to `latest` followed by a late AX error at `latest` -> still unconfirmed.
    let mut ops = make_ops(Ok((empty_screen(true), Tree::default())));
    ops.blind_prompt_fn = Box::new(|t| {
        if t < PASTE_WAIT + PASTE_AFTER_ANSWER {
            Ok(PastePromptCheck { allow: Some((140.0, 520.0)), checked: true, overlays_complete: true })
        } else {
            Err(AxRetryErr::Op(ictl_device::DeviceError::Timeout("blind probe timed out".into())))
        }
    });
    let mut outcome = crate::protocol::Outcome::default();
    let _ = run_native_type_with("上限失联", true, true, &mut outcome, &mut ops).await.unwrap();
    assert!(ops.prompt_taps >= 1);
    assert_eq!(ops.restores, 1, "late AX error on stuck prompt must not restore/wipe clipboard");
    assert_eq!(ops.return_pressed, 0);
    assert!(outcome.paste_prompt_unconfirmed);

    // 3. `Daemon::native_type_keys` skips key-typing and pre-paste AX immediately when `skip_keyboard_check = true`
    //    even if `IPHONE_CONTROL_TYPE_KEYS` is configured and text is pure ASCII.
    let dir = tempfile::Builder::new().prefix("ic-").tempdir_in(ictl_fs::tmp_root()).unwrap();
    let mut cfg = crate::config::Config::for_test(dir.path());
    cfg.skip_keyboard_check = true;
    cfg.type_keys = Some(crate::config::KeyLayout::Us);
    let daemon = Daemon::new(cfg);
    let mut g = daemon.inner.lock().await;
    let mut verified = Some(false);
    let key_out = daemon.native_type_keys(&mut g, None, "hello", true, &mut verified).await;
    assert!(
        matches!(key_out, KeyTypeOutcome::Paste(None)),
        "skip_keyboard_check must short-circuit native_type_keys with zero AX"
    );
    drop(g);
    daemon.shutdown().await;

    // 4. Blind replace fallback (`run_native_replace_blind`):
    //    4a. Empty replacement -> Cmd+A + HID Backspace (0x2A), no paste, optional Return, field_verified = Some(false).
    let mut ops = make_ops(Err(Error::preflight("unused")));
    let mut outcome = crate::protocol::Outcome::default();
    let (msg, delivery) = run_native_replace_blind("", false, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(delivery, Delivery::Sent);
    assert_eq!(outcome.field_verified, Some(false));
    assert!(!outcome.paste_prompt_unconfirmed);
    assert_eq!(ops.preflight_calls, 0);
    assert_eq!(ops.select_all_calls, 1);
    assert_eq!(ops.delete_backward_calls, 1);
    assert!(ops.pasted_texts.is_empty());
    assert_eq!(ops.return_pressed, 0);
    assert!(msg.contains("Emptied") || msg.contains("清空"), "{msg}");

    //    4b. Non-empty blind replacement -> Cmd+A + blind paste ("Allow Paste" tapped) + Return.
    let mut ops = make_ops(Err(Error::preflight("unused")));
    ops.blind_prompt_fn = Box::new(|t| {
        if t < Duration::from_secs(1) {
            Ok(PastePromptCheck { allow: Some((140.0, 520.0)), checked: true, overlays_complete: true })
        } else {
            Ok(PastePromptCheck { allow: None, checked: true, overlays_complete: true })
        }
    });
    let mut outcome = crate::protocol::Outcome::default();
    let (msg, delivery) = run_native_replace_blind("新关键词", true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(delivery, Delivery::Sent);
    assert_eq!(outcome.field_verified, Some(false));
    assert!(!outcome.paste_prompt_unconfirmed);
    assert_eq!(ops.preflight_calls, 0);
    assert_eq!(ops.select_all_calls, 1);
    assert_eq!(ops.delete_backward_calls, 0);
    assert_eq!(ops.pasted_texts, vec!["新关键词"]);
    assert_eq!(ops.prompt_taps, 1);
    assert_eq!(ops.restores, 2);
    assert_eq!(ops.return_pressed, 1);
    assert!(msg.contains("Allow Paste") || msg.contains("允许粘贴"), "{msg}");

    //    4c. Non-empty blind replacement when AX fails -> preserves clipboard, omits Return, sets
    //        `outcome.paste_prompt_unconfirmed`.
    let mut ops = make_ops(Err(Error::preflight("unused")));
    ops.blind_prompt_fn = Box::new(|_| {
        Err(AxRetryErr::Op(ictl_device::DeviceError::AxUnanswered { why: "axauditd dead".into(), handshake: true }))
    });
    let mut outcome = crate::protocol::Outcome::default();
    let (msg, delivery) = run_native_replace_blind("替换词", true, &mut outcome, &mut ops).await.unwrap();
    assert_eq!(delivery, Delivery::Sent);
    assert_eq!(outcome.field_verified, Some(false));
    assert!(outcome.paste_prompt_unconfirmed);
    assert_eq!(ops.preflight_calls, 0);
    assert_eq!(ops.select_all_calls, 1);
    assert_eq!(ops.elapsed, BLIND_PROMPT_WAIT);
    assert_eq!(ops.restores, 1);
    assert_eq!(ops.return_pressed, 0);
    assert!(!msg.contains("[paste_prompt_unconfirmed]"), "{msg}");
    assert!(!msg.contains("pressed Return") && !msg.contains("并按了回车"), "{msg}");

    // 5. Localized human note stays clean (no bracket tag) in both Chinese and English.
    let zh = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || unconfirmed_paste_note(true));
    assert!(zh.contains("允许粘贴") && zh.contains("未按回车") && !zh.contains('['), "{zh}");
    let en = ictl_l10n::with_lang(ictl_l10n::Lang::En, || unconfirmed_paste_note(true));
    assert!(en.contains("Allow Paste") && en.contains("Return not pressed") && !en.contains('['), "{en}");
}

#[tokio::test]
async fn run_ax_retry_with_skips_timeout_tunnel_rebuild_when_disabled() {
    use std::collections::VecDeque;

    struct FakeOps {
        outcomes: VecDeque<std::result::Result<ictl_device::Result<u32>, ictl_device::DeviceError>>,
        drops: usize,
        restarts: usize,
    }

    impl AxRetryOps<u32> for &mut FakeOps {
        async fn attempt(
            &mut self,
            _confirming: bool,
        ) -> std::result::Result<ictl_device::Result<u32>, ictl_device::DeviceError> {
            self.outcomes.pop_front().expect("unexpected extra attempt")
        }

        fn record_ax_success(&mut self) {}

        async fn drop_tunnel(&mut self) {
            self.drops += 1;
        }

        async fn restart_stuck_ax(&mut self, _kind: ictl_device::AxStuckKind, _why: &str) -> bool {
            self.restarts += 1;
            true
        }
    }

    // 1. Short blind-probe `DeviceError::Timeout` with `rebuild_on_timeout = false` must NOT drop the healthy tunnel.
    let mut ops = FakeOps {
        outcomes: VecDeque::from([Ok(Err(ictl_device::DeviceError::Timeout("800ms probe".into())))]),
        drops: 0,
        restarts: 0,
    };
    let err = run_ax_retry_with(false, false, &mut ops).await.unwrap_err();
    assert!(matches!(err, AxRetryErr::Op(ictl_device::DeviceError::Timeout(_))), "{err:?}");
    assert_eq!(ops.drops, 0, "bounded blind probe timeout must never tear down a healthy CoreDevice tunnel");
    assert_eq!(ops.restarts, 0);

    // 2. Genuine `DeviceError::TunnelClosed` still rebuilds the dead tunnel once even when `rebuild_on_timeout = false`.
    let mut ops = FakeOps {
        outcomes: VecDeque::from([Ok(Err(ictl_device::DeviceError::TunnelClosed("dead tunnel".into()))), Ok(Ok(99))]),
        drops: 0,
        restarts: 0,
    };
    assert_eq!(run_ax_retry_with(false, false, &mut ops).await.unwrap(), 99);
    assert_eq!(ops.drops, 1, "genuine TunnelClosed must still rebuild once");
    assert_eq!(ops.restarts, 0);
}

/// The App Store's "Write a Review" sheet (iPhone16,2, iOS 27.3): another process shows it, and its elements can't be
/// placed on the screen. The keyboard's keys come from that process too, before their host, or at other times aren't
/// among the app's elements at all. Either way the field being edited takes typing (#502)
#[test]
fn a_field_of_another_process_sheet_takes_typing() {
    let el = |pid, id, xc_type, label: &str, frame| ictl_ax::Element {
        object: Some(ictl_ax::ObjectRef { pid, id, is_app: id == 1 }),
        parent: (id != 1).then_some(0),
        xc_type,
        label: label.into(),
        frame: Some(frame),
        enabled: true,
        visible: true,
        ..Default::default()
    };
    let read = |app: &[ictl_ax::Element]| {
        let src = ictl_ax::node::to_node(app, &[], 430.0, 932.0, &Default::default(), false);
        let screen = ictl_device::ax::AxScreen {
            app: app.to_vec(),
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: 10,
            springboard_front: false,
            at: Instant::now(),
        };
        (screen, Tree::of(&src, ScreenSize { width: 430.0, height: 932.0 }))
    };
    let app = el(10, 1, 2, "App Store", (0.0, 0.0, 430.0, 932.0));
    let title = el(20, 2, 48, "撰写评论", (38.0, 74.0, 107.0, 34.0));
    let field = el(20, 3, 52, "", (54.0, 333.0, 318.0, 23.0));
    let edited = |mut f: ictl_ax::Element| {
        f.focused = true;
        f.traits = ictl_ax::tree::trait_bit::IS_EDITING;
        f
    };

    // no field tapped yet
    let (screen, tree) = read(&[app.clone(), title.clone(), field.clone()]);
    assert!(!takes_typing(&screen, &tree));

    // the keys aren't among the app's elements
    let (screen, tree) = read(&[app.clone(), title.clone(), edited(field.clone())]);
    assert!(!keyboard_up(&tree));
    assert!(takes_typing(&screen, &tree));

    // they are, but can't be placed: a Keyboard without keys
    let mut sheet = vec![app.clone(), title, field];
    for (i, c) in "qwertyuiop".chars().enumerate() {
        sheet.push(el(20, 10 + i as u64, 20, &c.to_string(), (4.0 + i as f64 * 42.0, 636.0, 42.0, 56.0)));
    }
    let mut host = el(20, 30, 0, "", (0.0, 629.0, 430.0, 303.0));
    host.traits = ictl_ax::tree::trait_bit::REMOTE_HOST;
    sheet.push(host);
    let (_, tree) = read(&sheet);
    assert!(tree.elements.iter().all(|e| e.kind != "Key" && e.kind != "Keyboard"), "{:?}", tree.elements);
    assert!(keyboard_up(&tree));

    // the app's own field: its keyboard would be among the app's elements
    let (screen, tree) = read(&[app, edited(el(10, 4, 49, "", (54.0, 333.0, 318.0, 23.0)))]);
    assert!(!takes_typing(&screen, &tree));
}

/// "No keyboard" names the switch that skips the check, after what it always said
#[test]
fn a_missing_keyboard_names_the_switch_that_skips_the_check() {
    for (lang, what) in [(ictl_l10n::Lang::Zh, "屏幕上没有键盘"), (ictl_l10n::Lang::En, "No keyboard on screen")]
    {
        let said = ictl_l10n::with_lang(lang, || no_keyboard(what).to_string());
        assert!(said.starts_with(what), "{said}");
        assert!(said.contains(crate::protocol::env::SKIP_KEYBOARD_CHECK), "{said}");
    }
}

/// #510: once shutdown has begun (SIGTERM/SIGINT) the wait for a launched app to reach the foreground ends at once
/// instead of polling up to `LAUNCH_WAIT` (8 s), so the request lets go of the device lock and the HID screen media
/// stream can be dropped promptly. The launch RPC itself was already sent.
#[tokio::test]
async fn native_launch_wait_stops_at_once_when_the_daemon_is_shutting_down() {
    use std::collections::VecDeque;

    struct ShutdownOps {
        base: Instant,
        elapsed: Duration,
        front_pids: VecDeque<i64>,
        sleeps: usize,
        polls: usize,
        shutting_down: bool,
    }

    impl super::LeaveOps for &mut ShutdownOps {
        async fn close_ax(&mut self) {}
        async fn sleep(&mut self, dur: Duration) {
            self.sleeps += 1;
            self.elapsed += dur;
        }
    }

    impl NativeLaunchOps for &mut ShutdownOps {
        async fn launch_foreground(&mut self) -> crate::error::Result<u64> {
            self.shutting_down = true;
            Ok(512)
        }
        async fn frontmost_pid(&mut self) -> crate::error::Result<i64> {
            self.polls += 1;
            Ok(self.front_pids.pop_front().unwrap_or(999))
        }
        fn record_bundle_pid(&mut self, _pid: i64, _bundle_id: &str) {}
        async fn bundle_of_pid(&mut self, _pid: i64) -> Option<String> {
            None
        }
        async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
            Ok(AlertProbe { alert: None, complete: true })
        }
        fn now(&self) -> Instant {
            self.base + self.elapsed
        }
        fn shutting_down(&self) -> bool {
            self.shutting_down
        }
    }

    // the outgoing app stays in front (999): without the shutdown check this would poll for 8 s
    let mut ops = ShutdownOps {
        base: Instant::now(),
        elapsed: Duration::ZERO,
        front_pids: VecDeque::new(),
        sleeps: 0,
        polls: 0,
        shutting_down: false,
    };
    let r = run_native_launch("com.apple.mobiletimer", &mut ops).await.unwrap();
    assert_eq!(r, LaunchOutcome { launch: ictl_wda::Launch::Slow, alert_checked: false });
    assert_eq!(ops.polls, 0, "no foreground poll after shutdown: the wait stops at the top of the loop");
    assert!(ops.elapsed < Duration::from_secs(8), "stopped well before the 8 s launch wait: {:?}", ops.elapsed);
}

/// #523: the elements of another process's sheet are listed where they are on the screen, and a screen without one
/// costs no hit test
#[tokio::test]
async fn a_sheet_of_another_process_is_listed_where_it_is() {
    use ictl_ax::ObjectRef;
    use ictl_device::ax::{TestAxFrontmost, TestAxNode};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    const SHEET: [(u64, &str, ictl_ax::offset::Frame); 3] = [
        (2, "关闭", (16.0, 16.0, 44.0, 44.0)),
        (3, "撰写评论", (38.0, 74.0, 107.0, 34.0)),
        (4, "昵称", (38.0, 400.0, 354.0, 44.0)),
    ];
    let d = crate::core::tests::test_daemon("sheet-of-another-process");
    let (mut tunnel, _peer) = ictl_device::Tunnel::for_test_duplex();
    let hits = Arc::new(AtomicU32::new(0));
    let counted = hits.clone();
    let srv = tunnel
        .attach_test_ax_hits(
            Some(39),
            || TestAxFrontmost::Close,
            |_| -> Option<TestAxNode> { None },
            move |x, y| {
                counted.fetch_add(1, Ordering::SeqCst);
                let y = y - 59.0;
                let on = SHEET.iter().find(|(_, _, f)| f.0 <= x && x < f.0 + f.2 && f.1 <= y && y < f.1 + f.3);
                on.map(|(id, _, _)| ObjectRef { pid: 20, id: *id, is_app: false })
            },
        )
        .await;
    let el = |pid, id, label: &str, xc_type, frame| ictl_ax::Element {
        object: Some(ObjectRef { pid, id, is_app: id == 1 }),
        parent: (id != 1).then_some(0),
        xc_type,
        label: label.into(),
        frame: Some(frame),
        enabled: true,
        visible: true,
        ..Default::default()
    };
    let screen = |app: Vec<ictl_ax::Element>, springboard_front| ictl_device::ax::AxScreen {
        app,
        app_complete: true,
        app_cutoff: None,
        overlays: Vec::new(),
        overlays_complete: true,
        overlays_cutoff: None,
        app_pid: 10,
        springboard_front,
        at: Instant::now(),
    };
    let app = el(10, 1, "App Store", 2, (0.0, 0.0, 430.0, 932.0));
    let own = el(10, 5, "搜索", 9, (20.0, 100.0, 100.0, 44.0));
    let mut with_sheet = vec![app.clone()];
    with_sheet.extend(SHEET.iter().map(|(id, label, f)| el(20, *id, label, 9, *f)));

    let mut g = d.inner.lock().await;
    g.session.tunnel = Some(tunnel);

    d.snapshot_tree(&mut g, &screen(vec![app, own], false)).await.unwrap();
    // widgets on the home screen
    let home = d.snapshot_tree(&mut g, &screen(with_sheet.clone(), true)).await.unwrap();
    assert!(home.elements.iter().all(|e| e.label != "关闭"));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let tree = d.snapshot_tree(&mut g, &screen(with_sheet, false)).await.unwrap();
    let at = |label: &str| tree.elements.iter().find(|e| e.label == label).map(|e| (e.center, e.size));
    assert_eq!(at("关闭"), Some(((38, 97), (44, 44))));
    assert_eq!(at("昵称"), Some(((215, 481), (354, 44))));
    assert!(hits.load(Ordering::SeqCst) > 0);
    srv.abort();
}
