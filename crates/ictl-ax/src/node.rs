//! An accessibility tree as the element tree WebDriverAgent's `/source` gives (an [`ictl_ui::Source`] of
//! `XCUIElementType` kinds with labels, names, values and frames), so `ictl_ui::Tree::of` reads it as it reads WDA's:
//! finding by text, what covers what, the keyboard, alerts, the lock screen and the passcode pad.
//!
//! Elements of other processes (a keyboard, an extension, a remote view) come with frames relative to the view
//! hosting them, which carries [`trait_bit::REMOTE_HOST`] and comes right before them; they are moved to screen
//! points by that host. Those without a host (home screen widgets) can't be placed and are left out, unless they are
//! moved to where hit tests found them first (a sheet: [`unplaced`], [`moved`]). A process whose elements are mostly
//! single characters is the on-screen keyboard: it becomes one `Keyboard` element.

use std::collections::{HashMap, HashSet};

use ictl_ui::{Node, Rect, Source};

use crate::tree::{Element, trait_bit};

/// x, y, width, height in screen points
type Frame = (f64, f64, f64, f64);

/// XCUIElementType names, by the enum's value (Apple's public order)
pub const TYPES: [&str; 83] = [
    "Any",
    "Other",
    "Application",
    "Group",
    "Window",
    "Sheet",
    "Drawer",
    "Alert",
    "Dialog",
    "Button",
    "RadioButton",
    "RadioGroup",
    "CheckBox",
    "DisclosureTriangle",
    "PopUpButton",
    "ComboBox",
    "MenuButton",
    "ToolbarButton",
    "Popover",
    "Keyboard",
    "Key",
    "NavigationBar",
    "TabBar",
    "TabGroup",
    "Toolbar",
    "StatusBar",
    "Table",
    "TableRow",
    "TableColumn",
    "Outline",
    "OutlineRow",
    "Browser",
    "CollectionView",
    "Slider",
    "PageIndicator",
    "ProgressIndicator",
    "ActivityIndicator",
    "SegmentedControl",
    "Picker",
    "PickerWheel",
    "Switch",
    "Toggle",
    "Link",
    "Image",
    "Icon",
    "SearchField",
    "ScrollView",
    "ScrollBar",
    "StaticText",
    "TextField",
    "SecureTextField",
    "DatePicker",
    "TextView",
    "Menu",
    "MenuItem",
    "MenuBar",
    "MenuBarItem",
    "Map",
    "WebView",
    "IncrementArrow",
    "DecrementArrow",
    "Timeline",
    "RatingIndicator",
    "ValueIndicator",
    "SplitGroup",
    "Splitter",
    "RelevanceIndicator",
    "ColorWell",
    "HelpTag",
    "Matte",
    "DockItem",
    "Ruler",
    "RulerMarker",
    "Grid",
    "LevelIndicator",
    "Cell",
    "LayoutArea",
    "LayoutItem",
    "Handle",
    "Stepper",
    "Tab",
    "TouchBar",
    "StatusItem",
];

/// The element's type name: the XCUIElementType, or, in a first pushed tree that lacks it, a guess from the traits
pub fn kind(e: &Element) -> &'static str {
    let k = typed_kind(e);
    // the lock screen's passcode field reads as a plain text field here (typed or not); WDA calls it a secure one,
    // which is what finds it when unlocking (`ictl_ui::passcode_field`, `cover_sheet`)
    if k == "TextField" && is_passcode_field(e) { "SecureTextField" } else { k }
}

fn typed_kind(e: &Element) -> &'static str {
    if let Some(t) = usize::try_from(e.xc_type).ok().filter(|t| (1..TYPES.len()).contains(t)) {
        return TYPES[t];
    }
    let t = e.traits;
    let has = |bit| t & bit != 0;
    if has(trait_bit::KEYBOARD_KEY) {
        "Key"
    } else if has(trait_bit::SEARCH_FIELD) {
        "SearchField"
    } else if has(trait_bit::TEXT_FIELD) {
        "TextField"
    } else if has(trait_bit::SWITCH) {
        "Switch"
    } else if has(trait_bit::ADJUSTABLE) {
        "Slider"
    } else if has(trait_bit::LINK) {
        "Link"
    } else if has(trait_bit::BUTTON) {
        "Button"
    } else if has(trait_bit::IMAGE) {
        "Image"
    } else if has(trait_bit::STATIC_TEXT) {
        "StaticText"
    } else {
        "Other"
    }
}

/// The lock screen's passcode field. Its value holds two numbers, how many digits were entered and how many there are,
/// in either order: 「共6位数，已输入2位」, "0 of 6 values entered", "0 valeur saisie sur 6", "0 von 6 Werten eingegeben".
/// Known words in the label or the value say so; with none (a language not listed), a 4- or 6-digit total still does
/// when words stand between the numbers, or when the label is one of [`PASSCODE_LABELS`] (languages that put none
/// there): a field showing a time, a fraction or a decimal ("6:00", "2/4", "1.6") is no passcode field, and taking it
/// for one made the screen read as locked
fn is_passcode_field(e: &Element) -> bool {
    let Some((total, _)) = ictl_ui::parse_passcode_value(&e.value) else { return false };
    let label = e.label.to_lowercase();
    let value = e.value.to_lowercase();
    PASSCODE_LABEL_WORDS.iter().any(|w| label.contains(w))
        || PASSCODE_VALUE_WORDS.iter().any(|w| value.contains(w))
        || (matches!(total, 4 | 6) && (words_between_numbers(&e.value) || PASSCODE_LABELS.contains(&e.label.trim())))
}

/// Whether letters stand between the first two numbers in `s`
fn words_between_numbers(s: &str) -> bool {
    let digit = |c: char| c.is_ascii_digit();
    let rest = s.trim_start_matches(|c| !digit(c)).trim_start_matches(digit);
    rest.find(digit).is_some_and(|next| rest[..next].chars().any(char::is_alphabetic))
}

/// Words in the passcode field's label (lowercase): 「密码栏」, "Passcode field", "Champ de code"
const PASSCODE_LABEL_WORDS: [&str; 3] = ["密码", "passcode", "champ de code"];

/// Words in the passcode field's value (lowercase)
const PASSCODE_VALUE_WORDS: [&str; 7] = ["位", "passcode", "digit", "entered", "saisie", "eingegeben", "introducido"];

/// The passcode field's whole label in languages whose value has no words between the numbers ("0/6 arvoa syötetty"),
/// and in Hebrew, which writes 1 and 2 as words. From iOS 27.3.1's strings, not read from phones
const PASSCODE_LABELS: [&str; 10] = [
    "পাসকোড লেখার ফিল্ড",     // Bengali
    "Pääsykoodikenttä",    // Finnish
    "שדה קוד הגישה",       // Hebrew
    "पासकोड का स्थान",      // Hindi
    "Jelkódmező",          // Hungarian
    "Құпиякод өрісі",      // Kazakh
    "പാസ്കോഡ് ഫീൽഡ്",          // Malayalam
    "ପାସ୍\u{200c}କୋଡ୍ କ୍ଷେତ୍ର", // Odia
    "ਪਾਸਕੋਡ ਖੇਤਰ",           // Punjabi
    "Parola alanı",        // Turkish
];

/// At least this many one-character elements make a process the keyboard
const KEYBOARD_KEYS: usize = 8;

fn is_key_char(label: &str) -> bool {
    let mut c = label.chars();
    c.next().is_some() && c.next().is_none()
}

/// Where each element goes, in screen points; None = left out
fn place(els: &[Element], keyboard: &HashSet<i64>, web: &HashSet<i64>) -> Vec<Option<Frame>> {
    let app_pid = els.first().map_or(0, Element::pid);
    // Fallback offset per remote pid when remote elements appear as siblings right after their host rather than as
    // descendants of the `REMOTE_HOST` element.
    let mut pid_offset: HashMap<i64, (f64, f64)> = HashMap::new();
    // Subtree-scoped `REMOTE_HOST` frame inherited along `e.parent` so nested remote subtrees and multiple hosts for
    // the same remote process each get their own enclosing host offset.
    let mut subtree_host: Vec<Option<Frame>> = Vec::with_capacity(els.len());
    let mut last_host: Option<Frame> = None;
    let mut out = Vec::with_capacity(els.len());
    for (i, e) in els.iter().enumerate() {
        let parent_host = e.parent.and_then(|p| subtree_host.get(p).copied().flatten());
        let is_host = e.traits & trait_bit::REMOTE_HOST != 0 && e.frame.is_some();
        if !is_host && e.pid() == app_pid {
            last_host = None;
        }

        let parent_out = e.parent.map(|p| out.get(p).copied().flatten().is_some());
        let placed = if parent_out == Some(false) {
            // under something left out
            None
        } else if let Some((x, y, w, h)) = e.frame {
            if i == 0 || e.pid() == app_pid {
                Some((x, y, w, h))
            } else {
                let chosen_offset = if let Some(hf) = parent_host {
                    if w <= hf.2 + 1.0 && h <= hf.3 + 1.0 {
                        pid_offset.entry(e.pid()).or_insert((hf.0, hf.1));
                        Some((hf.0, hf.1))
                    } else {
                        pid_offset.get(&e.pid()).copied()
                    }
                } else {
                    if let Some(hf) = last_host
                        && !pid_offset.contains_key(&e.pid())
                        && w <= hf.2 + 1.0
                        && h <= hf.3 + 1.0
                    {
                        pid_offset.insert(e.pid(), (hf.0, hf.1));
                    }
                    pid_offset.get(&e.pid()).copied()
                };
                match chosen_offset {
                    Some((dx, dy)) => Some((x + dx, y + dy, w, h)),
                    // the keyboard is kept (it marks the keyboard as shown) even when its keys can't be placed
                    None if keyboard.contains(&e.pid()) => Some((0.0, 0.0, 0.0, 0.0)),
                    // a page (WebKit's web content process) is listed without a host, in screen points
                    None if web.contains(&e.pid()) => Some((x, y, w, h)),
                    None => None,
                }
            }
        } else {
            Some((0.0, 0.0, 0.0, 0.0))
        };

        // Descendants and following remote siblings are offset by where the host itself was placed on screen.
        let my_host = if is_host {
            let host = placed.or(e.frame);
            last_host = host;
            host
        } else {
            parent_host
        };
        subtree_host.push(my_host);
        out.push(placed);
    }
    out
}

/// Text as WDA's XML gave it: no control characters but line breaks, no whitespace around it
fn text(s: &str) -> String {
    // Fast path: in UTF-8, scalar values `< 0x20` are exclusively single-byte ASCII bytes `< 0x20`.
    // When none (except `\n`) are present, filtering is an identity and we can trim directly without a second String.
    if s.bytes().all(|b| b >= 0x20 || b == b'\n') {
        return s.trim().to_owned();
    }
    let filtered: String = s.chars().filter(|c| *c == '\n' || u32::from(*c) >= 0x20).collect();
    let trimmed = filtered.trim();
    if trimmed.len() == filtered.len() { filtered } else { trimmed.to_owned() }
}

/// An element's value as its node shows it: its value, or its placeholder
fn shown_value(e: &Element) -> String {
    text(if e.value.is_empty() { &e.placeholder } else { &e.value })
}

/// `e` as a node of `kind` at `frame` (whole points), without children. Its name is its identifier, or its label;
/// its value is as [`shown_value`] gives it
fn node(kind: &str, e: &Element, (x, y, w, h): Frame) -> Node {
    let whole = |v: f64| v.round() as i64 as f64;
    let raw_value = text(&e.value);
    let raw_placeholder = text(&e.placeholder);
    let value_is_placeholder = if !raw_value.is_empty() {
        Some(false)
    } else if !raw_placeholder.is_empty() {
        Some(true)
    } else {
        None
    };
    Node {
        kind: kind.to_owned(),
        label: text(&e.label),
        name: text(if e.identifier.is_empty() { &e.label } else { &e.identifier }),
        value: if raw_value.is_empty() { raw_placeholder } else { raw_value },
        frame: Rect { x: whole(x), y: whole(y), w: whole(w), h: whole(h) },
        ax_object: e.object.map(|o| (o.pid, o.id, o.is_app)),
        value_is_placeholder,
        children: Vec::new(),
    }
}

/// An element of a read as its node shows it (kind, text, size), with the reference to ask it again by
#[derive(Debug, Clone, PartialEq)]
pub struct ElementRef {
    pub object: crate::ObjectRef,
    pub kind: &'static str,
    pub label: String,
    pub value: String,
    /// Width and height in whole points; None without a frame
    pub size: Option<(i64, i64)>,
    /// Its place in screen points if it is the app's own (another process's may be relative to its host)
    pub center: Option<(i64, i64)>,
    /// As read (another process's: relative to its host), to tell whether it moved since
    pub frame: Option<(f64, f64, f64, f64)>,
}

impl ElementRef {
    /// Whether `e`, this element asked again, still is what the read had: its kind, text and frame (to a point)
    pub fn unchanged(&self, e: &Element) -> bool {
        let near = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| {
            (a.0 - b.0).abs() <= 1.0 && (a.1 - b.1).abs() <= 1.0 && (a.2 - b.2).abs() <= 1.0 && (a.3 - b.3).abs() <= 1.0
        };
        kind(e) == self.kind
            && text(&e.label) == self.label
            && shown_value(e) == self.value
            && matches!((self.frame, e.frame), (Some(a), Some(b)) if near(a, b))
    }

    /// Whether `e`, this element asked again, still has the exact same object, kind, label, shown name (`identifier`
    /// or `label`), shown value, and whole-point rounded frame (zero-point tolerance, matching [`to_node`]). Used when
    /// verifying that a target found by scrolling has come to rest, so a list still creeping by 1 point or a recycled
    /// cell at the same frame is never mistaken for settled.
    pub fn unchanged_exact(&self, expected_name: &str, e: &Element) -> bool {
        let finite = |f: (f64, f64, f64, f64)| f.0.is_finite() && f.1.is_finite() && f.2.is_finite() && f.3.is_finite();
        let same_whole = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| {
            let w = |v: f64| v.round() as i64;
            finite(a) && finite(b) && (w(a.0), w(a.1), w(a.2), w(a.3)) == (w(b.0), w(b.1), w(b.2), w(b.3))
        };
        let shown_name = text(if e.identifier.is_empty() { &e.label } else { &e.identifier });
        e.object.is_none_or(|o| o == self.object)
            && kind(e) == self.kind
            && text(&e.label) == self.label
            && shown_name == expected_name
            && shown_value(e) == self.value
            && matches!((self.frame, e.frame), (Some(a), Some(b)) if same_whole(a, b))
    }

    /// Whether `part` lies within this element (to two points) in the same process, as a button's text does, or a
    /// checkbox's label: frames of one process are measured alike
    pub fn holds(&self, part: &ElementRef) -> bool {
        let (Some(o), Some(i)) = (self.frame, part.frame) else { return false };
        self.object.pid == part.object.pid && within(i, o)
    }

    /// Whether `e`, an element the read didn't list (a hit test's answer, asked alone), is this one under another
    /// object or a plain piece of it, in the same process and within its frame (to two points). UIKit's own rows and
    /// buttons answer a hit test with such elements, none of which a walk lists: their text and chevron (iPhone16,2,
    /// iOS 27.2.1: every Settings row, the back buttons), or a button of the row's label the size of its text, and a
    /// bare view of the row's frame (iPhone19,4, iOS 27.3: Settings' detail rows).
    ///
    /// Under another object: the same kind and label. A plain piece: text, an image or a bare view, not a control or
    /// a field itself, without text or with text that is part of this one's label (whole words). A covering alert's or
    /// sheet's button, field or other text doesn't pass, nor does anything of another process or outside the frame.
    ///
    /// Ancestry can't be asked instead: iOS's parent attribute (5002, what `-[AXElement parent]` asks) is none of
    /// the attributes `remoteAXService` maps (`-[AXPTranslator_iOS attributeFromRequest:]`, iOS 27.2), and the two
    /// parent-like ones it has answer with the list (39, the opaque element parent) and the application (41, the
    /// grouped parent) for these elements (iPhone19,4, iOS 27.3)
    pub fn holds_unlisted(&self, e: &Element) -> bool {
        const CONTROL: u64 = trait_bit::BUTTON
            | trait_bit::LINK
            | trait_bit::KEYBOARD_KEY
            | trait_bit::ADJUSTABLE
            | trait_bit::SWITCH
            | trait_bit::TEXT_FIELD
            | trait_bit::SEARCH_FIELD;
        let (Some(o), Some(i), Some(t)) = (e.object, e.frame, self.frame) else { return false };
        let label = text(&e.label);
        let itself = kind(e) == self.kind && !label.is_empty() && label == self.label;
        let piece = matches!(kind(e), "StaticText" | "Image" | "Other")
            && e.traits & CONTROL == 0
            && (label.is_empty() || has_words(&self.label, &label));
        o.pid == self.object.pid && within(i, t) && (itself || piece)
    }
}

/// Whether the frame `i` lies within `o`, to two points
fn within(i: (f64, f64, f64, f64), o: (f64, f64, f64, f64)) -> bool {
    i.0 >= o.0 - 2.0 && i.1 >= o.1 - 2.0 && i.0 + i.2 <= o.0 + o.2 + 2.0 && i.1 + i.3 <= o.1 + o.3 + 2.0
}

/// Whether `words` occurs in `text` as whole words: nothing alphanumeric right before or after it
fn has_words(text: &str, words: &str) -> bool {
    !words.is_empty()
        && text.match_indices(words).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + words.len()..].chars().next();
            !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
        })
}

/// Whether `e` is a text field being edited: typed keys go into it ([`trait_bit::IS_EDITING`])
pub fn editing(e: &Element) -> bool {
    e.focused && e.traits & trait_bit::IS_EDITING != 0
}

/// Whether `kind` ([`kind`]) is a text input's
pub fn is_text_input(kind: &str) -> bool {
    matches!(kind, "TextField" | "TextView" | "SearchField" | "SecureTextField")
}

/// Whether `kind` ([`kind`]) is a readable text input (not a password field, whose value cannot be verified)
pub fn is_readable_text_input(kind: &str) -> bool {
    matches!(kind, "TextField" | "TextView" | "SearchField")
}

/// The elements of `app` (a read's frontmost application tree) in reading order: what a tap by text is matched
/// against, to ask its target alone afterwards
pub fn element_refs(app: &[Element]) -> Vec<ElementRef> {
    let app_pid = app.first().map_or(0, Element::pid);
    let whole = |v: f64| v.round() as i64;
    app.iter()
        .filter_map(|e| {
            Some(ElementRef {
                object: e.object?,
                kind: kind(e),
                label: text(&e.label),
                value: shown_value(e),
                size: e.frame.map(|f| (whole(f.2), whole(f.3))),
                center: e
                    .frame
                    .filter(|_| e.pid() == app_pid)
                    .map(|f| (whole(f.0 + f.2 / 2.0), whole(f.1 + f.3 / 2.0))),
                frame: e.frame,
            })
        })
        .collect()
}

/// The processes in `app` that show the on-screen keyboard
fn keyboards(app: &[Element], web: &HashSet<i64>) -> HashSet<i64> {
    let app_pid = app.first().map_or(0, Element::pid);
    let mut keys: HashMap<i64, usize> = HashMap::new();
    // a page's own one-letter links are no keys
    for e in app.iter().filter(|e| e.pid() != app_pid && !web.contains(&e.pid()) && is_key_char(&e.label)) {
        *keys.entry(e.pid()).or_default() += 1;
    }
    keys.into_iter().filter(|(_, n)| *n >= KEYBOARD_KEYS).map(|(p, _)| p).collect()
}

/// Where `pid`'s elements in `app` stop being its sheet's: from the first with [`trait_bit::KEYBOARD_KEY`] on they are
/// the keyboard's (suggestions, keys), in screen points already. At times a sheet's process lists them after the
/// sheet (seen after `axauditd` was restarted with the keyboard up; iPhone16,2, iOS 27.3)
fn keyboard_start(app: &[Element], pid: i64) -> usize {
    app.iter().position(|e| e.pid() == pid && e.traits & trait_bit::KEYBOARD_KEY != 0).unwrap_or(app.len())
}

/// A process none of whose elements can be placed: a sheet it shows over the app, without a host in the app's tree
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Unplaced {
    pub pid: i64,
    /// Its elements with something to read on them and none under them, as a hit test names them, with their frames
    /// relative to the sheet
    pub targets: Vec<(crate::ObjectRef, Frame)>,
    /// Objects of the same process that are the keyboard's: they tell nothing about where the sheet is
    pub keyboard: HashSet<u64>,
}

/// The processes in `app` whose elements [`to_node`] would leave out. Where their sheets are can be asked by hit tests
/// ([`crate::offset`]), and [`moved`] then places them. Not a process whose keys can't be told from its sheet
/// ([`trait_bit::KEYBOARD_KEY`])
pub fn unplaced(app: &[Element], web: &HashSet<i64>) -> Vec<Unplaced> {
    let app_pid = app.first().map_or(0, Element::pid);
    // the usual screen: everything is the app's own
    if app.iter().all(|e| e.pid() == app_pid || web.contains(&e.pid())) {
        return Vec::new();
    }
    let keyboard = keyboards(app, web);
    let placed = place(app, &HashSet::new(), web);
    let parents: HashSet<usize> = app.iter().filter_map(|e| e.parent).collect();
    let mut pids: Vec<i64> = Vec::new();
    for e in app {
        if e.pid() != app_pid && !web.contains(&e.pid()) && !pids.contains(&e.pid()) {
            pids.push(e.pid());
        }
    }
    let sheet = |pid: i64| {
        let keys = keyboard_start(app, pid);
        if keys == app.len() && keyboard.contains(&pid) {
            return None;
        }
        let mut out = Unplaced { pid, ..Default::default() };
        for (i, e) in app.iter().enumerate().filter(|(_, e)| e.pid() == pid) {
            let Some(o) = e.object else { continue };
            if i >= keys {
                out.keyboard.insert(o.id);
                continue;
            }
            let Some(f) = e.frame else { continue };
            if placed[i].is_some() {
                return None;
            }
            let shows = !text(&e.label).is_empty() || !shown_value(e).is_empty() || is_text_input(kind(e));
            if shows && !parents.contains(&i) {
                out.targets.push((o, f));
            }
        }
        (!out.targets.is_empty()).then_some(out)
    };
    pids.into_iter().filter_map(sheet).collect()
}

/// `app` with the sheet of each process in `offsets` moved by its offset: in screen points then, like a web page. Its
/// elements go by the process number -pid here, which is added to `web` for [`to_node`]; the keyboard's keys of the
/// same process stay as they were
pub fn moved(app: &[Element], offsets: &HashMap<i64, (f64, f64)>, web: &mut HashSet<i64>) -> Vec<Element> {
    let mut out = app.to_vec();
    for (pid, (dx, dy)) in offsets {
        web.insert(-pid);
        let keys = keyboard_start(app, *pid);
        for e in out[..keys].iter_mut().filter(|e| e.pid() == *pid) {
            e.frame = e.frame.map(|(x, y, w, h)| (x + dx, y + dy, w, h));
            e.activation = e.activation.map(|(x, y)| (x + dx, y + dy));
            e.object = e.object.map(|o| crate::ObjectRef { pid: -o.pid, ..o });
        }
    }
    out
}

/// The tree for `app` (the frontmost application's tree, its element first) with `overlays` (what SpringBoard
/// draws over it: alerts, banners; in screen points) after it, on a `width`×`height` screen. `web`: the processes
/// that are WebKit's web content (a page's elements), placed as they come, as are those [`moved`].
/// `springboard_front`: SpringBoard is the app in front, as when it asks something over an app (see
/// `looks_like_dialog`)
pub fn to_node(
    app: &[Element],
    overlays: &[Element],
    width: f64,
    height: f64,
    web: &HashSet<i64>,
    springboard_front: bool,
) -> Source {
    let keyboard = keyboards(app, web);
    let placed = place(app, &keyboard, web);

    let root = app.first().cloned().unwrap_or_default();
    let mut out = node("Application", &root, (0.0, 0.0, width, height));
    // the keyboard's keys, gathered under one Keyboard element at the end (drawn over the app)
    let mut kb_keys: Vec<(usize, Frame)> = Vec::new();
    let is_dialog = springboard_front && looks_like_dialog(app);
    // For a synthesized SpringBoard Alert, exclude STATUS_BAR items (and their descendants) from both the alert
    // bounding box and its children so status bar buttons/time never pollute the dialog rect or button list.
    let alert_placed = if is_dialog {
        let filtered: Vec<Option<Frame>> = app
            .iter()
            .zip(&placed)
            .enumerate()
            .map(|(i, (e, f))| if i > 0 && e.traits & trait_bit::STATUS_BAR != 0 { None } else { *f })
            .collect();
        Some(inherit_skips(app, filtered))
    } else {
        None
    };
    let effective_placed = alert_placed.as_deref().unwrap_or(&placed);
    let children = build_children(app, effective_placed, Some(0), &keyboard, &mut kb_keys);
    if is_dialog {
        let title = app
            .iter()
            .skip(1)
            .find(|e| kind(e) == "StaticText" && !e.label.is_empty() && e.traits & trait_bit::STATUS_BAR == 0);
        let a = Element {
            label: title.map(|e| e.label.clone()).unwrap_or_default(),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let boxes: Vec<(usize, Frame)> =
            effective_placed.iter().enumerate().skip(1).filter_map(|(i, f)| f.map(|f| (i, f))).collect();
        let mut alert = node("Alert", &a, keys_box(&boxes).unwrap_or((0.0, 0.0, width, height)));
        alert.children = children;
        out.children.push(alert);
    } else {
        out.children = children;
    }
    let has_keyboard_type = app.iter().zip(&placed).any(|(e, p)| p.is_some() && kind(e) == "Keyboard");
    if !keyboard.is_empty() && !has_keyboard_type {
        let frame = keys_box(&kb_keys).unwrap_or((0.0, height * 0.6, width, height * 0.4));
        let mut kb = node("Keyboard", &Element::default(), frame);
        kb.children = kb_keys.iter().map(|(i, f)| node("Key", &app[*i], *f)).collect();
        out.children.push(kb);
    }
    // SpringBoard over the app, but not its status bar
    let shown: Vec<Option<Frame>> = overlays
        .iter()
        .map(|e| (e.traits & trait_bit::STATUS_BAR == 0).then_some(e.frame.unwrap_or_default()))
        .collect();
    let shown = inherit_skips(overlays, shown);
    let over = children_of(overlays, &shown);
    match flat_paste_prompt(overlays, &shown) {
        Some((title, frame)) => {
            let a = Element { label: title.to_owned(), enabled: true, visible: true, ..Default::default() };
            let mut alert = node("Alert", &a, frame);
            alert.children = over;
            out.children.push(alert);
        }
        None => out.children.extend(over),
    }
    Source { roots: vec![out], incomplete: false, app_pid: None, app_bundle: None }
}

/// The roots of `els` (SpringBoard's overlays have no parent), each with its own children
fn children_of(els: &[Element], placed: &[Option<Frame>]) -> Vec<Node> {
    build_children(els, placed, None, &HashSet::new(), &mut Vec::new())
}

/// Builds the nested `Node` forest under `root_parent` in O(N) using a single-pass adjacency index.
/// A keyboard process's elements aren't nodes: their keys go to `kb_keys`, what is under them takes their place.
fn build_children(
    els: &[Element],
    placed: &[Option<Frame>],
    root_parent: Option<usize>,
    keyboard: &HashSet<i64>,
    kb_keys: &mut Vec<(usize, Frame)>,
) -> Vec<Node> {
    let mut roots = Vec::new();
    let mut by_parent: Vec<Vec<usize>> = vec![Vec::new(); els.len()];
    for (i, e) in els.iter().enumerate() {
        match e.parent {
            None => roots.push(i),
            Some(p) if p < els.len() => by_parent[p].push(i),
            Some(_) => {}
        }
    }
    let start = match root_parent {
        None => roots.as_slice(),
        Some(p) if p < els.len() => by_parent[p].as_slice(),
        Some(_) => &[],
    };
    collect_nodes(els, placed, &by_parent, start, 0, keyboard, kb_keys)
}

fn collect_nodes(
    els: &[Element],
    placed: &[Option<Frame>],
    by_parent: &[Vec<usize>],
    indices: &[usize],
    depth: usize,
    keyboard: &HashSet<i64>,
    kb_keys: &mut Vec<(usize, Frame)>,
) -> Vec<Node> {
    if depth > 80 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(indices.len());
    for &i in indices {
        let Some(frame) = placed[i] else { continue };
        let e = &els[i];
        if keyboard.contains(&e.pid()) {
            if is_key_char(&e.label) && frame.2 > 0.0 && frame.3 > 0.0 {
                kb_keys.push((i, frame));
            }
            out.extend(collect_nodes(els, placed, by_parent, &by_parent[i], depth + 1, keyboard, kb_keys));
            continue;
        }
        let mut n = node(kind(e), e, frame);
        n.children = collect_nodes(els, placed, by_parent, &by_parent[i], depth + 1, keyboard, kb_keys);
        out.push(n);
    }
    out
}

/// SpringBoard in front with a few texts and two buttons or more, and none of the home screen's icons, a
/// keyboard, the passcode field or list cells: a question it asks over an app («“设置”想从“dtpasteboardd”粘贴»,
/// permission requests). Read through WDA it is an Alert; here it comes without one (iPhone 15 Pro Max, iOS 27.2.1)
fn looks_like_dialog(app: &[Element]) -> bool {
    // the status bar's items don't count (with SpringBoard in front they are its own: the lock screen, Face ID's
    // prompt read as an alert titled with the time)
    let shown: Vec<&Element> = app.iter().skip(1).filter(|e| e.traits & trait_bit::STATUS_BAR == 0).collect();
    let kinds: Vec<&str> = shown.iter().map(|e| kind(e)).collect();
    shown.len() <= 12
        && kinds.iter().filter(|k| **k == "Button").count() >= 2
        && kinds.contains(&"StaticText")
        && !kinds.iter().any(|k| matches!(*k, "Icon" | "Key" | "SecureTextField" | "Cell" | "Alert"))
}

/// The paste prompt drawn over an app without an alert element around it: its title and the box around its parts. An
/// iPad's SpringBoard answers just two texts and two buttons («Spotlight quiere pegar desde
/// dtpasteboardd», iPad mini 6, iPadOS 27.3), where an iPhone's come inside an Alert
fn flat_paste_prompt<'a>(overlays: &'a [Element], shown: &[Option<Frame>]) -> Option<(&'a str, Frame)> {
    let parts: Vec<(usize, Frame)> = shown.iter().enumerate().filter_map(|(i, f)| f.map(|f| (i, f))).collect();
    if parts.iter().any(|(i, _)| kind(&overlays[*i]) == "Alert")
        || !parts.iter().any(|(i, _)| kind(&overlays[*i]) == "Button")
    {
        return None;
    }
    let title = parts
        .iter()
        .map(|(i, _)| &overlays[*i])
        .find(|e| kind(e) == "StaticText" && e.label.contains("dtpasteboardd"))?;
    Some((&title.label, keys_box(&parts)?))
}

/// Elements under a left-out element are left out too
fn inherit_skips(els: &[Element], mut placed: Vec<Option<Frame>>) -> Vec<Option<Frame>> {
    for i in 0..els.len() {
        if let Some(p) = els[i].parent
            && p < i
            && placed[p].is_none()
        {
            placed[i] = None;
        }
    }
    placed
}

fn keys_box(keys: &[(usize, Frame)]) -> Option<Frame> {
    let real: Vec<_> = keys.iter().map(|(_, f)| *f).filter(|f| f.2 > 0.0 && f.3 > 0.0).collect();
    let x1 = real.iter().map(|f| f.0).reduce(f64::min)?;
    let y1 = real.iter().map(|f| f.1).reduce(f64::min)?;
    let x2 = real.iter().map(|f| f.0 + f.2).reduce(f64::max)?;
    let y2 = real.iter().map(|f| f.1 + f.3).reduce(f64::max)?;
    Some((x1, y1, x2 - x1, y2 - y1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::ObjectRef;

    fn el(pid: i64, id: u64, parent: Option<usize>, label: &str, xc: i64, frame: Frame) -> Element {
        Element {
            object: Some(ObjectRef { pid, id, is_app: parent.is_none() }),
            parent,
            label: label.into(),
            xc_type: xc,
            frame: Some(frame),
            enabled: true,
            visible: true,
            ..Default::default()
        }
    }

    fn tree(app: &[Element]) -> Source {
        to_node(app, &[], 430.0, 932.0, &HashSet::new(), false)
    }

    /// The first node labelled `label`
    fn find<'a>(s: &'a Source, label: &str) -> Option<&'a Node> {
        s.nodes().find(|n| n.label == label)
    }

    fn frame(n: &Node) -> (f64, f64, f64, f64) {
        (n.frame.x, n.frame.y, n.frame.w, n.frame.h)
    }

    /// The App Store's "Write a Review" (iPhone16,2, iOS 27.3, #523): another process's sheet, listed without a host
    fn review_sheet() -> Vec<Element> {
        vec![
            el(10, 1, None, "App Store", 2, (0.0, 0.0, 430.0, 932.0)),
            el(20, 2, Some(0), "关闭", 9, (16.0, 16.0, 44.0, 44.0)),
            el(20, 3, Some(0), "撰写评论", 48, (38.0, 74.0, 107.0, 34.0)),
            el(20, 4, Some(0), "", 52, (54.0, 333.0, 318.0, 23.0)),
        ]
    }

    #[test]
    fn a_sheet_without_a_host_is_placed_once_measured() {
        let none = HashSet::new();
        let app = review_sheet();
        assert!(find(&tree(&app), "关闭").is_none());
        let u = unplaced(&app, &none);
        assert_eq!(u.len(), 1);
        assert_eq!((u[0].pid, u[0].targets.len()), (20, 3));
        assert_eq!(u[0].targets[1], (ObjectRef { pid: 20, id: 3, is_app: false }, (38.0, 74.0, 107.0, 34.0)));

        let mut web = HashSet::new();
        let at = moved(&app, &HashMap::from([(20, (0.0, 59.0))]), &mut web);
        let t = to_node(&at, &[], 430.0, 932.0, &web, false);
        assert_eq!(frame(find(&t, "关闭").unwrap()), (16.0, 75.0, 44.0, 44.0));
        assert_eq!(frame(find(&t, "撰写评论").unwrap()), (38.0, 133.0, 107.0, 34.0));
        assert_eq!(at[0].frame, app[0].frame);
    }

    /// The same process lists the keyboard after its sheet, as it does once `axauditd` was restarted: suggestions, keys,
    /// then a host and the key under it. Those are in screen points already
    #[test]
    fn a_sheet_is_told_from_the_keyboard_of_its_process() {
        let key = |id: u64, label: &str, xc: i64, f: Frame, traits: u64| {
            let mut e = el(20, id, Some(0), label, xc, f);
            e.traits = traits;
            e
        };
        let mut app = review_sheet();
        app.push(key(50, "我, 我们的我", 75, (1.0, 584.0, 41.0, 45.0), 0x22_2000_0021));
        app.push(key(51, "更多建议", 9, (385.0, 588.0, 45.0, 45.0), 0x2_0000_0001));
        for (i, c) in "qwertyuiop".chars().enumerate() {
            let f = (4.7 + i as f64 * 42.3, 636.0, 42.3, 56.0);
            app.push(key(60 + i as u64, &c.to_string(), 20, f, 0x2_0000_0030));
        }
        app.push(key(80, "", 1, (0.0, 629.0, 430.0, 303.0), trait_bit::REMOTE_HOST));
        app.push(key(81, "下一个键盘", 9, (2.5, 863.7, 80.1, 68.7), 0x2_0000_0021));

        let u = unplaced(&app, &HashSet::new());
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].targets.iter().map(|(o, _)| o.id).collect::<Vec<_>>(), [2, 3, 4]);
        assert!(u[0].keyboard.contains(&51) && u[0].keyboard.contains(&60) && !u[0].keyboard.contains(&4));

        let mut web = HashSet::new();
        let at = moved(&app, &HashMap::from([(20, (0.0, 59.0))]), &mut web);
        let t = to_node(&at, &[], 430.0, 932.0, &web, false);
        assert_eq!(frame(find(&t, "撰写评论").unwrap()), (38.0, 133.0, 107.0, 34.0));
        // the keyboard shows as it did without the sheet's place
        assert!(find(&t, "更多建议").is_none() && find(&tree(&app), "更多建议").is_none());
        let boards = |s: &Source| s.nodes().filter(|n| n.kind == "Keyboard").count();
        assert_eq!((boards(&t), boards(&tree(&app))), (1, 1));
    }

    #[test]
    fn only_what_has_no_place_is_measured() {
        let none = HashSet::new();
        // the app alone; a web page
        assert!(unplaced(&review_sheet()[..1], &none).is_empty());
        assert!(unplaced(&review_sheet(), &HashSet::from([20])).is_empty());
        // hosted
        let mut hosted = review_sheet();
        let mut host = el(20, 9, Some(0), "", 0, (0.0, 59.0, 430.0, 873.0));
        host.traits |= trait_bit::REMOTE_HOST;
        hosted.insert(1, host);
        assert!(find(&tree(&hosted), "关闭").is_some());
        assert!(unplaced(&hosted, &none).is_empty());
        // with a keyboard's keys among them that can't be told from it
        let mut typing = review_sheet();
        for (i, c) in "qwertyuiop".chars().enumerate() {
            typing.push(el(20, 10 + i as u64, Some(0), &c.to_string(), 20, (4.0 + i as f64 * 42.0, 636.0, 42.0, 56.0)));
        }
        assert!(unplaced(&typing, &none).is_empty());
        // containers and elements that show nothing are no targets
        let mut boxes = review_sheet();
        boxes[1].label = String::new();
        boxes[3].parent = Some(2);
        assert_eq!(unplaced(&boxes, &none)[0].targets.iter().map(|(o, _)| o.id).collect::<Vec<_>>(), [4]);
    }

    #[test]
    fn a_field_is_edited_only_with_the_trait() {
        let mut f = el(10, 2, Some(0), "Name", 49, (10.0, 20.0, 100.0, 30.0));
        // a web page's fields all read as focused while none is edited
        f.focused = true;
        assert!(!editing(&f));
        f.traits |= trait_bit::IS_EDITING;
        assert!(editing(&f));
        f.focused = false;
        assert!(!editing(&f));
        assert!(is_text_input(kind(&f)) && is_readable_text_input(kind(&f)));
        assert!(is_text_input("SecureTextField") && !is_readable_text_input("SecureTextField"));
        assert!(!is_text_input("Button") && !is_readable_text_input("Button"));
    }

    #[test]
    fn element_refs_are_what_the_nodes_show() {
        let mut field = el(10, 2, Some(0), " Name ", 49, (10.4, 20.0, 100.6, 30.0));
        field.placeholder = "Your name".into();
        // another process's element: its frame may be relative to its host, so it has no place of its own
        let page = el(77, 9, Some(0), "E-mail", 49, (5.0, 6.0, 50.0, 14.0));
        let refs = element_refs(&[el(10, 1, None, "App", 2, (0.0, 0.0, 430.0, 932.0)), field, page]);
        assert_eq!(refs.len(), 3);
        let f = &refs[1];
        assert_eq!((f.kind, f.label.as_str(), f.value.as_str()), ("TextField", "Name", "Your name"));
        assert_eq!((f.size, f.center), (Some((101, 30)), Some((61, 35))));
        assert_eq!(f.object, ObjectRef { pid: 10, id: 2, is_app: false });
        assert_eq!((refs[2].center, refs[2].size), (None, Some((50, 14))));
    }

    #[test]
    fn an_unlisted_piece_of_a_row_counts_and_a_cover_does_not() {
        let app = el(10, 1, None, "App", 2, (0.0, 0.0, 430.0, 932.0));
        let row = el(10, 5, Some(0), "Persönliche Informationen, Name", 75, (0.0, 200.0, 430.0, 52.0));
        let refs = element_refs(&[app, row]);
        let k = &refs[1];
        // the row's text, a word of it, its chevron: pieces of it
        let mut chevron = el(10, 7, Some(0), "", 43, (400.0, 218.0, 10.0, 16.0));
        assert!(k.holds_unlisted(&el(10, 6, Some(0), "Persönliche Informationen", 48, (20.0, 210.0, 250.0, 20.0))));
        assert!(k.holds_unlisted(&el(10, 6, Some(0), "Name", 48, (300.0, 210.0, 80.0, 20.0))));
        assert!(k.holds_unlisted(&chevron));
        // a part of a word, another text (an alert's), a button or field, another process, outside the row: not
        assert!(!k.holds_unlisted(&el(10, 6, Some(0), "Info", 48, (20.0, 210.0, 50.0, 20.0))));
        assert!(!k.holds_unlisted(&el(10, 6, Some(0), "Abbrechen", 48, (20.0, 210.0, 90.0, 20.0))));
        assert!(!k.holds_unlisted(&el(10, 6, Some(0), "Name", 9, (300.0, 210.0, 80.0, 20.0))));
        assert!(!k.holds_unlisted(&el(10, 6, Some(0), "", 49, (300.0, 210.0, 80.0, 20.0))));
        assert!(!k.holds_unlisted(&el(39, 6, Some(0), "Name", 48, (300.0, 210.0, 80.0, 20.0))));
        assert!(!k.holds_unlisted(&el(10, 6, Some(0), "Name", 48, (300.0, 300.0, 80.0, 20.0))));
        // a bare view bigger than the row (a sheet's background), and a chevron that is a button
        assert!(!k.holds_unlisted(&el(10, 8, Some(0), "", 1, (0.0, 150.0, 430.0, 782.0))));
        chevron.traits = trait_bit::BUTTON;
        assert!(!k.holds_unlisted(&chevron));
        assert!(has_words("Persönliche Informationen, Name", "Informationen") && !has_words("Januar", "Ja"));
        // the row itself under another object: the same kind and label; not another label, process or place
        let button = el(10, 9, Some(0), "Datenoptionen, Roaming aus", 9, (0.0, 0.0, 430.0, 52.0));
        let refs = element_refs(&[el(10, 1, None, "App", 2, (0.0, 0.0, 430.0, 932.0)), button.clone()]);
        let mut twin = button.clone();
        twin.object = Some(ObjectRef { pid: 10, id: 99, is_app: false });
        assert!(refs[1].holds_unlisted(&twin));
        twin.label = "Datenoptionen".into();
        assert!(!refs[1].holds_unlisted(&twin));
        twin.label = button.label.clone();
        twin.object = Some(ObjectRef { pid: 39, id: 99, is_app: false });
        assert!(!refs[1].holds_unlisted(&twin));
        twin.object = Some(ObjectRef { pid: 10, id: 99, is_app: false });
        twin.frame = Some((0.0, 60.0, 430.0, 52.0));
        assert!(!refs[1].holds_unlisted(&twin));
    }

    #[test]
    fn a_reference_tells_a_changed_element_and_what_lies_within_it() {
        let app = el(10, 1, None, "App", 2, (0.0, 0.0, 430.0, 932.0));
        let choice = el(77, 5, Some(0), "Small", 9, (16.5, 256.0, 55.0, 18.0));
        let text = el(77, 6, Some(0), "Small", 48, (29.5, 256.0, 41.0, 18.0));
        let next = el(77, 7, Some(0), "Medium", 48, (29.5, 285.0, 57.0, 18.0));
        let native = el(10, 8, Some(0), "Small", 48, (29.5, 256.0, 41.0, 18.0));
        let refs = element_refs(&[app, choice.clone(), text, next, native]);
        let k = &refs[1];
        assert!(k.unchanged(&choice));
        let mut nudged = choice.clone();
        nudged.frame = Some((17.0, 256.5, 55.0, 18.0));
        assert!(k.unchanged(&nudged));
        let mut moved = choice.clone();
        moved.frame = Some((16.5, 300.0, 55.0, 18.0));
        let mut renamed = choice.clone();
        renamed.label = "Large".into();
        let mut set = choice.clone();
        set.value = "1".into();
        let mut gone = choice.clone();
        gone.frame = None;
        assert!(!k.unchanged(&moved) && !k.unchanged(&renamed) && !k.unchanged(&set) && !k.unchanged(&gone));
        // its text lies within it; the next line's doesn't, nor does another process's element at the same numbers
        assert!(k.holds(&refs[2]) && !k.holds(&refs[3]) && !k.holds(&refs[4]));
    }

    #[test]
    fn the_app_and_its_elements_nest_like_wda_source() {
        let els = vec![
            el(10, 1, None, "设置", 2, (0.0, 0.0, 430.0, 932.0)),
            el(10, 2, Some(0), "", 1, (0.0, 0.0, 430.0, 932.0)),
            el(10, 3, Some(1), "通用", 9, (20.0, 745.3, 390.0, 52.3)),
            el(10, 4, Some(0), "a & <b>", 48, (1.0, 2.0, 3.0, 4.0)),
        ];
        let s = tree(&els);
        assert_eq!(s.roots.len(), 1);
        let app = &s.roots[0];
        assert_eq!((app.kind.as_str(), app.label.as_str()), ("Application", "设置"));
        assert_eq!(app.children.iter().map(|c| c.kind.as_str()).collect::<Vec<_>>(), ["Other", "StaticText"]);
        // the button sits inside the Other, which is inside the app; its name is its label, in whole points
        let b = &app.children[0].children[0];
        assert_eq!((b.kind.as_str(), b.label.as_str(), b.name.as_str()), ("Button", "通用", "通用"));
        assert_eq!(frame(b), (20.0, 745.0, 390.0, 52.0));
        assert_eq!(app.children[1].label, "a & <b>");
    }

    #[test]
    fn another_process_is_placed_by_its_host_or_left_out() {
        let mut host = el(10, 2, Some(0), "", 1, (27.0, 81.0, 179.0, 203.0));
        host.traits = trait_bit::REMOTE_HOST;
        let els = vec![
            el(10, 1, None, "主屏", 2, (0.0, 0.0, 430.0, 932.0)),
            host,
            el(77, 1, Some(1), "上海市", 48, (19.0, 19.0, 52.0, 13.0)),
            el(10, 3, Some(0), "时钟", 44, (228.0, 402.0, 72.0, 95.0)),
            // a widget with no host before it
            el(88, 1, Some(0), "今天无日程", 48, (19.0, 97.0, 85.0, 21.0)),
        ];
        let s = tree(&els);
        assert_eq!(frame(find(&s, "上海市").unwrap()), (46.0, 100.0, 52.0, 13.0));
        assert!(find(&s, "今天无日程").is_none());
        assert!(find(&s, "时钟").is_some());
    }

    #[test]
    fn a_process_of_single_characters_is_the_keyboard() {
        let mut els = vec![el(10, 1, None, "备忘录", 2, (0.0, 0.0, 430.0, 932.0))];
        for (i, c) in "qwertyuiop".chars().enumerate() {
            els.push(el(55, i as u64 + 1, Some(0), &c.to_string(), 0, (i as f64 * 40.0, 600.0, 40.0, 50.0)));
        }
        let s = tree(&els);
        // the keys can't be placed (no host): one Keyboard over the lower part of the screen
        let kb = s.nodes().find(|n| n.kind == "Keyboard").expect("a keyboard");
        assert_eq!(frame(kb), (0.0, 559.0, 430.0, 373.0));
        assert!(kb.children.is_empty());
        assert!(find(&s, "q").is_none());
    }

    #[test]
    fn springboard_overlays_go_last_without_the_status_bar() {
        let app = vec![el(10, 1, None, "备忘录", 2, (0.0, 0.0, 430.0, 932.0))];
        let mut time = el(39, 2, None, "14:03", 48, (0.0, 0.0, 80.0, 30.0));
        time.traits = trait_bit::STATUS_BAR;
        let overlays = vec![
            time,
            el(39, 3, None, "“备忘录”想从“dtpasteboardd”粘贴", 7, (55.0, 390.0, 320.0, 175.0)),
            el(39, 4, Some(1), "允许粘贴", 9, (71.0, 501.0, 140.0, 49.0)),
        ];
        let s = to_node(&app, &overlays, 430.0, 932.0, &HashSet::new(), false);
        assert!(find(&s, "14:03").is_none());
        let alert = s.roots[0].children.last().unwrap();
        assert_eq!(alert.kind, "Alert");
        assert_eq!(alert.children[0].label, "允许粘贴");
    }

    #[test]
    fn a_first_tree_without_types_is_typed_by_traits() {
        let mut e = el(1, 1, Some(0), "x", 0, (0.0, 0.0, 1.0, 1.0));
        e.traits = trait_bit::BUTTON;
        assert_eq!(kind(&e), "Button");
        e.traits = trait_bit::SWITCH | trait_bit::BUTTON;
        assert_eq!(kind(&e), "Switch");
        e.xc_type = 48;
        assert_eq!(kind(&e), "StaticText");
    }

    #[test]
    fn the_lock_screen_passcode_field_reads_as_secure() {
        let field = |value: &str| Element { xc_type: 49, value: value.into(), ..Default::default() };
        assert_eq!(TYPES[49], "TextField");
        assert_eq!(kind(&field("共6位数，已输入0位")), "SecureTextField");
        assert_eq!(kind(&field("6-digit passcode, 2 entered")), "SecureTextField");
        // English, French, German and Spanish put the entered digits first (#174)
        assert_eq!(kind(&field("0 of 6 values entered")), "SecureTextField");
        assert_eq!(kind(&field("0 valeur saisie sur 6")), "SecureTextField");
        assert_eq!(kind(&field("0 von 6 Werten eingegeben")), "SecureTextField");
        assert_eq!(kind(&field("0 de 6 valores introducidos")), "SecureTextField");
        // a language with no known words: a 4- or 6-digit total is enough
        assert_eq!(kind(&field("6 中 3")), "SecureTextField");
        // the label alone says so, whatever the total
        let labelled = Element { label: "Passcode field".into(), ..field("2 / 8") };
        assert_eq!(kind(&labelled), "SecureTextField");
        assert_eq!(kind(&field("2 / 8")), "TextField");
        assert_eq!(kind(&field("2 杯咖啡 3 份")), "TextField");
        assert_eq!(kind(&field("0 0")), "TextField");
        assert_eq!(kind(&field("1 2 3")), "TextField");
        assert_eq!(kind(&field("hello")), "TextField");
        // a time, a fraction, a decimal: punctuation between the numbers, no words
        for v in ["6:00", "2/4", "1.6", "4-6", "06:04"] {
            assert_eq!(kind(&field(v)), "TextField", "{v}");
        }
        // a label known only as a whole needs a passcode's total, and is not looked for inside another label
        let finnish = |label: &str, value: &str| kind(&Element { label: label.into(), ..field(value) });
        assert_eq!(finnish("Pääsykoodikenttä", "0/6 arvoa syötetty"), "SecureTextField");
        assert_eq!(finnish("Pääsykoodikenttä", "12/34"), "TextField");
        assert_eq!(finnish("Pääsykoodikenttä", "6:00 7"), "TextField");
        assert_eq!(finnish("Uusi pääsykoodikenttä", "2/4"), "TextField");
        // untyped, a text field by its traits
        let untyped =
            Element { traits: trait_bit::TEXT_FIELD, value: "共6位数，已输入1位".into(), ..Default::default() };
        assert_eq!(kind(&untyped), "SecureTextField");
    }

    /// Every language of iOS 27, 4 and 6 digits, at every step of typing it (#471)
    #[test]
    fn the_passcode_field_is_known_in_every_language() {
        let fixture = include_str!("../../ictl-ui/tests/fixtures/passcode-fields-ios27.tsv");
        let mut read = 0;
        for line in fixture.lines().filter(|l| !l.starts_with('#')) {
            let [language, label, _total, values @ ..] = &line.split('\t').collect::<Vec<_>>()[..] else {
                panic!("{line}")
            };
            for value in values {
                let e = Element { xc_type: 49, label: (*label).into(), value: (*value).into(), ..Default::default() };
                assert_eq!(kind(&e), "SecureTextField", "{language}: {value}");
                read += 1;
            }
        }
        assert_eq!(read, 58 * (5 + 7));
    }

    #[test]
    fn a_page_is_placed_as_it_comes_and_a_widget_without_host_is_left_out() {
        let s = to_node(&page(), &[], 430.0, 932.0, &[20].into(), false);
        assert_eq!(frame(find(&s, "This domain is for use").unwrap()).1, 300.0);
        assert!(find(&s, "Widget").is_none());
    }

    fn page() -> Vec<Element> {
        let obj = |pid: i64, id: u64| Some(crate::ObjectRef { pid, id, is_app: false });
        let el = |pid, id, parent, label: &str, y| Element {
            object: obj(pid, id),
            parent,
            label: label.into(),
            frame: Some((20.0, y, 200.0, 40.0)),
            xc_type: 48,
            is_element: true,
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let mut app = el(10, 1, None, "Safari", 0.0);
        app.frame = Some((0.0, 0.0, 430.0, 932.0));
        vec![app, el(20, 2, Some(0), "This domain is for use", 300.0), el(30, 3, Some(0), "Widget", 500.0)]
    }

    fn question() -> Vec<Element> {
        let f = |y| (40.0, y, 350.0, 40.0);
        vec![
            el(39, 1, None, " ", 2, (0.0, 0.0, 430.0, 932.0)),
            el(39, 2, Some(0), "“设置”想从“dtpasteboardd”粘贴", 48, f(380.0)),
            el(39, 3, Some(0), "你允许这样做吗？", 48, f(420.0)),
            el(39, 4, Some(0), "允许粘贴", 9, f(480.0)),
            el(39, 5, Some(0), "不允许粘贴", 9, f(530.0)),
        ]
    }

    #[test]
    fn a_question_springboard_asks_reads_as_an_alert() {
        let els = question();
        let alert = |els: &[Element], front| {
            to_node(els, &[], 430.0, 932.0, &HashSet::new(), front).nodes().find(|n| n.kind == "Alert").cloned()
        };
        let a = alert(&els, true).expect("an alert");
        assert_eq!(a.label, "“设置”想从“dtpasteboardd”粘贴");
        assert_eq!(a.children.len(), 4);
        // the same in an app, or the lock screen's single button: no alert
        assert!(alert(&els, false).is_none());
        assert!(alert(&els[..4], true).is_none());
        // the status bar's time and buttons alone are no question
        let f = (40.0, 10.0, 350.0, 40.0);
        let bar = |id, label: &str, xc| Element { traits: trait_bit::STATUS_BAR, ..el(39, id, Some(0), label, xc, f) };
        let status_only = vec![els[0].clone(), bar(6, "18:36", 48), bar(7, "Wi-Fi", 9), bar(8, "电池", 9)];
        assert!(alert(&status_only, true).is_none());
        // status bar items alongside a real dialog must not enter the Alert box or its children
        let mut with_status = els.clone();
        with_status.push(bar(9, "18:36", 48));
        with_status.push(bar(10, "电池", 9));
        let a_clean = alert(&with_status, true).expect("dialog alert");
        assert_eq!(a_clean.children.len(), 4, "status bar items excluded from alert children");
        assert!(a_clean.frame.y >= 380.0, "status bar frame must not stretch alert box: {:?}", a_clean.frame);
    }

    #[test]
    fn a_paste_prompt_over_an_app_without_its_alert_reads_as_one() {
        let app = [el(10, 1, None, "Spotlight", 2, (0.0, 0.0, 1133.0, 744.0))];
        let mut time = el(39, 9, None, "14:03", 48, (0.0, 0.0, 80.0, 30.0));
        time.traits = trait_bit::STATUS_BAR;
        let mut over = vec![
            time,
            el(39, 1, None, "Spotlight quiere pegar desde dtpasteboardd", 48, (436.5, 282.5, 260.0, 42.5)),
            el(39, 2, None, "¿Quieres permitirlo?", 48, (436.5, 332.0, 260.0, 18.0)),
            el(39, 3, None, "Permitir pegar", 9, (422.5, 370.5, 288.0, 48.0)),
            el(39, 4, None, "No permitir pegar", 9, (422.5, 426.5, 288.0, 48.0)),
        ];
        let alert = |over: &[Element]| {
            to_node(&app, over, 1133.0, 744.0, &HashSet::new(), false).nodes().find(|n| n.kind == "Alert").cloned()
        };
        let a = alert(&over).expect("an alert");
        assert_eq!(a.label, "Spotlight quiere pegar desde dtpasteboardd");
        assert_eq!(a.children.len(), 4, "without the status bar");
        assert_eq!(frame(&a), (423.0, 283.0, 288.0, 192.0), "in whole points");
        // anything else SpringBoard draws stays as it comes
        over[1].label = "Mensaje nuevo".into();
        assert!(alert(&over).is_none());
    }

    #[test]
    fn multiple_remote_hosts_for_same_pid_inherit_their_own_subtree_offsets() {
        let mut host1 = el(10, 2, Some(0), "", 1, (20.0, 80.0, 180.0, 200.0));
        host1.traits = trait_bit::REMOTE_HOST;
        let mut host2 = el(10, 3, Some(0), "", 1, (220.0, 300.0, 180.0, 200.0));
        host2.traits = trait_bit::REMOTE_HOST;
        let els = vec![
            el(10, 1, None, "主屏", 2, (0.0, 0.0, 430.0, 932.0)),
            host1,                                                    // idx 1
            el(77, 1, Some(1), "容器1", 1, (5.0, 5.0, 100.0, 80.0)),  // idx 2
            el(77, 2, Some(2), "北京", 48, (10.0, 20.0, 40.0, 20.0)), // idx 3 (nested under host1)
            host2,                                                    // idx 4
            el(77, 3, Some(4), "深圳", 48, (15.0, 25.0, 40.0, 20.0)), // idx 5 (same pid 77 under host2)
        ];
        let s = tree(&els);
        assert_eq!(frame(find(&s, "北京").unwrap()), (30.0, 100.0, 40.0, 20.0));
        assert_eq!(frame(find(&s, "深圳").unwrap()), (235.0, 325.0, 40.0, 20.0));
    }

    #[test]
    fn a_nested_remote_host_offsets_its_subtree_by_its_own_screen_place() {
        let mut outer = el(10, 2, Some(0), "", 1, (20.0, 80.0, 300.0, 400.0));
        outer.traits = trait_bit::REMOTE_HOST;
        let mut inner = el(77, 1, Some(1), "", 1, (10.0, 30.0, 200.0, 200.0));
        inner.traits = trait_bit::REMOTE_HOST;
        let els = vec![
            el(10, 1, None, "主屏", 2, (0.0, 0.0, 430.0, 932.0)),
            outer,                                                 // idx 1: app process, screen points
            inner,                                                 // idx 2: pid 77, relative to outer
            el(88, 1, Some(2), "按钮", 9, (5.0, 7.0, 40.0, 20.0)), // idx 3: pid 88, relative to inner
        ];
        let s = tree(&els);
        // inner sits at (30, 110) on screen, so its own child goes there too, not at (5, 7) + (10, 30)
        assert_eq!(frame(find(&s, "按钮").unwrap()), (35.0, 117.0, 40.0, 20.0));
    }

    /// A read: the app's elements, SpringBoard's over it, the web content processes, SpringBoard in front
    type Read = (Vec<Element>, Vec<Element>, HashSet<i64>, bool);

    /// Reads of every kind the tests above make, and text XML has to escape or drop
    fn reads() -> Vec<Read> {
        let mut odd = vec![el(10, 1, None, " 设置 ", 2, (0.0, 0.0, 430.0, 932.0))];
        let mut e = el(10, 2, Some(0), "two\nlines\t\u{1}and \"quotes\" & <tags>", 9, (10.4, 20.5, 30.6, 40.5));
        e.identifier = "row-1".into();
        e.placeholder = "  搜索  ".into();
        odd.push(e);
        let mut field = el(10, 3, Some(0), "", 49, (0.0, 100.0, 430.0, 40.0));
        field.value = "共6位数，已输入2位".into();
        odd.push(field);
        let mut keyboard = vec![el(10, 1, None, "备忘录", 2, (0.0, 0.0, 430.0, 932.0))];
        let mut host = el(10, 2, Some(0), "", 1, (0.0, 560.0, 430.0, 372.0));
        host.traits = trait_bit::REMOTE_HOST;
        keyboard.push(host);
        for (i, c) in "asdfghjkl".chars().enumerate() {
            keyboard.push(el(55, i as u64 + 1, Some(1), &c.to_string(), 0, (i as f64 * 43.0, 10.0, 40.0, 50.0)));
        }
        let mut time = el(39, 2, None, "14:03", 48, (0.0, 0.0, 80.0, 30.0));
        time.traits = trait_bit::STATUS_BAR;
        let overlays = vec![
            time,
            el(39, 3, None, "“备忘录”想从“dtpasteboardd”粘贴", 7, (55.0, 390.0, 320.0, 175.0)),
            el(39, 4, Some(1), "允许粘贴", 9, (71.0, 501.0, 140.0, 49.0)),
        ];
        let mut host = el(10, 2, Some(0), "", 1, (27.0, 81.0, 179.0, 203.0));
        host.traits = trait_bit::REMOTE_HOST;
        let widgets = vec![
            el(10, 1, None, "主屏", 2, (0.0, 0.0, 430.0, 932.0)),
            host,
            el(77, 1, Some(1), "上海市", 48, (19.0, 19.0, 52.0, 13.0)),
            el(88, 1, Some(0), "今天无日程", 48, (19.0, 97.0, 85.0, 21.0)),
        ];
        let none = HashSet::new;
        vec![
            (odd, vec![], none(), false),
            (keyboard.clone(), overlays.clone(), none(), false),
            (keyboard[..3].to_vec(), vec![], none(), false),
            (widgets, vec![], none(), false),
            (page(), vec![], [20].into(), false),
            (question(), vec![], none(), true),
            (question()[..4].to_vec(), overlays, none(), true),
        ]
    }

    /// Written out (`debug … --out`) and read back, a tree is the same (modulo in-memory native `ax_object` refs,
    /// which WDA XML does not carry), while `to_node -> Tree::of -> redacted_for_output` preserves `ax_object` 1:1.
    #[test]
    fn a_tree_written_as_xml_reads_back_the_same() {
        fn strip_native_meta(n: &mut Node) {
            n.ax_object = None;
            n.value_is_placeholder = None;
            for c in &mut n.children {
                strip_native_meta(c);
            }
        }
        for (i, (app, overlays, web, front)) in reads().iter().enumerate() {
            let t = to_node(app, overlays, 430.0, 932.0, web, *front);
            let mut without_ax = t.clone();
            for r in &mut without_ax.roots {
                strip_native_meta(r);
            }
            assert_eq!(Source::from_xml(&t.to_xml()), without_ax, "read {i}");
        }
        // Verify exact `ax_object` propagation through `Tree::of` and `redacted_for_output`.
        let app = vec![
            el(10, 1, None, "Clock", 2, (0.0, 0.0, 430.0, 932.0)),
            el(10, 42, Some(0), "Alarm", 9, (20.0, 820.0, 80.0, 44.0)),
        ];
        let overlays = vec![el(55, 99, None, "Allow", 9, (120.0, 400.0, 100.0, 44.0))];
        let src = to_node(&app, &overlays, 430.0, 932.0, &HashSet::new(), false);
        let tree = ictl_ui::Tree::of(&src, ictl_ui::ScreenSize { width: 430.0, height: 932.0 });
        let alarm = tree.find_matching(ictl_ui::Selector::text("Alarm"));
        assert_eq!(alarm.len(), 1);
        assert_eq!(alarm[0].ax_object, Some((10, 42, false)));
        let allow = tree.find_matching(ictl_ui::Selector::text("Allow"));
        assert_eq!(allow.len(), 1);
        assert_eq!(allow[0].ax_object, Some((55, 99, true)));
        let redacted = tree.redacted_for_output();
        assert_eq!(redacted.find_matching(ictl_ui::Selector::text("Alarm"))[0].ax_object, Some((10, 42, false)));
    }

    /// P-4b: `node::text` no-control-character fast path and slow path match the original char-filter+trim definition
    /// across empty strings, clean ASCII/CJK/emoji, every C0 control byte, DEL/C1 controls, and Unicode whitespace.
    #[test]
    fn node_text_fast_path_matches_reference_across_controls_and_unicode() {
        fn text_ref(s: &str) -> String {
            s.chars().filter(|c| *c == '\n' || u32::from(*c) >= 0x20).collect::<String>().trim().to_owned()
        }

        let mut samples: Vec<String> = vec![
            "".into(),
            " ".into(),
            "   \n\n  ".into(),
            "\t\r\n".into(),
            "\u{00A0}\u{3000}".into(),
            "Wi-Fi".into(),
            "设置".into(),
            "  设置  ".into(),
            "😀 hello\nworld 🚀".into(),
            "\n  line1\nline2  \n".into(),
            "a\tb".into(),
            "a\r\nb".into(),
            "\x01  trimmed after strip  \x02".into(),
            "  \x01inner\x02  ".into(),
            "\x00only-controls\x1f".into(),
            "\x7fDEL\x7f".into(),
            "\u{0080}\u{0085}nel\u{0085}\u{009F}".into(),
            "\u{00A0}nbsp\u{3000}fullwidth\u{200B}".into(),
            "\x0b\u{3000}控制加全角空格\u{00A0}\x0c".into(),
        ];
        // Cover every single C0 control byte `0x00..=0x1F` at start, middle, and end.
        for b in 0x00u8..=0x1fu8 {
            let ch = char::from(b);
            samples.push(format!("{ch}"));
            samples.push(format!("{ch}  abc  {ch}"));
            samples.push(format!("x{ch}y"));
        }

        for s in &samples {
            assert_eq!(text(s), text_ref(s), "mismatch for {s:?}");
        }
    }

    #[test]
    fn element_ref_unchanged_exact_rejects_one_point_creep_and_cell_reuse() {
        let base = Element {
            object: Some(crate::ObjectRef { pid: 42, id: 7, is_app: false }),
            parent: Some(0),
            label: "隐私与安全".into(),
            identifier: "PRIVACY".into(),
            value: "已开启".into(),
            placeholder: String::new(),
            frame: Some((20.0, 831.2, 400.0, 51.0)),
            xc_type: 9,
            is_element: true,
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let app = vec![el(42, 1, None, "设置", 2, (0.0, 0.0, 440.0, 956.0)), base.clone()];
        let refs = element_refs(&app);
        let k = refs.iter().find(|r| r.object.id == 7).unwrap();

        // Identical element (and sub-half-point rounding within the exact same whole integer) passes.
        assert!(k.unchanged_exact("PRIVACY", &base));
        let subpixel = Element { frame: Some((20.4, 830.8, 399.6, 51.4)), ..base.clone() };
        assert!(k.unchanged_exact("PRIVACY", &subpixel));

        // 1-point creep in y (accepted by `unchanged()`'s <=1.0 tolerance!) MUST be rejected by `unchanged_exact`.
        let crept_y = Element { frame: Some((20.0, 830.2, 400.0, 51.0)), ..base.clone() };
        assert!(k.unchanged(&crept_y), "sanity: unchanged() permits 1pt tolerance");
        assert!(!k.unchanged_exact("PRIVACY", &crept_y), "1pt creep must fail unchanged_exact");

        // 1-point shift in x, width, or height -> rejected.
        for bad_frame in [
            Some((21.0, 831.2, 400.0, 51.0)),
            Some((20.0, 831.2, 399.0, 51.0)),
            Some((20.0, 831.2, 400.0, 52.0)),
            Some((f64::NAN, 831.2, 400.0, 51.0)),
            None,
        ] {
            let moved = Element { frame: bad_frame, ..base.clone() };
            assert!(!k.unchanged_exact("PRIVACY", &moved), "bad_frame={bad_frame:?}");
        }

        // Recycled cell at the EXACT same frame with different label, value, placeholder, identifier, kind, or object -> rejected.
        assert!(!k.unchanged_exact("PRIVACY", &Element { label: "通用".into(), ..base.clone() }));
        assert!(!k.unchanged_exact("PRIVACY", &Element { value: "已关闭".into(), ..base.clone() }));
        assert!(
            !k.unchanged_exact(
                "PRIVACY",
                &Element { value: String::new(), placeholder: "占位".into(), ..base.clone() }
            )
        );
        assert!(!k.unchanged_exact("PRIVACY", &Element { identifier: "OTHER_ID".into(), ..base.clone() }));
        assert!(!k.unchanged_exact("PRIVACY", &Element { identifier: String::new(), ..base.clone() }));
        assert!(!k.unchanged_exact("PRIVACY", &Element { xc_type: 48, ..base.clone() }));
        assert!(!k.unchanged_exact(
            "PRIVACY",
            &Element { object: Some(crate::ObjectRef { pid: 42, id: 8, is_app: false }), ..base.clone() }
        ));

        // Element without explicit identifier uses label as `shown_name`.
        let no_id = Element { identifier: String::new(), ..base };
        assert!(k.unchanged_exact("隐私与安全", &no_id));
        assert!(!k.unchanged_exact("PRIVACY", &no_id));
    }

    /// Native AX elements carry `value` and `placeholder` separately: a named/labelled empty field showing its
    /// placeholder matches in unscoped `wait_for`, while a field echoing typed text as a child `StaticText` does not.
    #[test]
    fn native_ax_placeholder_vs_typed_echo_in_unscoped_wait() {
        let screen = ictl_ui::ScreenSize { width: 430.0, height: 932.0 };
        let app_root = el(10, 1, None, "App", 2, (0.0, 0.0, 430.0, 932.0));

        // 1. Named & labelled empty native TextField showing its placeholder "Email" via child StaticText.
        let mut ph_field = el(10, 2, Some(0), "Email address", 49, (20.0, 200.0, 390.0, 44.0));
        ph_field.identifier = "emailField".into();
        ph_field.placeholder = "Email".into();
        let ph_child = el(10, 3, Some(1), "Email", 48, (30.0, 205.0, 100.0, 30.0));
        let ph_src = to_node(&[app_root.clone(), ph_field, ph_child], &[], 430.0, 932.0, &HashSet::new(), false);
        let ph_tree = ictl_ui::Tree::of(&ph_src, screen);
        assert_eq!(
            ph_tree.find_shown_matching(ictl_ui::Selector::text("Email")).len(),
            1,
            "real native placeholder on a named/labelled field must still match"
        );

        // 2. Native SearchField with typed text "Alice" echoed by child StaticText "Alice".
        let mut typed_field = el(10, 4, Some(0), "Search", 52, (20.0, 200.0, 390.0, 44.0));
        typed_field.identifier = "searchField".into();
        typed_field.placeholder = "Search".into();
        typed_field.value = "Alice".into();
        let typed_child = el(10, 5, Some(1), "Alice", 48, (30.0, 205.0, 100.0, 30.0));
        let typed_src = to_node(&[app_root, typed_field, typed_child], &[], 430.0, 932.0, &HashSet::new(), false);
        let typed_tree = ictl_ui::Tree::of(&typed_src, screen);
        assert!(
            typed_tree.find_shown_matching(ictl_ui::Selector::text("Alice")).is_empty(),
            "typed text echoed by child StaticText must not match unscoped wait"
        );
        assert!(
            typed_tree.scope_unsure(ictl_ui::Selector::text("Alice"), true),
            "typed echo must stay uncertain for disappearance waits"
        );
    }
}
