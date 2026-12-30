//! Pure geometric and semantic sparsity detection for parsed accessibility trees (`3B-1`).
//!
//! Screens such as games, maps, camera viewfinders, or WebGL/Canvas views expose almost no granular
//! accessibility nodes (or only a single giant canvas/map container plus one or two overlay buttons).
//! Detecting this purely from the parsed [`Tree`] lets `iphone_list_elements` (and `then="elements"`)
//! flag `sparse_tree: true` and guide agents straight to `iphone_screenshot(grid=true)` instead of
//! burning turns polling `list_elements` or `wait_for`.

use super::*;

/// Maximum element count (`self.elements.len() < 5`) eligible to be classified as a sparse tree.
pub const SPARSE_MAX_ELEMENTS: usize = 5;
/// Maximum granular interactive control count (`interactive_count < 3`) eligible to be sparse.
pub const SPARSE_MAX_INTERACTIVE: usize = 3;
/// Maximum granular UI screen coverage ratio (`coverage_ratio < 0.12`) eligible to be sparse.
pub const SPARSE_MAX_COVERAGE_RATIO: f64 = 0.12;
/// Single clipped element area fraction above which an element is treated as a giant canvas/map
/// background (`area > 0.40 * screen_area`) and excluded from both `covered_area` and `interactive_count`.
pub const GIANT_ELEMENT_MAX_FRACTION: f64 = 0.40;

/// Element kinds considered granular interactive controls when counting `interactive_count`.
const INTERACTIVE_KINDS: [&str; 17] = [
    "Button",
    "Cell",
    "Icon",
    "Link",
    "MenuItem",
    "SearchField",
    "TextField",
    "SecureTextField",
    "TextView",
    "Switch",
    "Tab",
    "SegmentedControl",
    "Slider",
    "Stepper",
    "Picker",
    "DatePicker",
    "PageIndicator",
];

/// Modal and keyboard element/container kinds whose visible presence on screen excludes a tree
/// from being misclassified as a sparse custom-drawn canvas (e.g. a 2-button action sheet or alert).
const MODAL_OR_KEYBOARD_KINDS: [&str; 5] = ["Alert", "Dialog", "Sheet", "Popover", "Keyboard"];

/// Lock-screen identifier cues that identify a lock/passcode screen even when a [`Tree`] is
/// constructed directly without going through [`Tree::of`].
const LOCK_GLYPH_MARKERS: [&str; 3] = ["proud-lock", "passcode-view", "call-to-action-label"];

/// Geometric and semantic coverage summary for a parsed [`Tree`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TreeCoverage {
    /// Total number of elements in [`Tree::elements`] (including any giant background nodes).
    pub element_count: usize,
    /// Number of onscreen, non-giant granular interactive controls in [`Tree::elements`].
    pub interactive_count: usize,
    /// Exact 2D union area (in square points) of onscreen, non-giant elements clipped to the screen.
    pub covered_area: f64,
    /// Oriented screen area (`width * height` in square points), or `0.0` if the screen size is missing/invalid.
    pub screen_area: f64,
    /// Fraction of the screen covered by granular UI elements (`covered_area / screen_area`, clamped to `0.0..=1.0`).
    pub coverage_ratio: f64,
    /// True when the tree has no exclusion condition and falls below all three sparsity thresholds.
    pub sparse: bool,
}

fn is_interactive_kind(kind: &str) -> bool {
    INTERACTIVE_KINDS.iter().any(|k| kind.eq_ignore_ascii_case(k))
}

fn is_modal_or_keyboard_kind(kind: &str) -> bool {
    MODAL_OR_KEYBOARD_KINDS.iter().any(|k| kind.eq_ignore_ascii_case(k))
}

fn element_has_lock_marker(e: &Element) -> bool {
    LOCK_GLYPH_MARKERS.iter().any(|m| e.label == *m || e.name == *m || e.value == *m)
        || [&e.label, &e.name, &e.value].iter().any(|t| t.contains("systemApertureElementIdentifierLock"))
}

fn element_rect(e: &Element) -> Option<Rect> {
    let v = e.visible;
    if v.x.is_finite() && v.y.is_finite() && v.w.is_finite() && v.h.is_finite() && v.w > 0.0 && v.h > 0.0 {
        return Some(v);
    }
    if v == Rect::default() && e.size.0 > 0 && e.size.1 > 0 {
        let w = e.size.0 as f64;
        let h = e.size.1 as f64;
        return Some(Rect { x: e.center.0 as f64 - w / 2.0, y: e.center.1 as f64 - h / 2.0, w, h });
    }
    None
}

fn clip_to_screen(rect: Rect, screen: ScreenSize) -> Option<(f64, f64, f64, f64)> {
    let x1 = rect.x.max(0.0).min(screen.width);
    let y1 = rect.y.max(0.0).min(screen.height);
    let x2 = (rect.x + rect.w).max(0.0).min(screen.width);
    let y2 = (rect.y + rect.h).max(0.0).min(screen.height);
    (x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite() && x2 > x1 && y2 > y1)
        .then_some((x1, y1, x2, y2))
}

fn clip_element(e: &Element, screen: ScreenSize) -> Option<(f64, f64, f64, f64)> {
    clip_to_screen(element_rect(e)?, screen)
}

/// Exact union area of axis-aligned rectangles `(x1, y1, x2, y2)` via X-coordinate discretization
/// and Y-interval merging (pure `f64`, zero rasterization error, zero extra dependencies).
fn rect_union_area(rects: &[(f64, f64, f64, f64)]) -> f64 {
    if rects.is_empty() {
        return 0.0;
    }
    let mut xs: Vec<f64> = Vec::with_capacity(rects.len() * 2);
    for &(x1, _, x2, _) in rects {
        xs.push(x1);
        xs.push(x2);
    }
    xs.sort_by(f64::total_cmp);
    xs.dedup();

    let mut intervals: Vec<(f64, f64)> = Vec::new();
    let mut total = 0.0;
    for pair in xs.windows(2) {
        let (xa, xb) = (pair[0], pair[1]);
        let dx = xb - xa;
        if dx <= 0.0 {
            continue;
        }
        intervals.clear();
        for &(x1, y1, x2, y2) in rects {
            if x1 <= xa && x2 >= xb {
                intervals.push((y1, y2));
            }
        }
        if intervals.is_empty() {
            continue;
        }
        intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let mut cur_y1 = intervals[0].0;
        let mut cur_y2 = intervals[0].1;
        let mut dy = 0.0;
        for &(y1, y2) in &intervals[1..] {
            if y1 <= cur_y2 {
                if y2 > cur_y2 {
                    cur_y2 = y2;
                }
            } else {
                dy += cur_y2 - cur_y1;
                cur_y1 = y1;
                cur_y2 = y2;
            }
        }
        dy += cur_y2 - cur_y1;
        total += dx * dy;
    }
    total
}

impl Tree {
    /// Computes exact granular UI coverage metrics and whether this complete accessibility tree is sparse.
    ///
    /// Hard exclusions (always `sparse == false`):
    /// - `self.incomplete` (or `self.incomplete_reason.is_some()`),
    /// - missing or non-positive/non-finite `self.screen`,
    /// - loading spinner screen (`self.loading` or an onscreen `ActivityIndicator` in `elements` or `containers`),
    /// - lock/passcode screen (`locked_cover`, `passcode_field`, `use_passcode_button`, or lock glyph markers),
    /// - visible modal/keyboard layers (`Alert`, `Dialog`, `Sheet`, `Popover`, `Keyboard` with clipped onscreen
    ///   area `> 0.0` in `elements` or `containers`, `self.alert().is_some()`, or any `Key` in `elements`).
    ///
    /// Single giant background/canvas nodes whose clipped area exceeds 40% of `screen_area` are excluded from
    /// both `covered_area` and `interactive_count` (while still counted in `element_count`).
    pub fn coverage(&self) -> TreeCoverage {
        let element_count = self.elements.len();
        let Some(screen) = self.screen else {
            return TreeCoverage {
                element_count,
                interactive_count: 0,
                covered_area: 0.0,
                screen_area: 0.0,
                coverage_ratio: 0.0,
                sparse: false,
            };
        };
        if !screen.width.is_finite() || !screen.height.is_finite() || screen.width <= 0.0 || screen.height <= 0.0 {
            return TreeCoverage {
                element_count,
                interactive_count: 0,
                covered_area: 0.0,
                screen_area: 0.0,
                coverage_ratio: 0.0,
                sparse: false,
            };
        }
        let screen_area = screen.width * screen.height;
        if !screen_area.is_finite() || screen_area <= 0.0 {
            return TreeCoverage {
                element_count,
                interactive_count: 0,
                covered_area: 0.0,
                screen_area: 0.0,
                coverage_ratio: 0.0,
                sparse: false,
            };
        }

        let giant_cutoff = GIANT_ELEMENT_MAX_FRACTION * screen_area;
        let mut rects: Vec<(f64, f64, f64, f64)> = Vec::with_capacity(element_count);
        let mut interactive_count = 0usize;
        for e in &self.elements {
            let Some(clipped) = clip_element(e, screen) else { continue };
            let area = (clipped.2 - clipped.0) * (clipped.3 - clipped.1);
            if area > giant_cutoff {
                continue;
            }
            rects.push(clipped);
            if is_interactive_kind(&e.kind) {
                interactive_count += 1;
            }
        }

        let covered_area = rect_union_area(&rects).clamp(0.0, screen_area);
        let coverage_ratio = (covered_area / screen_area).clamp(0.0, 1.0);

        let excluded = self.incomplete
            || self.incomplete_reason.is_some()
            || self.is_loading(screen)
            || self.is_lock_or_keypad()
            || self.has_visible_modal_or_keyboard(screen);

        let sparse = !excluded
            && element_count < SPARSE_MAX_ELEMENTS
            && interactive_count < SPARSE_MAX_INTERACTIVE
            && coverage_ratio < SPARSE_MAX_COVERAGE_RATIO;

        TreeCoverage { element_count, interactive_count, covered_area, screen_area, coverage_ratio, sparse }
    }

    /// Returns `true` when this complete, unfiltered accessibility tree has almost no granular UI controls
    /// (typical of games, maps, camera viewfinders, or WebGL/Canvas views).
    pub fn is_sparse(&self) -> bool {
        self.elements.len() < SPARSE_MAX_ELEMENTS && self.coverage().sparse
    }

    fn is_loading(&self, screen: ScreenSize) -> bool {
        self.loading
            || self
                .elements
                .iter()
                .chain(self.containers.iter())
                .any(|e| e.kind.eq_ignore_ascii_case("ActivityIndicator") && clip_element(e, screen).is_some())
    }

    fn is_lock_or_keypad(&self) -> bool {
        self.locked_cover
            || crate::passcode_field(&self.elements).is_some()
            || crate::use_passcode_button(&self.elements).is_some()
            || self
                .elements
                .iter()
                .chain(self.containers.iter())
                .chain(self.anchors.iter())
                .any(element_has_lock_marker)
    }

    fn has_visible_modal_or_keyboard(&self, screen: ScreenSize) -> bool {
        self.alert().is_some()
            || self.elements.iter().any(|e| e.kind.eq_ignore_ascii_case("Key"))
            || self
                .elements
                .iter()
                .chain(self.containers.iter())
                .any(|e| is_modal_or_keyboard_kind(&e.kind) && clip_element(e, screen).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: ScreenSize = ScreenSize { width: 400.0, height: 800.0 }; // screen_area = 320_000

    fn make_el(kind: &str, label: &str, x: f64, y: f64, w: f64, h: f64) -> Element {
        Element {
            kind: kind.into(),
            label: label.into(),
            center: ((x + w / 2.0).round() as i64, (y + h / 2.0).round() as i64),
            size: (w.round() as i64, h.round() as i64),
            visible: Rect { x, y, w, h },
            ..Default::default()
        }
    }

    fn tree_with(screen: Option<ScreenSize>, elements: Vec<Element>) -> Tree {
        Tree { elements, screen, ..Default::default() }
    }

    #[test]
    fn rect_union_area_handles_disjoint_overlapping_cross_and_clipping() {
        // Disjoint: 100x50 + 60x40 = 5000 + 2400 = 7400.
        assert!((rect_union_area(&[(0.0, 0.0, 100.0, 50.0), (200.0, 100.0, 260.0, 140.0)]) - 7400.0).abs() < 1e-9);

        // Kills M09: disjoint Y-intervals within the SAME X slice must all accumulate in the `else` branch.
        // Two 100x40 rectangles stacked vertically at x in [10, 110]: 4000 + 4000 = 8000.
        assert!((rect_union_area(&[(10.0, 10.0, 110.0, 50.0), (10.0, 100.0, 110.0, 140.0)]) - 8000.0).abs() < 1e-9);
        // Three disjoint Y-bands in the same X slice (middle band formed by two overlapping rects):
        // dx = 100, dy = (20-0) + (100-50) + (170-150) = 90 -> area = 9000.
        let three_bands = [
            (10.0, 0.0, 110.0, 20.0),
            (10.0, 50.0, 110.0, 80.0),
            (10.0, 70.0, 110.0, 100.0),
            (10.0, 150.0, 110.0, 170.0),
        ];
        assert!((rect_union_area(&three_bands) - 9000.0).abs() < 1e-9);
        // Same-X vertically disjoint labels reaching exactly 12% combined coverage (2 * 200x96 = 38_400 on 400x800):
        // dropping the first Y-band would compute 6% and falsely mark sparse!
        let vertical_12 = tree_with(
            Some(PHONE),
            vec![
                make_el("StaticText", "Top", 50.0, 100.0, 200.0, 96.0),
                make_el("StaticText", "Bottom", 50.0, 300.0, 200.0, 96.0),
            ],
        );
        let cov_v12 = vertical_12.coverage();
        assert!((cov_v12.covered_area - 38_400.0).abs() < 1e-9);
        assert!((cov_v12.coverage_ratio - 0.12).abs() < 1e-9);
        assert!(!cov_v12.sparse && !vertical_12.is_sparse());

        // Identical overlapping rectangles: union is 10_000, NOT 40_000.
        let stacked = vec![(10.0, 10.0, 110.0, 110.0); 4];
        assert!((rect_union_area(&stacked) - 10_000.0).abs() < 1e-9);

        // Cross shape: horizontal 200x40 (8000) + vertical 40x200 (8000) - center 40x40 (1600) = 14_400.
        let cross = [(0.0, 80.0, 200.0, 120.0), (80.0, 0.0, 120.0, 200.0)];
        assert!((rect_union_area(&cross) - 14_400.0).abs() < 1e-9);

        // 4 identical overlapping 100x100 StaticTexts on 400x800: naive sum would be 12.5% (>=12%),
        // but exact union is 10_000 / 320_000 = 3.125% (<12%) -> MUST be sparse!
        let els: Vec<_> = (0..4).map(|i| make_el("StaticText", &format!("T{i}"), 10.0, 10.0, 100.0, 100.0)).collect();
        let t = tree_with(Some(PHONE), els);
        let cov = t.coverage();
        assert_eq!(cov.element_count, 4);
        assert_eq!(cov.interactive_count, 0);
        assert!((cov.covered_area - 10_000.0).abs() < 1e-9);
        assert!((cov.coverage_ratio - (10_000.0 / 320_000.0)).abs() < 1e-9);
        assert!(cov.sparse);
        assert_eq!(t.is_sparse(), cov.sparse);

        // Partial offscreen clipping + landscape screen (800x400): (-50, 0, 100x100) clips to (0..50, 0..100) = 5000.
        let landscape = ScreenSize { width: 800.0, height: 400.0 };
        let clipped = tree_with(Some(landscape), vec![make_el("StaticText", "Edge", -50.0, 0.0, 100.0, 100.0)]);
        let c = clipped.coverage();
        assert!((c.covered_area - 5000.0).abs() < 1e-9);
        assert!((c.screen_area - 320_000.0).abs() < 1e-9);
        assert!(c.sparse);

        // Pins `element_rect`'s `Rect::default()` fallback to `(center, size)` for hand-constructed `Element`s.
        let fallback_big = tree_with(
            Some(PHONE),
            vec![Element {
                kind: "StaticText".into(),
                label: "Banner".into(),
                center: (200, 300),
                size: (400, 120),
                visible: Rect::default(),
                ..Default::default()
            }],
        );
        let cov_fb = fallback_big.coverage();
        assert!((cov_fb.covered_area - 48_000.0).abs() < 1e-9);
        assert!((cov_fb.coverage_ratio - 0.15).abs() < 1e-9);
        assert!(!cov_fb.sparse && !fallback_big.is_sparse());

        let fallback_btn = tree_with(
            Some(PHONE),
            vec![Element {
                kind: "Button".into(),
                label: "Play".into(),
                center: (50, 50),
                size: (40, 40),
                visible: Rect::default(),
                ..Default::default()
            }],
        );
        let cov_fb_btn = fallback_btn.coverage();
        assert!((cov_fb_btn.covered_area - 1600.0).abs() < 1e-9);
        assert_eq!(cov_fb_btn.interactive_count, 1);
        assert!(cov_fb_btn.sparse);

        // Zero-sized or explicitly invalid `visible` (non-default) must NOT fabricate area via fallback.
        let zero_and_bad = tree_with(
            Some(PHONE),
            vec![
                Element {
                    kind: "Button".into(),
                    center: (50, 50),
                    size: (0, 0),
                    visible: Rect::default(),
                    ..Default::default()
                },
                Element {
                    kind: "Button".into(),
                    center: (200, 200),
                    size: (300, 120),
                    visible: Rect { x: 10.0, y: 10.0, w: -50.0, h: 40.0 },
                    ..Default::default()
                },
                Element {
                    kind: "Button".into(),
                    center: (200, 200),
                    size: (300, 120),
                    visible: Rect { x: f64::NAN, y: 10.0, w: 50.0, h: 40.0 },
                    ..Default::default()
                },
            ],
        );
        let cov_bad = zero_and_bad.coverage();
        assert_eq!(cov_bad.covered_area, 0.0);
        assert_eq!(cov_bad.interactive_count, 0);
        assert!(cov_bad.sparse);
    }

    #[test]
    fn giant_single_canvas_is_excluded_from_both_area_and_interactive_count() {
        // Screen area = 320_000; 40% cutoff = 128_000.
        // 1. Giant Map (400x700 = 280_000 > 128_000) + 2 small buttons (44x44 each) -> sparse!
        let map_tree = tree_with(
            Some(PHONE),
            vec![
                make_el("Map", "地图", 0.0, 50.0, 400.0, 700.0),
                make_el("Button", "Back", 10.0, 60.0, 44.0, 44.0),
                make_el("Button", "Layers", 340.0, 60.0, 44.0, 44.0),
            ],
        );
        let cov = map_tree.coverage();
        assert_eq!(cov.element_count, 3);
        assert_eq!(cov.interactive_count, 2);
        assert!((cov.covered_area - 2.0 * 44.0 * 44.0).abs() < 1e-9);
        assert!(cov.sparse);
        assert!(map_tree.is_sparse());

        // 2. Giant Button wrapping a game canvas (400x700 > 40%) + 2 small overlay Buttons ->
        //    giant Button MUST be excluded from BOTH covered_area AND interactive_count (interactive_count == 2 < 3)!
        let giant_btn_tree = tree_with(
            Some(PHONE),
            vec![
                make_el("Button", "GameCanvas", 0.0, 50.0, 400.0, 700.0),
                make_el("Button", "Pause", 10.0, 60.0, 44.0, 44.0),
                make_el("Button", "Hint", 340.0, 60.0, 44.0, 44.0),
            ],
        );
        let cov_btn = giant_btn_tree.coverage();
        assert_eq!(cov_btn.element_count, 3);
        assert_eq!(cov_btn.interactive_count, 2, "giant Button must not count as a granular interactive control");
        assert!(cov_btn.sparse);
        assert!(giant_btn_tree.is_sparse());

        // 3. Exact 40% boundary (400x320 = 128_000 == 0.40 * 320_000): NOT > 0.40, so kept -> coverage 40% >= 12% -> NOT sparse.
        let exact_40 = tree_with(Some(PHONE), vec![make_el("Other", "Card", 0.0, 100.0, 400.0, 320.0)]);
        let cov40 = exact_40.coverage();
        assert!((cov40.coverage_ratio - 0.40).abs() < 1e-9);
        assert!(!cov40.sparse);
        assert!(!exact_40.is_sparse());

        // 4. Just above 40% (400x321 = 128_400 > 128_000): excluded -> coverage 0% -> sparse!
        let over_40 = tree_with(Some(PHONE), vec![make_el("Other", "Canvas", 0.0, 100.0, 400.0, 321.0)]);
        let cov_over = over_40.coverage();
        assert_eq!(cov_over.covered_area, 0.0);
        assert!(cov_over.sparse);
        assert!(over_40.is_sparse());
    }

    #[test]
    fn threshold_boundaries_login_page_home_icons_and_empty_screen() {
        // 1. Empty screen (0 elements, valid screen) -> sparse.
        let empty = tree_with(Some(PHONE), vec![]);
        assert!(empty.is_sparse());
        assert!(empty.coverage().sparse);

        // 2. Minimal native login screen (StaticText + TextField + SecureTextField + Button = 4 elements, <12% area,
        //    3 interactive controls) -> MUST NOT be sparse!
        let login = tree_with(
            Some(PHONE),
            vec![
                make_el("StaticText", "Sign In", 150.0, 100.0, 100.0, 30.0),
                make_el("TextField", "Email", 40.0, 180.0, 200.0, 40.0),
                make_el("SecureTextField", "Password", 40.0, 240.0, 200.0, 40.0),
                make_el("Button", "Log In", 40.0, 300.0, 120.0, 44.0),
            ],
        );
        let cov_login = login.coverage();
        assert_eq!(cov_login.element_count, 4);
        assert_eq!(cov_login.interactive_count, 3);
        assert!(cov_login.coverage_ratio < 0.12);
        assert!(!cov_login.sparse, "minimal native login screen must not be flagged sparse");
        assert!(!login.is_sparse());

        // 3. Minimal home screen page with 3 app Icons (<12% area) -> Icon is interactive -> MUST NOT be sparse!
        let home_icons = tree_with(
            Some(PHONE),
            vec![
                make_el("Icon", "Photos", 30.0, 80.0, 60.0, 60.0),
                make_el("Icon", "Camera", 130.0, 80.0, 60.0, 60.0),
                make_el("Icon", "Notes", 230.0, 80.0, 60.0, 60.0),
            ],
        );
        assert_eq!(home_icons.coverage().interactive_count, 3);
        assert!(!home_icons.is_sparse(), "home screen icons are interactive controls");

        // 4. Every listed interactive kind is recognized (case-insensitive).
        for kind in INTERACTIVE_KINDS {
            let lower = kind.to_ascii_lowercase();
            let t = tree_with(
                Some(PHONE),
                vec![
                    make_el(&lower, "a", 10.0, 10.0, 20.0, 20.0),
                    make_el(kind, "b", 40.0, 10.0, 20.0, 20.0),
                    make_el(kind, "c", 70.0, 10.0, 20.0, 20.0),
                ],
            );
            assert_eq!(t.coverage().interactive_count, 3, "kind {kind} must count as interactive");
            assert!(!t.is_sparse(), "3x {kind} must not be sparse");
        }

        // 5. Element count boundary: 4 tiny labels -> sparse; 5 tiny labels -> NOT sparse.
        let four = tree_with(
            Some(PHONE),
            (0..4).map(|i| make_el("StaticText", &format!("L{i}"), 10.0, (i * 30) as f64, 40.0, 20.0)).collect(),
        );
        assert!(four.is_sparse());
        let five = tree_with(
            Some(PHONE),
            (0..5).map(|i| make_el("StaticText", &format!("L{i}"), 10.0, (i * 30) as f64, 40.0, 20.0)).collect(),
        );
        assert!(!five.is_sparse());
        assert!(!five.coverage().sparse);

        // 6. Coverage ratio boundary on 400x800 (320_000): 12% = 38_400.
        //    38_300 (< 12%) -> sparse; 38_400 (== 12%) -> NOT sparse.
        let under_12 = tree_with(Some(PHONE), vec![make_el("StaticText", "Banner", 0.0, 0.0, 383.0, 100.0)]);
        assert!(under_12.coverage().coverage_ratio < 0.12);
        assert!(under_12.is_sparse());

        let exact_12 = tree_with(Some(PHONE), vec![make_el("StaticText", "Banner", 0.0, 0.0, 384.0, 100.0)]);
        assert!((exact_12.coverage().coverage_ratio - 0.12).abs() < 1e-9);
        assert!(!exact_12.is_sparse());
    }

    #[test]
    fn hard_exclusions_prevent_false_positives_on_incomplete_invalid_lock_and_modals() {
        // 1. Incomplete tree (even with 0 elements) -> NOT sparse.
        let mut inc = tree_with(Some(PHONE), vec![]);
        inc.incomplete = true;
        assert!(!inc.is_sparse());
        assert!(!inc.coverage().sparse);

        let mut inc_reason = tree_with(Some(PHONE), vec![]);
        inc_reason.incomplete_reason = Some(IncompleteReason::Timeout);
        assert!(!inc_reason.is_sparse());

        // 2. Missing or invalid screen dimensions -> NOT sparse.
        for bad_screen in [
            None,
            Some(ScreenSize { width: 0.0, height: 800.0 }),
            Some(ScreenSize { width: 400.0, height: 0.0 }),
            Some(ScreenSize { width: -400.0, height: 800.0 }),
            Some(ScreenSize { width: f64::NAN, height: 800.0 }),
            Some(ScreenSize { width: f64::INFINITY, height: 800.0 }),
        ] {
            let t = tree_with(bad_screen, vec![]);
            assert!(!t.is_sparse(), "bad screen {bad_screen:?} must not be sparse");
            assert!(!t.coverage().sparse);
        }

        // 3. Loading spinner screen (`tree.loading` or visible `ActivityIndicator`) -> NOT sparse.
        let mut loading_flag = tree_with(Some(PHONE), vec![make_el("Button", "Back", 16.0, 60.0, 44.0, 44.0)]);
        loading_flag.loading = true;
        assert!(!loading_flag.is_sparse(), "tree.loading == true must exclude sparse");
        assert!(!loading_flag.coverage().sparse);

        let parsed_spinner = parse_tree(
            r#"<XCUIElementTypeApplication x="0" y="0" width="400" height="800">
                <XCUIElementTypeButton label="Back" x="16" y="60" width="44" height="44"/>
                <XCUIElementTypeActivityIndicator x="180" y="380" width="40" height="40"/>
            </XCUIElementTypeApplication>"#,
            PHONE,
        );
        assert!(parsed_spinner.loading);
        assert!(!parsed_spinner.is_sparse(), "parsed spinner page must not be flagged sparse");

        // Visible `ActivityIndicator` in `elements` or `containers` excludes sparse even if `loading` was left false.
        let ai_el = tree_with(
            Some(PHONE),
            vec![
                make_el("Button", "Back", 16.0, 60.0, 44.0, 44.0),
                make_el("activityindicator", "In progress", 180.0, 380.0, 40.0, 40.0),
            ],
        );
        assert!(!ai_el.is_sparse(), "visible ActivityIndicator element must exclude sparse");

        let ai_container = Tree {
            elements: vec![make_el("Button", "Back", 16.0, 60.0, 44.0, 44.0)],
            containers: vec![make_el("ActivityIndicator", "", 180.0, 380.0, 40.0, 40.0)],
            screen: Some(PHONE),
            ..Default::default()
        };
        assert!(!ai_container.is_sparse(), "visible ActivityIndicator container must exclude sparse");

        let ai_offscreen = Tree {
            elements: vec![make_el("Button", "Pause", 10.0, 10.0, 40.0, 40.0)],
            containers: vec![make_el("ActivityIndicator", "", 500.0, 500.0, 40.0, 40.0)],
            screen: Some(PHONE),
            ..Default::default()
        };
        assert!(ai_offscreen.is_sparse(), "offscreen ActivityIndicator must not suppress sparse_tree");

        // 4. Lock screen (`locked_cover`), passcode field, Touch ID `use_passcode_button` (2 buttons, `locked_cover == false`),
        //    and lock glyph markers in `elements`/`containers`/`anchors` (`locked_cover == false`) -> NOT sparse.
        let mut locked = tree_with(Some(PHONE), vec![make_el("Button", "Cancel", 20.0, 700.0, 80.0, 44.0)]);
        locked.locked_cover = true;
        assert!(!locked.is_sparse());

        let mut passcode = tree_with(
            Some(PHONE),
            vec![Element {
                kind: "SecureTextField".into(),
                value: "0 of 6 values entered".into(),
                visible: Rect { x: 100.0, y: 200.0, w: 200.0, h: 40.0 },
                ..Default::default()
            }],
        );
        assert!(!passcode.is_sparse(), "passcode field must exclude sparse");
        passcode.elements.clear();
        assert!(passcode.is_sparse());

        // Touch ID prompt (`locked_cover == false`): both labeled "Use Passcode" and structural 2-button stack.
        let use_passcode_labeled = tree_with(
            Some(PHONE),
            vec![
                make_el("Button", "Use Passcode", 140.0, 500.0, 120.0, 44.0),
                make_el("Button", "Cancel", 140.0, 600.0, 120.0, 44.0),
            ],
        );
        assert!(!use_passcode_labeled.locked_cover);
        assert!(!use_passcode_labeled.is_sparse(), "Touch ID Use Passcode prompt must exclude sparse");

        let use_passcode_stacked = tree_with(
            Some(PHONE),
            vec![
                make_el("Button", "Code verwenden", 140.0, 500.0, 120.0, 44.0),
                make_el("Button", "Abbrechen", 140.0, 600.0, 120.0, 44.0),
            ],
        );
        assert!(!use_passcode_stacked.locked_cover);
        assert!(!use_passcode_stacked.is_sparse(), "localized 2-button Touch ID stack must exclude sparse");

        // Lock markers with `locked_cover == false` across `elements`, `containers`, and `anchors` (kills M17).
        for marker in ["proud-lock", "passcode-view", "call-to-action-label", "systemApertureElementIdentifierLock"] {
            let mark_el = Element {
                kind: "Other".into(),
                name: marker.into(),
                visible: Rect { x: 180.0, y: 40.0, w: 30.0, h: 30.0 },
                ..Default::default()
            };
            let in_els = tree_with(Some(PHONE), vec![mark_el.clone()]);
            assert!(
                !in_els.locked_cover && !in_els.is_sparse(),
                "lock marker {marker} in elements must exclude sparse"
            );

            let in_containers = Tree {
                elements: vec![make_el("Button", "Camera", 320.0, 720.0, 44.0, 44.0)],
                containers: vec![mark_el.clone()],
                screen: Some(PHONE),
                ..Default::default()
            };
            assert!(
                !in_containers.locked_cover && !in_containers.is_sparse(),
                "lock marker {marker} in containers must exclude sparse"
            );

            let in_anchors = Tree {
                elements: vec![make_el("Button", "Camera", 320.0, 720.0, 44.0, 44.0)],
                anchors: vec![mark_el],
                screen: Some(PHONE),
                ..Default::default()
            };
            assert!(
                !in_anchors.locked_cover && !in_anchors.is_sparse(),
                "lock marker {marker} in anchors must exclude sparse"
            );
        }

        // 5. Visible modal/keyboard in `elements` OR unlabeled `containers` (case-insensitive) + `Key` -> NOT sparse.
        for modal in ["Alert", "alert", "Dialog", "Sheet", "Popover", "Keyboard"] {
            let in_el = tree_with(
                Some(PHONE),
                vec![
                    make_el(modal, "Modal", 20.0, 500.0, 100.0, 60.0),
                    make_el("Button", "OK", 30.0, 510.0, 60.0, 30.0),
                ],
            );
            assert!(!in_el.is_sparse(), "visible {modal} element must exclude sparse");

            let in_container = Tree {
                elements: vec![make_el("Button", "OK", 30.0, 510.0, 60.0, 30.0)],
                containers: vec![make_el(modal, "", 20.0, 500.0, 100.0, 60.0)],
                screen: Some(PHONE),
                ..Default::default()
            };
            assert!(!in_container.is_sparse(), "visible unlabeled {modal} container must exclude sparse");

            // Offscreen modal container (clipped area == 0.0) must NOT exclude an otherwise sparse canvas!
            let offscreen_container = Tree {
                elements: vec![make_el("Button", "Pause", 10.0, 10.0, 40.0, 40.0)],
                containers: vec![make_el(modal, "", 500.0, 500.0, 100.0, 60.0)],
                screen: Some(PHONE),
                ..Default::default()
            };
            assert!(
                offscreen_container.is_sparse(),
                "offscreen {modal} container with 0 clipped area must not falsely suppress sparse_tree"
            );
        }

        // `Key` element excludes sparse even when only 1 key is listed.
        let key_tree = tree_with(Some(PHONE), vec![make_el("key", "a", 10.0, 600.0, 30.0, 40.0)]);
        assert!(!key_tree.is_sparse());
    }

    #[test]
    fn real_device_fixtures_are_never_misclassified_as_sparse() {
        let phone = ScreenSize { width: 430.0, height: 932.0 };
        let ipad_land =
            View { screen: ScreenSize { width: 1024.0, height: 768.0 }, rotation: Some(Rotation::TopToRight) };
        let ipad_port =
            View { screen: ScreenSize { width: 768.0, height: 1024.0 }, rotation: Some(Rotation::Portrait) };

        let fixtures: [(&str, &str, View); 19] = [
            ("home.xml", include_str!("../tests/fixtures/home.xml"), phone.into()),
            ("lockscreen.xml", include_str!("../tests/fixtures/lockscreen.xml"), phone.into()),
            ("lockscreen-ios27.xml", include_str!("../tests/fixtures/lockscreen-ios27.xml"), phone.into()),
            ("passcode-view-ios27.xml", include_str!("../tests/fixtures/passcode-view-ios27.xml"), phone.into()),
            ("passcode-partial-ios27.xml", include_str!("../tests/fixtures/passcode-partial-ios27.xml"), phone.into()),
            (
                "notification-center-ios27.xml",
                include_str!("../tests/fixtures/notification-center-ios27.xml"),
                phone.into(),
            ),
            (
                "settings-floating-search-ios27.xml",
                include_str!("../tests/fixtures/settings-floating-search-ios27.xml"),
                phone.into(),
            ),
            (
                "settings-floating-search-native-ios27.xml",
                include_str!("../tests/fixtures/settings-floating-search-native-ios27.xml"),
                phone.into(),
            ),
            ("home-widgets-ios27.xml", include_str!("../tests/fixtures/home-widgets-ios27.xml"), phone.into()),
            ("settings-wallet-ios27.xml", include_str!("../tests/fixtures/settings-wallet-ios27.xml"), phone.into()),
            (
                "clock-stopwatch-de-ios27.xml",
                include_str!("../tests/fixtures/clock-stopwatch-de-ios27.xml"),
                phone.into(),
            ),
            (
                "ipad-settings-sidebar-landscape.xml",
                include_str!("../tests/fixtures/ipad-settings-sidebar-landscape.xml"),
                ipad_land,
            ),
            ("ipad-touchid-landscape.xml", include_str!("../tests/fixtures/ipad-touchid-landscape.xml"), ipad_land),
            (
                "ipad-touchid-landscape-home-left.xml",
                include_str!("../tests/fixtures/ipad-touchid-landscape-home-left.xml"),
                ipad_land,
            ),
            ("ipad-touchid-portrait.xml", include_str!("../tests/fixtures/ipad-touchid-portrait.xml"), ipad_port),
            ("ipad-passcode-landscape.xml", include_str!("../tests/fixtures/ipad-passcode-landscape.xml"), ipad_land),
            (
                "ipad-passcode-landscape-home-left.xml",
                include_str!("../tests/fixtures/ipad-passcode-landscape-home-left.xml"),
                ipad_land,
            ),
            ("ipad-passcode-portrait.xml", include_str!("../tests/fixtures/ipad-passcode-portrait.xml"), ipad_port),
            ("ipad-lockscreen-portrait.xml", include_str!("../tests/fixtures/ipad-lockscreen-portrait.xml"), ipad_port),
        ];

        for (name, xml, view) in fixtures {
            let tree = parse_tree(xml, view);
            let cov = tree.coverage();
            assert!(!cov.sparse, "real fixture {name} must not be classified as sparse: {cov:?}");
            assert!(!tree.is_sparse(), "real fixture {name} is_sparse() must agree with coverage()");
        }
    }
}
