//! 锁屏：密码键盘的键位、密码栏、「使用密码」按钮、是哪种封面界面

use super::*;

/// 锁屏密码键盘上 0～9 各键的中心点；没找齐 10 个返回 None。
/// 找到了也不代表键盘在屏幕上——按键后要核对密码栏的已输入位数。
/// 键位不像电话键盘时也返回 None（见 `keypad_layout_ok`）。
/// 每个数字必须正好认出一个键：只要 Key 类型的元素凑得齐 10 个就只用 Key（英文锁屏上 "3 Notifications" 这样的按钮
/// 占不了 3），同一数字仍在两个不同位置出现就不按（宁可调不出键盘，也不能按错键）
pub fn keypad(elements: &[Element]) -> Option<[(i64, i64); 10]> {
    let found = |kinds: &[&str]| {
        let mut keys: [Vec<(i64, i64)>; 10] = Default::default();
        for e in elements.iter().filter(|e| kinds.contains(&e.kind.as_str())) {
            if let Some(d) = [e.label.trim(), e.name.trim()].into_iter().find_map(digit_key_label) {
                keys[d].push(e.center);
            }
        }
        keys
    };
    let only_keys = found(&["Key"]);
    let keys = if only_keys.iter().all(|k| !k.is_empty()) { only_keys } else { found(&["Button", "Key"]) };
    let mut out = [(0, 0); 10];
    for (d, at) in keys.iter().enumerate() {
        let first = *at.first()?;
        // the same key read twice (at its place) is one key; a second place for one digit is not
        if at.iter().any(|p| (p.0 - first.0).abs() > KEY_TOL || (p.1 - first.1).abs() > KEY_TOL) {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "锁屏上数字 {d} 出现在不止一个位置，认不准是哪个键，不按：{at:?}",
                    "The lock screen shows digit {d} in more than one place, so its key is not certain, not pressing: {at:?}"
                )
            );
            return None;
        }
        out[d] = first;
    }
    if !keypad_layout_ok(&out) {
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!(
                "锁屏数字键的位置不像电话键盘（坐标可能没换算对），不按：{out:?}",
                "The lock screen keypad doesn't look like a phone keypad (coordinates may be converted wrongly), not pressing: {out:?}"
            )
        );
        return None;
    }
    Some(out)
}

/// 键的标签可能是 "2" 或 "2 ABC"；"10"、"3条通知" 这类锁屏上别的按钮不算
fn digit_key_label(t: &str) -> Option<usize> {
    let mut chars = t.chars();
    let (first, second) = (chars.next()?, chars.next());
    let d = first.to_digit(10)?;
    second.is_none_or(char::is_whitespace).then_some(d as usize)
}

/// 同一行（列）的键中心最多差这么多点
const KEY_TOL: i64 = 10;

/// 键位像电话键盘：1 2 3、4 5 6、7 8 9 三行各自同高、从左到右、自上而下，三列上下对齐，0 在 8 正下方。
/// 坐标换算错了（例如横屏时没把竖屏坐标转过来，1 2 3 会竖着排）就过不了：宁可调不出键盘，也不能按错键
fn keypad_layout_ok(k: &[(i64, i64); 10]) -> bool {
    let near = |a: i64, b: i64| (a - b).abs() <= KEY_TOL;
    let rows = [[1, 2, 3], [4, 5, 6], [7, 8, 9]];
    let rows_ok = rows.iter().all(|r| {
        near(k[r[0]].1, k[r[1]].1) && near(k[r[0]].1, k[r[2]].1) && k[r[0]].0 < k[r[1]].0 && k[r[1]].0 < k[r[2]].0
    });
    let cols_ok = (1..=3).all(|c| near(k[c].0, k[c + 3].0) && near(k[c].0, k[c + 6].0));
    rows_ok && cols_ok && k[1].1 < k[4].1 && k[4].1 < k[7].1 && near(k[0].0, k[8].0) && k[0].1 > k[8].1
}

/// 密码键盘右下角的按钮：有输入时是「删除」（每按一下删一位），没输入时是「取消」。
/// 标签随语言变，按位置认：和 9 同一列、在 9 下面的 Button（iPhone 上在 0 的右下，iPad 上和 0 同一行）
pub fn delete_key(elements: &[Element], pad: &[(i64, i64); 10]) -> Option<(i64, i64)> {
    let (col, row9) = (pad[9].0, pad[9].1);
    elements
        .iter()
        .filter(|e| e.kind == "Button" && (e.center.0 - col).abs() <= 10 && e.center.1 > row9 + 50)
        .map(|e| e.center)
        .next()
}

/// 有 Touch ID 的机型（iPad mini 5，iPadOS 26.6.1 真机）上滑后先是「触控 ID」提示，只有「使用密码」和「取消」两个按钮，
/// 树里没有数字键和密码栏，点「使用密码」才出键盘。返回它的中心。英文标签没在真机上核对过。
/// 别的语言认不出文字时按结构找：整棵树只有这两个按钮、上下叠在同一条竖线上，没有锁屏本身的标识（「按下主屏幕按钮
/// 以解锁」也是个按钮）和密码栏，「使用密码」在上（三个真机样本都是）。万一点成了「取消」，只是回到锁屏，不算输错密码
pub fn use_passcode_button(elements: &[Element]) -> Option<(i64, i64)> {
    let by_label = elements.iter().find(|e| {
        e.kind == "Button"
            && (USE_PASSCODE_LABELS.contains(&e.label.as_str()) || USE_PASSCODE_LABELS.contains(&e.name.as_str()))
    });
    if let Some(e) = by_label {
        return Some(e.center);
    }
    let buttons: Vec<&Element> = elements.iter().filter(|e| e.kind == "Button").collect();
    let stacked = |a: &Element, b: &Element| (a.center.0 - b.center.0).abs() <= 20 && a.center.1 != b.center.1;
    // the lock screen itself (its "press Home to unlock" is a button too, with a notification above it)
    let lock_screen = elements
        .iter()
        .any(|e| ["call-to-action-label", "proud-lock", "lockscreen-date-view"].contains(&e.name.as_str()));
    // the upper one: Use Passcode is above Cancel in every sample, whatever order the tree lists them in
    (buttons.len() == 2 && stacked(buttons[0], buttons[1]) && !lock_screen && passcode_field(elements).is_none())
        .then(|| buttons.iter().map(|b| b.center).min_by_key(|c| c.1))
        .flatten()
}

/// 「触控 ID」提示的结构，和界面语言无关：SpringBoard 的 `SBCoverSheetWindow` 里没有锁屏日期（不是锁屏本身，
/// 也不是通知中心），只有两个按钮。按钮上的字只认得中文和英文（[`USE_PASSCODE_LABELS`]），繁中、日、德、法……
/// 的系统上靠这个认出锁屏：认不出时把锁着的 iPad 当成了解锁的，之后不再查锁屏
pub(super) fn touch_id_prompt(src: &Source) -> bool {
    // two buttons exactly and no lock screen date: a read cut off may have lost the rest of either
    if src.incomplete {
        return false;
    }
    // the first element by that name: another kind of element called so isn't the window
    let Some(window) = src.nodes().find(|n| n.name == "SBCoverSheetWindow") else { return false };
    window.kind == "Window"
        && !window.nodes().any(|n| n.says("lockscreen-date-view"))
        && window.nodes().filter(|n| n.kind == "Button").count() == 2
}

/// 「触控 ID」提示上「使用密码」按钮的标签（英文的没在真机上核对过）
const USE_PASSCODE_LABELS: [&str; 3] = ["使用密码", "Use Passcode", "Enter Passcode"];

/// 元素树里锁屏密码栏的 (总位数, 已输入位数)
pub fn passcode_field(elements: &[Element]) -> Option<(u32, u32)> {
    elements.iter().filter(|e| e.kind == "SecureTextField").find_map(|e| parse_passcode_value(&e.value))
}

/// For the log when the keypad is up and [`passcode_field`] finds nothing: what could be the field in a language or
/// of a type it doesn't know. Text fields and elements with a number in their value are given with their text; the
/// rest by type only, since a lock screen can also show notifications
pub fn passcode_field_clues(elements: &[Element]) -> String {
    const MAX: usize = 60;
    let cut = |t: &str| t.chars().take(MAX).collect::<String>();
    let clues: Vec<String> = elements
        .iter()
        .filter(|e| e.kind != "Key" && [&e.label, &e.name].iter().all(|t| digit_key_label(t.trim()).is_none()))
        .map(|e| {
            if e.kind.ends_with("TextField") || e.value.chars().any(char::is_numeric) {
                format!("{}(label={:?} name={:?} value={:?})", e.kind, cut(&e.label), cut(&e.name), cut(&e.value))
            } else {
                e.kind.clone()
            }
        })
        .collect();
    clues.join(", ")
}

/// 锁屏密码栏的值形如「共6位数，已输入2位」或英文「0 of 6 values entered」，返回 (总位数, 已输入位数)。
/// 中文先说总位数，英、法、德、西语先说已输入几位（#174）；已输入位数不会超过总位数，所以大的是总位数，与语言无关。
/// 有的语言把已输入的 1 位、2 位写成单词，值里只剩总位数一个数字，见 [`ENTERED_AS_WORDS`]
pub fn parse_passcode_value(value: &str) -> Option<(u32, u32)> {
    static DIGITS: LazyLock<Regex> = LazyLock::new(|| regex(r"\d+"));
    let nums: Vec<u32> = DIGITS.find_iter(value).filter_map(|m| m.as_str().parse().ok()).collect();
    match nums[..] {
        [a, b] if a.max(b) > 0 => Some((a.max(b), a.min(b))),
        [total] => {
            let (_, entered) = ENTERED_AS_WORDS.iter().find(|(words, _)| value.contains(words))?;
            (total >= *entered).then_some((total, *entered))
        }
        _ => None,
    }
}

/// 写成单词的已输入位数，连同后面的「共……中的」，免得别的文字里碰巧有这个词。
/// 取自系统自带的文字（iOS 26.1 和 27.3.1），没在真机上核对过
const ENTERED_AS_WORDS: [(&str, u32); 5] = [
    ("אחד מתוך", 1),       // 希伯来语
    ("שני ערכים מתוך", 2), // 希伯来语，iOS 27
    ("שניים מתוך", 2),     // 希伯来语，iOS 26
    ("واحدة من", 1),       // 阿拉伯语，iOS 26
    ("قيمتين من", 2),      // 阿拉伯语，iOS 26
];

/// SpringBoard 元素树看到的是哪种「封面」界面。用来纠正 `/wda/locked`（见 `ictl_wda::WdaClient::locked`）。
/// 锁屏的标识（iOS 27 iPhone 和 iPadOS 26.6.1 iPad mini 5 真机样本）：
/// - Face ID 机型锁屏有锁图标 `proud-lock`（灵动岛里还有 `systemApertureElementIdentifierLock`），上滑后的密码键盘有 `passcode-view`
/// - Touch ID 机型没有锁图标，锁屏有 `call-to-action-label`（「按下主屏幕按钮以解锁」）；上滑后的「触控 ID」提示和数字键盘
///   都没有与语言无关的标识，只能认「使用密码」按钮和锁屏密码栏（值是「共6位数，已输入0位」这样的）
/// - 通知中心和锁屏是同一个界面（都有 `lockscreen-date-view`），但没有上面这些
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverSheet {
    Locked,
    NotificationCenter,
    None,
}

pub fn cover_sheet(src: &Source) -> CoverSheet {
    let lock_glyph = src.nodes().any(|n| {
        ["proud-lock", "passcode-view", "call-to-action-label"].iter().any(|m| n.says(m))
            || [&n.label, &n.name, &n.value].iter().any(|t| t.contains("systemApertureElementIdentifierLock"))
    });
    let use_passcode = src.nodes().any(|n| USE_PASSCODE_LABELS.contains(&n.label.as_str()));
    let passcode_field = src.nodes().any(|n| n.kind == "SecureTextField" && parse_passcode_value(&n.value).is_some());
    if lock_glyph || use_passcode || passcode_field || touch_id_prompt(src) {
        CoverSheet::Locked
    } else if src.nodes().any(|n| n.says("lockscreen-date-view")) {
        CoverSheet::NotificationCenter
    } else {
        CoverSheet::None
    }
}
