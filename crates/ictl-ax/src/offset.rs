//! Where a sheet another process shows is on the screen (the App Store's "Write a Review", #523).
//!
//! Its elements come with frames relative to the sheet, and without the host element that places other remote content
//! ([`crate::node`]). No attribute of theirs gives a place on the screen either (1 to 92 tried on iPhone16,2, iOS
//! 27.3). A hit test does tell which element is at a point of the screen, and an element answers exactly within its
//! frame (its four edges, to 0.1 point; a text view's top to 0.7). So a point that answers with an element bounds the
//! offset to that point minus the element's frame, and points just inside opposite edges bound it to a point.
//!
//! Only answers that name an element of the read bound it. Any other may be due to something over the sheet (the
//! keyboard, an alert) and only steers which point is asked next; a piece of an element that the read didn't list (the
//! icon in a share sheet's cell) speaks for that element at most, as containers also answer outside their own frame. An offset is given only once it is bounded to about a
//! point on both axes and another element agrees with it; or else the sheet stays left out, as a tap in the wrong
//! place is worse than none.

/// x, y, width, height
pub type Frame = (f64, f64, f64, f64);

/// At most this many hit tests for one offset not known yet (about 16 are usual, 10 ms each)
pub const MAX_HITS: usize = 48;
/// How far inside an element's edge a point is asked, which is how exactly the offset gets bounded on each side
const INSET: f64 = 0.5;
/// Bounds crossing by no more than this are the frames' rounding, not a contradiction
const SLACK: f64 = 1.0;
/// Frames alike to this are the same element's (a text view answers with another element of the same frame)
const SAME: f64 = 0.5;
/// This many other elements at most are asked whether they agree
const WITNESSES: usize = 4;

/// What is on top at a point of the screen
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    /// One of the sheet's elements: its frame as the read had it
    Element(Frame),
    /// Something of the sheet's process that the read didn't list, with its frame
    Unlisted(Frame),
    /// Anything else, or nothing
    Other,
}

impl Hit {
    fn is(self, t: Frame) -> bool {
        matches!(self, Self::Element(f) if same_frame(f, t))
    }

    /// Whether it is a piece of `t`
    fn piece_of(self, t: Frame) -> bool {
        let Self::Unlisted(f) = self else { return false };
        f.0 >= t.0 - SAME && f.1 >= t.1 - SAME && f.0 + f.2 <= t.0 + t.2 + SAME && f.1 + f.3 <= t.1 + t.3 + SAME
    }

    /// Whether its own frame has the point, given relative to the sheet
    fn has(self, x: f64, y: f64) -> bool {
        let (Self::Element(f) | Self::Unlisted(f)) = self else { return false };
        f.0 <= x && x <= f.0 + f.2 && f.1 <= y && y <= f.1 + f.3
    }
}

/// Asks for the element at a point of the screen
pub trait Hits {
    /// What is on top at the point. Err: stop asking (no answer, no time left)
    fn at(&mut self, x: f64, y: f64) -> impl std::future::Future<Output = Result<Hit, ()>>;
}

/// Whether two frames are one element's
pub fn same_frame(a: Frame, b: Frame) -> bool {
    (a.0 - b.0).abs() <= SAME && (a.1 - b.1).abs() <= SAME && (a.2 - b.2).abs() <= SAME && (a.3 - b.3).abs() <= SAME
}

/// The range an offset can be in on one axis
#[derive(Debug, Clone, Copy)]
struct Bounds {
    lo: f64,
    hi: f64,
}

impl Bounds {
    const ANY: Self = Self { lo: f64::NEG_INFINITY, hi: f64::INFINITY };

    /// The point `p` lies within the element from `start` on, `size` long
    fn see(&mut self, p: f64, start: f64, size: f64) {
        self.lo = self.lo.max(p - start - size);
        self.hi = self.hi.min(p - start);
    }

    fn contradict(self) -> bool {
        self.lo > self.hi + SLACK
    }

    /// The offset, once bounded: the whole point in the middle, as sheets begin at one, or else the middle itself
    fn settled(self) -> Option<f64> {
        if self.contradict() || self.hi - self.lo > 2.0 * INSET + 0.01 {
            return None;
        }
        let mid = f64::midpoint(self.lo, self.hi);
        let whole = mid.round();
        Some(if (whole - mid).abs() <= INSET { whole } else { mid })
    }
}

/// What the answers so far say
struct Evidence<'a, H> {
    hits: &'a mut H,
    left: usize,
    x: Bounds,
    y: Bounds,
}

impl<H: Hits> Evidence<'_, H> {
    /// Asks for a point. None: give up (no answer, too many asked, or the answers contradict each other: the sheet is
    /// moving, or its elements aren't placed alike)
    async fn ask(&mut self, x: f64, y: f64) -> Option<Hit> {
        self.left = self.left.checked_sub(1)?;
        let on = self.hits.at(x, y).await.ok()?;
        if let Hit::Element(f) = on {
            self.x.see(x, f.0, f.2);
            self.y.see(y, f.1, f.3);
            if self.x.contradict() || self.y.contradict() {
                return None;
            }
        }
        Some(on)
    }

    fn settled(&self) -> Option<(f64, f64)> {
        Some((self.x.settled()?, self.y.settled()?))
    }

    /// Asks just inside `t`'s top left and bottom right corners as `(dx, dy)` places it. Some(false): it isn't there
    async fn confirm(&mut self, t: Frame, (dx, dy): (f64, f64)) -> Option<bool> {
        for (x, y) in [(t.0 + INSET, t.1 + INSET), (t.0 + t.2 - INSET, t.1 + t.3 - INSET)] {
            if !self.ask(x + dx, y + dy).await?.is(t) {
                return Some(false);
            }
        }
        Some(self.settled().is_some())
    }

    /// Narrows one axis down by `t`, which answered at `at`: halves the range by asking at `t`'s near edge, then
    /// confirms what is left just inside both edges. `guess` is tried first
    async fn narrow(&mut self, t: Frame, at: (f64, f64), vertical: bool, guess: Option<f64>) -> Option<()> {
        let (start, size) = if vertical { (t.1, t.3) } else { (t.0, t.2) };
        let point = |p: f64| if vertical { (at.0, p) } else { (p, at.1) };
        let bounds = |e: &Self| if vertical { e.y } else { e.x };
        if let Some(g) = guess.filter(|g| bounds(self).lo <= *g && *g <= bounds(self).hi) {
            for p in [g + start + INSET, g + start + size - INSET] {
                let (x, y) = point(p);
                if !self.ask(x, y).await?.is(t) {
                    break;
                }
            }
            if bounds(self).settled().is_some() {
                return Some(());
            }
        }
        let mut likely = bounds(self);
        while likely.hi - likely.lo > INSET {
            let mid = f64::midpoint(likely.lo, likely.hi);
            let (x, y) = point(mid + start);
            let on = self.ask(x, y).await?;
            if on.is(t) || on.piece_of(t) {
                likely.hi = mid;
            } else {
                likely.lo = mid;
            }
        }
        let mid = f64::midpoint(likely.lo, likely.hi);
        for p in [mid + start + INSET, mid + start + size - INSET] {
            let (x, y) = point(p);
            self.ask(x, y).await?;
        }
        bounds(self).settled().map(|_| ())
    }
}

/// How far the sheet with the elements `targets` (frames relative to it, those without elements of their own under
/// them) is moved on a `width`×`height` screen. `known`: where it was at the last read, confirmed first. None when it
/// can't be told for sure
pub async fn measure(
    targets: &[Frame],
    (width, height): (f64, f64),
    known: Option<(f64, f64)>,
    hits: &mut impl Hits,
) -> Option<(f64, f64)> {
    let mut targets: Vec<Frame> = targets
        .iter()
        .copied()
        .filter(|f| [f.0, f.1, f.2, f.3].iter().all(|v| v.is_finite()) && f.2 >= 8.0 && f.3 >= 8.0)
        .collect();
    targets.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.total_cmp(&b.0)));
    targets.dedup_by(|a, b| same_frame(*a, *b));
    if targets.is_empty() || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let mut left = MAX_HITS;
    if let Some(off) = known {
        // the lowest ones are the likeliest to be under the keyboard
        for t in targets.iter().filter(|t| on_screen(**t, off, (width, height))).take(2) {
            let mut e = Evidence { hits, left, x: Bounds::ANY, y: Bounds::ANY };
            let there = e.confirm(*t, off).await;
            left = e.left;
            if there == Some(true)
                && let Some(off) = e.settled()
                && agreed(&mut e, *t, off, &targets, (width, height)).await == Some(true)
            {
                return Some(off);
            }
        }
    }
    let mut e = Evidence { hits, left, x: Bounds::ANY, y: Bounds::ANY };
    let (centred, first, at) = find(&mut e, &targets, (width, height)).await?;
    e.narrow(first, at, false, Some(centred)).await?;
    // straight above and below a point of its own the rest of it is
    let at = (e.x.settled()? + first.0 + first.2 / 2.0, at.1);
    e.narrow(first, at, true, None).await?;
    let off = e.settled()?;
    agreed(&mut e, first, off, &targets, (width, height)).await?.then_some(off)
}

/// Whether all of `t` is on the screen at the offset
fn on_screen(t: Frame, (dx, dy): (f64, f64), (width, height): (f64, f64)) -> bool {
    t.0 + dx >= 0.0 && t.1 + dy >= 0.0 && t.0 + t.2 + dx <= width && t.1 + t.3 + dy <= height
}

/// Finds a first element: asks down the column of the screen that crosses the most of them. Gives the sideways offset
/// that column goes by, the element and the point it answered at
async fn find<H: Hits>(
    e: &mut Evidence<'_, H>,
    targets: &[Frame],
    (width, height): (f64, f64),
) -> Option<(f64, Frame, (f64, f64))> {
    let left = targets.iter().map(|t| t.0).fold(f64::INFINITY, f64::min);
    let right = targets.iter().map(|t| t.0 + t.2).fold(f64::NEG_INFINITY, f64::max);
    // sheets are centred, and their margins alike on both sides
    let centred = ((width - left - right) / 2.0).max(0.0).round();
    let crossed = |x: f64| -> f64 { targets.iter().filter(|t| t.0 < x && x < t.0 + t.2).map(|t| t.3).sum() };
    let column = targets
        .iter()
        .map(|t| t.0 + (t.2 / 2.0).min(16.0))
        .max_by(|a, b| crossed(*a).total_cmp(&crossed(*b)).then(b.total_cmp(a)))?;
    let mut offsets = vec![centred];
    if centred > 1.0 {
        offsets.push(0.0);
    }
    const STEPS: usize = 16;
    let step = height / STEPS as f64;
    for shift in [0.0, 0.5] {
        for dx in &offsets {
            for i in 1..STEPS {
                let at = (dx + column, (i as f64 + shift) * step);
                // leave enough to narrow it down
                if e.left <= MAX_HITS / 2 {
                    return None;
                }
                if let Hit::Element(f) = e.ask(at.0, at.1).await? {
                    return Some((*dx, f, at));
                }
            }
        }
    }
    None
}

/// Whether the other elements agree with the offset measured by `by`: one of them, or a piece of it, answers in its
/// middle, and none answers where it shouldn't. One with something over it says nothing. With no others there is nothing to ask
async fn agreed<H: Hits>(
    e: &mut Evidence<'_, H>,
    by: Frame,
    off: (f64, f64),
    targets: &[Frame],
    screen: (f64, f64),
) -> Option<bool> {
    let middle = |t: Frame| (t.0 + t.2 / 2.0, t.1 + t.3 / 2.0);
    let far = |t: &Frame| (t.0 - by.0).abs() + (t.1 - by.1).abs();
    let mut others: Vec<Frame> =
        targets.iter().copied().filter(|t| !same_frame(*t, by) && on_screen(*t, off, screen)).collect();
    if others.is_empty() {
        return Some(true);
    }
    others.sort_by(|a, b| far(b).total_cmp(&far(a)));
    for t in others.into_iter().take(WITNESSES) {
        let (x, y) = middle(t);
        // an answer that doesn't fit gives up in `ask`
        let on = e.ask(x + off.0, y + off.1).await?;
        if on.is(t) || (on.piece_of(t) && on.has(x, y)) {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: (f64, f64) = (430.0, 932.0);

    /// The App Store's "Write a Review" sheet as the phone lists it (iPhone16,2, iOS 27.3): it is at (0, 59)
    fn review() -> Vec<Frame> {
        vec![
            (16.0, 16.0, 44.0, 44.0),
            (370.0, 16.0, 44.0, 44.0),
            (38.0, 74.0, 107.0, 34.0),
            (38.0, 112.0, 90.0, 20.0),
            (134.0, 162.0, 162.0, 30.0),
            (54.0, 262.0, 318.0, 23.0),
            (54.0, 333.0, 318.0, 23.0),
            (38.0, 400.0, 354.0, 44.0),
        ]
    }

    /// A screen with a sheet on it
    struct Sim {
        sheet: Vec<Frame>,
        at: (f64, f64),
        /// Pieces of its elements the read didn't list
        pieces: Vec<Frame>,
        /// What is over the sheet, in screen points
        over: Vec<Frame>,
        /// The sheet moves by this much between two hit tests
        drift: f64,
        /// No answer from this hit test on
        dead_from: usize,
        asked: usize,
    }

    impl Sim {
        fn new(sheet: Vec<Frame>, at: (f64, f64)) -> Self {
            Self { sheet, at, pieces: Vec::new(), over: Vec::new(), drift: 0.0, dead_from: usize::MAX, asked: 0 }
        }

        async fn measure(&mut self, screen: (f64, f64), known: Option<(f64, f64)>) -> Option<(f64, f64)> {
            self.asked = 0;
            let targets = self.sheet.clone();
            measure(&targets, screen, known, self).await
        }
    }

    fn within(f: &Frame, x: f64, y: f64) -> bool {
        f.0 <= x && x < f.0 + f.2 && f.1 <= y && y < f.1 + f.3
    }

    impl Hits for Sim {
        async fn at(&mut self, x: f64, y: f64) -> Result<Hit, ()> {
            self.asked += 1;
            if self.asked >= self.dead_from {
                return Err(());
            }
            let on = if self.over.iter().any(|f| within(f, x, y)) {
                Hit::Other
            } else {
                let on = |all: &[Frame]| all.iter().rev().find(|f| within(f, x - self.at.0, y - self.at.1)).copied();
                // the sheet's background answers wherever nothing else does, even outside its own frame
                let background = Hit::Unlisted((0.0, 74.0, 430.0, 363.3));
                on(&self.pieces).map(Hit::Unlisted).or_else(|| on(&self.sheet).map(Hit::Element)).unwrap_or(background)
            };
            self.at.1 += self.drift;
            Ok(on)
        }
    }

    #[tokio::test]
    async fn a_sheet_is_found_and_then_confirmed_cheaply() {
        let mut s = Sim::new(review(), (0.0, 59.0));
        assert_eq!(s.measure(PHONE, None).await, Some((0.0, 59.0)));
        assert!(s.asked <= 30, "{}", s.asked);
        assert_eq!(s.measure(PHONE, Some((0.0, 59.0))).await, Some((0.0, 59.0)));
        assert_eq!(s.asked, 3);
    }

    #[tokio::test]
    async fn a_sheet_that_moved_is_measured_again() {
        // dragged down, by little or much, and turned
        for (at, screen) in
            [((0.0, 60.0), PHONE), ((0.0, 71.0), PHONE), ((0.0, 400.0), PHONE), ((251.0, 0.0), (932.0, 430.0))]
        {
            let mut s = Sim::new(review(), at);
            assert_eq!(s.measure(screen, Some((0.0, 59.0))).await, Some(at));
            assert!(s.asked <= MAX_HITS, "{}", s.asked);
        }
    }

    /// Wherever the sheet is, the answer is either right to a point or missing
    #[tokio::test]
    async fn never_a_wrong_place() {
        let (mut told, mut all) = (0, 0);
        for (w, h) in [PHONE, (1024.0, 1366.0), (1366.0, 1024.0)] {
            for dx in [0.0, 8.0, 100.5, 297.0, 331.0] {
                for dy in (0..700).step_by(23) {
                    let at = (dx, f64::from(dy) + 0.25);
                    let mut s = Sim::new(review(), at);
                    let centred = (dx - (w - 430.0) / 2.0).abs() < 1.0;
                    let got = s.measure((w, h), None).await;
                    assert!(s.asked <= MAX_HITS);
                    if let Some(o) = got {
                        assert!((o.0 - at.0).abs() <= 1.0 && (o.1 - at.1).abs() <= 1.0, "{at:?} {o:?}");
                    }
                    if centred || (w, dx) == (430.0, 0.0) {
                        all += 1;
                        told += usize::from(got.is_some());
                    }
                }
            }
        }
        // those centred, as sheets are: nearly always found (not when hardly any of it is left on the screen)
        assert!(told * 10 >= all * 9, "{told} of {all}");
    }

    #[tokio::test]
    async fn an_ipad_s_form_sheet_is_found() {
        // 430 wide in the middle of 1024
        let mut s = Sim::new(review(), (297.0, 210.0));
        assert_eq!(s.measure((1024.0, 1366.0), None).await, Some((297.0, 210.0)));
    }

    /// The App Store's share sheet (iPhone16,2, iOS 27.3), 412 wide at (9, 59): the middle of each cell answers with
    /// the icon in it, which the read doesn't list
    #[tokio::test]
    async fn icons_in_cells_speak_for_their_cells() {
        let cell = |i: usize, y: f64, h: f64| (25.3 + 93.3 * i as f64, y, 82.0, h);
        let mut sheet = vec![(112.3, 46.3, 266.3, 18.0), (112.3, 64.3, 266.3, 20.0)];
        let mut pieces = vec![(33.3, 33.3, 64.0, 64.0)];
        for (y, h, n) in [(113.3, 135.0, 2), (249.3, 120.3, 4), (371.3, 134.3, 4)] {
            for i in 0..n {
                let c = cell(i, y, h);
                sheet.push(c);
                pieces.push((c.0 + 8.0, y + 16.0, 66.0, 66.0));
                pieces.push((c.0, y + 90.0, 82.0, 14.3));
            }
        }
        for at in [(9.0, 59.0), (9.0, 310.0)] {
            let mut s = Sim::new(sheet.clone(), at);
            s.pieces = pieces.clone();
            assert_eq!(s.measure(PHONE, None).await, Some(at));
            assert_eq!(s.measure(PHONE, Some((9.0, 59.0))).await, Some(at));
            assert!(s.asked <= MAX_HITS);
        }
    }

    #[tokio::test]
    async fn the_keyboard_over_it_does_no_harm() {
        let mut s = Sim::new(review(), (0.0, 59.0));
        s.over = vec![(0.0, 400.0, 430.0, 532.0)];
        assert_eq!(s.measure(PHONE, None).await, Some((0.0, 59.0)));
        assert_eq!(s.measure(PHONE, Some((0.0, 59.0))).await, Some((0.0, 59.0)));
        // an alert over all of it but one element: nothing agrees with that one
        s.over = vec![(0.0, 130.0, 430.0, 802.0), (0.0, 0.0, 200.0, 130.0)];
        assert_eq!(s.measure(PHONE, None).await, None);
        assert_eq!(s.measure(PHONE, Some((0.0, 59.0))).await, None);
        // all of it
        s.over = vec![(0.0, 0.0, 430.0, 932.0)];
        assert_eq!(s.measure(PHONE, Some((0.0, 59.0))).await, None);
        assert!(s.asked <= MAX_HITS);
    }

    /// Something covers part of an element: its edge looks nearer than it is
    #[tokio::test]
    async fn an_element_covered_in_part_gives_no_wrong_place() {
        for y in (60..520).step_by(7) {
            for h in [5.0, 12.0, 40.0, 150.0] {
                let mut s = Sim::new(review(), (0.0, 59.0));
                s.over = vec![(0.0, f64::from(y), 430.0, h)];
                for known in [None, Some((0.0, 59.0)), Some((0.0, 80.0))] {
                    let got = s.measure(PHONE, known).await;
                    assert!(got.is_none_or(|o| o == (0.0, 59.0)), "{y} {h} {known:?} {got:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_sheet_still_moving_is_left_out() {
        for drift in [-12.0, -4.0, 4.0, 12.0] {
            let mut s = Sim::new(review(), (0.0, 300.0));
            s.drift = drift;
            assert_eq!(s.measure(PHONE, None).await, None, "{drift}");
        }
    }

    /// The sheet is drawn smaller than it was read (its opening animation): each element is moved by another amount
    #[tokio::test]
    async fn elements_that_disagree_give_nothing() {
        let read = review();
        let mut s = Sim::new(read.clone(), (0.0, 59.0));
        for f in &mut s.sheet {
            *f = (f.0 * 0.9 + 21.0, f.1 * 0.9, f.2 * 0.9, f.3 * 0.9);
        }
        struct Stale(Sim, Vec<Frame>);
        impl Hits for Stale {
            async fn at(&mut self, x: f64, y: f64) -> Result<Hit, ()> {
                Ok(match self.0.at(x, y).await? {
                    Hit::Element(f) => Hit::Element(self.1[self.0.sheet.iter().position(|g| *g == f).unwrap()]),
                    other => other,
                })
            }
        }
        let mut stale = Stale(s, read.clone());
        assert_eq!(measure(&read, PHONE, Some((0.0, 59.0)), &mut stale).await, None);
        assert_eq!(measure(&read, PHONE, None, &mut stale).await, None);
    }

    #[tokio::test]
    async fn no_answer_ends_it_at_once() {
        for dead_from in [1, 2, 9] {
            let mut s = Sim::new(review(), (0.0, 59.0));
            s.dead_from = dead_from;
            assert_eq!(s.measure(PHONE, None).await, None);
            assert_eq!(s.asked, dead_from);
        }
        assert_eq!(Sim::new(Vec::new(), (0.0, 0.0)).measure(PHONE, None).await, None);
        assert_eq!(Sim::new(vec![(f64::NAN, 0.0, 50.0, 50.0)], (0.0, 0.0)).measure(PHONE, None).await, None);
    }
}
