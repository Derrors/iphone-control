use super::parse::{is_percentage, is_scroll_bar};
use super::*;

/// [`super::cover_sheet`] on WDA's XML, as the client reads it
fn cover_sheet(xml: &str) -> CoverSheet {
    super::cover_sheet(&Source::from_xml(xml))
}

fn touch_id_prompt(xml: &str) -> bool {
    super::lock::touch_id_prompt(&Source::from_xml(xml))
}

const SCREEN: ScreenSize = ScreenSize { width: 430.0, height: 932.0 };
const HOME: &str = include_str!("../tests/fixtures/home.xml");
const LOCK: &str = include_str!("../tests/fixtures/lockscreen.xml");
const LOCK_IOS27: &str = include_str!("../tests/fixtures/lockscreen-ios27.xml");
const PIN_IOS27: &str = include_str!("../tests/fixtures/passcode-view-ios27.xml");
const NC_IOS27: &str = include_str!("../tests/fixtures/notification-center-ios27.xml");
const PARTIAL_IOS27: &str = include_str!("../tests/fixtures/passcode-partial-ios27.xml");
const SETTINGS_IOS27: &str = include_str!("../tests/fixtures/settings-floating-search-ios27.xml");
const HOME_WIDGETS_IOS27: &str = include_str!("../tests/fixtures/home-widgets-ios27.xml");
const WALLET_IOS27: &str = include_str!("../tests/fixtures/settings-wallet-ios27.xml");
const IPAD_TOUCHID: &str = include_str!("../tests/fixtures/ipad-touchid-landscape.xml");
/// iPhone 15, iOS 27.2, German: Clock → Stopwatch, with four scroll bars labelled "… Rollbalken"
const CLOCK_DE_IOS27: &str = include_str!("../tests/fixtures/clock-stopwatch-de-ios27.xml");
const IPAD_PIN: &str = include_str!("../tests/fixtures/ipad-passcode-landscape.xml");
const IPAD_LOCK_P: &str = include_str!("../tests/fixtures/ipad-lockscreen-portrait.xml");
const IPAD_TOUCHID_P: &str = include_str!("../tests/fixtures/ipad-touchid-portrait.xml");
const IPAD_PIN_P: &str = include_str!("../tests/fixtures/ipad-passcode-portrait.xml");
const IPAD_TOUCHID_LEFT: &str = include_str!("../tests/fixtures/ipad-touchid-landscape-home-left.xml");
const IPAD_PIN_LEFT: &str = include_str!("../tests/fixtures/ipad-passcode-landscape-home-left.xml");
const IPAD_LAND: ScreenSize = ScreenSize { width: 1024.0, height: 768.0 };

fn land(o: Option<Rotation>) -> View {
    View { screen: IPAD_LAND, rotation: o }
}

/// iPad 横屏主屏：Application 是屏幕坐标，窗口是竖屏坐标
fn ipad_home(window: (u32, u32)) -> String {
    ipad_home_at(window, (386, 546), None)
}

/// `icon` 是「计算器」图标的原始坐标；`status_bar_x` 是竖屏坐标里状态栏竖条（32x1024）的 x
fn ipad_home_at(window: (u32, u32), icon: (u32, u32), status_bar_x: Option<u32>) -> String {
    let bar = status_bar_x.map_or(String::new(), |x| {
        format!(
            r#"<XCUIElementTypeWindow type="XCUIElementTypeWindow" x="0" y="0" width="768" height="1024">
<XCUIElementTypeStatusBar type="XCUIElementTypeStatusBar" x="{x}" y="0" width="32" height="1024"/></XCUIElementTypeWindow>"#
        )
    });
    format!(
        r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="1024" height="768">
<XCUIElementTypeWindow type="XCUIElementTypeWindow" x="0" y="0" width="{}" height="{}">
<XCUIElementTypeIcon type="XCUIElementTypeIcon" label="计算器" x="{}" y="{}" width="96" height="72"/>
</XCUIElementTypeWindow>{bar}</XCUIElementTypeApplication>"#,
        window.0, window.1, icon.0, icon.1
    )
}

#[test]
fn delete_key_found_by_position_on_real_keypad() {
    let els = parse(PARTIAL_IOS27, SCREEN);
    let pad = keypad(&els).unwrap();
    assert_eq!(delete_key(&els, &pad), Some((327, 857)));
    assert_eq!(passcode_field(&els), Some((6, 2)));
    // 「紧急情况」在左下，不能认成删除
    assert!(els.iter().any(|e| e.label == "紧急情况"));
}

/// The Touch ID prompt in a language whose words aren't known (here German): still a lock screen, and its first
/// button (Use Passcode) is the one to tap. The lock screen itself, with its two buttons in the corners, isn't it
#[test]
fn a_touch_id_prompt_in_any_language() {
    let german = |xml: &str| {
        xml.replace("使用密码", "Code verwenden")
            .replace("取消", "Abbrechen")
            .replace("触控 ID", "Touch ID")
            .replace("触控ID", "Touch ID")
    };
    let portrait = View { screen: ScreenSize { width: 768.0, height: 1024.0 }, rotation: Some(Rotation::Portrait) };
    let cases = [
        (IPAD_TOUCHID_P, portrait),
        (IPAD_TOUCHID, land(Some(Rotation::TopToLeft))),
        (IPAD_TOUCHID_LEFT, land(Some(Rotation::TopToLeft))),
    ];
    for (xml, view) in cases {
        let de = german(xml);
        assert!(!de.contains("使用密码"));
        assert_eq!(cover_sheet(&de), CoverSheet::Locked);
        assert_eq!(use_passcode_button(&parse(&de, view)), use_passcode_button(&parse(xml, view)), "the same button");
        assert!(use_passcode_button(&parse(xml, view)).is_some());
        // listed the other way round: still the upper one
        let mut reversed = parse(&de, view);
        reversed.reverse();
        assert_eq!(use_passcode_button(&reversed), use_passcode_button(&parse(xml, view)));
    }
    // the name on something that isn't a window: not the prompt
    let other = IPAD_TOUCHID.replace(
        "<XCUIElementTypeWindow type=\"XCUIElementTypeWindow\" name=\"SBCoverSheetWindow\"",
        "<XCUIElementTypeWindow type=\"XCUIElementTypeWindow\"><XCUIElementTypeOther name=\"SBCoverSheetWindow\"/",
    );
    assert!(!touch_id_prompt(&german(&other)));
    assert!(touch_id_prompt(&german(IPAD_TOUCHID)));
    assert_eq!(use_passcode_button(&parse(IPAD_LOCK_P, portrait)), None, "not a button on the lock screen");
    // the notification center has the same window, with the lock screen's date: not taken for the prompt
    assert_eq!(cover_sheet(NC_IOS27), CoverSheet::NotificationCenter);
    for xml in [HOME, SETTINGS_IOS27, HOME_WIDGETS_IOS27, WALLET_IOS27] {
        assert_eq!(cover_sheet(xml), CoverSheet::None);
    }
}

#[test]
fn cover_sheet_kinds_from_real_trees() {
    assert_eq!(cover_sheet(LOCK_IOS27), CoverSheet::Locked);
    // 密码键盘界面没有 lockscreen-date-view，也必须算锁屏（自动解锁靠它判断是否解开了）
    assert_eq!(cover_sheet(PIN_IOS27), CoverSheet::Locked);
    assert_eq!(cover_sheet(NC_IOS27), CoverSheet::NotificationCenter);
    assert_eq!(cover_sheet(HOME), CoverSheet::None);
    // 真机样本也要能正常解析
    for xml in [LOCK_IOS27, PIN_IOS27, NC_IOS27] {
        assert!(!parse(xml, SCREEN).is_empty());
    }
}

fn labels(els: &[Element]) -> Vec<String> {
    els.iter().map(|e| if e.label.is_empty() { e.name.clone() } else { e.label.clone() }).collect()
}

fn home() -> Vec<Element> {
    parse(HOME, SCREEN)
}

#[test]
fn full_screen_containers_are_dropped() {
    let h = home();
    assert!(!labels(&h).contains(&"Home screen icons".to_owned()));
    assert!(h.iter().all(|e| e.kind != "Application" && e.kind != "Window"));
}

#[test]
fn child_repeating_parent_label_and_rect_is_deduped() {
    let h = home();
    let l = labels(&h);
    assert_eq!(l.iter().filter(|s| *s == "设置").count(), 1);
    assert_eq!(h[l.iter().position(|s| s == "设置").unwrap()].kind, "Icon");
}

#[test]
fn offscreen_page_and_degenerate_elements_are_dropped() {
    let l = labels(&home());
    assert!(!l.contains(&"第二页的 App".to_owned()));
    assert!(!l.contains(&"零宽".to_owned()));
}

#[test]
fn unlabeled_elements_are_dropped() {
    assert!(home().iter().all(|e| !(e.label.is_empty() && e.name.is_empty() && e.value.is_empty())));
}

#[test]
fn center_is_clipped_to_visible_part() {
    let h = home();
    assert_eq!(h.iter().find(|e| e.label == "被顶出屏幕一半").unwrap().center, (150, 10));
}

#[test]
fn scroll_bars_are_dropped() {
    assert!(!labels(&home()).iter().any(|l| l.contains("滚动条")));
    assert!(!labels(&parse(SETTINGS_IOS27, SCREEN)).iter().any(|l| l.contains("滚动条")));
}

/// Scroll bars are recognised by shape and value, not by their label, so they are dropped in any
/// system language (here German, with "0\u{a0}%" as the value)
#[test]
fn scroll_bars_are_dropped_in_any_language() {
    let els = parse(CLOCK_DE_IOS27, ScreenSize { width: 393.0, height: 852.0 });
    let l = labels(&els);
    assert!(!l.iter().any(|l| l.contains("Rollbalken")), "{l:?}");
    assert!(l.iter().any(|l| l == "Stoppuhr") && l.iter().any(|l| l == "Start"), "{l:?}");
    assert!(els.iter().any(|e| e.kind == "PageIndicator"), "a percentage-free value stays");
}

#[test]
fn percentages_in_several_locales() {
    for v in ["0%", "73%", "100 %", "0\u{a0}%", "0\u{202f}%", "%40"] {
        assert!(is_percentage(v), "{v:?}");
    }
    for v in ["", "%", "1", "Seite 1 von 2", "50% off", "1,5 %"] {
        assert!(!is_percentage(v), "{v:?}");
    }
    let screen = (393.0, 852.0);
    assert!(!is_scroll_bar("Other", "Akku", "80 %", (60.0, 120.0), screen), "too wide for a scroll bar");
    assert!(!is_scroll_bar("Slider", "Lautstärke", "50 %", (300.0, 30.0), screen), "only Other");
    assert!(is_scroll_bar("Other", "Barre de défilement verticale, 1 page", "0\u{202f}%", (30.0, 700.0), screen));
    assert!(!is_scroll_bar("Other", "Download", "40 %", (350.0, 6.0), screen), "a thin progress strip stays");
    assert!(!is_scroll_bar("Other", "Download", "40 %", (120.0, 30.0), screen), "a short one too");
}

/// 真机：设置首页往上滑后，「钱包与Apple Pay」那一行（832～886）被底部悬浮搜索栏盖住：
/// 栏的底板从 856 起，实际吞点击的范围再往上约 20 点，露出来的部分点不中
#[test]
fn tap_point_avoids_floating_search_bar() {
    let t = parse_tree(SETTINGS_IOS27, SCREEN);
    let wallet = t.elements.iter().find(|e| e.label == "钱包与Apple Pay").unwrap();
    assert_eq!(wallet.center, (215, 859));
    assert_eq!(t.tap_point(wallet), TapPoint::Covered { by: "搜索".into() });
    // 中心在栏上方、下半截被盖住的：改点上半截
    let mut half = wallet.clone();
    half.visible = Rect { y: 810.0, ..half.visible };
    half.center = (215, 837);
    match t.tap_point(&half) {
        TapPoint::Moved { at, by } => {
            assert!(at.1 < 832.0 && at.1 >= 810.0, "{at:?}");
            assert_eq!(by, "搜索");
        }
        other => panic!("{other:?}"),
    }
    // 没被挡的照常点中心
    let wallpaper = t.elements.iter().find(|e| e.label == "相机").unwrap();
    assert_eq!(t.tap_point(wallpaper), TapPoint::Center((wallpaper.center.0 as f64, wallpaper.center.1 as f64)));
    // 搜索栏自己（在最上层）不算被挡
    let search = t.elements.iter().find(|e| e.kind == "SearchField").unwrap();
    assert!(matches!(t.tap_point(search), TapPoint::Center(_)));
}

/// 真机：设置 › 钱包与Apple Pay。单元格里的背景层排在按钮后面、滚到导航栏底下的行排在导航栏后面，都不算盖住
#[test]
fn decorations_and_content_under_nav_bar_do_not_cover() {
    let t = parse_tree(WALLET_IOS27, SCREEN);
    for label in ["通知、隐式推送", "设置"] {
        let e = t.elements.iter().find(|e| e.label == label).unwrap();
        assert!(matches!(t.tap_point(e), TapPoint::Center(_)), "{label}");
    }
}

/// 真机：天气的定位服务弹窗，按钮后面排着弹窗自己的背景层（没有文字）
#[test]
fn alert_buttons_are_not_covered_by_their_own_alert() {
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
        <XCUIElementTypeAlert type="XCUIElementTypeAlert" label="打开定位服务" x="55" y="404" width="320" height="149">
          <XCUIElementTypeButton type="XCUIElementTypeButton" label="取消" x="219" y="488" width="140" height="49"/>
          <XCUIElementTypeOther type="XCUIElementTypeOther" x="55" y="404" width="320" height="149"/>
        </XCUIElementTypeAlert>
    </XCUIElementTypeApplication>"#;
    let t = parse_tree(xml, SCREEN);
    let cancel = t.elements.iter().find(|e| e.label == "取消").unwrap();
    assert!(matches!(t.tap_point(cancel), TapPoint::Center(_)));
}

/// iPad mini 5 / iPadOS 26.6.1 横屏的设置：浮动侧栏的列表后面跟着几层和侧栏一样大、没有文字的容器。
/// 它们不是盖在列表上的东西，侧栏里的「通用」要点得到
#[test]
fn ipad_floating_sidebar_rows_are_not_covered_by_sidebar_backdrop() {
    let xml = include_str!("../tests/fixtures/ipad-settings-sidebar-landscape.xml");
    let tree = parse_tree(xml, IPAD_LAND);
    for text in ["通用", "电池", "辅助功能", "关于本机"] {
        let e = find(&tree.elements, text)[0];
        assert!(matches!(tree.tap_point(e), TapPoint::Center(_)), "{text}: {:?}", tree.tap_point(e));
    }
}

#[test]
fn tap_point_reports_fully_covered() {
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
        <XCUIElementTypeScrollView type="XCUIElementTypeScrollView" x="0" y="0" width="430" height="932">
          <XCUIElementTypeButton type="XCUIElementTypeButton" label="底下的按钮" x="100" y="500" width="100" height="40"/>
        </XCUIElementTypeScrollView>
        <XCUIElementTypeOther type="XCUIElementTypeOther" x="0" y="450" width="430" height="200">
          <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="浮层" x="10" y="460" width="60" height="20"/>
        </XCUIElementTypeOther>
    </XCUIElementTypeApplication>"#;
    let t = parse_tree(xml, SCREEN);
    let b = t.elements.iter().find(|e| e.label == "底下的按钮").unwrap();
    assert_eq!(t.tap_point(b), TapPoint::Covered { by: "浮层".into() });
}

/// A candidate point that only clears the covering control before rounding must not be returned rounded onto it:
/// the 51-point-tall button's closest uncovered fractional point (150,114.75) rounds to 115, the alert's top edge
#[test]
fn tap_point_rounding_never_moves_the_point_onto_the_covering_control() {
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="底下的按钮" x="100" y="100" width="100" height="51"/>
        <XCUIElementTypeAlert type="XCUIElementTypeAlert" label="提示" x="80" y="115" width="150" height="80"/>
    </XCUIElementTypeApplication>"#;
    let t = parse_tree(xml, ScreenSize { width: 400.0, height: 800.0 });
    let b = t.elements.iter().find(|e| e.label == "底下的按钮").unwrap();
    let alert = Rect { x: 80.0, y: 115.0, w: 150.0, h: 80.0 };
    match t.tap_point(b) {
        TapPoint::Moved { at, by } => {
            assert!(!alert.contains(at), "rounded tap {at:?} landed on the alert covering the button");
            assert!(b.visible.contains(at), "rounded tap {at:?} left the button");
            assert_eq!(by, "提示");
        }
        other => panic!("expected a moved tap off the alert, got {other:?}"),
    }
}

/// 真机：主屏天气小组件里的文字，WDA 给的是相对小组件的坐标
#[test]
fn widget_contents_are_moved_to_screen_coordinates() {
    let els = parse(HOME_WIDGETS_IOS27, SCREEN);
    let city = els.iter().find(|e| e.label == "示例市").unwrap();
    // 小组件内容区在 (29,84)，文字在其中 (19,19) 起 52x13
    assert_eq!(city.center, (74, 110));
    // 主屏图标本来就是屏幕坐标，不受影响
    let clock = els.iter().find(|e| e.label == "时钟" && e.kind == "Icon").unwrap();
    assert!(clock.center.1 > 400);
}

/// 真机（iOS 26，App 内浏览器）：WebView 在原生导航栏下面 (0,100)，WKWebView 内部那层报 (0,0) 且和 WebView
/// 一样大，看着像小组件；但网页元素给的是屏幕坐标，不能再加 WebView 的偏移
#[test]
fn web_contents_keep_screen_coordinates() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
    <XCUIElementTypeApplication type="XCUIElementTypeApplication" name="App" label="App" x="0" y="0" width="402" height="874">
      <XCUIElementTypeWindow type="XCUIElementTypeWindow" x="0" y="0" width="402" height="874">
        <XCUIElementTypeOther type="XCUIElementTypeOther" x="0" y="0" width="402" height="874">
          <XCUIElementTypeNavigationBar type="XCUIElementTypeNavigationBar" name="Page" x="0" y="56" width="402" height="44"/>
          <XCUIElementTypeOther type="XCUIElementTypeOther" x="0" y="100" width="402" height="774">
            <XCUIElementTypeWebView type="XCUIElementTypeWebView" x="0" y="100" width="402" height="697">
              <XCUIElementTypeWebView type="XCUIElementTypeWebView" x="0" y="100" width="402" height="697">
                <XCUIElementTypeOther type="XCUIElementTypeOther" x="0" y="0" width="402" height="697">
                  <XCUIElementTypeOther type="XCUIElementTypeOther" x="0" y="100" width="402" height="2990">
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" value="Getting started" name="Getting started" label="Getting started" x="19" y="375" width="80" height="27"/>
                  </XCUIElementTypeOther>
                </XCUIElementTypeOther>
              </XCUIElementTypeWebView>
            </XCUIElementTypeWebView>
          </XCUIElementTypeOther>
        </XCUIElementTypeOther>
      </XCUIElementTypeWindow>
    </XCUIElementTypeApplication>"#;
    let els = parse(xml, SCREEN);
    let text = els.iter().find(|e| e.label == "Getting started").unwrap();
    // 截图上就在这里，不是错开 100 点的 (59,488)
    assert_eq!(text.center, (59, 388));
}

/// 真机（iPhone 15 Pro Max，iOS 27.2.1，原生控制）：设置首页底部悬浮的搜索栏在扁平的树里只是一个 SearchField，
/// 也要像工具栏一样挡住下面的行。它吞掉输入框（866）往上 58 点以内的点击：806 还能进下面那一行，812 就不行
#[test]
fn a_native_floating_search_field_covers_the_rows_under_it() {
    const XML: &str = include_str!("../tests/fixtures/settings-floating-search-native-ios27.xml");
    let row = |t: &Tree, label: &str| t.elements.iter().find(|e| e.label == label).cloned().unwrap();
    let t = parse_tree(XML, SCREEN);
    // 766..818: clear of it, tapped at its center
    assert!(matches!(t.tap_point(&row(&t, "相机")), TapPoint::Center(_)));
    // 818..870: all of it is where the bar takes taps
    assert!(matches!(t.tap_point(&row(&t, "主屏幕与App资源库")), TapPoint::Covered { .. }));
    // 790..842: tapped above 808
    let lower = XML.replace(r#"y="766" width="390" height="52""#, r#"y="790" width="390" height="52""#);
    let t = parse_tree(&lower, SCREEN);
    match t.tap_point(&row(&t, "相机")) {
        TapPoint::Moved { at, .. } => assert!(at.1 <= 806.0, "{at:?}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn close_to_tolerates_small_drift_only() {
    let t = parse_tree(SETTINGS_IOS27, SCREEN);
    let mut moved = t.clone();
    for e in &mut moved.elements {
        e.center.1 += 2;
    }
    assert!(t.close_to(&moved, 2));
    assert!(!t.close_to(&moved, 1));
    moved.elements.pop();
    assert!(!t.close_to(&moved, 2));
}

#[test]
fn still_along_ignores_values_and_the_other_axis() {
    let t = parse_tree(SETTINGS_IOS27, SCREEN);
    let mut carousel = t.clone();
    carousel.elements[0].value = "第 2 页".into();
    carousel.elements[0].center.0 += 100;
    assert!(t.still_along(&carousel, true, 3));
    assert!(!t.still_along(&carousel, false, 3));
    let mut scrolled = t.clone();
    scrolled.elements[0].center.1 += 10;
    assert!(!t.still_along(&scrolled, true, 3));
}

#[test]
fn noise_is_dropped_but_tap_targets_stay() {
    let h = parse(HOME_WIDGETS_IOS27, SCREEN);
    let l = labels(&h);
    assert!(!l.iter().any(|s| s == "label-view"));
    // 状态栏（时间、信号、电量）
    assert!(!h.iter().any(|e| e.label.contains("电池电量")));
    assert!(h.iter().any(|e| e.kind == "Icon" && e.label == "设置"));
    let s = parse(SETTINGS_IOS27, SCREEN);
    // 按钮里重复按钮文字的 StaticText 和右边的箭头图标不再单列
    assert_eq!(s.iter().filter(|e| e.label == "钱包与Apple Pay").count(), 1);
    assert!(!s.iter().any(|e| e.label == "chevron.forward"));
    assert!(s.iter().any(|e| e.kind == "Button" && e.label == "通知"));
}

#[test]
fn long_text_and_ids_are_clipped_in_description() {
    let e = Element {
        kind: "Button".into(),
        label: "很长".repeat(100),
        name: format!("Open.{}", "X".repeat(100)),
        ..Default::default()
    };
    let d = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || e.describe());
    assert!(d.contains("…(共 200 字)") && d.chars().count() < 160, "{d}");
    assert!(filter(std::slice::from_ref(&e), "很长很长").len() == 1, "筛选仍按全文");
}

#[test]
fn filter_matches_type_but_find_does_not() {
    let s = parse(SETTINGS_IOS27, SCREEN);
    assert_eq!(filter(&s, "searchfield").len(), 1);
    assert!(find(&s, "SearchField").is_empty());
}

#[test]
fn find_shown_ignores_text_typed_into_fields() {
    let els = vec![
        Element {
            kind: "TextView".into(),
            label: "红烧肉做法".into(),
            value: "红烧肉做法".into(),
            ..Default::default()
        },
        Element { kind: "SearchField".into(), label: "搜索".into(), value: "红烧肉".into(), ..Default::default() },
    ];
    assert!(find_shown(&els, "红烧肉").is_empty());
    assert_eq!(find_shown(&els, "搜索").len(), 1);
    let mut more = els.clone();
    more.push(Element { kind: "StaticText".into(), label: "家常红烧肉".into(), ..Default::default() });
    assert_eq!(find_shown(&more, "红烧肉")[0].label, "家常红烧肉");

    // MatchMode::Exact checks only label/name (never value), consistent with find_matching
    let with_value =
        vec![Element {
            kind: "StaticText".into(), label: "状态".into(), value: "已连接".into(), ..Default::default()
        }];
    let exact = Selector { text: "已连接", mode: MatchMode::Exact, ..Default::default() };
    assert!(find_shown_matching(&with_value, exact).is_empty());
    assert!(find_matching(&with_value, exact).is_empty());
    // Auto/Contains still match non-editable value
    assert_eq!(find_shown(&with_value, "已连接").len(), 1);
}

#[test]
fn loading_indicator_and_alert_are_reported() {
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
        <XCUIElementTypeActivityIndicator type="XCUIElementTypeActivityIndicator" x="200" y="450" width="30" height="30"/>
        <XCUIElementTypeAlert type="XCUIElementTypeAlert" label="“微信”想给你发送通知" x="55" y="390" width="320" height="173"/>
    </XCUIElementTypeApplication>"#;
    let t = parse_tree(xml, SCREEN);
    assert!(t.loading);
    assert_eq!(t.alert().unwrap().label, "“微信”想给你发送通知");
    assert!(!parse_tree(HOME, SCREEN).loading);
}

#[test]
fn type_prefix_is_removed() {
    let kinds: Vec<_> = home().iter().map(|e| e.kind.clone()).collect();
    for k in ["Icon", "Button", "StaticText"] {
        assert!(kinds.contains(&k.to_owned()));
    }
}

#[test]
fn describe_matches_toolkit_format() {
    let h = home();
    let d = |l: &str| h.iter().find(|e| e.label == l).unwrap().describe();
    assert_eq!(
        d("显示与亮度"),
        r#"Button "显示与亮度" id="com.apple.settings.displayAndBrightness" @(215,676) 390x53"#
    );
    assert!(d("设置").contains(r#"value="1个新项目""#));
}

#[test]
fn find_prefers_exact_over_substring() {
    let h = home();
    let names = |v: Vec<&Element>| v.into_iter().map(|e| e.label.clone()).collect::<Vec<_>>();
    assert_eq!(names(find(&h, "时钟")), ["时钟"]);
    assert_eq!(names(find(&h, "亮度")), ["显示与亮度"]);
    assert!(find(&h, "不存在").is_empty());
    assert_eq!(names(find(&h, "com.apple.settings.displayAndBrightness")), ["显示与亮度"]);
}

#[test]
fn filter_is_case_insensitive_and_checks_value() {
    let h = home();
    assert_eq!(filter(&h, "新项目").iter().map(|e| e.label.as_str()).collect::<Vec<_>>(), ["设置"]);
}

#[test]
fn selector_combines_kind_id_and_match_mode() {
    let els = vec![
        Element {
            kind: "StaticText".into(), label: "搜索".into(), name: "title.search".into(), ..Default::default()
        },
        Element {
            kind: "SearchField".into(),
            label: "搜索".into(),
            name: "field.search".into(),
            value: "搜索".into(),
            ..Default::default()
        },
        Element { kind: "Button".into(), label: "搜索".into(), name: "btn.search".into(), ..Default::default() },
        Element {
            kind: "Button".into(), label: "搜索历史".into(), name: "btn.history".into(), ..Default::default()
        },
    ];
    let by_kind = find_matching(&els, Selector { text: "搜索", kind: Some("button"), ..Default::default() });
    assert_eq!(by_kind.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["btn.search"]);
    let by_prefix_kind = find_matching(
        &els,
        Selector {
            text: "搜索", kind: Some("XCUIElementTypeButton"), mode: MatchMode::Contains, ..Default::default()
        },
    );
    assert_eq!(by_prefix_kind.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["btn.search", "btn.history"]);
    let by_lowercase_prefix = find_matching(
        &els,
        Selector { text: "搜索", kind: Some("xcuielementtypebutton"), mode: MatchMode::Exact, ..Default::default() },
    );
    assert_eq!(by_lowercase_prefix.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["btn.search"]);
    // Multi-byte UTF-8 kind string crossing byte 15 must not panic
    assert!(
        find_matching(&els, Selector { text: "搜索", kind: Some("这是一个很长的中文类型名"), ..Default::default() })
            .is_empty()
    );
    let by_id_only = find_matching(&els, Selector { text: "", id: Some("field.search"), ..Default::default() });
    assert_eq!(by_id_only.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["SearchField"]);
    let exact_miss = find_matching(
        &els,
        Selector { text: "历史", kind: Some("Button"), mode: MatchMode::Exact, ..Default::default() },
    );
    assert!(exact_miss.is_empty());
    // find_shown_matching still excludes typed text inside an editable field
    let shown = find_shown_matching(&els, Selector { text: "搜索", kind: Some("SearchField"), ..Default::default() });
    assert!(shown.is_empty(), "editable field whose label equals its value is ignored");
}

fn key(label: &str, at: (i64, i64), kind: &str) -> Element {
    Element {
        kind: kind.into(),
        label: label.into(),
        name: label.into(),
        center: at,
        size: (80, 80),
        ..Default::default()
    }
}

/// 电话键盘上数字 d 的位置：1 2 3 / 4 5 6 / 7 8 9 / 0 在 8 下面，间距 100
fn phone(d: i64) -> (i64, i64) {
    if d == 0 { (200, 400) } else { ((d - 1) % 3 * 100 + 100, (d - 1) / 3 * 100 + 100) }
}

#[test]
fn keypad_needs_all_ten_digits() {
    let keys: Vec<_> = (0..10).map(|d| key(&d.to_string(), phone(d), "Key")).collect();
    let pad = keypad(&keys).unwrap();
    assert_eq!(pad[0], (200, 400));
    assert_eq!(pad[9], (300, 300));
    assert!(keypad(&keys[..9]).is_none());
}

#[test]
fn keypad_accepts_letters_after_digit_but_not_multi_digit_labels() {
    let keys: Vec<_> = (0..10).map(|d| key(&format!("{d} ABC"), phone(d), "Button")).collect();
    assert!(keypad(&keys).is_some());
    let mut keys: Vec<_> = (0..9).map(|d| key(&d.to_string(), phone(d), "Key")).collect();
    keys.push(key("10", phone(0), "Key"));
    assert!(keypad(&keys).is_none());
    // 锁屏通知上的「3条通知」不能占掉 3 的位置
    let mut keys = vec![key("3条通知", (999, 50), "Button")];
    keys.extend((0..10).map(|d| key(&d.to_string(), phone(d), "Key")));
    assert_eq!(keypad(&keys).unwrap()[3], (300, 100));
}

#[test]
fn keypad_ignores_non_key_types() {
    let keys: Vec<_> = (0..10).map(|d| key(&d.to_string(), phone(d), "StaticText")).collect();
    assert!(keypad(&keys).is_none());
}

/// 横屏时竖屏坐标没换算：1 2 3 竖着排。不能当成键盘去按（会按错数字）
#[test]
fn keypad_with_wrong_layout_is_rejected() {
    let rotated: Vec<_> = (0..10).map(|d| key(&d.to_string(), (phone(d).1, phone(d).0), "Key")).collect();
    assert!(keypad(&rotated).is_none());
    let mut swapped: Vec<_> = (0..10).map(|d| key(&d.to_string(), phone(d), "Key")).collect();
    swapped[1].center = phone(3);
    swapped[3].center = phone(1);
    assert!(keypad(&swapped).is_none());
    let mut zero_on_top: Vec<_> = (0..10).map(|d| key(&d.to_string(), phone(d), "Key")).collect();
    zero_on_top[0].center = (200, 0);
    assert!(keypad(&zero_on_top).is_none());
}

/// 回归用例 #1：键盘收起时 Key 元素仍在树里。只能证明"树里有"，解锁逻辑不能拿它判断键盘已显示
#[test]
fn hidden_keypad_still_present_in_tree() {
    let els = parse(LOCK, SCREEN);
    let pad = keypad(&els).expect("隐藏的键盘仍能解析出 10 个键");
    assert_eq!(pad[1], (103, 371));
    assert_eq!(pad[0], (215, 695));
    let field = els.iter().find(|e| e.kind == "SecureTextField").unwrap();
    assert_eq!(parse_passcode_value(&field.value), Some((6, 0)));
}

#[test]
fn passcode_value_variants() {
    assert_eq!(parse_passcode_value("共6位数，已输入0位"), Some((6, 0)));
    assert_eq!(parse_passcode_value("共6位数，已输入2位"), Some((6, 2)));
    assert_eq!(parse_passcode_value("6-digit passcode, 3 entered"), Some((6, 3)));
    // 英、法、德、西语先说已输入几位（#174）
    assert_eq!(parse_passcode_value("0 of 6 values entered"), Some((6, 0)));
    assert_eq!(parse_passcode_value("2 of 6 values entered"), Some((6, 2)));
    assert_eq!(parse_passcode_value("0 valeur saisie sur 6"), Some((6, 0)));
    assert_eq!(parse_passcode_value("0 von 6 Werten eingegeben"), Some((6, 0)));
    assert_eq!(parse_passcode_value("0 de 4 valores introducidos"), Some((4, 0)));
    assert_eq!(parse_passcode_value("6 of 6 values entered"), Some((6, 6)));
    assert_eq!(parse_passcode_value("0 0"), None);
    assert_eq!(parse_passcode_value("共4位数"), None);
    assert_eq!(parse_passcode_value(""), None);
    // iOS 26 的希伯来语、阿拉伯语把 1 位、2 位写成单词（iOS 27 的在下面的样本里）
    assert_eq!(parse_passcode_value("הוקש ערך אחד מתוך 6 ערכים"), Some((6, 1)));
    assert_eq!(parse_passcode_value("הוקשו שניים מתוך 6 ערכים"), Some((6, 2)));
    assert_eq!(parse_passcode_value("تم إدخال قيمة واحدة من 6"), Some((6, 1)));
    assert_eq!(parse_passcode_value("تم إدخال قيمتين من 6"), Some((6, 2)));
    assert_eq!(parse_passcode_value("הוקשו שניים מתוך 1 ערכים"), None);
}

/// iOS 27 的每种语言，4 位和 6 位密码，从一位没输到输满，都读得出位数（#471）
#[test]
fn passcode_value_in_every_language() {
    let mut read = 0;
    for line in include_str!("../tests/fixtures/passcode-fields-ios27.tsv").lines().filter(|l| !l.starts_with('#')) {
        let [language, _label, total, values @ ..] = &line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("{line}")
        };
        let total: u32 = total.parse().unwrap();
        assert_eq!(values.len() as u32, total + 1, "{language}");
        for (entered, value) in (0..).zip(values) {
            assert_eq!(parse_passcode_value(value), Some((total, entered)), "{language}: {value}");
            read += 1;
        }
    }
    assert_eq!(read, 58 * (5 + 7));
}

#[test]
fn orientation_from_wda_and_screen_size() {
    assert_eq!(Rotation::from_wda_orientation("LANDSCAPE"), Some(Rotation::TopToLeft));
    assert_eq!(Rotation::from_wda_orientation("UIA_DEVICE_ORIENTATION_LANDSCAPERIGHT"), Some(Rotation::TopToRight));
    assert_eq!(
        Rotation::from_wda_orientation("UIA_DEVICE_ORIENTATION_PORTRAIT_UPSIDEDOWN"),
        Some(Rotation::UpsideDown)
    );
    assert_eq!(Rotation::from_wda_orientation("PORTRAIT"), Some(Rotation::Portrait));
    assert_eq!(Rotation::from_wda_orientation("UNKNOWN"), None);
    let portrait = ScreenSize { width: 768.0, height: 1024.0 };
    assert_eq!(Rotation::TopToRight.orient(portrait), IPAD_LAND);
    assert_eq!(Rotation::Portrait.orient(IPAD_LAND), portrait);
    assert_eq!(Rotation::UpsideDown.orient(portrait), portrait);
}

/// 真机：摄像头在左（z=270）时，HID 按竖放发 (265,314) 落在了界面的 (314,165)，反过来要换算回 (265,314)
#[test]
fn rotation_maps_screen_points_back_to_portrait() {
    let p = ScreenSize { width: 932.0, height: 430.0 }.portrait();
    assert_eq!(p, ScreenSize { width: 430.0, height: 932.0 });
    assert_eq!(Rotation::from_degrees(270.0), Some(Rotation::TopToLeft));
    assert_eq!(Rotation::from_degrees(90.0), Some(Rotation::TopToRight));
    assert_eq!(Rotation::from_degrees(-90.0), Some(Rotation::TopToLeft));
    assert_eq!(Rotation::from_degrees(0.0), Some(Rotation::Portrait));
    assert_eq!(Rotation::from_degrees(45.0), None);
    for z in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.4, 90.1] {
        assert_eq!(Rotation::from_degrees(z), None);
    }
    assert_eq!(Rotation::TopToLeft.to_portrait((314.0, 165.0), p), (265.0, 314.0));
    // 顶边在右：界面左上角是竖放时的左下角
    assert_eq!(Rotation::TopToRight.to_portrait((0.0, 0.0), p), (0.0, 932.0));
    assert_eq!(Rotation::TopToRight.to_portrait((226.0, 97.0), p), (97.0, 706.0));
    assert_eq!(Rotation::UpsideDown.to_portrait((0.0, 0.0), p), (430.0, 932.0));
    assert_eq!(Rotation::Portrait.to_portrait((12.0, 34.0), p), (12.0, 34.0));
}

/// 真机：横屏主屏上「计算器」树里在 (434,582)，截图里在 (582,334) 附近
#[test]
fn ipad_landscape_springboard_is_rotated_to_screen_coordinates_by_orientation_without_status_bar() {
    let left = parse(&ipad_home((768, 1024)), land(Some(Rotation::TopToLeft)));
    assert_eq!((left[0].center, left[0].size), ((582, 334), (72, 96)));
    let right = parse(&ipad_home((768, 1024)), land(Some(Rotation::TopToRight)));
    assert_eq!((right[0].center, right[0].size), ((442, 434), (72, 96)));
}

/// App 里（窗口和屏幕一样是横的）坐标本来就是屏幕坐标，不转
#[test]
fn ipad_landscape_app_tree_is_not_rotated() {
    let els = parse(&ipad_home((1024, 768)), land(Some(Rotation::TopToLeft)));
    assert_eq!((els[0].center, els[0].size), ((434, 582), (96, 72)));
}

/// 竖屏时屏幕下半截（y > 768）的元素也要在：转屏前缓存的横屏尺寸会把它们当成屏幕外
#[test]
fn ipad_portrait_keeps_elements_below_768() {
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="768" height="1024">
<XCUIElementTypeWindow type="XCUIElementTypeWindow" x="0" y="0" width="768" height="1024">
<XCUIElementTypeIcon type="XCUIElementTypeIcon" label="Safari浏览器" x="40" y="940" width="69" height="69"/>
</XCUIElementTypeWindow>
<XCUIElementTypeWindow type="XCUIElementTypeWindow" x="0" y="0" width="1024" height="768"/>
</XCUIElementTypeApplication>"#;
    let portrait = View { screen: ScreenSize { width: 768.0, height: 1024.0 }, rotation: Some(Rotation::Portrait) };
    assert_eq!(parse(xml, portrait)[0].center, (74, 974));
}

/// 横屏锁屏：转好之后键盘是电话键盘的样子，「取消/删除」和 0 同一行，「使用密码」在提示页中间（真机截图对得上）
#[test]
fn ipad_landscape_lock_screen_keypad_and_use_passcode() {
    let els = parse(IPAD_PIN, land(Some(Rotation::TopToLeft)));
    let pad = keypad(&els).expect("转好坐标后应能认出键盘");
    let want = [
        (512, 586),
        (406, 282),
        (512, 282),
        (618, 282),
        (406, 384),
        (512, 384),
        (618, 384),
        (406, 484),
        (512, 484),
        (618, 484),
    ];
    assert_eq!(pad, want);
    assert_eq!(delete_key(&els, &pad), Some((618, 586)));
    assert_eq!(passcode_field(&els), Some((6, 0)));
    assert_eq!(use_passcode_button(&els), None);

    let bouncer = parse(IPAD_TOUCHID, land(Some(Rotation::TopToLeft)));
    assert_eq!(use_passcode_button(&bouncer), Some((512, 430)));
    assert!(keypad(&bouncer).is_none());
    assert_eq!(passcode_field(&bouncer), None);
}

/// 没有状态栏、也不知道方向就不转；没转的竖屏坐标排不成电话键盘，认不出键盘，一位都不会按
#[test]
fn ipad_landscape_keypad_without_status_bar_or_orientation_is_not_used() {
    let no_bar = regex::Regex::new(r"<XCUIElementTypeStatusBar [^>]*/>").unwrap().replace(IPAD_PIN, "");
    assert!(!no_bar.contains("StatusBar"));
    assert!(keypad(&parse(&no_bar, land(None))).is_none());
    assert!(keypad(&parse(&no_bar, land(Some(Rotation::Portrait)))).is_none());
    // 有状态栏就按它转，不用方向
    assert!(keypad(&parse(IPAD_PIN, land(None))).is_some());
}

/// Touch ID 的 iPad 锁屏、上滑后的提示、数字键盘都要认成锁屏：WDA 在锁屏时启动时 `/wda/locked` 报 false，
/// 认不出就会当成没锁（真机上发生过：工具照常执行，停在锁屏上）
#[test]
fn ipad_touch_id_lock_screens_are_locked() {
    for xml in [IPAD_LOCK_P, IPAD_TOUCHID_P, IPAD_PIN_P, IPAD_TOUCHID, IPAD_PIN] {
        assert_eq!(cover_sheet(xml), CoverSheet::Locked);
    }
    assert_eq!(cover_sheet(NC_IOS27), CoverSheet::NotificationCenter);
    assert_eq!(cover_sheet(HOME), CoverSheet::None);
}

/// 真机竖屏：提示页点「使用密码」，键盘页按键是电话键盘、「取消/删除」和 0 同一行
#[test]
fn ipad_portrait_touch_id_and_keypad_from_real_trees() {
    let portrait = View { screen: ScreenSize { width: 768.0, height: 1024.0 }, rotation: Some(Rotation::Portrait) };
    let bouncer = parse(IPAD_TOUCHID_P, portrait);
    assert_eq!(use_passcode_button(&bouncer), Some((384, 533)));
    assert!(keypad(&bouncer).is_none());
    let els = parse(IPAD_PIN_P, portrait);
    let pad = keypad(&els).unwrap();
    assert_eq!((pad[1], pad[0]), ((278, 410), (384, 714)));
    assert_eq!(delete_key(&els, &pad), Some((490, 714)));
    assert_eq!(passcode_field(&els), Some((6, 0)));
}

/// 真机两个横屏方向 WDA 都报 `LANDSCAPE`，「计算器」都在截图的 (582,334)：
/// Home 键在右时原始框 (386,546)、状态栏贴树的右边；Home 键在左时原始框 (286,406)、状态栏贴树的左边（x=0）
#[test]
fn ipad_landscape_direction_comes_from_status_bar_not_orientation() {
    let o = land(Some(Rotation::TopToLeft));
    let home_right = parse(&ipad_home_at((768, 1024), (386, 546), Some(736)), o);
    assert_eq!((home_right[0].center, home_right[0].size), ((582, 334), (72, 96)));
    let home_left = parse(&ipad_home_at((768, 1024), (286, 406), Some(0)), o);
    assert_eq!((home_left[0].center, home_left[0].size), ((582, 334), (72, 96)));
    // 状态栏说了算，方向报反了也一样
    let reported_right = land(Some(Rotation::TopToRight));
    assert_eq!(parse(&ipad_home_at((768, 1024), (386, 546), Some(736)), reported_right)[0].center, (582, 334));
    // 状态栏不是贴边的竖条：按方向
    assert_eq!(parse(&ipad_home_at((768, 1024), (386, 546), Some(300)), o)[0].center, (582, 334));
}

/// Home 键在左的横屏锁屏：WDA 照样报 LandscapeLeft，按状态栏换算后键位、「使用密码」和 Home 键在右时一样
#[test]
fn ipad_landscape_home_left_lock_screen_matches_home_right() {
    let o = land(Some(Rotation::TopToLeft));
    let right = parse(IPAD_PIN, o);
    let left = parse(IPAD_PIN_LEFT, o);
    let pad = keypad(&left).expect("Home 键在左也应认出键盘");
    assert_eq!(Some(pad), keypad(&right));
    assert_eq!(delete_key(&left, &pad), Some((618, 586)));
    assert_eq!(use_passcode_button(&parse(IPAD_TOUCHID_LEFT, o)), Some((512, 430)));
    assert_eq!(cover_sheet(IPAD_PIN_LEFT), CoverSheet::Locked);
}

#[test]
fn a_list_that_stopped_is_still_though_cells_came_and_went() {
    let tree = |rows: &[(&str, i64)]| {
        let cells: String = rows
            .iter()
            .map(|(l, y)| format!(r#"<XCUIElementTypeButton type="XCUIElementTypeButton" label="{l}" x="20" y="{y}" width="390" height="44"/>"#))
            .collect();
        parse_tree(
            &format!(
                r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" label="A" x="0" y="0" width="430" height="932">{cells}</XCUIElementTypeApplication>"#
            ),
            View { screen: ScreenSize { width: 430.0, height: 932.0 }, rotation: None },
        )
    };
    let a = tree(&[("通用", 100), ("辅助功能", 150), ("墙纸", 200), ("相机", 250), ("搜索", 300)]);
    // one cell more at the bottom edge, the rest where they were: stopped
    let b = tree(&[("通用", 100), ("辅助功能", 150), ("墙纸", 200), ("相机", 250), ("搜索", 300), ("待机显示", 850)]);
    assert!(b.still_along_common(&a, true, 3));
    assert!(!b.still_along(&a, true, 3), "the strict check waits for the same list");
    // still moving
    let c = tree(&[("辅助功能", 120), ("墙纸", 170), ("相机", 220), ("搜索", 270), ("待机显示", 320)]);
    assert!(!c.still_along_common(&a, true, 3));
    // too little in common to tell
    let d = tree(&[("墙纸", 200), ("x", 400), ("y", 450), ("z", 500), ("w", 550), ("v", 600)]);
    assert!(!d.still_along_common(&a, true, 3));
}

/// Every device sample, read, written out and read again, is the same tree
#[test]
fn a_source_written_as_xml_reads_back_the_same() {
    for xml in [
        HOME,
        LOCK,
        LOCK_IOS27,
        PIN_IOS27,
        NC_IOS27,
        PARTIAL_IOS27,
        SETTINGS_IOS27,
        HOME_WIDGETS_IOS27,
        WALLET_IOS27,
        IPAD_TOUCHID,
        CLOCK_DE_IOS27,
        IPAD_PIN,
        IPAD_LOCK_P,
        IPAD_TOUCHID_P,
        IPAD_PIN_P,
        IPAD_TOUCHID_LEFT,
        IPAD_PIN_LEFT,
    ] {
        let src = Source::from_xml(xml);
        assert!(!src.incomplete && src.roots.len() == 1);
        assert_eq!(Source::from_xml(&src.to_xml()), src);
    }
}

/// XML cut off keeps what came, nested as it was, and says it is incomplete; a node's kind is its `type`, or its tag
#[test]
fn a_cut_source_keeps_what_came() {
    let src = Source::from_xml(
        r#"<App label=" a "><XCUIElementTypeButton type="XCUIElementTypeCell" label="b"/><Text label="c">"#,
    );
    assert!(src.incomplete);
    let kinds: Vec<(&str, &str)> = src.nodes().map(|n| (n.kind.as_str(), n.label.as_str())).collect();
    assert_eq!(kinds, [("App", "a"), ("Cell", "b"), ("Text", "c")]);
    assert_eq!(src.roots[0].children.len(), 2);
    assert!(!Source::from_xml("<App><B/></App>").incomplete);
}

/// Deeper than any real tree: not read (and said so), so a hostile one can't run the stack out
#[test]
fn a_source_too_deep_is_cut() {
    let xml = "<A>".repeat(2000) + "<B label=\"deep\"/>" + &"</A>".repeat(2000) + "<C label=\"after\"/>";
    let src = Source::from_xml(&xml);
    assert!(src.incomplete);
    assert_eq!(src.nodes().count(), 513);
    assert!(src.nodes().all(|n| n.label != "deep"));
    assert_eq!(src.roots.last().map(|n| n.label.as_str()), Some("after"));
}

/// A cut-off read can't show the Touch ID prompt: it needs exactly two buttons and no lock screen date, which only
/// the whole window can tell. The notification center cut after its first two buttons isn't taken for it
#[test]
fn a_cut_read_is_no_touch_id_prompt() {
    let window = NC_IOS27.find("SBCoverSheetWindow").expect("the cover sheet window");
    let mut at = window;
    for _ in 0..3 {
        at += NC_IOS27[at..].find("<XCUIElementTypeButton ").expect("three buttons") + 1;
    }
    let cut = &NC_IOS27[..at - 1];
    assert!(!cut.contains("lockscreen-date-view"));
    assert!(Source::from_xml(cut).incomplete);
    assert!(!touch_id_prompt(cut));
    assert_ne!(cover_sheet(cut), CoverSheet::Locked);
}

#[test]
fn screen_rect_turns_every_direction_and_tree_rect_leaves_upside_down_alone() {
    let portrait = ScreenSize { width: 430.0, height: 932.0 };
    let r = Rect { x: 100.0, y: 200.0, w: 50.0, h: 30.0 };
    for rot in [Rotation::Portrait, Rotation::TopToLeft, Rotation::TopToRight, Rotation::UpsideDown] {
        let screen = rot.orient(portrait);
        let t = rot.screen_rect(r, screen);
        // the centre goes where `to_portrait` takes it back from
        let back = rot.to_portrait((t.x + t.w / 2.0, t.y + t.h / 2.0), portrait);
        assert_eq!(back, (r.x + r.w / 2.0, r.y + r.h / 2.0), "{rot:?}");
        let (w, h) = if rot.is_landscape() { (r.h, r.w) } else { (r.w, r.h) };
        assert_eq!((t.w, t.h), (w, h), "{rot:?}");
    }
    let land = Rotation::TopToRight.orient(portrait);
    assert_eq!(Rotation::TopToRight.tree_rect(r, land), Rotation::TopToRight.screen_rect(r, land));
    assert_eq!(Rotation::TopToLeft.tree_rect(r, land), Rotation::TopToLeft.screen_rect(r, land));
    assert_eq!(Rotation::UpsideDown.tree_rect(r, portrait), r, "WDA trees stay as they are upside down");
    assert_ne!(Rotation::UpsideDown.screen_rect(r, portrait), r);
}

/// B1-20: Unicode characters whose lowercase form expands in UTF-8 byte length (e.g. `'İ'` 2 bytes -> `"i\u{0307}"`
/// 3 bytes) must not be rejected by an ASCII byte-length shortcut in `find_shown_matching`.
#[test]
fn find_shown_matching_handles_unicode_case_expansion() {
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="390" height="844">
<XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="İ" x="10" y="20" width="100" height="30"/>
</XCUIElementTypeApplication>"#;
    let els = parse(xml, View { screen: ScreenSize { width: 390.0, height: 844.0 }, rotation: None });
    assert_eq!(els.len(), 1);
    assert_eq!(els[0].label.len(), 2);
    assert_eq!("İ".to_lowercase().len(), 3);
    // Contains mode exercises `shown_contains` -> `contains_lowercased("İ", "i\u{0307}")`.
    let sel = Selector { text: "İ", mode: MatchMode::Contains, ..Default::default() };
    assert_eq!(find_shown_matching(&els, sel).len(), 1);
    // Also matches when searching with the already-lowercased 3-byte form `"i\u{0307}"`.
    let sel_lower = Selector { text: "i\u{0307}", mode: MatchMode::Contains, ..Default::default() };
    assert_eq!(find_shown_matching(&els, sel_lower).len(), 1);
}

#[test]
fn within_scopes_to_unlabeled_row_cell_and_prefers_exact_anchor() {
    let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
  <XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="100" width="430" height="700">
    <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="100" width="430" height="60">
      <XCUIElementTypeOther type="XCUIElementTypeOther" x="0" y="100" width="430" height="60">
        <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Alice Chen" x="20" y="120" width="120" height="20"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del.alice.chen" x="340" y="110" width="70" height="40"/>
      </XCUIElementTypeOther>
    </XCUIElementTypeCell>
    <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="160" width="430" height="60">
      <XCUIElementTypeOther type="XCUIElementTypeOther" x="0" y="160" width="430" height="60">
        <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Alice" x="20" y="180" width="100" height="20"/>
        <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del.alice" x="340" y="170" width="70" height="40"/>
      </XCUIElementTypeOther>
    </XCUIElementTypeCell>
    <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="220" width="430" height="60">
      <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Bob" x="20" y="240" width="100" height="20"/>
      <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del.bob" x="340" y="230" width="70" height="40"/>
    </XCUIElementTypeCell>
  </XCUIElementTypeTable>
</XCUIElementTypeApplication>"#;
    let tree = parse_tree(xml, SCREEN);
    // Exact anchor "Alice" wins over "Alice Chen" and returns only Alice's Delete button
    let alice = tree.find_matching(Selector { text: "Delete", within: Some("Alice"), ..Default::default() });
    assert_eq!(alice.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["del.alice"]);
    // Substring anchor "Chen" falls back to substring and scopes to Alice Chen's cell only
    let chen = tree.find_matching(Selector { text: "Delete", within: Some("chen"), ..Default::default() });
    assert_eq!(chen.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["del.alice.chen"]);
    // Bob's row
    let bob = tree.find_matching(Selector { text: "Delete", within: Some("Bob"), ..Default::default() });
    assert_eq!(bob.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["del.bob"]);
    // Non-existent row returns empty (never leaks across the table)
    let missing = tree.find_matching(Selector { text: "Delete", within: Some("Charlie"), ..Default::default() });
    assert!(missing.is_empty());
}

#[test]
fn within_and_within_kind_scope_dialogs_bars_and_real_fixtures() {
    // 1. Alert dialog overlaying page buttons with identical labels
    let dialog_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
  <XCUIElementTypeNavigationBar type="XCUIElementTypeNavigationBar" name="Contacts" x="0" y="44" width="430" height="44">
    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="nav.delete" x="360" y="44" width="60" height="44"/>
  </XCUIElementTypeNavigationBar>
  <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="page.delete" x="150" y="400" width="120" height="44"/>
  <XCUIElementTypeAlert type="XCUIElementTypeAlert" x="50" y="340" width="330" height="180">
    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Delete contact?" x="80" y="360" width="270" height="30"/>
    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Cancel" name="alert.cancel" x="60" y="460" width="140" height="44"/>
    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="alert.delete" x="220" y="460" width="140" height="44"/>
  </XCUIElementTypeAlert>
  <XCUIElementTypeTabBar type="XCUIElementTypeTabBar" x="0" y="849" width="430" height="83">
    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Contacts" name="tab.contacts" x="10" y="855" width="90" height="44"/>
  </XCUIElementTypeTabBar>
</XCUIElementTypeApplication>"#;
    let tree = parse_tree(dialog_xml, SCREEN);
    // By within_kind alone (with XCUIElementType prefix and case-insensitive)
    let in_alert = tree.find_matching(Selector {
        text: "Delete",
        within_kind: Some("XCUIElementTypeAlert"),
        ..Default::default()
    });
    assert_eq!(in_alert.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["alert.delete"]);
    // By unlabeled alert's child title text
    let by_title =
        tree.find_matching(Selector { text: "Delete", within: Some("Delete contact?"), ..Default::default() });
    assert_eq!(by_title.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["alert.delete"]);
    // NavigationBar matched directly by name
    let in_nav = tree.find_matching(Selector { text: "Delete", within: Some("Contacts"), ..Default::default() });
    assert_eq!(in_nav.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["nav.delete"]);
    // TabBar matched by within_kind alone
    let in_tab = tree.find_matching(Selector { text: "Contacts", within_kind: Some("tabbar"), ..Default::default() });
    assert_eq!(in_tab.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["tab.contacts"]);

    // 2. Real iPad WDA fixture: toggle switch inside Airplane Mode row & sidebar CollectionView
    let ipad_xml = include_str!("../tests/fixtures/ipad-settings-sidebar-landscape.xml");
    let ipad = parse_tree(ipad_xml, IPAD_LAND);
    let toggle =
        ipad.find_matching(Selector {
            text: "", kind: Some("Switch"), within: Some("飞行模式"), ..Default::default()
        });
    assert_eq!(toggle.len(), 1);
    // Inner toggle sits on the right side of the row (x ~ 268), not the row container center (~170)
    assert!(toggle[0].center.0 > 230, "expected inner toggle switch, got {:?}", toggle[0]);
    let sidebar_bt = ipad.find_matching(Selector { text: "蓝牙", within: Some("边栏"), ..Default::default() });
    assert!(!sidebar_bt.is_empty());
    assert!(sidebar_bt.iter().all(|e| e.center.0 < 330));

    // 3. Real iOS 27 native AX flat fixture: SearchField geometrically encloses sibling Dictate button
    let native_xml = include_str!("../tests/fixtures/settings-floating-search-native-ios27.xml");
    let native = parse_tree(native_xml, SCREEN);
    let dictate = native.find_matching(Selector {
        text: "听写",
        within: Some("搜索"),
        within_kind: Some("SearchField"),
        ..Default::default()
    });
    assert_eq!(dictate.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Dictate"]);
}

#[test]
fn within_handles_flat_native_rows_and_isolates_split_columns() {
    // Flat native AX tree (no Cell wrappers): Alice & Bob rows with sibling Delete buttons
    let flat_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
  <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Alice" x="20" y="200" width="120" height="22"/>
  <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del.alice" x="340" y="192" width="70" height="38"/>
  <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Bob" x="20" y="260" width="120" height="22"/>
  <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del.bob" x="340" y="252" width="70" height="38"/>
</XCUIElementTypeApplication>"#;
    let flat = parse_tree(flat_xml, SCREEN);
    let alice = flat.find_matching(Selector { text: "Delete", within: Some("Alice"), ..Default::default() });
    assert_eq!(alice.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["del.alice"]);
    let bob = flat.find_matching(Selector { text: "Delete", within: Some("Bob"), ..Default::default() });
    assert_eq!(bob.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["del.bob"]);

    // Split view: left sidebar CollectionView and right detail Table have items at the exact same y
    let split_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="1024" height="768">
  <XCUIElementTypeCollectionView type="XCUIElementTypeCollectionView" x="10" y="32" width="320" height="726">
    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Wi-Fi" x="26" y="200" width="120" height="24"/>
  </XCUIElementTypeCollectionView>
  <XCUIElementTypeTable type="XCUIElementTypeTable" x="346" y="32" width="668" height="726">
    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="detail.delete" x="900" y="192" width="80" height="40"/>
  </XCUIElementTypeTable>
</XCUIElementTypeApplication>"#;
    let split = parse_tree(split_xml, IPAD_LAND);
    // Flat-row fallback must NOT cross from sidebar CollectionView into detail Table at the same y
    let cross = split.find_matching(Selector { text: "Delete", within: Some("Wi-Fi"), ..Default::default() });
    assert!(cross.is_empty(), "split-view columns must not cross-match: {cross:?}");

    let completely_flat = split_xml
        .lines()
        .filter(|line| !line.contains("CollectionView") && !line.contains("Table"))
        .collect::<String>();
    for x in [900, 350] {
        let xml = completely_flat.replace("x=\"900\"", &format!("x=\"{x}\""));
        let flat = parse_tree(&xml, IPAD_LAND);
        assert!(
            flat.find_matching(Selector { text: "Delete", within: Some("Wi-Fi"), ..Default::default() }).is_empty()
        );
    }

    // Near-full-screen unlabeled Group must not absorb unrelated rows when implicitly scoping by anchor text
    let big_group_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
  <XCUIElementTypeGroup type="XCUIElementTypeGroup" x="0" y="0" width="430" height="900">
    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Alice" x="20" y="200" width="120" height="22"/>
    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del.alice" x="340" y="192" width="70" height="38"/>
    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Bob" x="20" y="300" width="120" height="22"/>
    <XCUIElementTypeButton type="XCUIElementTypeButton" label="Delete" name="del.bob" x="340" y="292" width="70" height="38"/>
  </XCUIElementTypeGroup>
</XCUIElementTypeApplication>"#;
    let big = parse_tree(big_group_xml, SCREEN);
    let only_alice = big.find_matching(Selector { text: "Delete", within: Some("Alice"), ..Default::default() });
    assert_eq!(only_alice.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["del.alice"]);

    for wrapper in ["Group", "LayoutItem", "Table"] {
        let xml = big_group_xml
            .replace("Group", wrapper)
            .replace("width=\"430\" height=\"900\"", "width=\"410\" height=\"600\"");
        let xml = xml
            .replace("height=\"932\">", "height=\"932\"><Sheet x=\"0\" y=\"0\" width=\"430\" height=\"900\">")
            .replace("</XCUIElementTypeApplication>", "</Sheet></XCUIElementTypeApplication>");
        let tree = parse_tree(&xml, SCREEN);
        let rows = tree.find_matching(Selector { text: "Delete", within: Some("Alice"), ..Default::default() });
        assert_eq!(rows.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["del.alice"], "{wrapper}");
    }

    // find_shown_matching with within still ignores typed text inside an editable SearchField
    let search_xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
  <XCUIElementTypeSheet type="XCUIElementTypeSheet" x="0" y="200" width="430" height="600">
    <XCUIElementTypeSearchField type="XCUIElementTypeSearchField" label="Tokyo" value="Tokyo" x="20" y="220" width="390" height="40"/>
  </XCUIElementTypeSheet>
</XCUIElementTypeApplication>"#;
    let search = parse_tree(search_xml, SCREEN);
    assert!(
        search
            .find_shown_matching(Selector { text: "Tokyo", within_kind: Some("Sheet"), ..Default::default() })
            .is_empty()
    );
}

/// A digit found in two places can't be pressed: no keypad
#[test]
fn keypad_with_a_digit_in_two_places_is_refused() {
    let mut keys: Vec<_> = (0..10).map(|d| key(&d.to_string(), phone(d), "Key")).collect();
    keys.push(key("5", (500, 500), "Key"));
    assert!(keypad(&keys).is_none());
    // the same key read twice at its place is one key
    let mut keys: Vec<_> = (0..10).map(|d| key(&d.to_string(), phone(d), "Key")).collect();
    keys.push(key("5", phone(5), "Key"));
    assert_eq!(keypad(&keys).unwrap()[5], phone(5));
}

/// An English lock screen notification button such as "3 Notifications" isn't a key: the ten Key elements win,
/// wherever the button is in the tree
#[test]
fn notification_button_with_a_digit_does_not_take_a_key() {
    let mut keys = vec![key("3 Notifications", (999, 50), "Button")];
    keys.extend((0..10).map(|d| key(&d.to_string(), phone(d), "Key")));
    assert_eq!(keypad(&keys).unwrap()[3], phone(3));
    // with Button keys ("3 DEF") the button is a second 3: refused, not guessed
    let mut keys = vec![key("3 Notifications", (999, 50), "Button")];
    keys.extend((0..10).map(|d| key(&format!("{d} ABC"), phone(d), "Button")));
    assert!(keypad(&keys).is_none());
}

/// The keypad as the daemon read it from a foldable iPhone held sideways (iPhone19,4 inner display, iOS 27.2.1,
/// 2026-12-14), in the panel's portrait points: 1 2 3 up a column, 0 to the right of 8. Not turned to the screen,
/// it is no phone keypad, and no key may be pressed
#[test]
fn sideways_keypad_in_portrait_points_is_refused() {
    let logged = [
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
    let keys: Vec<_> = (0..10).map(|d| key(&d.to_string(), logged[d], "Key")).collect();
    assert!(keypad(&keys).is_none());
}

#[test]
fn nested_input_echo_is_neither_a_wait_result_nor_a_scope_title() {
    let tree = parse_tree(
        r#"<Application x="0" y="0" width="430" height="932">
            <Sheet x="10" y="180" width="410" height="400">
                <SearchField label="Search" value="Alice" x="20" y="200" width="390" height="40">
                    <StaticText label="Alice" x="35" y="210" width="80" height="20"/>
                </SearchField>
                <Button label="Save" x="200" y="420" width="140" height="44"/>
            </Sheet>
        </Application>"#,
        SCREEN,
    );
    let sheet = Selector { within_kind: Some("Sheet"), ..Default::default() };
    for text in ["Alice", "ali"] {
        assert!(tree.find_shown_matching(Selector { text, ..sheet }).is_empty());
        assert!(tree.find_shown_matching(Selector { text: "Save", within: Some(text), ..sheet }).is_empty());
    }
    assert_eq!(tree.find_shown_matching(Selector { text: "Save", within: Some("Search"), ..sheet }).len(), 1);
}

/// Without a scope, a StaticText echoing typed text (proven via `placeholderValue` or native AX placeholder metadata)
/// is no wait result: it stays uncertain. Real placeholders on fields with or without `name`/`label` still match, and
/// WDA trees without `placeholderValue` preserve #411 so named/labelled placeholders never time out.
#[test]
fn unscoped_wait_does_not_accept_a_search_term_echoed_by_top_level_children() {
    // 1. Confirmed typed echo (`placeholderValue` differs from `value`): rejected & uncertain in unscoped wait.
    let typed = parse_tree(
        r#"<Application x="0" y="0" width="430" height="932">
            <Sheet x="10" y="180" width="410" height="400">
                <SearchField label="Search" placeholderValue="Search" value="Alice" x="20" y="200" width="390" height="40">
                    <StaticText label="Alice" x="35" y="210" width="80" height="20"/>
                </SearchField>
                <Button label="Save" x="200" y="420" width="140" height="44"/>
            </Sheet>
        </Application>"#,
        SCREEN,
    );
    for text in ["Alice", "ali"] {
        assert!(typed.find_shown_matching(Selector::text(text)).is_empty(), "{text} echoed is no result");
        assert!(typed.scope_unsure(Selector::text(text), true), "{text} echoed must stay uncertain");
    }
    // the field's own label and a real result still count
    assert_eq!(typed.find_shown_matching(Selector::text("Search")).len(), 1);
    assert_eq!(typed.find_shown_matching(Selector::text("Save")).len(), 1);
    assert!(!typed.scope_unsure(Selector::text("Save"), true));

    // 2. Named/labelled field showing its real placeholder (`placeholderValue == value`): MUST match in unscoped wait.
    let labelled_ph = parse_tree(
        r#"<Application x="0" y="0" width="430" height="932">
            <TextField name="emailField" label="Email address" placeholderValue="Email" value="Email" x="20" y="200" width="390" height="44">
                <StaticText label="Email" x="35" y="210" width="80" height="20"/>
            </TextField>
        </Application>"#,
        SCREEN,
    );
    assert_eq!(labelled_ph.find_shown_matching(Selector::text("Email")).len(), 1);

    // 3. WDA XML without `placeholderValue` (excluded by SOURCE_EXCLUDED): named field placeholder MUST still match.
    let named_no_attr = parse_tree(
        r#"<Application x="0" y="0" width="430" height="932">
            <TextField name="emailField" value="Email" x="20" y="200" width="390" height="44">
                <StaticText label="Email" x="35" y="210" width="80" height="20"/>
            </TextField>
        </Application>"#,
        SCREEN,
    );
    assert_eq!(named_no_attr.find_shown_matching(Selector::text("Email")).len(), 1);
}

#[test]
fn scope_prefers_an_elided_exact_title_and_excludes_nested_anchors() {
    let tree = parse_tree(
        r#"<Application x="0" y="0" width="430" height="932">
      <Cell label="Alice Chen" x="10" y="100" width="400" height="60">
        <Button label="Delete" name="chen" x="300" y="110" width="90" height="40"/>
      </Cell>
      <Cell label="Alice, Online" x="10" y="200" width="400" height="60">
        <StaticText label="Alice" x="20" y="210" width="80" height="20"/>
        <Button label="Delete" name="alice" x="300" y="210" width="90" height="40"/>
      </Cell>
    </Application>"#,
        SCREEN,
    );
    let sel = Selector {
        text: "Delete",
        within: Some("Alice"),
        within_kind: Some("Cell"),
        mode: MatchMode::Exact,
        ..Default::default()
    };
    assert_eq!(tree.find_matching(sel).iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["alice"]);
    assert_eq!(tree.find_shown_matching(sel).len(), 1);
    assert!(tree.find_matching(Selector { within: Some("Ali"), ..sel }).is_empty());
    let wallet = parse_tree(WALLET_IOS27, SCREEN);
    let switches =
        wallet.find_matching(Selector { within: Some("蜂窝数据"), kind: Some("Switch"), ..Default::default() });
    assert_eq!(switches.iter().map(|e| e.center.0).collect::<Vec<_>>(), [360]);
}

#[test]
fn flat_scope_uses_only_following_siblings_and_never_crosses_an_overlay() {
    let xml = r#"<Application x="0" y="0" width="430" height="932">
      <Button label="Delete" name="page" x="60" y="420" width="90" height="40"/>
      <Alert x="40" y="300" width="350" height="200"/>
      <StaticText label="Remove Alice?" x="60" y="340" width="200" height="25"/>
      <Button label="Delete" name="dialog" x="180" y="420" width="90" height="40"/>
    </Application>"#;
    let tree = parse_tree(xml, SCREEN);
    for within in [None, Some("Remove Alice?")] {
        let sel = Selector { text: "Delete", within, within_kind: Some("Alert"), ..Default::default() };
        assert_eq!(tree.find_matching(sel).iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["dialog"]);
        assert_eq!(tree.find_shown_matching(sel).len(), 1);
    }
    let covered =
        xml.replace("<Alert ", r#"<SearchField label="Search" x="40" y="410" width="350" height="60"/><Alert "#);
    let flat = parse_tree(&covered, SCREEN);
    assert!(flat.find_matching(Selector { text: "Delete", within: Some("Search"), ..Default::default() }).is_empty());
    let nested = parse_tree(
        r#"<Application x="0" y="0" width="430" height="932">
      <Window x="0" y="0" width="430" height="932">
        <SearchField label="Search" x="20" y="400" width="390" height="60"/>
        <Alert x="40" y="300" width="350" height="200">
          <Button label="Delete" x="180" y="410" width="90" height="40"/>
        </Alert>
      </Window>
    </Application>"#,
        SCREEN,
    );
    assert!(nested.find_matching(Selector { text: "Delete", within: Some("Search"), ..Default::default() }).is_empty());
}

fn flat(body: &str, screen: ScreenSize) -> Tree {
    parse_tree(
        &format!(
            r#"<Application x="0" y="0" width="{}" height="{}">{body}</Application>"#,
            screen.width, screen.height
        ),
        screen,
    )
}

fn centers(found: Vec<&Element>) -> Vec<i64> {
    found.iter().map(|e| e.center.0).collect()
}

fn within<'a>(text: &'a str, title: &'a str) -> Selector<'a> {
    Selector { text, within: Some(title), ..Default::default() }
}

/// `Alice [Follow]  Bob [Follow]` on one line: each button goes with the title next to it, or with none
#[test]
fn a_flat_row_with_two_titles_gives_each_its_own_button() {
    let row = |a: &str, b: &str| {
        flat(
            &format!(
                r#"<StaticText label="Alice" x="16" y="300" width="50" height="30"/>
                <Button label="{a}" x="75" y="300" width="70" height="30"/>
                <StaticText label="Bob" x="215" y="300" width="50" height="30"/>
                <Button label="{b}" x="275" y="300" width="70" height="30"/>"#
            ),
            SCREEN,
        )
    };
    let tree = row("Follow", "Follow");
    assert_eq!(centers(tree.find_matching(within("Follow", "Alice"))), [110]);
    assert_eq!(centers(tree.find_matching(within("Follow", "Bob"))), [310]);
    // only the other one's button is left: not taken, and not reported as gone either
    let tree = row("Following", "Follow");
    let exact = Selector { mode: MatchMode::Exact, ..within("Follow", "Alice") };
    assert!(tree.find_matching(exact).is_empty());
    assert!(tree.scope_unsure(exact, false) && tree.scope_unsure(exact, true));
    // a status between the title and the button is part of the row, also with two such items on the line
    let tree = flat(
        r#"<StaticText label="Alice" x="10" y="300" width="40" height="30"/><StaticText label="Online" x="55" y="300" width="50" height="30"/>
        <Button label="Follow" x="110" y="300" width="60" height="30"/><StaticText label="Bob" x="220" y="300" width="40" height="30"/>
        <StaticText label="Away" x="265" y="300" width="50" height="30"/><Button label="Follow" x="320" y="300" width="60" height="30"/>"#,
        SCREEN,
    );
    assert_eq!(centers(tree.find_matching(within("Follow", "Alice"))), [140]);
    assert_eq!(centers(tree.find_matching(within("Follow", "Bob"))), [350]);
    // titles that are buttons themselves tell nothing: refused rather than guessed
    let tree = flat(
        r#"<Button label="Alice" x="16" y="300" width="50" height="30"/><Button label="Follow" x="75" y="300" width="70" height="30"/>
        <Button label="Bob" x="215" y="300" width="50" height="30"/><Button label="Follow" x="275" y="300" width="70" height="30"/>"#,
        SCREEN,
    );
    assert!(tree.find_matching(within("Follow", "Bob")).is_empty());
    assert!(tree.scope_unsure(within("Follow", "Bob"), false));
    // still there for a wait
    assert!(!tree.find_shown_matching(within("Follow", "Bob")).is_empty());
}

#[test]
fn a_wide_flat_row_is_unsure_not_absent() {
    let body = r#"<StaticText label="Alice" x="60" y="200" width="80" height="30"/>
        <StaticText label="Uploading" x="200" y="200" width="90" height="30"/>
        <StaticText label="Done" x="200" y="300" width="90" height="30"/>"#;
    let sel = within("Uploading", "Alice");
    let narrow = flat(body, SCREEN);
    assert_eq!(narrow.find_shown_matching(sel).len(), 1);
    let wide = flat(body, ScreenSize { width: 932.0, height: 430.0 });
    assert!(wide.find_shown_matching(sel).is_empty() && wide.scope_unsure(sel, true));
    // on another line, or without the row: absent for sure
    for sel in [within("Done", "Alice"), within("Uploading", "Bob")] {
        assert!(!wide.scope_unsure(sel, true), "{sel:?}");
    }
}

/// A field's placeholder comes as its value, and again as a text inside it
#[test]
fn a_placeholder_inside_a_field_still_counts_without_a_scope() {
    let tree = flat(
        r#"<Sheet x="0" y="200" width="430" height="400"><TextField value="Email" x="20" y="300" width="390" height="44">
            <StaticText label="Email" x="30" y="305" width="100" height="30"/></TextField></Sheet>"#,
        SCREEN,
    );
    assert_eq!(tree.find_shown_matching(Selector::text("Email")).len(), 1);
    let scoped = Selector { text: "Email", within_kind: Some("Sheet"), ..Default::default() };
    assert!(tree.find_shown_matching(scoped).is_empty() && tree.scope_unsure(scoped, true));
}

#[test]
fn a_control_that_carries_the_title_itself_is_found() {
    let native = parse_tree(include_str!("../tests/fixtures/settings-floating-search-native-ios27.xml"), SCREEN);
    let vpn = Selector { kind: Some("Switch"), ..within("", "VPN") };
    let found = native.find_matching(vpn);
    assert_eq!(found.iter().map(|e| e.label.as_str()).collect::<Vec<_>>(), ["VPN"]);
    assert!(native.matched_scope(vpn, found[0]).is_some(), "the tap rechecks the scope");
    assert_eq!(native.find_shown_matching(vpn).len(), 1);

    let cell = flat(
        r#"<Table x="0" y="100" width="430" height="700"><Cell x="0" y="300" width="430" height="52">
            <StaticText label="Wi-Fi" x="20" y="310" width="100" height="30"/>
            <Switch label="Wi-Fi" value="0" x="350" y="310" width="60" height="30"/></Cell></Table>"#,
        SCREEN,
    );
    assert_eq!(centers(cell.find_matching(Selector { kind: Some("Switch"), ..within("", "Wi-Fi") })), [380]);
    // the title itself is still no target
    assert!(cell.find_matching(within("Wi-Fi", "Wi-Fi")).is_empty());
    assert!(cell.find_matching(Selector { kind: Some("StaticText"), ..within("", "Wi-Fi") }).is_empty());

    let named = flat(
        r#"<StaticText label="Alice Chen" x="20" y="300" width="100" height="30"/>
        <Button label="Delete Alice Chen" x="250" y="300" width="150" height="30"/>"#,
        SCREEN,
    );
    assert_eq!(centers(named.find_matching(within("Delete", "Alice"))), [325]);
    // another control in the row is preferred, and one that may be in it isn't replaced by the title's own button
    let body = r#"<Button label="Alice" x="20" y="300" width="100" height="30"/><Button label="More" x="300" y="300" width="60" height="30"/>"#;
    let button = Selector { kind: Some("Button"), ..within("", "Alice") };
    assert_eq!(centers(flat(body, SCREEN).find_matching(button)), [330]);
    assert!(flat(body, IPAD_LAND).find_matching(button).is_empty());
}

#[test]
fn a_name_typed_into_a_search_field_does_not_hide_the_result_row() {
    for label in ["Search", "Alice"] {
        let tree = flat(
            &format!(
                r#"<SearchField label="{label}" value="Alice" x="16" y="60" width="398" height="40">
                    <StaticText label="Alice" x="30" y="65" width="80" height="30"/>
                    <Button label="Clear text" x="380" y="65" width="30" height="30"/></SearchField>
                <Table x="0" y="110" width="430" height="700"><Cell x="0" y="120" width="430" height="60">
                    <StaticText label="Alice Chen" x="20" y="130" width="150" height="30"/>
                    <Button label="Delete" x="340" y="130" width="70" height="40"/></Cell></Table>"#
            ),
            SCREEN,
        );
        let sel = within("Delete", "Alice");
        assert_eq!(centers(tree.find_matching(sel)), [375], "{label}");
        assert_eq!(tree.find_shown_matching(sel).len(), 1, "{label}");
        assert!(tree.find_matching(within("Clear text", "Alice")).is_empty(), "{label}");
    }
}

#[test]
fn a_title_inside_a_button_stands_for_that_buttons_row() {
    let body = r#"<Button label="Alice, Online" x="16" y="300" width="250" height="44">
            <StaticText label="Alice" x="20" y="305" width="60" height="30"/></Button>
        <Button label="Delete" x="330" y="300" width="80" height="44"/>
        <Button label="Alice Chen, Online" x="16" y="400" width="250" height="44">
            <StaticText label="Alice Chen" x="20" y="405" width="60" height="30"/></Button>
        <Button label="Delete" x="331" y="400" width="80" height="44"/>"#;
    let tree = flat(body, SCREEN);
    assert_eq!(centers(tree.find_matching(within("Delete", "Alice"))), [370]);
    assert_eq!(centers(tree.find_matching(within("Delete", "Alice Chen"))), [371]);
    // Alice's own row has no such button: another Alice's is not taken for it
    let tree = flat(&body.replacen("Delete", "Edit", 1), SCREEN);
    assert!(tree.find_matching(within("Delete", "Alice")).is_empty());
}

/// What a scope is told apart by: its title and the target's own row, not running seconds or other rows
#[test]
fn a_scopes_identity_ignores_running_seconds_and_other_rows_only() {
    let alert = |title: &str, text: &str| {
        let tree = flat(
            &format!(
                r#"<Alert x="50" y="300" width="330" height="200"><StaticText label="{title}" x="60" y="310" width="200" height="30"/>
                <StaticText label="{text}" x="60" y="350" width="200" height="30"/>
                <Button label="Delete" x="60" y="430" width="200" height="44"/></Alert>"#
            ),
            SCREEN,
        );
        let sel = Selector { text: "Delete", within_kind: Some("Alert"), ..Default::default() };
        tree.matched_scope(sel, tree.find_matching(sel)[0]).unwrap().identity
    };
    for (a, b) in [("59 s", "58 s"), ("还剩 59 秒", "还剩 8 秒"), ("2 分钟前", "3 分钟前"), ("2 min ago", "3 min ago")]
    {
        assert_eq!(alert("Sure?", a), alert("Sure?", b), "{a} {b}");
    }
    // read between two of its values, the running time is missing altogether
    assert_eq!(alert("Sure?", "59 s"), alert("Sure?", ""));
    for (a, b) in [("¥10", "¥100"), ("Alice", "Bob"), ("7:00", "8:00"), ("iPhone 5s", "iPhone 6s"), ("10%", "20%")] {
        assert_ne!(alert("Sure?", a), alert("Sure?", b), "{a} {b}");
    }
    assert_ne!(alert("Alice", ""), alert("Bob", ""));

    let table = |titles: &[&str], cells: bool| {
        let rows: String = titles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let y = 200 + 60 * i;
                let row = format!(
                    r#"<StaticText label="{t}" x="20" y="{y}" width="100" height="30"/><Button label="Delete" x="250" y="{y}" width="80" height="30"/>"#
                );
                if cells { format!(r#"<Cell x="0" y="{y}" width="430" height="50">{row}</Cell>"#) } else { row }
            })
            .collect();
        let tree = flat(&format!(r#"<Table x="0" y="100" width="430" height="700">{rows}</Table>"#), SCREEN);
        let sel = Selector { text: "Delete", within_kind: Some("Table"), ..Default::default() };
        let scope = tree.matched_scope(sel, tree.find_matching(sel)[1]).unwrap();
        assert_eq!(scope.description, titles[1]);
        scope.identity
    };
    for cells in [true, false] {
        assert_eq!(table(&["A", "Alice"], cells), table(&["B", "Alice", "C"], cells), "cells: {cells}");
        assert_ne!(table(&["A", "Alice"], cells), table(&["A", "Bob"], cells), "cells: {cells}");
    }
}

#[test]
fn redacted_for_output_redacts_elements_and_blocker_names_without_mutating_original() {
    let xml = r#"
        <XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
            <XCUIElementTypeButton type="XCUIElementTypeButton" label="下一步" x="50" y="80" width="330" height="50"/>
            <XCUIElementTypeAlert type="XCUIElementTypeAlert" label="短信验证码 482910，5分钟内有效" x="20" y="60" width="390" height="90">
                <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="您的验证码是 482910，5分钟内有效" x="30" y="75" width="370" height="40"/>
            </XCUIElementTypeAlert>
        </XCUIElementTypeApplication>
    "#;
    let orig = parse_tree(xml, SCREEN);
    let redacted = orig.redacted_for_output();

    // Original tree stays completely untouched (for internal callers / cache / unlock).
    assert!(orig.elements.iter().any(|e| e.label.contains("482910")));
    assert!(!orig.find_matching(Selector::text("482910")).is_empty());

    // Redacted tree hides OTP everywhere, blocks text search oracle, and redacts blocker name in TapPoint::Covered.
    assert!(!redacted.elements.iter().any(|e| e.label.contains("482910")), "{:?}", redacted.elements);
    assert!(redacted.elements.iter().any(|e| e.label.contains("[OTP_REDACTED]")), "{:?}", redacted.elements);
    assert!(redacted.find_matching(Selector::text("482910")).is_empty(), "search oracle must not match redacted OTP");
    assert!(
        redacted.find_shown_matching(Selector::text("482910")).is_empty(),
        "wait_for oracle must not match redacted OTP"
    );
    let btn = redacted.find_matching(Selector::text("下一步"))[0];
    match redacted.tap_point(btn) {
        TapPoint::Covered { by } | TapPoint::Moved { by, .. } => {
            assert!(!by.contains("482910"), "Blocker.name leaked OTP: {by}");
            assert!(by.contains("[OTP_REDACTED]"), "Blocker.name should contain placeholder: {by}");
        }
        TapPoint::Center(_) => panic!("expected button under alert to be covered by blocker"),
    }
}

/// #471: the log of a keypad without a known passcode field shows what the field could be, not the text of other
/// elements (a lock screen can show notifications) nor the digit keys
#[test]
fn passcode_field_clues_show_candidates_only() {
    let portrait = View { screen: ScreenSize { width: 768.0, height: 1024.0 }, rotation: Some(Rotation::Portrait) };
    let mut els = parse(IPAD_PIN_P, portrait);
    let field = els.iter_mut().find(|e| e.kind == "SecureTextField").unwrap();
    field.kind = "TextField".into();
    field.label = "Поле".into();
    field.value = "0/6".into();
    let mut notification = field.clone();
    notification.kind = "StaticText".into();
    notification.label = "a private message".into();
    notification.value = String::new();
    els.push(notification);
    assert_eq!(passcode_field(&els), None);

    let clues = passcode_field_clues(&els);
    assert!(clues.contains(r#"TextField(label="Поле""#) && clues.contains(r#"value="0/6""#), "{clues}");
    assert!(clues.ends_with("StaticText") && !clues.contains("private"), "{clues}");
    assert!(!clues.contains("Key"), "{clues}");
}
