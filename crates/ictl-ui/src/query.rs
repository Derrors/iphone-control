//! 在解析好的树里找：按文字找元素、点哪里、和上一次读的比

use super::*;

impl Tree {
    /// A Keyboard is on screen. Not to be looked for in [`Tree::elements`]: it has no text, so it isn't listed there
    pub fn has_keyboard(&self) -> bool {
        self.containers.iter().any(|c| c.kind == "Keyboard")
    }

    /// 和另一棵树看起来一样：元素一一对应、文字相同，位置最多差 `tol` 点。
    /// 列表惯性滚动的尾巴每次只挪一两点，按完全相同判断要多等一两秒
    pub fn close_to(&self, o: &Tree, tol: i64) -> bool {
        self.loading == o.loading
            && self.elements.len() == o.elements.len()
            && self.elements.iter().zip(&o.elements).all(|(a, b)| {
                (&a.kind, &a.label, &a.name, &a.value, a.size) == (&b.kind, &b.label, &b.name, &b.value, b.size)
                    && (a.center.0 - b.center.0).abs() <= tol
                    && (a.center.1 - b.center.1).abs() <= tol
            })
    }

    /// 滑动后判断列表停没停：只看沿滑动方向（`vertical`）的位置，不看值和另一个方向。
    /// 网页里自动轮播的图、播放进度一直在变，但列表已经停了
    pub fn still_along(&self, o: &Tree, vertical: bool, tol: i64) -> bool {
        self.elements.len() == o.elements.len()
            && self.elements.iter().zip(&o.elements).all(|(a, b)| {
                let (pa, pb) = if vertical { (a.center.1, b.center.1) } else { (a.center.0, b.center.0) };
                (&a.kind, &a.label, &a.name) == (&b.kind, &b.label, &b.name) && (pa - pb).abs() <= tol
            })
    }

    /// [`Self::still_along`], judged on the elements both reads have: a list that scrolls moves cells in and out at its
    /// edges, so the two lists differ while it moves and right after it stops. Matched by type, label and name, in
    /// order of appearance; at least half of the smaller read (and 3) must match, and all of them stand still
    pub fn still_along_common(&self, o: &Tree, vertical: bool, tol: i64) -> bool {
        fn key(e: &Element) -> (&str, &str, &str) {
            (e.kind.as_str(), e.label.as_str(), e.name.as_str())
        }
        let mut theirs: std::collections::HashMap<(&str, &str, &str), std::collections::VecDeque<&Element>> =
            std::collections::HashMap::new();
        for e in &o.elements {
            theirs.entry(key(e)).or_default().push_back(e);
        }
        let mut matched = 0usize;
        for a in &self.elements {
            let Some(b) = theirs.get_mut(&key(a)).and_then(|q| q.pop_front()) else { continue };
            let (pa, pb) = if vertical { (a.center.1, b.center.1) } else { (a.center.0, b.center.0) };
            if (pa - pb).abs() > tol {
                return false;
            }
            matched += 1;
        }
        let smaller = self.elements.len().min(o.elements.len());
        matched >= 3 && matched * 2 >= smaller
    }

    /// 弹窗（系统权限弹窗、App 自己的提示框）
    pub fn alert(&self) -> Option<&Element> {
        self.elements.iter().find(|e| e.kind == "Alert")
    }

    /// Find elements matching `sel`, honoring `within` / `within_kind` against both labeled elements and
    /// unlabeled structural containers (e.g. `Cell`, `Alert`, `Sheet`, `TabBar`) preserved in this tree.
    pub fn find_matching(&self, sel: Selector<'_>) -> Vec<&Element> {
        search(&self.elements, Some(self), sel, false).0
    }

    /// Like [`Self::find_matching`], excluding editable fields whose current value matches `sel.text`
    /// (used by `wait_for` so a freshly typed search term doesn't count as a search result).
    pub fn find_shown_matching(&self, sel: Selector<'_>) -> Vec<&Element> {
        search(&self.elements, Some(self), sel, true).0
    }

    /// A scroll search stops early only when its scope matches exactly, even for a kind-only target.
    pub fn exact_scope(&self, sel: Selector<'_>) -> bool {
        sel.within.is_none() || !resolve_scopes(&self.elements, Some(self), sel, false).partial
    }

    /// Nothing matches `sel` for certain, yet something on screen may be what it names: rows are inferred from positions
    /// where the tree has no containers, and that can be ambiguous (`RowFit::Unsure`). Must not be read as "gone".
    /// `shown`: as [`Self::find_shown_matching`] looks.
    pub fn scope_unsure(&self, sel: Selector<'_>, shown: bool) -> bool {
        let (found, unsure) = search(&self.elements, Some(self), sel, shown);
        found.is_empty() && unsure
    }

    /// Resolve the same row or dialog again after a scroll came to rest, or when a sensitive tap resumes after
    /// confirmation. Only the description is public UI text. The identity stays in memory for this one request.
    ///
    /// The identity holds the scope, its title and the texts of the target's own row or dialog, so another contact or
    /// amount there is another target. Other rows of a list and running seconds (`steady_text`) are left out: they
    /// change on their own.
    pub fn matched_scope(&self, sel: Selector<'_>, e: &Element) -> Option<MatchedScope> {
        if !sel.has_scope() {
            return None;
        }
        let scopes = resolve_scopes(&self.elements, Some(self), sel, false);
        let scope = scopes.owner(e, self.screen).or_else(|| scopes.anchored_at(e))?;
        let anchor = scope.anchor.unwrap_or(scope.root);
        let root_tight = is_tight_container(scope.root, self.screen);
        let own = self
            .containers
            .iter()
            .filter(|c| is_tight_container(c, self.screen) && span_contains(c.span, e.span))
            .filter(|c| span_contains(scope.root.span, c.span))
            .min_by_key(|c| c.span.1 - c.span.0);
        let beside = |m: &Element| {
            if scope.row {
                return true;
            }
            match own {
                Some(c) => span_contains(c.span, m.span) || (root_tight && m.layer != Layer::Scroll),
                None => root_tight || m.span == e.span || same_line(m, e),
            }
        };
        let members = self
            .elements
            .iter()
            .chain(&self.anchors)
            .filter(|m| !m.input_echo && !EDITABLE.contains(&m.kind.as_str()))
            .filter(|m| !matches!(m.kind.as_str(), "ProgressIndicator" | "ActivityIndicator"))
            .filter(|m| scope.contains(m, self.screen) && beside(m))
            .map(|m| (&m.kind, steady_text(&m.label), steady_text(&m.name), steady_text(&m.value)))
            // Nothing but a running time says nothing about the row, and a page that replaces it every second is now
            // and then read without it (Safari, iOS 27.3)
            .filter(|(kind, label, ..)| kind.as_str() != "StaticText" || label != "#")
            .collect::<Vec<_>>();
        let key = |n: &Element| format!("{:?}", (&n.kind, &n.label, &n.name, &n.value));
        let title = if !EDITABLE.contains(&anchor.kind.as_str()) && !anchor.label.is_empty() {
            &anchor.label
        } else if let Some(title) = self.elements.iter().chain(&self.anchors).find(|m| {
            !m.input_echo
                && m.kind == "StaticText"
                && !m.label.is_empty()
                && scope.contains(m, self.screen)
                && beside(m)
        }) {
            &title.label
        } else if !anchor.name.is_empty() && anchor.name != anchor.value {
            &anchor.name
        } else {
            &anchor.kind
        };
        let identity = format!(
            "{:?}",
            (self.app_pid, &self.app_bundle, scopes.partial, key(scope.root), key(anchor), title, members)
        );
        Some(MatchedScope { identity, description: clip(title, 80, 60), partial: scopes.partial })
    }

    /// 点 `e` 时落在哪。WDA 不给可见性（太慢），只能按位置推：树里在它后面出现、又不是它后代、并且能盖住它的东西
    /// 画在它上面。单靠树里的先后会误判（单元格里的背景层排在按钮后面；导航栏排在滚到它底下的内容前面），所以按层限定：
    /// - 栏里的元素只会被键盘、弹窗、面板盖住
    /// - 可滚动内容里的元素会被内容外面的任何东西盖住（悬浮栏、浮层横幅），但和整个滚动区一样大或更大的非模态层不算：
    ///   那是滚动区的背景、边缘效果（iPadOS 26 浮动侧栏的列表后面跟着几层和侧栏一样大的空容器），不是盖在上面的东西
    /// - 其他元素只会被浮在上面的层（工具栏、标签栏、键盘、弹窗、面板）盖住
    pub fn tap_point(&self, e: &Element) -> TapPoint {
        let cover =
            |p: (f64, f64)| self.blockers.iter().find(|b| b.span.0 > e.span.1 && can_cover(e, b) && b.rect.contains(p));
        let center = (e.center.0 as f64, e.center.1 as f64);
        let Some(first) = cover(center) else { return TapPoint::Center(center) };
        let v = e.visible;
        let inset = (v.w / 4.0).min(v.h / 4.0).min(4.0);
        let along =
            |start: f64, len: f64, n: usize, i: usize| start + inset + (len - 2.0 * inset) * i as f64 / (n - 1) as f64;
        let mut points: Vec<(f64, f64)> = (0..7)
            .flat_map(|i| (0..5).map(move |j| (i, j)))
            .map(|(i, j)| (along(v.x, v.w, 7, i), along(v.y, v.h, 5, j)))
            .collect();
        let d = |p: &(f64, f64)| (p.0 - center.0).powi(2) + (p.1 - center.1).powi(2);
        points.sort_by(|a, b| d(a).total_cmp(&d(b)));
        let by = if first.name.is_empty() {
            ictl_l10n::tr!("没有文字的浮层", "an overlay without text").to_owned()
        } else {
            first.name.clone()
        };
        // the point is rounded before it is tested: a candidate that rounds onto the covering control, or out of
        // what is visible of the element, is skipped for the next one
        match points.into_iter().map(|p| (p.0.round(), p.1.round())).find(|p| v.contains(*p) && cover(*p).is_none()) {
            Some(p) => TapPoint::Moved { at: p, by },
            None => TapPoint::Covered { by },
        }
    }
}

fn can_cover(e: &Element, b: &Blocker) -> bool {
    (e.group == 0 || b.group != e.group)
        && match e.layer {
            Layer::Bar => b.modal,
            Layer::Scroll => b.modal || !e.scroller.is_some_and(|s| b.rect.covers(&s)),
            Layer::Plain => b.floating,
        }
}

/// 超长文字截断显示（筛选、按名字点仍按全文）
pub(super) fn clip(s: &str, max: usize, keep: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_owned()
    } else {
        ictl_l10n::trf!("{}…(共 {n} 字)", "{}…({n} characters)", s.chars().take(keep).collect::<String>())
    }
}

impl Element {
    /// Inside a scroll area's content (a list's rows, a page): what a swipe moves. Bars, a scroll area itself and
    /// what lies outside one don't move with it. A tree read natively has no scroll areas: nothing is
    pub fn in_scroll(&self) -> bool {
        self.layer == Layer::Scroll
    }

    /// `needle` is already lowercase so a page of elements can share it.
    pub fn matches_filter(&self, needle: &str) -> bool {
        self.contains_text(needle) || self.kind.to_lowercase().contains(needle)
    }

    pub fn contains_text(&self, needle: &str) -> bool {
        needle.is_empty() || self.haystack().contains(needle)
    }

    fn haystack(&self) -> String {
        format!("{} {} {}", self.label, self.name, self.value).to_lowercase()
    }

    /// 与 toolkit 相同的一行描述：`Button "显示与亮度" id="..." @(215,676) 390x53`。超长的文字和标识截断
    pub fn describe(&self) -> String {
        format!("{} @({},{}) {}x{}", self.describe_text(), self.center.0, self.center.1, self.size.0, self.size.1)
    }

    /// Text and identifier without a position. Suitable for rows collected from earlier viewports.
    pub fn describe_text(&self) -> String {
        let text =
            [&self.label, &self.name, &self.value].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
        let mut s = format!("{} \"{}\"", self.kind, clip(&text, 80, 60));
        if !self.name.is_empty() && !self.label.is_empty() && self.name != self.label {
            let id = if self.name.chars().count() > 48 {
                format!("{}…", self.name.chars().take(40).collect::<String>())
            } else {
                self.name.clone()
            };
            s += &format!(" id=\"{id}\"");
        }
        if !self.value.is_empty() && self.value != self.label && self.value != self.name {
            let v: String = self.value.chars().take(60).collect();
            s += &format!(" value=\"{v}\"");
        }
        s
    }
}

/// `text` with running seconds ("59 s", "59 秒后") and relative times ("2 分钟前", "2 min ago") made equal. Nothing
/// else: clock times, amounts and percentages can be what tells one row from another.
fn steady_text(text: &str) -> std::borrow::Cow<'_, str> {
    static RUNNING: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)^\(?\d+\s*s\)?$|\d+\s*秒|\d+\s*(?:secs?|seconds?)\b|\d+\s*(?:分钟|小时)前|\d+\s*(?:m|mins?|minutes?|h|hrs?|hours?)\s+ago\b",
        )
        .expect("valid regex")
    });
    RUNNING.replace_all(text, "#")
}

/// Actual match used by the daemon for confirmation and partial-match reporting.
pub struct MatchedScope {
    pub description: String,
    pub identity: String,
    pub partial: bool,
}

/// 输入框类元素
pub(super) const EDITABLE: [&str; 4] = ["TextField", "SearchField", "TextView", "SecureTextField"];

/// How [`Selector::text`] is matched against elements
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MatchMode {
    /// Exact label or name first, falling back to case-insensitive substring match
    #[default]
    Auto,
    /// Exact label or name match only
    Exact,
    /// Case-insensitive substring match in label, name, or value
    Contains,
}

/// Combined element filter: optional text plus optional type (`kind`), accessibility id (`name`),
/// [`MatchMode`], and optional container scope (`within` / `within_kind`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Selector<'a> {
    pub text: &'a str,
    pub kind: Option<&'a str>,
    pub id: Option<&'a str>,
    pub mode: MatchMode,
    /// Scope matches to a container or row matching this text/identifier (exact match preferred over substring)
    pub within: Option<&'a str>,
    /// Scope matches to a container of this element type (e.g. `Alert`, `Cell`, `TabBar`; case-insensitive)
    pub within_kind: Option<&'a str>,
}

/// Case-insensitive `XCUIElementType` comparison, stripping an optional `XCUIElementType` prefix.
fn kind_matches(element_kind: &str, wanted: &str) -> bool {
    const PREFIX: &str = "XCUIElementType";
    let wanted = wanted
        .get(..PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(PREFIX))
        .map_or(wanted, |_| &wanted[PREFIX.len()..]);
    element_kind.eq_ignore_ascii_case(wanted)
}

impl<'a> Selector<'a> {
    pub fn text(text: &'a str) -> Self {
        Self { text, kind: None, id: None, mode: MatchMode::Auto, within: None, within_kind: None }
    }

    /// Whether any container scope (`within` or `within_kind`) is active.
    pub fn has_scope(&self) -> bool {
        self.within.is_some() || self.within_kind.is_some()
    }

    /// Whether `e` satisfies the structural constraints (`kind` and `id`), ignoring `text` and `within`
    pub fn matches_structure(&self, e: &Element) -> bool {
        if let Some(kind) = self.kind.filter(|k| !k.is_empty())
            && !kind_matches(&e.kind, kind)
        {
            return false;
        }
        if let Some(id) = self.id.filter(|s| !s.is_empty())
            && e.name != id
        {
            return false;
        }
        true
    }
}

/// Tight semantic containers used when implicitly promoting an anchor element matching `within`
/// (e.g. `StaticText "Alice"` -> its enclosing `Cell` or `Alert`), deliberately excluding broad
/// list/page wrappers (`Table`, `CollectionView`, `ScrollView`, `WebView`) so a missing `Cell`
/// never leaks across every row in a list.
const TIGHT_CONTAINERS: [&str; 18] = [
    "Cell",
    "TableRow",
    "OutlineRow",
    "LayoutItem",
    "Group",
    "Alert",
    "Sheet",
    "Dialog",
    "Popover",
    "Drawer",
    "Menu",
    "Keyboard",
    "NavigationBar",
    "Toolbar",
    "TabBar",
    "TabGroup",
    "SegmentedControl",
    "SearchField",
];

fn is_tight_container(c: &Element, screen: Option<ScreenSize>) -> bool {
    if matches!(c.kind.as_str(), "Group" | "LayoutItem") {
        // A list with margins is still a list. Never promote a row to a page-sized wrapper.
        return c.size.1 <= 96 && screen.is_none_or(|s| c.size.1 as f64 <= s.height * 0.25);
    }
    TIGHT_CONTAINERS.contains(&c.kind.as_str())
}

fn span_contains(outer: (usize, usize), inner: (usize, usize)) -> bool {
    outer.0 < inner.0 && inner.1 <= outer.1
}

fn rect_encloses(outer: Rect, inner: Rect) -> bool {
    const TOL: f64 = 2.0;
    outer.w > 0.0
        && outer.h > 0.0
        && inner.w > 0.0
        && inner.h > 0.0
        && inner.x >= outer.x - TOL
        && inner.y >= outer.y - TOL
        && inner.x + inner.w <= outer.x + outer.w + TOL
        && inner.y + inner.h <= outer.y + outer.h + TOL
}

/// A leaf alone is not evidence of a flat tree. A native field or bar can be followed
/// by its controls directly under Application. Never pull in a nested or earlier page control.
fn flat_contains(c: &Element, e: &Element) -> bool {
    c.app_child
        && e.app_child
        && c.parent == e.parent
        && c.span.0 == c.span.1
        && c.span.1 < e.span.0
        && e.group == 0
        && e.layer == Layer::Plain
        && matches!(
            c.kind.as_str(),
            "SearchField" | "Cell" | "Alert" | "Sheet" | "TabBar" | "Toolbar" | "NavigationBar"
        )
        && rect_encloses(c.visible, e.visible)
}

// A later overlay takes priority over a page field occupying the same rectangle.
// Keep this relation consistent when resolving titles, filtering targets and rechecking identity.
fn flat_owner<'a>(containers: &'a [Element], e: &Element) -> Option<&'a Element> {
    if !e.app_child {
        return None;
    }
    containers.iter().rev().find(|c| flat_contains(c, e))
}

/// Whether an element is in a scope. Where a tree has no containers, a row is only inferred from positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RowFit {
    Out,
    /// On the same line, but it may belong to another column or another title
    Unsure,
    In,
}

/// Siblings side by side, of the height of ordinary controls
fn same_line(a: &Element, e: &Element) -> bool {
    if a.parent != e.parent || a.layer != e.layer || a.group != e.group || a.scroller != e.scroller {
        return false;
    }
    let (a, b) = (a.visible, e.visible);
    let small = a.h.min(b.h);
    let large = a.h.max(b.h);
    let dy = (a.y + a.h / 2.0 - b.y - b.h / 2.0).abs();
    small > 0.0 && large <= 96.0 && large <= (small * 3.0).max(44.0) && dy <= (small * 0.5).min(14.0)
}

fn side_gap(a: &Element, b: &Element) -> f64 {
    let (a, b) = (a.visible, b.visible);
    (a.x - b.x - b.w).max(b.x - a.x - a.w)
}

/// Controls that show their row's title as their own content (a SwiftUI row is one Button around its texts)
const TITLED: [&str; 7] = ["Button", "Link", "Icon", "MenuItem", "Switch", "Tab", "Cell"];

#[derive(Clone, Copy)]
struct Scope<'a> {
    root: &'a Element,
    anchor: Option<&'a Element>,
    row: bool,
    elements: &'a [Element],
    hidden: &'a [Element],
    containers: &'a [Element],
}

impl Scope<'_> {
    fn fit(self, e: &Element, screen: Option<ScreenSize>) -> RowFit {
        if self.root.span == e.span || self.anchor.is_some_and(|a| a.span == e.span) {
            return RowFit::Out;
        }
        if self.row {
            let of = |a: &Element| self.row_fit(a, e, screen);
            return self.anchor.map_or(RowFit::Out, of).max(of(self.root));
        }
        let inside = span_contains(self.root.span, e.span)
            || (flat_contains(self.root, e)
                && flat_owner(self.containers, e).is_none_or(|owner| owner.span == self.root.span));
        if inside { RowFit::In } else { RowFit::Out }
    }

    /// Whether `e` is in the row titled `a`
    fn row_fit(self, a: &Element, e: &Element, screen: Option<ScreenSize>) -> RowFit {
        if !same_line(a, e) || flat_owner(self.containers, e).is_some() {
            return RowFit::Out;
        }
        // Without a parent, even adjacent buttons can belong to different panes on an iPad.
        if a.app_child && screen.is_some_and(|s| s.width >= 600.0) {
            return RowFit::Unsure;
        }
        let reach = screen.map_or(300.0, |s| (s.width * 0.7).min(300.0));
        if side_gap(a, e) > reach {
            return RowFit::Unsure;
        }
        // Two items side by side (`Alice [Follow]  Bob [Follow]`): a control goes with the title next to it. A text
        // between the two is another item's title only past a control of the first (`Alice  Online  [Delete]` is one)
        let mid = |e: &Element| e.visible.x + e.visible.w / 2.0;
        let between = |t: f64, a: f64, b: f64| a.min(b) < t && t < a.max(b);
        let split = |t: &Element| {
            self.elements.iter().any(|c| {
                !matches!(c.kind.as_str(), "StaticText" | "Image" | "Other")
                    && c.span != a.span
                    && c.span != e.span
                    && between(mid(c), mid(a), mid(t))
                    && same_line(c, e)
            })
        };
        let titles = self.elements.iter().filter(|t| {
            t.span != a.span
                && t.span != e.span
                && !t.input_echo
                && same_line(t, e)
                && (t.kind == "StaticText"
                    || (TITLED.contains(&t.kind.as_str())
                        && self.hidden.iter().any(|h| span_contains(t.span, h.span) && h.label != t.label)))
        });
        let (inner, outer): (Vec<_>, Vec<_>) = titles.partition(|t| between(mid(t), mid(a), mid(e)));
        let near = inner.iter().map(|t| side_gap(t, e)).fold(side_gap(a, e), f64::min);
        let rival = inner.iter().any(|t| split(t)) || outer.iter().any(|t| side_gap(t, e) < near);
        if rival { RowFit::Unsure } else { RowFit::In }
    }

    fn contains(self, e: &Element, screen: Option<ScreenSize>) -> bool {
        self.fit(e, screen) == RowFit::In
    }
}

#[derive(Default)]
struct Scopes<'a> {
    items: Vec<Scope<'a>>,
    excluded: std::collections::HashSet<(usize, usize)>,
    partial: bool,
}

impl<'a> Scopes<'a> {
    fn owner(&self, e: &Element, screen: Option<ScreenSize>) -> Option<Scope<'a>> {
        if self.excluded.contains(&e.span) {
            return None;
        }
        self.items.iter().copied().find(|s| s.contains(e, screen))
    }

    /// The scope whose title `e` itself is, or shows as its own content
    fn anchored_at(&self, e: &Element) -> Option<Scope<'a>> {
        self.items
            .iter()
            .copied()
            .find(|s| s.anchor.is_some_and(|a| a.span == e.span) || (s.row && s.root.span == e.span))
    }
}

fn resolve_scopes<'a>(elements: &'a [Element], tree: Option<&'a Tree>, sel: Selector<'_>, shown: bool) -> Scopes<'a> {
    let containers = tree.map_or(&[][..], |t| t.containers.as_slice());
    let hidden = tree.map_or(&[][..], |t| t.anchors.as_slice());
    let screen = tree.and_then(|t| t.screen);
    let within = sel.within.map(str::trim);
    let kind = sel.within_kind.map(str::trim);
    if within == Some("") || kind == Some("") {
        return Scopes::default();
    }
    let kind_ok = |e: &Element| kind.is_none_or(|k| kind_matches(&e.kind, k));
    let lower = within.unwrap_or_default().to_lowercase();
    // What is typed into a field names no row. But an empty field gives its placeholder as its value, and the tree
    // doesn't say which it is: a tap takes a field by its value (`echoing`) only when nothing else has that title.
    let collect = |partial: bool, echoing: bool| {
        let mut result = Scopes { partial, ..Default::default() };
        let matches = |e: &Element| {
            let Some(w) = within else { return !(shown && e.input_echo) };
            if e.input_echo {
                return false;
            }
            if EDITABLE.contains(&e.kind.as_str()) {
                if echoing {
                    return e.label == w || e.name == w || e.value == w;
                }
                return if partial { shown_contains(e, &lower) } else { shown_exact(e, w) };
            }
            if partial {
                contains_lowercased(&e.label, &lower)
                    || contains_lowercased(&e.value, &lower)
                    || (e.label.is_empty() && contains_lowercased(&e.name, &lower))
            } else {
                e.label == w || e.name == w || e.value == w
            }
        };
        // Prefer directly named containers. The public list can also contain controls
        // with real children, for example the outer Switch wrapping a smaller Switch.
        for (c, structural) in containers.iter().map(|c| (c, true)).chain(elements.iter().map(|c| (c, false))) {
            if !kind_ok(c) || !matches(c) || result.excluded.contains(&c.span) {
                continue;
            }
            if structural || (c.span.0 < c.span.1 && elements.iter().any(|o| span_contains(c.span, o.span))) {
                result.excluded.insert(c.span);
                result.items.push(Scope { root: c, anchor: None, row: false, elements, hidden, containers });
            }
        }
        if within.is_none() {
            return result;
        }
        let direct = result.items.len();
        for a in elements.iter().chain(hidden) {
            if !matches(a) || result.excluded.contains(&a.span) {
                continue;
            }
            if result.items[..direct].iter().any(|s| s.contains(a, screen)) {
                result.excluded.insert(a.span);
                continue;
            }
            // Stop at the nearest structural boundary. In particular, never walk
            // through a Table to turn a row title into a scope covering its whole Sheet.
            let around = containers
                .iter()
                .filter(|c| kind_ok(c) && span_contains(c.span, a.span))
                .min_by_key(|c| c.span.1 - c.span.0);
            let owner = around.or_else(|| flat_owner(containers, a).filter(|c| kind_ok(c)));
            let scope = if let Some(c) = owner.filter(|c| kind.is_some() || is_tight_container(c, screen)) {
                Scope { root: c, anchor: Some(a), row: false, elements, hidden, containers }
            } else if kind.is_none() {
                // a title inside a button: what is beside that button is in its row too
                let root = elements
                    .iter()
                    .filter(|c| TITLED.contains(&c.kind.as_str()) && span_contains(c.span, a.span))
                    .filter(|c| around.is_none_or(|o| span_contains(o.span, c.span)))
                    .min_by_key(|c| c.span.1 - c.span.0)
                    .unwrap_or(a);
                Scope { root, anchor: Some(a), row: true, elements, hidden, containers }
            } else {
                continue;
            };
            result.excluded.insert(a.span);
            result.items.push(scope);
        }
        result
    };
    let mut found = collect(false, false);
    if within.is_some() && found.items.is_empty() && sel.mode != MatchMode::Exact {
        found = collect(true, false);
    }
    if within.is_some() && found.items.is_empty() && !shown {
        found = collect(false, true);
    }
    found
}

/// Elements matching `sel`, and whether others may match but can't be told to be in its scope
/// ([`Tree::scope_unsure`])
fn search<'a>(
    elements: &'a [Element],
    tree: Option<&'a Tree>,
    sel: Selector<'_>,
    shown: bool,
) -> (Vec<&'a Element>, bool) {
    let pool = elements.iter().filter(|e| sel.matches_structure(e));
    if !sel.has_scope() {
        if !shown {
            return (match_text(pool.collect(), sel, shown), false);
        }
        // What is typed into a field is echoed by its StaticText child too: that echo alone is no wait result, only
        // uncertainty (as in the scoped path). An empty field with no label of its own shows its placeholder that way,
        // which is text on screen
        let (echoes, rest): (Vec<_>, Vec<_>) = pool.partition(|e| e.input_echo);
        let found = match_text(rest, sel, shown);
        if !found.is_empty() {
            return (found, false);
        }
        let echoed = match_text(echoes, sel, shown);
        if echoed.is_empty() {
            return (Vec::new(), false);
        }
        let (placeholder, _): (Vec<_>, Vec<_>) = echoed.into_iter().partition(|e| is_placeholder_echo(e, elements));
        if !placeholder.is_empty() {
            return (placeholder, false);
        }
        return (Vec::new(), true);
    }
    let scopes = resolve_scopes(elements, tree, sel, shown);
    let screen = tree.and_then(|t| t.screen);
    let (mut inside, mut unsure) = (Vec::new(), Vec::new());
    for e in pool.clone().filter(|e| !scopes.excluded.contains(&e.span)) {
        match scopes.items.iter().map(|s| s.fit(e, screen)).max() {
            // What a field shows is no result, but its placeholder is echoed the same way: not proof of absence either
            Some(RowFit::In) if shown && e.input_echo => unsure.push(e),
            Some(RowFit::In) => inside.push(e),
            Some(RowFit::Unsure) => unsure.push(e),
            Some(RowFit::Out) | None => {}
        }
    }
    let found = match_text(inside, sel, shown);
    if !shown && !sel.text.is_empty() && same_in_one_row(&scopes, &found, screen) {
        return (Vec::new(), true);
    }
    if !found.is_empty() {
        return (found, false);
    }
    if !match_text(unsure, sel, shown).is_empty() {
        return (Vec::new(), true);
    }
    // Nothing beside the title: a control that carries the title itself (a native Settings row is one Switch "VPN",
    // a button may say "Delete Alice") is what was meant, unless it was asked for by that very title
    let title = sel.within.unwrap_or_default().trim().to_lowercase();
    if title.is_empty() || sel.text.trim().to_lowercase() == title {
        return (Vec::new(), false);
    }
    let own = pool
        .filter(|e| !matches!(e.kind.as_str(), "StaticText" | "Image" | "Other") && !(shown && e.input_echo))
        .filter(|e| contains_lowercased(&e.label, &title) || contains_lowercased(&e.name, &title))
        .filter(|e| scopes.anchored_at(e).is_some())
        .collect();
    (match_text(own, sel, shown), false)
}

/// Two controls of the same text in one inferred row: which of them the title goes with is a guess
fn same_in_one_row(scopes: &Scopes<'_>, found: &[&Element], screen: Option<ScreenSize>) -> bool {
    scopes.items.iter().filter(|s| s.row).any(|s| {
        let row: Vec<_> = found.iter().filter(|e| s.contains(e, screen)).collect();
        row.iter().enumerate().any(|(i, a)| {
            row[i + 1..].iter().any(|b| (&a.kind, &a.label) == (&b.kind, &b.label) && !span_contains(a.span, b.span))
        })
    })
}

fn match_text<'a>(pool: Vec<&'a Element>, sel: Selector<'_>, shown: bool) -> Vec<&'a Element> {
    if sel.text.is_empty() {
        return pool;
    }
    if matches!(sel.mode, MatchMode::Auto | MatchMode::Exact) {
        let same =
            |e: &Element| if shown { shown_exact(e, sel.text) } else { e.label == sel.text || e.name == sel.text };
        let exact: Vec<_> = pool.iter().copied().filter(|e| same(e)).collect();
        if !exact.is_empty() || sel.mode == MatchMode::Exact {
            return exact;
        }
    }
    let t = sel.text.to_lowercase();
    pool.into_iter().filter(|e| if shown { shown_contains(e, &t) } else { e.contains_text(&t) }).collect()
}

/// Whether `echo` is the text a field shows because its value is its placeholder: the editable field it is inside has
/// no label or identifier of its own, so the value it echoes is all the field says. A field with its own label
/// echoes what was typed into it instead
fn is_placeholder_echo(echo: &Element, elements: &[Element]) -> bool {
    let text = [&echo.label, &echo.name, &echo.value].into_iter().find(|t| !t.is_empty());
    elements.iter().any(|f| {
        EDITABLE.contains(&f.kind.as_str())
            && span_contains(f.span, echo.span)
            && f.label.is_empty()
            && f.name.is_empty()
            && text.is_some_and(|t| *t == f.value)
    })
}

/// 类型/标签/名字/值里包含 `text` 的元素（不区分大小写）。列元素时筛选用，可以按类型筛（如 `SearchField`）
pub fn filter<'a>(elements: &'a [Element], text: &str) -> Vec<&'a Element> {
    let t = text.to_lowercase();
    elements.iter().filter(|e| e.matches_filter(&t)).collect()
}

/// 按文字找元素：先找标签或名字完全相同的，没有再找标签/名字/值包含该文字的（不看类型）
pub fn find<'a>(elements: &'a [Element], text: &str) -> Vec<&'a Element> {
    find_matching(elements, Selector::text(text))
}

/// 按组合选择器找元素。无文字的容器和被去重的行标题只在完整的 [`Tree::find_matching`] 中可用。
pub fn find_matching<'a>(elements: &'a [Element], sel: Selector<'_>) -> Vec<&'a Element> {
    search(elements, None, sel, false).0
}

/// 等某段文字出现时用：同 [`find`]，但不算输入框里的内容（刚输入的搜索词不能算「结果出来了」）
pub fn find_shown<'a>(elements: &'a [Element], text: &str) -> Vec<&'a Element> {
    find_shown_matching(elements, Selector::text(text))
}

fn contains_lowercased(hay: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if hay.is_ascii() && needle_lower.is_ascii() {
        if hay.len() < needle_lower.len() {
            return false;
        }
        return hay.as_bytes().windows(needle_lower.len()).any(|w| w.eq_ignore_ascii_case(needle_lower.as_bytes()));
    }
    hay.to_lowercase().contains(needle_lower)
}

fn shown_exact(e: &Element, text: &str) -> bool {
    if EDITABLE.contains(&e.kind.as_str()) {
        (e.label != e.value && e.label == text) || (e.name != e.value && e.name == text)
    } else {
        e.label == text || e.name == text
    }
}

fn shown_contains(e: &Element, lower: &str) -> bool {
    if !EDITABLE.contains(&e.kind.as_str()) {
        return contains_lowercased(&e.label, lower)
            || contains_lowercased(&e.name, lower)
            || contains_lowercased(&e.value, lower);
    }
    (e.label != e.value && contains_lowercased(&e.label, lower))
        || (e.name != e.value && contains_lowercased(&e.name, lower))
}

/// 同 [`find_shown`]，同时支持 `kind`、`id`、`mode`、`within`、`within_kind` 组合条件
pub fn find_shown_matching<'a>(elements: &'a [Element], sel: Selector<'_>) -> Vec<&'a Element> {
    search(elements, None, sel, true).0
}

/// Returns all non-occluded visible elements whose visible rectangle contains `(x, y)`, ignoring containers larger
/// than 35% of `tree.screen` (when screen dimensions are known). Sorted from smallest area outward, breaking ties by
/// the latest element in tree order (drawn on top).
pub fn elements_at(tree: &Tree, x: f64, y: f64) -> Vec<&Element> {
    elements_at_upto(tree, x, y, Some(0.35))
}

/// [`elements_at`] with its area cap given as the share of `tree.screen` an element may cover (`None`: no cap, so a
/// fallback hit test still finds a full-screen view)
pub fn elements_at_upto(tree: &Tree, x: f64, y: f64, max_area_share: Option<f64>) -> Vec<&Element> {
    let max_area = max_area_share.and_then(|share| tree.screen.map(|s| s.width * s.height * share));
    let mut hits: Vec<(f64, usize, &Element)> = tree
        .elements
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            let r = e.visible;
            if r.w <= 0.0 || r.h <= 0.0 || x < r.x || x > r.x + r.w || y < r.y || y > r.y + r.h {
                return false;
            }
            if max_area.is_some_and(|limit| r.w * r.h > limit) {
                return false;
            }
            !tree.blockers.iter().any(|b| b.span.0 > e.span.1 && can_cover(e, b) && b.rect.contains((x, y)))
        })
        .map(|(idx, e)| (e.visible.w * e.visible.h, idx, e))
        .collect();
    hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    hits.into_iter().map(|(_, _, e)| e).collect()
}

/// Returns the most specific non-occluded visible element at `(x, y)`.
pub fn element_at(tree: &Tree, x: f64, y: f64) -> Option<&Element> {
    elements_at(tree, x, y).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ictl_types::ScreenSize;

    fn el(kind: &str, label: &str, x: f64, y: f64, w: f64, h: f64) -> Element {
        Element {
            kind: kind.into(),
            label: label.into(),
            visible: Rect { x, y, w, h },
            center: ((x + w / 2.0) as i64, (y + h / 2.0) as i64),
            size: (w as i64, h as i64),
            ..Default::default()
        }
    }

    #[test]
    fn element_at_prefers_smallest_then_topmost_and_ignores_large_containers() {
        let tree = Tree {
            screen: Some(ScreenSize { width: 400.0, height: 800.0 }), // 35% = 112_000
            elements: vec![
                el("Other", "container", 0.0, 0.0, 400.0, 700.0),  // 280_000 -> ignored
                el("Cell", "row", 0.0, 100.0, 400.0, 60.0),        // 24_000
                el("Button", "back-btn", 20.0, 110.0, 80.0, 40.0), // 3_200
                el("Button", "top-btn", 20.0, 110.0, 80.0, 40.0),  // 3_200 (later = topmost)
            ],
            ..Default::default()
        };
        assert_eq!(element_at(&tree, 50.0, 130.0).map(|e| e.label.as_str()), Some("top-btn"));
        assert_eq!(element_at(&tree, 250.0, 130.0).map(|e| e.label.as_str()), Some("row"));
        assert!(element_at(&tree, 250.0, 500.0).is_none());
    }

    #[test]
    fn elements_at_includes_parent_button_and_excludes_occluded_elements() {
        let screen = ScreenSize { width: 400.0, height: 800.0 };
        let nested = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="极速支付" x="100" y="600" width="200" height="50">
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="¥99" x="165" y="610" width="70" height="30"/>
                </XCUIElementTypeButton>
            </XCUIElementTypeApplication>"#,
            screen,
        );
        let labels: Vec<&str> = elements_at(&nested, 200.0, 625.0).into_iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["¥99", "极速支付"]);

        let occluded = parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="极速支付" x="100" y="500" width="200" height="50"/>
                <XCUIElementTypeAlert type="XCUIElementTypeAlert" label="提示" x="50" y="450" width="300" height="200">
                    <XCUIElementTypeButton type="XCUIElementTypeButton" label="取消" x="100" y="500" width="200" height="50"/>
                </XCUIElementTypeAlert>
            </XCUIElementTypeApplication>"#,
            screen,
        );
        let occ_labels: Vec<&str> =
            elements_at(&occluded, 200.0, 525.0).into_iter().map(|e| e.label.as_str()).collect();
        assert!(!occ_labels.contains(&"极速支付"), "{occ_labels:?}");
        assert!(occ_labels.contains(&"取消"), "{occ_labels:?}");
    }
}
