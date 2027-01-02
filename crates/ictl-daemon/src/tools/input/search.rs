//! Element tapping by name and scroll-to-find helpers.

use super::super::*;
use super::Stroke;

/// Split timing between element observation/search and the actual tap dispatch inside [`Daemon::tap_element`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TapTiming {
    pub observe: Duration,
    pub dispatch: Duration,
}

struct ObserveGuard<'a> {
    start: Instant,
    slot: Option<&'a mut Duration>,
}

impl<'a> ObserveGuard<'a> {
    fn new(slot: Option<&'a mut Duration>) -> Self {
        Self { start: Instant::now(), slot }
    }

    fn finish(mut self) {
        if let Some(slot) = self.slot.take() {
            *slot = slot.saturating_add(self.start.elapsed());
        }
    }
}

impl Drop for ObserveGuard<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            *slot = slot.saturating_add(self.start.elapsed());
        }
    }
}

/// 边滑边找时每次滑多久：1 秒的慢滑停下时几乎没有惯性，内容移动和手指移动差不多（iPhone 12 mini 设置首页：
/// 手指移 300 点，0.3 秒滚了 618 点，0.6 秒 420 点，1 秒 282 点；W3C 在抬起前停一下也去不掉惯性）
const SEARCH_SWIPE_SECONDS: f64 = 1.0;

/// 边滑边找找到之后、点之前，隔这么久再读一次，看要点的那个是不是还在原处（[`target_at_rest_for`]）
const TARGET_REST_GAP: Duration = Duration::from_millis(250);
/// 最多等这么久让它停在原处；到时照样点最后一次读到的位置
const TARGET_REST_MAX: Duration = Duration::from_millis(2000);

/// 要点的那个匹配（按 [`Tree::find_matching`] 的第 `index` 个）在哪里：中心和大小
pub(super) fn target_place(tree: &Tree, sel: elements::Selector<'_>, index: usize) -> Option<((i64, i64), (i64, i64))> {
    tree.find_matching(sel).get(index).map(|e| (e.center, e.size))
}

fn target_place_for(
    tree: &Tree,
    sel: elements::Selector<'_>,
    index: usize,
    privacy_active: bool,
) -> Option<((i64, i64), (i64, i64))> {
    if privacy_active {
        let redacted = tree.redacted_for_output();
        target_place(&redacted, sel, index)
    } else {
        target_place(tree, sel, index)
    }
}

#[cfg(test)]
pub(super) async fn target_at_rest(
    tree: Tree,
    (sel, index): (elements::Selector<'_>, usize),
    (gap, max): (Duration, Duration),
    read: impl AsyncFnMut() -> Option<Tree>,
) -> Option<Tree> {
    target_at_rest_for(tree, (sel, index), (gap, max), false, read).await
}

/// 边滑边找停下时用的是 [`STILL_TOLERANCE`]（两次读之间动了不超过 3 点就算停了），列表减速的尾巴还在挪的时候也算；
/// 这时点下去只让列表停住，点不到要点的那个，却照样报「已点击」（真机 iOS 27.2.1，设置里带 scroll 点「隐私与安全」：
/// 6 次只进去 1 次；先停 2 秒再点 4 次进去 3 次）。所以点之前再读（`read`，隔 `gap`，用的是 [`TARGET_REST_GAP`]），
/// 直到它连着两次在同一个地方，最多 `max`（[`TARGET_REST_MAX`]）；返回最后读到的树。读失败了、它不见了就不再等，
/// 普通定位用手上最新的那棵。限定容器时，必须复核到同一作用域：对不上就在 `max` 内再读，读失败、一直对不上或仍在移动则放弃。
async fn target_at_rest_for(
    mut tree: Tree,
    (sel, index): (elements::Selector<'_>, usize),
    (gap, max): (Duration, Duration),
    privacy_active: bool,
    mut read: impl AsyncFnMut() -> Option<Tree>,
) -> Option<Tree> {
    let t0 = Instant::now();
    let scope = |tree: &Tree| {
        if privacy_active {
            let redacted = tree.redacted_for_output();
            let e = *redacted.find_matching(sel).get(index)?;
            redacted.matched_scope(sel, e).map(|s| s.identity)
        } else {
            let e = *tree.find_matching(sel).get(index)?;
            tree.matched_scope(sel, e).map(|s| s.identity)
        }
    };
    let expected = if sel.has_scope() { scope(&tree) } else { None };
    while t0.elapsed() < max {
        let Some(was) = target_place_for(&tree, sel, index, privacy_active) else { break };
        tokio::time::sleep(gap).await;
        let Some(next) = read().await else { return (!sel.has_scope()).then_some(tree) };
        let now = target_place_for(&next, sel, index, privacy_active);
        // another row, or this one read while it was changing: only a read that shows the same row again will do
        let same_row = !sel.has_scope() || (expected.is_some() && scope(&next) == expected);
        if (now == Some(was) && same_row) || now.is_none() {
            return Some(next);
        }
        tree = next;
    }
    expected.is_none().then_some(tree)
}

/// 边滑边找时算找到了：有匹配，而且要点的那个没有被整个盖住（停在底部工具栏、悬浮栏下面的还要再滑一下）。
/// index 超出匹配个数也算找到：滑下去不会让序号变得更有意义，交给后面照常报
fn reachable_in(tree: &Tree, matches: &[&elements::Element], index: usize) -> bool {
    match matches.get(index) {
        Some(e) => !matches!(tree.tap_point(e), TapPoint::Covered { .. }),
        None => !matches.is_empty(),
    }
}

/// 有能点到的匹配，按 [`Tree::find_matching`]：没有文字完全相同的就算包含它的
pub(in crate::tools) fn reachable(tree: &Tree, sel: elements::Selector<'_>, index: usize) -> bool {
    reachable_in(tree, &tree.find_matching(sel), index)
}

/// 有能点到的、文字（标签或名字）完全相同的匹配。边滑边找只在这时停下：当前屏只有包含它的（找「App」时的
/// 「Apple账户」）不算，要找的多半在后面。即使目标文字允许任意匹配，作用域也要完全相同才停。
pub(in crate::tools) fn reachable_exact(tree: &Tree, sel: elements::Selector<'_>, index: usize) -> bool {
    let exact_sel = match sel.mode {
        elements::MatchMode::Contains => sel,
        elements::MatchMode::Auto | elements::MatchMode::Exact => {
            elements::Selector { mode: elements::MatchMode::Exact, ..sel }
        }
    };
    tree.exact_scope(sel) && reachable_in(tree, &tree.find_matching(exact_sel), index)
}

/// 边滑边找的一次滑动：屏幕正中，竖着滑 35% 屏高（前后两屏有重叠，不会漏过一行）。`down` 看下面的内容，手指往上
pub(in crate::tools) fn search_stroke(width: f64, height: f64, down: bool) -> ((f64, f64), (f64, f64)) {
    let x = (width / 2.0).round();
    let (low, high) = ((height * 0.68).round(), (height * 0.33).round());
    if down { ((x, low), (x, high)) } else { ((x, high), (x, low)) }
}

/// Which of a read's elements (`refs`, [`ictl_ax::node::element_refs`]) the tree's element `e` is: the one with its
/// kind, text and size at its place, or else the one in the same order among those alike (as many in the read as in
/// the tree, or there is no telling)
pub(super) fn ref_of(
    tree: &Tree,
    e: &elements::Element,
    refs: &[ictl_ax::node::ElementRef],
) -> Option<ictl_ax::node::ElementRef> {
    let found: Vec<_> = refs
        .iter()
        .filter(|f| f.kind == e.kind && f.label == e.label && f.value == e.value && f.size == Some(e.size))
        .collect();
    if let Some(f) = found.iter().find(|f| f.center == Some(e.center)) {
        return Some((*f).clone());
    }
    let alike =
        |o: &&elements::Element| o.kind == e.kind && o.label == e.label && o.value == e.value && o.size == e.size;
    let at = tree.elements.iter().filter(alike).position(|o| std::ptr::eq(o, e))?;
    (tree.elements.iter().filter(alike).count() == found.len()).then(|| found[at].clone())
}

/// How old the last read may be for a tap to go by it ([`Daemon::known_target`]): the caller was shown that
/// screen, or one after it, and may have thought about it for a while
pub(in crate::tools) const KNOWN_READ_MAX: Duration = Duration::from_secs(120);

/// Compile-time sensitive-button clearance for [`Daemon::tap_element`] (`A6-a`).
pub(crate) enum TapSensitive<'a> {
    /// Non-task or `guard_sensitive == false`: already holds a sealed [`ictl_tasks::SensitivePermit`].
    Exempt(ictl_tasks::SensitivePermit),
    /// Guarded AI task: must verify the resolved target element against [`tap_element_sensitive_ask`] and mint a
    /// [`ictl_tasks::SensitivePermit`] via `pending.allow_clean()` or `approved.verify(&ask.fingerprint)` before tapping.
    Check {
        pending: ictl_tasks::PendingSensitive<'a>,
        approved: Option<ictl_tasks::ApprovedSensitive<SensitiveFingerprint>>,
    },
}

/// Target specification for [`Daemon::tap_element`]
pub(crate) struct TapTarget<'a> {
    pub text: &'a str,
    pub index: usize,
    pub max_age: Duration,
    pub scroll: Option<crate::protocol::ScrollSearch>,
    pub selector: &'a crate::protocol::ElementSelector,
    /// Execution method (`Auto` / `Hid` / `Ax`). `Ax` is preflight-rejected on WDA routes and dispatches via
    /// [`Daemon::native_ax_press`] after all guards and `SensitivePermit` verification (`2D-2`).
    pub method: crate::protocol::TapMethod,
    /// Compile-time witness gate enforced right before submitting the tap (`A6-a`).
    pub sensitive_guard: TapSensitive<'a>,
    /// Privacy guard context (`1A`): enforces post-unlock foreground protection and runs element matching/output
    /// against `Tree::redacted_for_output()` when `privacy.active`, while `sensitive_guard` still inspects the raw tree.
    pub privacy: PrivacyCtx<'a>,
    /// Whether `call_guard` (Condition B) and `banner_guard` apply to this caller (`!env_guard_exempt`).
    pub env_guard_active: bool,
}

/// Outcome of [`Daemon::tap_element`]: either finished normally or paused to ask human confirmation before tapping.
pub(crate) enum TapResult {
    Done((String, bool)),
    Ask(SensitiveAsk),
}

/// Outcome of probing a single native target element after [`TARGET_REST_GAP`] during scroll-search settling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SingleProbe {
    /// Target element was read and matched object, kind, label, name, value, and exact whole-point frame (0-point
    /// tolerance): the list is at rest; caller still MUST attach SpringBoard overlays before tapping.
    AtRest,
    /// Target element was read and confirmed to have moved (>= 1 pt) or changed identity (e.g. recycled list cell):
    /// the pre-sleep tree's coordinates are provably stale. Must obtain a fresh full tree (`read_full_tree`); if that
    /// fails, refuse to reuse the stale pre-sleep tree instead of tapping old coordinates.
    Changed,
    /// Probe could not read the element (gone, transient timeout, or missing tunnel): fall back to `read_full_tree`,
    /// preserving `main`'s fallback to `attach_overlays` if `read_full_tree` also fails (still requiring overlays).
    Unreadable,
}

/// Result of [`settle_scrolled_target_for`].
///
/// The error variants carry no `Tree`, making it structurally impossible for callers (`tap_element`) to proceed with a
/// provably stale or overlay-free tree.
#[derive(Debug)]
pub(super) enum ScrollSettleOutcome {
    /// Target settled (or fell back to a complete tree) with SpringBoard overlays confirmed present.
    Ready {
        tree: Tree,
        /// True when the final native tree reused the pre-sleep app snapshot via `with_overlays_or` instead of a fresh
        /// full tree walk, so `check_tap_target_context` must verify `ax_frontmost_pid` in parallel with rotation.
        verify_foreground: bool,
    },
    /// Single-element probe confirmed the target moved or changed identity, and `read_full_tree` failed.
    MovedUnreadable(crate::error::Error),
    /// SpringBoard overlays could not be attached and fallback `read_full_tree` also failed.
    OverlaysUnavailable(crate::error::Error),
    /// The selector names a container (`within` / `within_kind`) and no fresh full read confirmed the target still
    /// sits in the same one: a reused list cell keeps its button while its title changes, so nothing is tapped.
    ScopeUnverified,
    /// SpringBoard overlays were incomplete even after a fresh full read.
    OverlaysIncomplete,
}
/// Injectable I/O operations for [`settle_scrolled_target_for`] so production code and unit tests share one state machine.
pub(super) trait ScrollSettleOps {
    fn probe_single(&mut self) -> impl std::future::Future<Output = SingleProbe>;
    fn attach_overlays(&mut self, tree: Tree) -> impl std::future::Future<Output = Option<Tree>>;
    fn read_full_tree(&mut self) -> impl std::future::Future<Output = crate::error::Result<Tree>>;
}

/// Resolves the target element `(sel, index)` in `tree` to its native `(ElementRef, expected_name)` from `screen.app`,
/// only when the element belongs to the frontmost app process itself (`object.pid == screen.app_pid`, guaranteeing its
/// frame is in screen coordinates rather than relative to a remote host) and has a frame. Never for a scoped selector:
/// the button alone can't tell whose row it is in, so the whole tree has to be read again.
pub(super) fn single_rest_target(
    tree: &Tree,
    screen: &ictl_device::ax::AxScreen,
    sel: elements::Selector<'_>,
    index: usize,
) -> Option<(ictl_ax::node::ElementRef, String)> {
    if sel.has_scope() {
        return None;
    }
    let e = tree.find_matching(sel).get(index).copied()?;
    let refs = ictl_ax::node::element_refs(&screen.app);
    let k = ref_of(tree, e, &refs)?;
    if k.object.pid != screen.app_pid || k.frame.is_none() {
        return None;
    }
    Some((k, e.name.clone()))
}

/// Waits for a scroll-search target to come to rest and guarantees SpringBoard overlays are attached before returning.
///
/// On native iOS 27+, intermediate scroll viewports skip SpringBoard overlay walks (`has_overlays = false`). When the
/// target resolves to a unique same-PID element (`can_probe_single = true`), this waits [`TARGET_REST_GAP`] and probes
/// that single element first (`probe_single`):
/// - `SingleProbe::AtRest` skips a full app walk and unconditionally runs `attach_overlays` (`with_overlays_or`),
///   preventing tapping underneath a system alert while setting `verify_foreground = true` for `check_tap_target_context`.
/// - `SingleProbe::Changed` (moved by >=1 pt or recycled cell with changed label/value/name/kind/object) immediately
///   requires a fresh `read_full_tree` (continuing [`target_at_rest_for`] if still moving); if `read_full_tree` fails,
///   returns [`ScrollSettleOutcome::MovedUnreadable`] instead of reusing the provably stale pre-sleep tree.
/// - `SingleProbe::Unreadable` (probe timed out or element missing) immediately falls back to `read_full_tree` and,
///   only if that also fails, attaches overlays onto the last tree before returning.
#[cfg(test)]
pub(super) async fn settle_scrolled_target<Ops: ScrollSettleOps>(
    tree: Tree,
    has_overlays: bool,
    can_probe_single: bool,
    target: (elements::Selector<'_>, usize),
    pace: (Duration, Duration),
    ops: &mut Ops,
) -> ScrollSettleOutcome {
    settle_scrolled_target_for(tree, has_overlays, can_probe_single, target, pace, false, ops).await
}

#[allow(clippy::too_many_arguments)]
async fn settle_scrolled_target_for<Ops: ScrollSettleOps>(
    mut tree: Tree,
    mut has_overlays: bool,
    can_probe_single: bool,
    (sel, index): (elements::Selector<'_>, usize),
    (gap, max): (Duration, Duration),
    privacy_active: bool,
    ops: &mut Ops,
) -> ScrollSettleOutcome {
    let started_overlay_free = !has_overlays;
    let mut full_tree_read = false;
    let mut read_err: Option<crate::error::Error> = None;
    if let Some(was) = target_place_for(&tree, sel, index, privacy_active) {
        if can_probe_single {
            let t0 = Instant::now();
            if t0.elapsed() < max {
                tokio::time::sleep(gap).await;
                match ops.probe_single().await {
                    SingleProbe::AtRest => {}
                    probe @ (SingleProbe::Changed | SingleProbe::Unreadable) => match ops.read_full_tree().await {
                        Ok(next) => {
                            has_overlays = true;
                            full_tree_read = true;
                            let still = target_place_for(&next, sel, index, privacy_active) == Some(was);
                            tree = next;
                            if !still {
                                let remaining = max.saturating_sub(t0.elapsed());
                                if !remaining.is_zero() {
                                    let rested = target_at_rest_for(
                                        tree,
                                        (sel, index),
                                        (gap, remaining),
                                        privacy_active,
                                        async || ops.read_full_tree().await.ok(),
                                    )
                                    .await;
                                    let Some(rested) = rested else { return ScrollSettleOutcome::ScopeUnverified };
                                    tree = rested;
                                }
                            }
                        }
                        Err(e) if probe == SingleProbe::Changed => {
                            return ScrollSettleOutcome::MovedUnreadable(e);
                        }
                        Err(e) => {
                            read_err = Some(e);
                        }
                    },
                }
            }
        } else {
            let rested = target_at_rest_for(tree, (sel, index), (gap, max), privacy_active, async || {
                match ops.read_full_tree().await {
                    Ok(next) => {
                        full_tree_read = true;
                        Some(next)
                    }
                    Err(e) => {
                        read_err = Some(e);
                        None
                    }
                }
            })
            .await;
            let Some(rested) = rested else { return ScrollSettleOutcome::ScopeUnverified };
            tree = rested;
            if full_tree_read {
                has_overlays = true;
            }
        }
    }
    if !has_overlays {
        if let Some(updated) = ops.attach_overlays(tree.clone()).await {
            if updated.overlays_incomplete {
                match ops.read_full_tree().await {
                    Ok(full) if !full.overlays_incomplete => {
                        tree = full;
                        full_tree_read = true;
                    }
                    Ok(_) => return ScrollSettleOutcome::OverlaysIncomplete,
                    Err(e) => return ScrollSettleOutcome::OverlaysUnavailable(e),
                }
            } else {
                tree = updated;
            }
        } else if let Some(err) = read_err {
            return ScrollSettleOutcome::OverlaysUnavailable(err);
        } else {
            match ops.read_full_tree().await {
                Ok(full) if !full.overlays_incomplete => {
                    tree = full;
                    full_tree_read = true;
                }
                Ok(_) => return ScrollSettleOutcome::OverlaysIncomplete,
                Err(e) => return ScrollSettleOutcome::OverlaysUnavailable(e),
            }
        }
    }
    if tree.overlays_incomplete {
        return ScrollSettleOutcome::OverlaysIncomplete;
    }
    ScrollSettleOutcome::Ready { tree, verify_foreground: started_overlay_free && !full_tree_read }
}

/// Runs the native `ax_frontmost_pid` tunnel probe (when `check_pid`) and SpringBoard lockdown `interface_rotation`
/// probe concurrently via `tokio::join!`.
pub(super) async fn join_native_context<P, R>(
    check_pid: bool,
    pid_fut: P,
    rot_fut: R,
) -> (Option<i64>, Option<Rotation>)
where
    P: std::future::Future<Output = Option<i64>>,
    R: std::future::Future<Output = Option<Rotation>>,
{
    tokio::join!(async { if check_pid { pid_fut.await } else { None } }, rot_fut)
}

struct DaemonScrollSettleOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    single_target: Option<(ictl_ax::node::ElementRef, String)>,
    last_screen: Option<ictl_device::ax::AxScreen>,
}

impl ScrollSettleOps for DaemonScrollSettleOps<'_> {
    async fn probe_single(&mut self) -> SingleProbe {
        let Some((ref k, ref expected_name)) = self.single_target else {
            return SingleProbe::Unreadable;
        };
        match self.daemon.ax_element(self.g, k.object).await {
            Some(fresh) if k.unchanged_exact(expected_name, &fresh) => SingleProbe::AtRest,
            Some(_) => SingleProbe::Changed,
            None => SingleProbe::Unreadable,
        }
    }

    async fn attach_overlays(&mut self, tree: Tree) -> Option<Tree> {
        let screen = self.last_screen.take()?;
        self.g.session.tunnel.as_ref()?;
        let updated = Box::pin(self.daemon.with_overlays_or(self.g, screen, tree)).await.ok()?;
        self.g.cache.elements = Some((Instant::now(), updated.clone()));
        self.g.cache.seen.saw_tree(&updated);
        Some(updated)
    }

    async fn read_full_tree(&mut self) -> crate::error::Result<Tree> {
        Box::pin(self.daemon.tree(self.g, Duration::ZERO)).await
    }
}

impl Daemon {
    /// 边滑边找的一次慢滑（[`search_stroke`]），等停下后读一棵新树。`x`：在这个横坐标上滑（iPad 分栏界面的左栏），
    /// 不给就是屏幕正中。`overlays` 为 false 时跳过原生中间页的 SpringBoard 浮层遍历（不写入 `g.cache.elements`），
    /// 并返回底层 [`ictl_device::ax::AxScreen`] 以便滚动结束后经 `with_overlays_or` 补齐浮层。
    pub(in crate::tools) async fn search_scroll_with(
        &self,
        g: &mut Inner,
        down: bool,
        x: Option<f64>,
        overlays: bool,
        privacy: PrivacyCtx<'_>,
    ) -> crate::error::Result<(Tree, Option<ictl_device::ax::AxScreen>)> {
        #[cfg(test)]
        if let Some(next) = self.test_search_scroll.lock().unwrap_or_else(|p| p.into_inner()).pop_front() {
            if next.is_ok() {
                g.bump_screen_gen();
            }
            return next;
        }
        let screen = self.screen(g).await.map_err(Error::preflight)?;
        let (mut from, mut to) = search_stroke(screen.width, screen.height, down);
        if let Some(x) = x {
            (from.0, to.0) = (x, x);
        }
        Box::pin(self.swipe_internal(
            g,
            Stroke { from, to, seconds: SEARCH_SWIPE_SECONDS, hold: 0.0 },
            None,
            false,
            privacy,
        ))
        .await?;
        g.bump_screen_gen();
        // the read that saw the list stop is the screen now: not read again (about 0.3 s a swipe, 8 to 15 a search)
        if let Some((tree, snap)) = self.swiped_with(g, overlays).await {
            if overlays || !matches!(self.route(g), Route::Native) {
                g.cache.elements = Some((Instant::now(), tree.clone()));
            } else {
                g.cache.elements = None;
            }
            g.cache.seen.saw_tree(&tree);
            return Ok((tree, snap));
        }
        if overlays { Ok((self.tree(g, Duration::ZERO).await?, None)) } else { self.tree_without_overlays(g).await }
    }

    /// The tree read as the last swipe's list stopped, if still fresh ([`SWIPED_TREE_FRESH`]) and confirmed still by
    /// two reads (a screen with few elements isn't); taken. Under native control that read was of the app alone: what
    /// SpringBoard shows over it (an alert) is read now when `overlays` is true, or the raw `AxScreen` is returned
    /// alongside the tree when `overlays` is false.
    async fn swiped_with(&self, g: &mut Inner, overlays: bool) -> Option<(Tree, Option<ictl_device::ax::AxScreen>)> {
        let usable = |at: &Instant, still: bool| still && at.elapsed() < SWIPED_TREE_FRESH;
        if let Some(s) = g.cache.swiped_tree.take().filter(|s| usable(&s.at, s.still)) {
            return Some((s.read, None));
        }
        let s = g.cache.swiped_snap.take().filter(|s| usable(&s.at, s.still))?;
        if overlays {
            Box::pin(self.with_overlays(g, s.read)).await.ok().map(|t| (t, None))
        } else {
            Box::pin(self.snapshot_tree(g, &s.read)).await.ok().map(|t| (t, Some(s.read)))
        }
    }

    pub(crate) async fn tap_element(
        &self,
        g: &mut Inner,
        target: TapTarget<'_>,
        may_continue: &mut dyn FnMut() -> bool,
        mut timing: Option<&mut TapTiming>,
    ) -> crate::error::Result<TapResult> {
        let obs_guard = ObserveGuard::new(timing.as_deref_mut().map(|t| &mut t.observe));
        let TapTarget { text, index, max_age, scroll, selector, method, sensitive_guard, privacy, env_guard_active } =
            target;
        if method == crate::protocol::TapMethod::Ax && !matches!(self.route(g), Route::Native) {
            let msg = match self.route(g) {
                Route::Wda { .. } => ictl_l10n::tr!(
                    "method=\"ax\" 仅支持 iOS 27+ 原生控制（Native），当前设备走 WDA，请使用默认的 \"auto\" 或 \"hid\"",
                    "method=\"ax\" is only supported on iOS 27+ Native control; this device uses WDA, so use default \"auto\" or \"hid\""
                ),
                _ => ictl_l10n::tr!(
                    "method=\"ax\" 需要 iOS 27+ 原生控制（Native）通道就绪",
                    "method=\"ax\" requires an active iOS 27+ Native control route"
                ),
            };
            return Err(Error::preflight(msg));
        }
        let privacy_active = privacy.active;
        self.ensure_unlocked(g).await.map_err(Error::preflight)?;
        Box::pin(self.check_foreground_after_unlock(g, privacy.active, privacy.approved_task)).await?;
        let sel = ui_selector(text, selector);
        let target_desc = describe_selector(text, selector);
        // The anchor can change while the target alone still looks identical.
        let max_age = if sel.has_scope() { Duration::ZERO } else { max_age };
        // `IPHONE_CONTROL_TAP_KNOWN`: a target the last read had, checked alone and on top, is tapped by that read
        let known = if scroll.is_none() && max_age.is_zero() {
            self.known_target(g, sel, index, privacy_active).await
        } else {
            None
        };
        let mut by_known = known.is_some();
        let (mut tree, mut from_cache) = match known {
            Some(tree) => (tree, false),
            None => self.tree_with_source(g, max_age).await.map_err(Error::preflight)?,
        };
        fn view_of<'a>(t: &'a Tree, privacy_active: bool) -> std::borrow::Cow<'a, Tree> {
            if privacy_active {
                std::borrow::Cow::Owned(t.redacted_for_output())
            } else {
                std::borrow::Cow::Borrowed(t)
            }
        }
        // 屏幕上没有、又要边滑边找：慢滑一小段（不带惯性，不会把要找的甩过去）、等停下再读树，
        // 找到文字完全相同的或滑到底为止。一路上记下第一次看到包含它的是滑了几次的时候
        let mut scrolled = 0;
        let mut back = 0;
        let mut at_end = false;
        let mut last_screen: Option<ictl_device::ax::AxScreen> = None;
        // The user just approved a target this search had stopped at. If it is still on this fresh read, searching for
        // a better match again would scroll it away and ask about it once more; the approval check below still
        // compares it with what was approved.
        let approved_here = matches!(&sensitive_guard, TapSensitive::Check { approved: Some(_), .. })
            && reachable(&view_of(&tree, privacy_active), sel, index);
        if let Some(s) = scroll.filter(|_| !approved_here) {
            let failed_scroll = |e: Error, completed: u32| {
                let message = ictl_l10n::trf!(
                    "查找目标时滚动失败（此前已完成 {completed} 次滑动），尚未点击目标；请查看屏幕：{e}",
                    "Scroll search failed after {completed} completed swipes; the target was not tapped. Inspect the screen: {e}"
                );
                e.with_message(message)
            };
            let mut partial_at = None;
            loop {
                let cur_view = view_of(&tree, privacy_active);
                if reachable_exact(&cur_view, sel, index) {
                    break;
                }
                if partial_at.is_none() && reachable(&cur_view, sel, index) {
                    partial_at = Some(scrolled);
                }
                if at_end || scrolled >= s.max {
                    break;
                }
                // the task was paused or the caller went away: no more swiping, and nothing tapped
                if !may_continue() {
                    return Err(Error::preflight(stopped_searching(scrolled)));
                }
                let (next, screen) = Box::pin(self.search_scroll_with(g, s.down, None, false, privacy))
                    .await
                    .map_err(|e| failed_scroll(e, scrolled))?;
                scrolled += 1;
                at_end = super::scroll::unchanged_viewport(&tree, &next);
                tree = next;
                last_screen = screen;
            }
            // 没有文字完全相同的，包含它的又已经滑过去了：往回滑到看到它的地方（多滑一次，前后两屏有重叠）
            if !reachable_exact(&view_of(&tree, privacy_active), sel, index)
                && !reachable(&view_of(&tree, privacy_active), sel, index)
                && let Some(k) = partial_at
            {
                while back <= scrolled - k && !reachable(&view_of(&tree, privacy_active), sel, index) {
                    if !may_continue() {
                        return Err(Error::preflight(stopped_searching(scrolled + back)));
                    }
                    let (next, screen) = Box::pin(self.search_scroll_with(g, !s.down, None, false, privacy))
                        .await
                        .map_err(|e| failed_scroll(e, scrolled + back))?;
                    tree = next;
                    last_screen = screen;
                    back += 1;
                }
            }
        }
        let mut verify_foreground = false;
        if scrolled + back > 0 {
            from_cache = false;
            let native_overlay_free = matches!(self.route(g), Route::Native);
            let target_visible = !privacy_active || reachable(&view_of(&tree, true), sel, index);
            let single_target = last_screen
                .as_ref()
                .filter(|_| native_overlay_free && target_visible)
                .and_then(|s| single_rest_target(&tree, s, sel, index));
            let can_probe_single = single_target.is_some();
            let mut ops = DaemonScrollSettleOps { daemon: self, g, single_target, last_screen };
            match Box::pin(settle_scrolled_target_for(
                tree,
                !native_overlay_free,
                can_probe_single,
                (sel, index),
                (TARGET_REST_GAP, TARGET_REST_MAX),
                privacy_active,
                &mut ops,
            ))
            .await
            {
                ScrollSettleOutcome::Ready { tree: settled_tree, verify_foreground: vf } => {
                    tree = settled_tree;
                    verify_foreground = vf;
                }
                ScrollSettleOutcome::MovedUnreadable(e) => {
                    return Err(Error::preflight(ictl_l10n::trf!(
                        "滚动后目标位置或内容已变化，重新读界面失败，没有点击；请先查看屏幕：{e}",
                        "The target moved or changed after scrolling and re-reading the screen failed, not tapped; inspect the screen first: {e}"
                    )));
                }
                ScrollSettleOutcome::OverlaysUnavailable(e) => {
                    return Err(Error::preflight(e));
                }
                ScrollSettleOutcome::OverlaysIncomplete => {
                    return Err(Error::preflight(ictl_l10n::tr!(
                        "滚动后无法完整确认系统浮层，没有点击；请先查看屏幕",
                        "Could not fully confirm system overlays after scrolling, not tapped; inspect the screen first"
                    )));
                }
                ScrollSettleOutcome::ScopeUnverified => {
                    return Ok(TapResult::Done((
                        ictl_l10n::tr!(
                            "无法复核滚动后的目标容器，没有点击",
                            "Could not recheck the scoped target after scrolling, not tapped"
                        )
                        .to_owned(),
                        true,
                    )));
                }
            }
        }
        let searched = match (scrolled, at_end, back) {
            (0, ..) => String::new(),
            (n, _, b @ 1..) => ictl_l10n::trf!(
                "(滑了 {n} 次没有文字完全相同的,又往回滑了 {b} 次)",
                " (scrolled {n} times without an exact match, then {b} back)"
            ),
            (n, true, 0) => ictl_l10n::trf!("(滑了 {n} 次,已到尽头)", " (scrolled {n} times, reached the end)"),
            (n, false, 0) => ictl_l10n::trf!("(滑了 {n} 次)", " (scrolled {n} times)"),
        };
        // 点之前刚读的树就是操作前的界面（比操作开始前记下的更新）
        // (not the last read a known target is tapped by: what was seen since the last action stays the screen before)
        if !by_known {
            g.cache.before_action = Some(std::mem::take(&mut g.cache.seen));
        }
        let mut allow_banner_dismiss = true;
        loop {
            let view_tree = view_of(&tree, privacy_active);
            let matches = view_tree.find_matching(sel);
            if matches.is_empty() {
                let limited = self.snapshot_note(g, &tree);
                let hint = if view_tree.scope_unsure(sel, false) {
                    ictl_l10n::tr!(
                        ";同一行有匹配的元素,但分不清它属不属于指定的容器,没有点击;请改用 id 或 within_kind 限定,或截图后按坐标点",
                        "; a matching element is on the same line, but whether it belongs to that container is unclear, so nothing was tapped: narrow it with id or within_kind, or tap by coordinates from a screenshot"
                    )
                    .to_owned()
                } else if scroll.is_some() {
                    String::new()
                } else {
                    ictl_l10n::tr!(
                        ";可能在屏幕外,可带 scroll 边滑边找",
                        "; it may be off screen: pass scroll to look further"
                    )
                    .to_owned()
                };
                return Ok(TapResult::Done((
                    if selector.is_empty() {
                        ictl_l10n::trf!(
                            "没找到包含 \"{text}\" 的元素{searched},先用 iphone_list_elements 或截图看看屏幕{limited}{hint}",
                            "Not found: no element contains \"{text}\"{searched}; look at the screen with iphone_list_elements or a screenshot first{limited}{hint}",
                        )
                    } else {
                        ictl_l10n::trf!(
                            "没找到匹配 {target_desc} 的元素{searched},先用 iphone_list_elements 或截图看看屏幕{limited}{hint}",
                            "Not found: no element matches {target_desc}{searched}; look at the screen with iphone_list_elements or a screenshot first{limited}{hint}",
                        )
                    },
                    true,
                )));
            }
            if index >= matches.len() {
                let list: Vec<_> = matches.iter().map(|e| e.describe()).collect();
                return Ok(TapResult::Done((
                    ictl_l10n::trf!(
                        "只匹配到 {} 个:\n{}",
                        "Only matched {} (index out of range):\n{}",
                        matches.len(),
                        list.join("\n")
                    ),
                    true,
                )));
            }
            let e = matches[index];
            // Map back to the unredacted raw element at the same index so `sensitive_guard` and `ref_of` always inspect
            // the real underlying UI element, while all user/agent-visible output (`describe`, `Moved`/`Covered` blocker
            // names) comes strictly from `view_tree`.
            let raw_e = view_tree
                .elements
                .iter()
                .position(|x| std::ptr::eq(x, e))
                .and_then(|idx| tree.elements.get(idx))
                .unwrap_or(e);
            let scope = view_tree.matched_scope(sel, e);
            if sel.has_scope() && scope.is_none() {
                return Ok(TapResult::Done((
                    ictl_l10n::tr!("无法复核目标容器，没有点击", "Could not recheck the scope, not tapped").to_owned(),
                    true,
                )));
            }
            let partial_only = scroll.is_some()
                && sel.mode == elements::MatchMode::Auto
                && !text.is_empty()
                && e.label != text
                && e.name != text;
            // 中心被悬浮栏、键盘、浮层之类盖住时，点上去会落在盖着的东西上
            let ((x, y), moved) = match view_tree.tap_point(e) {
                TapPoint::Center(p) => (p, String::new()),
                TapPoint::Moved { at, by } => (
                    at,
                    if method == crate::protocol::TapMethod::Ax {
                        String::new()
                    } else {
                        ictl_l10n::trf!(
                            ";它的中心被「{by}」盖住,改点没被盖住的 ({},{})",
                            "; its center is covered by “{by}”, tapped an uncovered part at ({},{}) instead",
                            fmt_g(at.0),
                            fmt_g(at.1)
                        )
                    },
                ),
                TapPoint::Covered { by } => {
                    return Ok(TapResult::Done((
                        ictl_l10n::trf!(
                            "被挡住:{} 整个被「{by}」盖住,没有点;先滑动让它露出来,或截图后按坐标点",
                            "Covered: {} is completely covered by “{by}”, not tapped; scroll to reveal it first, or tap by coordinates from a screenshot",
                            e.describe()
                        ),
                        true,
                    )));
                }
            };
            // paused, taken over or left while the tree was read or the list moved: nothing is tapped
            if !may_continue() {
                return Err(Error::preflight(stopped_searching(scrolled + back)));
            }
            let (drift, measured_rot) =
                self.check_tap_target_context(g, &tree, from_cache, verify_foreground, x, y).await;
            if let Some(drift) = drift {
                g.cache.elements = None;
                return Ok(TapResult::Done((drift, true)));
            }
            // Real-device environment guards (`1E`): Condition B incoming-call banner + top notification banner guard
            // strictly BEFORE `sensitive_guard` and tapping. On `Dismissed`, re-read once and re-resolve target.
            match Box::pin(self.check_tap_element_guards(
                g,
                &tree,
                x,
                y,
                from_cache || by_known,
                env_guard_active,
                privacy.approved_task,
                allow_banner_dismiss,
            ))
            .await?
            {
                crate::tools::env_guard::TapElementGuardOutcome::Clean => {}
                crate::tools::env_guard::TapElementGuardOutcome::Dismissed => {
                    allow_banner_dismiss = false;
                    by_known = false;
                    from_cache = false;
                    verify_foreground = false;
                    tree = self.tree(g, Duration::ZERO).await.map_err(Error::preflight)?;
                    g.cache.before_action = Some(std::mem::take(&mut g.cache.seen));
                    continue;
                }
            }
            let permit = match sensitive_guard {
                TapSensitive::Exempt(permit) => permit,
                TapSensitive::Check { pending, approved } => {
                    match tap_element_sensitive_ask(&tree, raw_e, x, y, &target_desc, scope.as_ref()) {
                        None if approved.is_some() && sel.has_scope() => {
                            return Ok(TapResult::Done((
                                ictl_l10n::tr!(
                                    "确认期间目标已变化，没有点击",
                                    "Target changed during confirmation, not tapped"
                                )
                                .to_owned(),
                                true,
                            )));
                        }
                        None => pending.allow_clean(),
                        Some(ask) => match approved.and_then(|a| a.verify(&ask.fingerprint).ok()) {
                            Some(permit) => permit,
                            None => return Ok(TapResult::Ask(ask)),
                        },
                    }
                }
            };
            obs_guard.finish();
            let t_disp = Instant::now();
            let tap_res = match method {
                crate::protocol::TapMethod::Auto | crate::protocol::TapMethod::Hid => {
                    self.tap_at_with_rotation(g, x, y, measured_rot, permit).await
                }
                crate::protocol::TapMethod::Ax => match raw_e.ax_object {
                    Some((pid, id, is_app)) => {
                        self.native_ax_press(g, ictl_ax::ObjectRef { pid, id, is_app }, permit).await
                    }
                    None => {
                        drop(permit);
                        Err(Error::preflight(ictl_l10n::tr!(
                            "目标元素缺少无障碍对象句柄，无法使用 method=\"ax\"；请改用 \"auto\" 或 \"hid\"",
                            "Target element has no accessibility object handle for method=\"ax\"; use \"auto\" or \"hid\" instead"
                        )))
                    }
                },
            };
            if let Some(t) = timing {
                t.dispatch = t.dispatch.saturating_add(t_disp.elapsed());
            }
            tap_res?;
            g.cache.last_tap = Some((x, y));
            // `IPHONE_CONTROL_TYPE_KEYS`: typing that follows asks this field alone whether it is being edited yet.
            // Password fields (`SecureTextField`) are skipped here so typing doesn't spin for `EDITING_WAIT` before
            // falling back to paste.
            if self.cfg.type_keys.is_some()
                && matches!(self.route(g), Route::Native)
                && ictl_ax::node::is_readable_text_input(&raw_e.kind)
                && let Some(k) = g.cache.read.as_ref().and_then(|r| ref_of(&tree, raw_e, &r.refs))
            {
                g.cache.typing_into = Some((Instant::now(), k.object));
            }
            let mut note = if matches.len() > 1 {
                ictl_l10n::trf!(
                    "(共匹配 {} 个,点的是第 {index} 个)",
                    " ({} matches, tapped number {index})",
                    matches.len()
                )
            } else {
                String::new()
            };
            if let Some(scope) = scope.filter(|s| s.partial) {
                let title = scope.description;
                note.push_str(&ictl_l10n::trf!("（容器为部分匹配「{title}」）", " (partial scope match “{title}”)"));
            }
            let found = match (scrolled, partial_only) {
                (0, false) => String::new(),
                (0, true) => ictl_l10n::tr!(
                    "(没有文字完全相同的,点的是包含它的)",
                    " (no exact match, tapped one that contains it)"
                )
                .to_owned(),
                (_, true) => ictl_l10n::trf!(
                    "{searched}(没有文字完全相同的,点的是包含它的)",
                    "{searched} (no exact match, tapped one that contains it)"
                ),
                (n, false) => ictl_l10n::trf!("(滑了 {n} 次后找到)", " (found after {n} scrolls)"),
            };
            // a caller can tell this path from a read when something goes wrong
            let by_read = if by_known {
                ictl_l10n::tr!(
                    "(按上次读到的界面:目标和点击处最上层的元素已核对,没有重读屏幕)",
                    " (by the last read: the target and the element on top at the tap point checked, the screen not read again)"
                )
            } else {
                ""
            };
            let ax_tag = if method == crate::protocol::TapMethod::Ax { " (ax)" } else { "" };
            return Ok(TapResult::Done((
                ictl_l10n::trf!(
                    "已点击 {}{ax_tag}{found}{note}{moved}{by_read}",
                    "Tapped {}{ax_tag}{found}{note}{moved}{by_read}",
                    e.describe()
                ),
                false,
            )));
        }
    }

    /// `IPHONE_CONTROL_TAP_KNOWN`, under native control: the last read's tree when the tap's target is in it and
    /// still is what and where that read had it, with nothing over it, found out without reading the screen: the
    /// target asked alone has the kind, text and frame of the read, and the phone names it, or a part of it the read
    /// had (a button's text, the label of a page's checkbox), as the element on top at the tap point
    /// ([`Self::ax_element_at`]). So no alert, sheet, keyboard or other app covers it. Two requests, about 30 ms,
    /// where a read takes 0.2 to 0.5 s (iPhone19,4, iOS 27.3, Wi-Fi). None: read the screen, as for a target the
    /// last read didn't have, one that changed or moved, one with something else on top, one whose centre a read
    /// finds covered, or a read older than [`KNOWN_READ_MAX`].
    ///
    /// The target is the one the selector picked in that read: an element of the same text that appeared since
    /// isn't seen (the caller planned its taps on the screen it was shown)
    async fn known_target(
        &self,
        g: &mut Inner,
        sel: elements::Selector<'_>,
        index: usize,
        privacy_active: bool,
    ) -> Option<Tree> {
        // Scoped selectors (`within` / `within_kind`) must re-read the live screen so a reused list cell
        // whose label changed since the previous read can't pass a single-element check on its button alone.
        if !self.cfg.tap_known || !matches!(self.route(g), Route::Native) || sel.has_scope() {
            return None;
        }
        let (k, (x, y)) = {
            let read = g.cache.read.as_ref()?;
            if read.at.elapsed() > KNOWN_READ_MAX || read.tree.app_pid != Some(read.pid) {
                return None;
            }
            let view = if privacy_active {
                std::borrow::Cow::Owned(read.tree.redacted_for_output())
            } else {
                std::borrow::Cow::Borrowed(&read.tree)
            };
            let ve = view.find_matching(sel).get(index).copied()?;
            // one whose centre is covered is tapped elsewhere, by what a read says covers it
            let TapPoint::Center(p) = view.tap_point(ve) else { return None };
            let pos = view.elements.iter().position(|x| std::ptr::eq(x, ve))?;
            let raw_e = read.tree.elements.get(pos)?;
            (ref_of(&read.tree, raw_e, &read.refs)?, p)
        };
        let now = self.ax_element(g, k.object).await?;
        if !k.unchanged(&now) {
            tracing::debug!("the tap's target {:?} is not what the last read had: reading the screen", k.label);
            return None;
        }
        let top = self.ax_element_at(g, x, y).await;
        let same = |a: ictl_ax::ObjectRef, b: ictl_ax::ObjectRef| (a.pid, a.id) == (b.pid, b.id);
        let part = top.and_then(|o| g.cache.read.as_ref()?.refs.iter().find(|r| same(r.object, o)).cloned());
        // one the read didn't list, asked alone (one more request): the target under another object, or a plain piece
        // of it, as UIKit's own rows and buttons answer ([`ictl_ax::node::ElementRef::holds_unlisted`])
        let unlisted = match (top, &part) {
            (Some(o), None) if !same(o, k.object) => {
                let e = self.ax_element(g, o).await;
                let piece = e.as_ref().is_some_and(|e| k.holds_unlisted(e));
                tracing::debug!(
                    "the tap's target {:?}: on top is {:?} {:?}, which the read didn't list: {}",
                    k.label,
                    e.as_ref().map(ictl_ax::node::kind),
                    e.as_ref().and_then(|e| e.frame),
                    if piece { "part of the target" } else { "not part of the target" }
                );
                piece
            }
            _ => false,
        };
        if !top.is_some_and(|o| same(o, k.object)) && !part.as_ref().is_some_and(|p| k.holds(p)) && !unlisted {
            tracing::debug!(
                "the tap's target {:?} is not on top at ({x}, {y}), {:?} is: reading the screen",
                k.label,
                part.as_ref().map(|p| (p.kind, &p.label)).ok_or(top)
            );
            return None;
        }
        g.cache.read.as_ref().map(|read| read.tree.clone())
    }

    /// Lightweight TOCTOU check right before tapping an element: verify the tap point stays inside the tree's screen,
    /// the orientation didn't flip, and (when tapping from a cached tree or a single-element scroll-settle fast path)
    /// the foreground app didn't switch since the tree was read (PID under native control, queried in parallel with
    /// SpringBoard rotation via `tokio::join!`; bundle ID under WDA). Under native control, always measures live
    /// interface rotation and returns it so [`Self::tap_at_with_rotation`] skips a duplicate lockdown query.
    async fn check_tap_target_context(
        &self,
        g: &mut Inner,
        tree: &Tree,
        from_cache: bool,
        verify_foreground: bool,
        x: f64,
        y: f64,
    ) -> (Option<String>, Option<Rotation>) {
        let mut current_pid = None;
        let mut current_bundle = None;
        let mut current_landscape = None;
        let mut measured_rot = None;
        match self.route(g) {
            Route::Native => {
                let device = g.conn.device().cloned();
                let check_pid = (from_cache || verify_foreground) && tree.app_pid.is_some();
                let (pid_res, rot) = join_native_context(
                    check_pid,
                    async {
                        let t = g.session.tunnel.as_mut()?;
                        let pid = Box::pin(t.ax_frontmost_pid(Duration::from_millis(500))).await.ok();
                        g.session.ax_used = Some(Instant::now());
                        pid
                    },
                    self.native_rotation_for(device),
                )
                .await;
                current_pid = pid_res;
                if let Some(rot) = rot {
                    self.observe_rotation(g, rot, crate::core::RotationSource::SpringBoard).await;
                    current_landscape = Some(rot.is_landscape());
                    measured_rot = Some(rot);
                }
            }
            Route::Wda { client: w, .. } if from_cache => {
                if tree.app_bundle.is_some()
                    && let Ok(bundle) = w.active_app().await
                    && !bundle.is_empty()
                {
                    current_bundle = Some(bundle);
                }
                if tree.screen.is_some()
                    && let Ok(rot) = w.orientation().await
                {
                    current_landscape = Some(rot.is_landscape());
                }
            }
            Route::Wda { .. } | Route::Hid | Route::Unavailable => {}
        }
        let drift = target_context_drift(
            tree.screen,
            (x, y),
            current_landscape,
            tree.app_pid,
            current_pid,
            tree.app_bundle.as_deref(),
            current_bundle.as_deref(),
        )
        .map(TargetDrift::message);
        (drift, measured_rot)
    }
}

/// Why a tap derived from an earlier tree was refused right before sending input
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TargetDrift {
    OutOfBounds,
    OrientationChanged,
    ForegroundChanged,
}

impl TargetDrift {
    fn message(self) -> String {
        match self {
            Self::OutOfBounds => ictl_l10n::tr!(
                "目标坐标超出了当前屏幕范围,没有点;请重新读界面或截图确认",
                "Target coordinates are outside the screen, not tapped; read the screen or take a screenshot again"
            ),
            Self::OrientationChanged => ictl_l10n::tr!(
                "点击前屏幕方向刚发生变化,没有点;请重新读界面或截图后再点",
                "The screen orientation changed before tapping, not tapped; read the screen or take a screenshot and try again"
            ),
            Self::ForegroundChanged => ictl_l10n::tr!(
                "点击前前台 App 刚发生变化,没有点;请先截图或读界面确认当前页面",
                "The foreground app changed before tapping, not tapped; take a screenshot or list elements to inspect the new screen"
            ),
        }
        .to_owned()
    }
}

pub(super) fn target_context_drift(
    tree_screen: Option<ScreenSize>,
    point: (f64, f64),
    current_landscape: Option<bool>,
    tree_pid: Option<i64>,
    current_pid: Option<i64>,
    tree_bundle: Option<&str>,
    current_bundle: Option<&str>,
) -> Option<TargetDrift> {
    if let (Some(expected), Some(actual)) = (tree_pid, current_pid)
        && expected != actual
    {
        return Some(TargetDrift::ForegroundChanged);
    }
    if let (Some(expected), Some(actual)) = (tree_bundle, current_bundle)
        && !expected.is_empty()
        && !actual.is_empty()
        && expected != actual
    {
        return Some(TargetDrift::ForegroundChanged);
    }
    if let Some(screen) = tree_screen {
        if let Some(land) = current_landscape
            && (screen.width - screen.height).abs() > 1.0
            && (screen.width > screen.height) != land
        {
            return Some(TargetDrift::OrientationChanged);
        }
        if !(point.0.is_finite()
            && point.1.is_finite()
            && point.0 >= 0.0
            && point.1 >= 0.0
            && point.0 <= screen.width
            && point.1 <= screen.height)
        {
            return Some(TargetDrift::OutOfBounds);
        }
    }
    None
}

/// [`Daemon::tap_element`] stopped before tapping: the task was paused or taken over, or the caller went away
fn stopped_searching(completed: u32) -> String {
    ictl_l10n::trf!(
        "点击前被打断（任务暂停、被接管或调用方已离开），此前已完成 {completed} 次滑动，没有点击；请先查看屏幕",
        "Interrupted before tapping (the task was paused or taken over, or the caller went away) after {completed} swipes; nothing was tapped. Look at the screen first"
    )
}
