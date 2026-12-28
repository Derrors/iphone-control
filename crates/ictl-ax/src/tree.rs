//! Elements as remoteAXService describes them, and the trees the phone pushes.
//!
//! Attribute numbers are AccessibilityPlatformTranslation's, as iOS 27 answers them (not public; found in our own
//! rounds of experiments, `docs/dev/ios27-native.md`).

use std::collections::HashMap;
#[cfg(any(feature = "debug-cmds", test))]
use std::collections::HashSet;

use crate::archive::{Obj, ObjectRef};

pub mod attr {
    pub const ACTIVATION_POINT: i128 = 1;
    pub const ATTRIBUTED_LABEL: i128 = 3;
    pub const CHILDREN: i128 = 8;
    /// Children in VoiceOver's order
    pub const NAVIGATION_ORDER: i128 = 9;
    pub const FRAME: i128 = 21;
    pub const IDENTIFIER: i128 = 25;
    pub const IS_ELEMENT: i128 = 26;
    pub const ENABLED: i128 = 27;
    pub const FOCUSED: i128 = 28;
    pub const SELECTED: i128 = 30;
    pub const VISIBLE: i128 = 32;
    pub const LABEL: i128 = 33;
    pub const PLACEHOLDER: i128 = 42;
    /// Reverse-engineered `remoteAXService` protocol index: accessibility role (kept intentionally as protocol documentation)
    pub const ROLE: i128 = 45;
    /// Selected text range (`NSValue` with `NS.special = 4`, UTF-16 code-unit `location` and `length`; `location = 2147483647` when unset)
    pub const SELECTED_TEXT_RANGE: i128 = 47;
    pub const VALUE: i128 = 53;
    /// Raw accessibility value (iOS AX 5059): batched inside `AXUIElementCopyMultipleAttributeValues`,
    /// unlike [`VALUE`] (53) which triggers an unbatched per-element IPC fetch
    pub const RAW_VALUE: i128 = 54;
    /// XCUIElementType
    pub const AUTOMATION_TYPE: i128 = 61;
    pub const IS_REMOTE: i128 = 66;
    /// Reverse-engineered `remoteAXService` protocol index: remote host PID (kept intentionally as protocol documentation)
    pub const REMOTE_PID: i128 = 69;
    pub const TRAITS: i128 = 77;
    /// Currently selected text in a text input (empty string when only a caret is present)
    pub const SELECTED_TEXT: i128 = 86;
    /// Voice Control / active-keyboard input labels (`NSArray<NSString>`); on the `space` key this follows the active
    /// keyboard's own language (`"space"` for English even on a Chinese-locale phone, `"空格键"` for Simplified Pinyin)
    pub const USER_INPUT_LABELS: i128 = 87;

    /// What a walk asks of each element: batch-pure attributes that avoid unbatched per-node IPC fetches
    /// (`ENABLED`/27, `FOCUSED`/28, `VISIBLE`/32, `VALUE`/53, and unconditional `NAVIGATION_ORDER`/9).
    /// `enabled`, `selected`, and `focused` are derived from batched `TRAITS`/77, value comes from batched
    /// `RAW_VALUE`/54, and `NAVIGATION_ORDER`/9 is queried lazily only when `CHILDREN`/8 is empty on a root
    /// or remote/web container.
    pub const WALK: [i64; 8] = [
        CHILDREN as i64,
        FRAME as i64,
        IDENTIFIER as i64,
        LABEL as i64,
        PLACEHOLDER as i64,
        RAW_VALUE as i64,
        AUTOMATION_TYPE as i64,
        TRAITS as i64,
    ];

    /// What a single-element typing-field query asks: includes explicit input-state flags (`ENABLED`, `FOCUSED`,
    /// `VISIBLE`, `VALUE`) plus selection range/text (without children)
    pub const TYPING_FIELD: [i64; 12] = [
        FRAME as i64,
        IDENTIFIER as i64,
        ENABLED as i64,
        FOCUSED as i64,
        VISIBLE as i64,
        LABEL as i64,
        PLACEHOLDER as i64,
        VALUE as i64,
        AUTOMATION_TYPE as i64,
        TRAITS as i64,
        SELECTED_TEXT_RANGE as i64,
        SELECTED_TEXT as i64,
    ];

    /// What a keyboard tail scan asks of each element to inspect the `space` and return/submit keys
    pub const KEYBOARD_KEY: [i64; 7] = [
        CHILDREN as i64,
        NAVIGATION_ORDER as i64,
        IDENTIFIER as i64,
        LABEL as i64,
        AUTOMATION_TYPE as i64,
        TRAITS as i64,
        USER_INPUT_LABELS as i64,
    ];

    /// What an overlay walk asks of each element (same batch-pure set as [`WALK`])
    pub const OVERLAY: [i64; 8] = WALK;
}

/// UIAccessibilityTraits bits, private ones included (observed on iOS 27)
pub mod trait_bit {
    pub const BUTTON: u64 = 1;
    pub const LINK: u64 = 1 << 1;
    pub const IMAGE: u64 = 1 << 2;
    pub const SELECTED: u64 = 1 << 3;
    pub const KEYBOARD_KEY: u64 = 1 << 5;
    pub const STATIC_TEXT: u64 = 1 << 6;
    pub const NOT_ENABLED: u64 = 1 << 8;
    pub const SEARCH_FIELD: u64 = 1 << 10;
    pub const ADJUSTABLE: u64 = 1 << 12;
    /// Reverse-engineered `remoteAXService` protocol index: header trait bit (kept intentionally as protocol documentation)
    pub const HEADER: u64 = 1 << 16;
    pub const TEXT_FIELD: u64 = 1 << 18;
    /// A text field being edited: typed keys go into it. Set as that begins (Safari: about 0.4 s after the tap on a
    /// page's field, a native field at once; iPhone19,4, iOS 27.3). The focused attribute doesn't tell: while no field
    /// of a web page is edited, all of them read as focused
    pub const IS_EDITING: u64 = 1 << 21;
    /// SpringBoard's status bar items
    pub const STATUS_BAR: u64 = 1 << 23;
    /// Tab bar buttons (`UITabBarButton`, private `kAXTabButtonTrait`; observed on iPhone16,2 iOS 27.3).
    /// Unbatched `VALUE` (53) synthesizes `0`/`1` from [`SELECTED`] for these, whereas batched `RAW_VALUE` (54) omits it.
    pub const TAB_BUTTON: u64 = 1 << 28;
    /// A view showing another process's elements, which come right after it with frames relative to it
    pub const REMOTE_HOST: u64 = 1 << 34;
    pub const SWITCH: u64 = 1 << 53;
}

/// One element
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Element {
    pub object: Option<ObjectRef>,
    /// Index of the parent in the same list; None for the first element (the application)
    pub parent: Option<usize>,
    pub depth: usize,
    pub label: String,
    pub value: String,
    pub placeholder: String,
    pub identifier: String,
    /// x, y, width, height in screen points (for another process's elements: relative to their host, see
    /// [`crate::node`])
    pub frame: Option<(f64, f64, f64, f64)>,
    pub activation: Option<(f64, f64)>,
    /// XCUIElementType; 0 in the first tree pushed after a change
    pub xc_type: i64,
    pub traits: u64,
    pub is_element: bool,
    pub enabled: bool,
    pub selected: bool,
    pub focused: bool,
    pub visible: bool,
    pub remote: bool,
    /// Selected text range in UTF-16 code units `(location, length)` when [`attr::SELECTED_TEXT_RANGE`] was requested
    pub selected_range: Option<(usize, usize)>,
    /// Selected text when [`attr::SELECTED_TEXT`] was requested
    pub selected_text: String,
    /// Voice Control / active-keyboard labels when [`attr::USER_INPUT_LABELS`] was requested
    pub user_input_labels: Vec<String>,
}

impl Element {
    pub fn pid(&self) -> i64 {
        self.object.map_or(0, |o| o.pid)
    }
}

pub(crate) fn object_ref(o: &Obj) -> Option<ObjectRef> {
    if o.class() != Some("AXPTranslationObject") {
        return None;
    }
    Some(ObjectRef {
        pid: o.field("pid").and_then(Obj::as_int).unwrap_or(0) as i64,
        id: o.field("objectID").and_then(Obj::as_int).unwrap_or(0) as u64,
        is_app: o.field("isApplicationElement").and_then(Obj::as_bool).unwrap_or(false),
    })
}

fn text(o: Option<&Obj>) -> String {
    match o {
        Some(Obj::Str(s)) => s.clone(),
        Some(Obj::Int(i)) => i.to_string(),
        Some(Obj::Real(f)) if f.is_finite() => {
            if f.fract() == 0.0 {
                format!("{f:.0}")
            } else {
                f.to_string()
            }
        }
        Some(Obj::Bool(b)) => u8::from(*b).to_string(),
        _ => String::new(),
    }
}

fn range(o: &Obj) -> Option<(usize, usize)> {
    if o.class() != Some("NSValue") {
        return None;
    }
    let loc = o.field("NS.rangeval.location").and_then(Obj::as_int)?;
    let len = o.field("NS.rangeval.length").and_then(Obj::as_int)?;
    // NSNotFound comes across as i32::MAX (2147483647) or i64::MAX
    if loc < 0 || len < 0 || loc >= i32::MAX as i128 {
        return None;
    }
    Some((usize::try_from(loc).ok()?, usize::try_from(len).ok()?))
}

/// An element from its attributes (a dictionary keyed by attribute number), and its children
pub fn element(
    object: Option<ObjectRef>,
    attrs: &Obj,
    parent: Option<usize>,
    depth: usize,
) -> (Element, Vec<ObjectRef>) {
    let mut e = Element { object, parent, depth, enabled: true, visible: true, ..Element::default() };
    let mut attributed_label: Option<&Obj> = None;
    let mut raw_value: Option<&Obj> = None;
    let mut saw_value = false;
    let mut saw_traits = false;
    let mut saw_enabled = false;
    let mut saw_selected = false;
    let mut saw_focused = false;
    let mut nav_order: Option<&[Obj]> = None;
    let mut children: Option<&[Obj]> = None;

    if let Obj::Dict(entries) = attrs {
        for (k, v) in entries {
            let Some(k) = k.as_int() else { continue };
            match k {
                attr::LABEL => e.label = text(Some(v)),
                attr::ATTRIBUTED_LABEL => attributed_label = Some(v),
                attr::VALUE => {
                    e.value = text(Some(v));
                    saw_value = true;
                }
                attr::RAW_VALUE => raw_value = Some(v),
                attr::IDENTIFIER => e.identifier = text(Some(v)),
                attr::PLACEHOLDER => e.placeholder = text(Some(v)),
                attr::FRAME => {
                    if let Obj::Rect(x, y, w, h) = v {
                        e.frame = Some((*x, *y, *w, *h));
                    }
                }
                attr::ACTIVATION_POINT => {
                    if let Obj::Point(x, y) = v {
                        e.activation = Some((*x, *y));
                    }
                }
                attr::AUTOMATION_TYPE => {
                    if let Some(i) = v.as_int() {
                        e.xc_type = i as i64;
                    }
                }
                attr::TRAITS => {
                    if let Some(i) = v.as_int() {
                        e.traits = i as u64;
                        saw_traits = true;
                    }
                }
                attr::IS_ELEMENT => {
                    if let Some(b) = v.as_bool() {
                        e.is_element = b;
                    }
                }
                attr::ENABLED => {
                    if let Some(b) = v.as_bool() {
                        e.enabled = b;
                        saw_enabled = true;
                    }
                }
                attr::SELECTED => {
                    if let Some(b) = v.as_bool() {
                        e.selected = b;
                        saw_selected = true;
                    }
                }
                attr::FOCUSED => {
                    if let Some(b) = v.as_bool() {
                        e.focused = b;
                        saw_focused = true;
                    }
                }
                attr::VISIBLE => {
                    if let Some(b) = v.as_bool() {
                        e.visible = b;
                    }
                }
                attr::IS_REMOTE => {
                    if let Some(b) = v.as_bool() {
                        e.remote = b;
                    }
                }
                attr::SELECTED_TEXT_RANGE => e.selected_range = range(v),
                attr::SELECTED_TEXT => e.selected_text = text(Some(v)),
                attr::USER_INPUT_LABELS => {
                    if let Some(arr) = v.as_array() {
                        e.user_input_labels = arr
                            .iter()
                            .filter_map(|item| match item {
                                Obj::Str(s) if !s.is_empty() => Some(s.clone()),
                                _ => None,
                            })
                            .collect();
                    }
                }
                attr::NAVIGATION_ORDER => nav_order = v.as_array(),
                attr::CHILDREN => children = v.as_array(),
                _ => {}
            }
        }
    }
    if e.label.is_empty() && attributed_label.is_some() {
        e.label = text(attributed_label);
    }
    if !saw_value && raw_value.is_some() {
        e.value = text(raw_value);
    }
    // Derive boolean state from batched `TRAITS` whenever the corresponding unbatched attribute was not requested.
    if saw_traits {
        if !saw_enabled {
            e.enabled = (e.traits & trait_bit::NOT_ENABLED) == 0;
        }
        if !saw_selected {
            e.selected = (e.traits & trait_bit::SELECTED) != 0;
        }
        if !saw_focused {
            e.focused = (e.traits & trait_bit::IS_EDITING) != 0;
        }
        // Unbatched `VALUE` (53) synthesizes `0`/`1` on tab bar buttons (`TAB_BUTTON`, 1 << 28) and `1` on selected
        // buttons (e.g. `UISegmentedControl` segments), whereas batched `RAW_VALUE` (54) omits those values.
        if !saw_value && e.value.is_empty() {
            if e.traits & trait_bit::TAB_BUTTON != 0 {
                e.value = if e.selected { "1" } else { "0" }.to_owned();
            } else if e.selected && e.traits & trait_bit::BUTTON != 0 {
                e.value = "1".to_owned();
            }
        }
    }
    // Some apps carry the value in the identifier (Calculator's display: "StandardInputView;value:144")
    if let Some((name, v)) = e.identifier.split_once(";value:")
        && !name.is_empty()
    {
        if e.value.is_empty() {
            e.value = v.to_owned();
        }
        e.identifier = name.to_owned();
    }
    let kids = nav_order.or(children).map(|l| l.iter().filter_map(object_ref).collect()).unwrap_or_default();
    (e, kids)
}

/// Deeper than this the walk stops (a malformed tree, or a cycle)
const MAX_DEPTH: usize = 60;

/// Elements in reading order from `root`, depth first, each with the attributes `attrs` holds for it. Elements
/// without attributes are left out with their descendants
#[cfg(any(feature = "debug-cmds", test))]
pub fn assemble(root: ObjectRef, attrs: &HashMap<ObjectRef, Obj>) -> Vec<Element> {
    // an element is its process and ID: a reference to it may carry another `is_app` than the one its attributes came
    // under (looked up as it was, its whole subtree was left out without a word); it keeps the attributes' own
    let by_id: HashMap<(i64, u64), (&ObjectRef, &Obj)> = attrs.iter().map(|(k, v)| ((k.pid, k.id), (k, v))).collect();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![(root, None, 0usize)];
    while let Some((o, parent, depth)) = stack.pop() {
        // the same element can be listed under two parents
        let key = (o.pid, o.id);
        let Some(&(o, a)) = by_id.get(&key) else { continue };
        if depth > MAX_DEPTH || !seen.insert(key) {
            continue;
        }
        let (e, kids) = element(Some(*o), a, parent, depth);
        out.push(e);
        let idx = out.len() - 1;
        for k in kids.into_iter().rev() {
            stack.push((k, Some(idx), depth + 1));
        }
    }
    out
}

/// Elements in reading order from `root`, depth first, from already-parsed `(element, children)` entries keyed by
/// `(pid, id)`. Consumes entries as they are visited so nothing is re-parsed.
pub(crate) fn assemble_parsed(
    root: ObjectRef,
    mut parsed: HashMap<(i64, u64), (Element, Vec<ObjectRef>)>,
) -> Vec<Element> {
    let mut out = Vec::with_capacity(parsed.len());
    let mut stack = vec![(root, None, 0usize)];
    while let Some((o, parent, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        // the same element can be listed under two parents; removing on first visit acts as the visited set
        let Some((mut e, kids)) = parsed.remove(&(o.pid, o.id)) else { continue };
        e.parent = parent;
        e.depth = depth;
        out.push(e);
        let idx = out.len() - 1;
        for k in kids.into_iter().rev() {
            stack.push((k, Some(idx), depth + 1));
        }
    }
    out
}

/// A tree the phone pushed after the screen changed
#[cfg(feature = "debug-cmds")]
#[derive(Debug, Clone)]
pub struct Pushed {
    /// The frontmost application's element first
    pub elements: Vec<Element>,
    /// The first tree after a change: it lacks some attributes (the element types); a second, complete one
    /// follows within about half a second
    pub initial: bool,
}

#[cfg(feature = "debug-cmds")]
impl Pushed {
    /// The application's process
    pub fn app_pid(&self) -> i64 {
        self.elements.first().map_or(0, Element::pid)
    }
}

/// The tree in a `treeDump` result (the list of responses the phone pushes): the frontmost app's element
/// (request type 4) and every element's attributes (type 5)
#[cfg(feature = "debug-cmds")]
pub fn from_dump(list: &[Obj], kind: &str) -> Option<Pushed> {
    let mut app = None;
    let mut attrs = HashMap::new();
    for r in list {
        let request_type = r.field("associatedRequestType").and_then(Obj::as_int);
        let Some(result) = r.field("resultData") else { continue };
        match request_type {
            Some(4) => app = object_ref(result),
            Some(5) => {
                if let Some(o) = r.field("associatedTranslationObject").and_then(object_ref) {
                    attrs.insert(o, result.clone());
                }
            }
            _ => {}
        }
    }
    let elements = assemble(app?, &attrs);
    (!elements.is_empty()).then_some(Pushed { elements, initial: kind == "AXPTreeDumpTypeInitialDump" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(pid: i64, id: u64) -> Obj {
        Obj::Object {
            class: "AXPTranslationObject".into(),
            fields: vec![("pid".into(), Obj::Int(pid.into())), ("objectID".into(), Obj::Int(id.into()))],
        }
    }

    pub(crate) fn attrs(entries: Vec<(i128, Obj)>) -> Obj {
        Obj::Dict(entries.into_iter().map(|(k, v)| (Obj::Int(k), v)).collect())
    }

    #[cfg(feature = "debug-cmds")]
    fn response(kind: i128, object: Option<Obj>, result: Obj) -> Obj {
        let mut fields = vec![("associatedRequestType".to_owned(), Obj::Int(kind)), ("resultData".to_owned(), result)];
        if let Some(o) = object {
            fields.push(("associatedTranslationObject".into(), o));
        }
        Obj::Object { class: "AXPTranslatorResponse".into(), fields }
    }

    #[cfg(feature = "debug-cmds")]
    #[test]
    fn a_dump_is_assembled_in_reading_order() {
        let list = vec![
            response(4, None, obj(10, 1)),
            response(
                5,
                Some(obj(10, 1)),
                attrs(vec![
                    (attr::LABEL, Obj::Str("设置".into())),
                    (attr::CHILDREN, Obj::Array(vec![obj(10, 2), obj(10, 3)])),
                    (attr::FRAME, Obj::Rect(0.0, 0.0, 430.0, 932.0)),
                ]),
            ),
            response(
                5,
                Some(obj(10, 3)),
                attrs(vec![
                    (attr::LABEL, Obj::Str("通用".into())),
                    (attr::AUTOMATION_TYPE, Obj::Int(9)),
                    (attr::TRAITS, Obj::Int(1)),
                    (attr::IDENTIFIER, Obj::Str("com.apple.settings.general".into())),
                ]),
            ),
            response(
                5,
                Some(obj(10, 2)),
                attrs(vec![(attr::LABEL, Obj::Str("飞行模式".into())), (attr::VALUE, Obj::Int(0))]),
            ),
        ];
        let p = from_dump(&list, "AXPTreeDumpTypeAdditionalData").unwrap();
        assert!(!p.initial);
        assert_eq!(p.app_pid(), 10);
        let labels: Vec<_> = p.elements.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["设置", "飞行模式", "通用"]);
        assert_eq!(p.elements[1].parent, Some(0));
        assert_eq!(p.elements[1].value, "0");
        assert_eq!(p.elements[2].xc_type, 9);
        assert_eq!(p.elements[2].identifier, "com.apple.settings.general");
    }

    /// A child referenced with another `is_app` than its attributes were stored under is still found, with its
    /// subtree, and keeps the attributes' own reference
    #[test]
    fn a_child_is_found_whatever_its_reference_says_about_being_an_app() {
        let r = |id, is_app| ObjectRef { pid: 10, id, is_app };
        let mut stored = HashMap::new();
        stored.insert(r(1, true), attrs(vec![(attr::LABEL, Obj::Str("app".into()))]));
        stored.insert(r(2, true), attrs(vec![(attr::LABEL, Obj::Str("listed as an app".into()))]));
        stored.insert(r(3, false), attrs(vec![(attr::LABEL, Obj::Str("its child".into()))]));
        // the children as the parents name them: 2 without the app flag
        let mut with_kids = |of: ObjectRef, kids: Vec<Obj>| {
            if let Some(Obj::Dict(d)) = stored.get_mut(&of) {
                d.push((Obj::Int(attr::CHILDREN), Obj::Array(kids)));
            }
        };
        with_kids(r(1, true), vec![obj(10, 2)]);
        with_kids(r(2, true), vec![obj(10, 3)]);
        let els = assemble(r(1, true), &stored);
        let labels: Vec<_> = els.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["app", "listed as an app", "its child"]);
        assert_eq!(els[1].object, Some(r(2, true)), "the stored reference");
    }

    #[test]
    fn a_value_kept_in_the_identifier_is_split_off() {
        let (e, _) =
            element(None, &attrs(vec![(attr::IDENTIFIER, Obj::Str("StandardInputView;value:144".into()))]), None, 0);
        assert_eq!((e.identifier.as_str(), e.value.as_str()), ("StandardInputView", "144"));
    }

    #[test]
    fn selection_range_text_and_user_input_labels_are_parsed() {
        let ns_range = |loc: i128, len: i128| Obj::Object {
            class: "NSValue".into(),
            fields: vec![
                ("NS.rangeval.location".into(), Obj::Int(loc)),
                ("NS.rangeval.length".into(), Obj::Int(len)),
                ("NS.special".into(), Obj::Int(4)),
            ],
        };
        let (e, _) = element(
            None,
            &attrs(vec![
                (attr::SELECTED_TEXT_RANGE, ns_range(0, 5)),
                (attr::SELECTED_TEXT, Obj::Str("Wi-Fi".into())),
                (attr::USER_INPUT_LABELS, Obj::Array(vec![Obj::Str("space".into()), Obj::Str(String::new())])),
            ]),
            None,
            0,
        );
        assert_eq!(e.selected_range, Some((0, 5)));
        assert_eq!(e.selected_text, "Wi-Fi");
        assert_eq!(e.user_input_labels, vec!["space"]);
        // NSNotFound is ignored
        let (nf, _) = element(None, &attrs(vec![(attr::SELECTED_TEXT_RANGE, ns_range(2147483647, 0))]), None, 0);
        assert_eq!(nf.selected_range, None);
    }

    #[test]
    fn traits_bitmask_derives_enabled_selected_and_focused_with_explicit_override() {
        // Disabled & selected button derived purely from batched TRAITS (no ENABLED/SELECTED/FOCUSED attrs)
        let (disabled_sel, _) = element(
            None,
            &attrs(vec![(
                attr::TRAITS,
                Obj::Int((trait_bit::BUTTON | trait_bit::NOT_ENABLED | trait_bit::SELECTED) as i128),
            )]),
            None,
            0,
        );
        assert!(!disabled_sel.enabled);
        assert!(disabled_sel.selected);
        assert!(!disabled_sel.focused);
        assert!(disabled_sel.visible);

        // SearchField (1 << 10) must NOT be confused with Selected (1 << 3); IS_EDITING (1 << 21) derives focused
        let (search_editing, _) = element(
            None,
            &attrs(vec![(
                attr::TRAITS,
                Obj::Int((trait_bit::SEARCH_FIELD | trait_bit::TEXT_FIELD | trait_bit::IS_EDITING) as i128),
            )]),
            None,
            0,
        );
        assert!(search_editing.enabled);
        assert!(!search_editing.selected);
        assert!(search_editing.focused);

        // Explicit ENABLED / SELECTED / FOCUSED attributes override traits (e.g., TYPING_FIELD / pushed treeDump)
        let (explicit, _) = element(
            None,
            &attrs(vec![
                (
                    attr::TRAITS,
                    Obj::Int((trait_bit::NOT_ENABLED | trait_bit::SELECTED | trait_bit::IS_EDITING) as i128),
                ),
                (attr::ENABLED, Obj::Bool(true)),
                (attr::SELECTED, Obj::Bool(false)),
                (attr::FOCUSED, Obj::Bool(false)),
                (attr::VISIBLE, Obj::Bool(false)),
            ]),
            None,
            0,
        );
        assert!(explicit.enabled);
        assert!(!explicit.selected);
        assert!(!explicit.focused);
        assert!(!explicit.visible);
    }

    #[test]
    fn raw_value_populates_value_and_typing_field_remains_unchanged() {
        let (from_raw, _) = element(None, &attrs(vec![(attr::RAW_VALUE, Obj::Str("On".into()))]), None, 0);
        assert_eq!(from_raw.value, "On");

        let (from_raw_int, _) = element(None, &attrs(vec![(attr::RAW_VALUE, Obj::Int(1))]), None, 0);
        assert_eq!(from_raw_int.value, "1");

        // Explicit VALUE takes precedence over RAW_VALUE when both are present (including explicit empty VALUE)
        let (prefer_value, _) = element(
            None,
            &attrs(vec![(attr::VALUE, Obj::Str("formatted".into())), (attr::RAW_VALUE, Obj::Str("raw".into()))]),
            None,
            0,
        );
        assert_eq!(prefer_value.value, "formatted");

        let (prefer_empty_value, _) = element(
            None,
            &attrs(vec![(attr::VALUE, Obj::Str(String::new())), (attr::RAW_VALUE, Obj::Str("raw".into()))]),
            None,
            0,
        );
        assert_eq!(prefer_empty_value.value, "");

        // Non-finite RAW_VALUE (observed on UIKit date-picker labels on iOS 27.3) becomes empty string
        let (nan_raw, _) = element(None, &attrs(vec![(attr::RAW_VALUE, Obj::Real(f64::NAN))]), None, 0);
        assert_eq!(nan_raw.value, "");

        // TabBar buttons (`TAB_BUTTON`, 1 << 28) synthesize "0"/"1" when explicit VALUE is absent and RAW_VALUE is empty
        let (tab_off, _) = element(
            None,
            &attrs(vec![(attr::TRAITS, Obj::Int((trait_bit::BUTTON | trait_bit::TAB_BUTTON) as i128))]),
            None,
            0,
        );
        assert_eq!(tab_off.value, "0");
        assert!(!tab_off.selected);

        let (tab_on, _) = element(
            None,
            &attrs(vec![(
                attr::TRAITS,
                Obj::Int((trait_bit::BUTTON | trait_bit::TAB_BUTTON | trait_bit::SELECTED) as i128),
            )]),
            None,
            0,
        );
        assert_eq!(tab_on.value, "1");
        assert!(tab_on.selected);

        // Selected non-tab Button (e.g. UISegmentedControl segment with empty RAW_VALUE) synthesizes "1",
        // while a non-Button selected row (e.g. Auto-Lock checkmark) stays empty and non-empty RAW_VALUE / explicit VALUE win.
        let (seg_on, _) = element(
            None,
            &attrs(vec![
                (attr::TRAITS, Obj::Int((trait_bit::BUTTON | trait_bit::SELECTED) as i128)),
                (attr::RAW_VALUE, Obj::Str(String::new())),
            ]),
            None,
            0,
        );
        assert_eq!(seg_on.value, "1");

        let (checkmark_row, _) =
            element(None, &attrs(vec![(attr::TRAITS, Obj::Int(trait_bit::SELECTED as i128))]), None, 0);
        assert!(checkmark_row.selected);
        assert_eq!(checkmark_row.value, "");

        let (tab_with_raw, _) = element(
            None,
            &attrs(vec![
                (attr::TRAITS, Obj::Int((trait_bit::BUTTON | trait_bit::TAB_BUTTON | trait_bit::SELECTED) as i128)),
                (attr::RAW_VALUE, Obj::Str("custom".into())),
            ]),
            None,
            0,
        );
        assert_eq!(tab_with_raw.value, "custom");

        let (tab_explicit_empty, _) = element(
            None,
            &attrs(vec![
                (attr::TRAITS, Obj::Int((trait_bit::BUTTON | trait_bit::TAB_BUTTON | trait_bit::SELECTED) as i128)),
                (attr::VALUE, Obj::Str(String::new())),
            ]),
            None,
            0,
        );
        assert_eq!(tab_explicit_empty.value, "");

        // WALK is batch-pure (no unbatched ENABLED/FOCUSED/VISIBLE/VALUE/NAVIGATION_ORDER) while TYPING_FIELD keeps them
        assert_eq!(attr::OVERLAY, attr::WALK);
        for dropped in [attr::NAVIGATION_ORDER, attr::ENABLED, attr::FOCUSED, attr::VISIBLE, attr::VALUE] {
            assert!(!attr::WALK.contains(&(dropped as i64)), "WALK must not request unbatched attr {dropped}");
        }
        assert!(attr::WALK.contains(&(attr::RAW_VALUE as i64)));
        assert!(attr::WALK.contains(&(attr::TRAITS as i64)));
        for kept in
            [attr::ENABLED, attr::FOCUSED, attr::VISIBLE, attr::VALUE, attr::SELECTED_TEXT_RANGE, attr::SELECTED_TEXT]
        {
            assert!(attr::TYPING_FIELD.contains(&(kept as i64)), "TYPING_FIELD must preserve attr {kept}");
        }
    }
}
