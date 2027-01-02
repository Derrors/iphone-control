//! Looking at the screen: the element tree, waiting for it to settle or for a text, system alerts

use super::*;

impl Daemon {
    /// 当前界面的元素树。缓存不超过 `max_age` 就直接用（0 = 总是重读）；重读的结果写回缓存
    pub(crate) async fn tree(&self, g: &mut Inner, max_age: Duration) -> crate::error::Result<Tree> {
        self.tree_with_source(g, max_age).await.map(|(tree, _)| tree)
    }

    /// Like [`Self::tree`], also returning whether the tree came from cache (`true`) or a fresh screen read (`false`).
    pub(crate) async fn tree_with_source(
        &self,
        g: &mut Inner,
        max_age: Duration,
    ) -> crate::error::Result<(Tree, bool)> {
        if !max_age.is_zero()
            && let Some((t, tree)) = &g.cache.elements
            && t.elapsed() <= max_age
        {
            let tree = tree.clone();
            g.cache.seen.saw_tree(&tree);
            return Ok((tree, true));
        }
        let tree = match self.route(g) {
            Route::Wda { client: w, .. } => w.tree().await?,
            Route::Native => Box::pin(self.ax_tree(g, self.ax_wait())).await?,
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        };
        g.cache.elements = Some((Instant::now(), tree.clone()));
        g.cache.seen.saw_tree(&tree);
        Ok((tree, false))
    }

    /// Fresh screen tree omitting SpringBoard overlays under native control (used on intermediate `scroll_collect`
    /// viewports where overlays are checked at start and end only). Does not overwrite `g.cache.elements` with an
    /// overlay-free native tree.
    pub(super) async fn tree_without_overlays(
        &self,
        g: &mut Inner,
    ) -> crate::error::Result<(Tree, Option<ictl_device::ax::AxScreen>)> {
        let (tree, screen, cacheable) = match self.route(g) {
            Route::Wda { client: w, .. } => (w.tree().await?, None, true),
            Route::Native => {
                let s = Box::pin(self.ax_snapshot(g, self.ax_wait(), false)).await?;
                let tree = self.snapshot_tree(g, &s).await?;
                (tree, Some(s), false)
            }
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        };
        g.cache.elements = cacheable.then(|| (Instant::now(), tree.clone()));
        g.cache.seen.saw_tree(&tree);
        Ok((tree, screen))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn list_elements(
        &self,
        g: &mut Inner,
        filter: &str,
        limit: usize,
        max_age: Duration,
        keep_locked: bool,
        privacy_active: bool,
        approved_task: Option<&ictl_tasks::Task>,
        control_mode: crate::protocol::ControlMode,
    ) -> crate::error::Result<(String, crate::protocol::Data)> {
        if keep_locked {
            // only looking (a read-only viewer): the passcode isn't typed for it
            let locked = match self.route(g) {
                Route::Wda { client: w, .. } => w.locked().await?,
                Route::Native => self.native_locked(g).await?,
                Route::Hid | Route::Unavailable => false,
            };
            if locked {
                g.cache.unlocked_at = None;
                return Err(ictl_l10n::tr!(
                    "手机锁着：只看不操作时不会替你解锁",
                    "The phone is locked: it isn't unlocked for someone who only watches"
                )
                .into());
            }
        } else {
            self.ensure_unlocked_for_mode(g, control_mode).await?;
            Box::pin(self.check_foreground_after_unlock(g, privacy_active, approved_task)).await?;
        }
        let raw_tree = self.tree(g, max_age).await?;
        // Evaluate sparsity on the complete, unfiltered tree BEFORE `filter`, `limit`, and output redaction so
        // empty filter results on rich screens never trigger a false `sparse_tree: true`.
        let sparse = raw_tree.is_sparse();
        let tree = if privacy_active { raw_tree.redacted_for_output() } else { raw_tree };
        let els = &tree.elements;
        let shown: Vec<&elements::Element> =
            if filter.is_empty() { els.iter().collect() } else { elements::filter(els, filter) };
        let lines: Vec<_> = shown.iter().take(limit).map(|e| e.describe()).collect();
        let matched_count = shown.len();
        let truncated = matched_count > limit;
        let data = crate::protocol::Data::Elements {
            elements: shown.iter().take(limit).map(|e| element_data(e)).collect(),
            matched_count: Some(matched_count),
            truncated: Some(truncated),
            incomplete: tree.incomplete.then_some(true),
            incomplete_reason: tree.incomplete_reason.map(|r| r.as_str().to_owned()),
            sparse_tree: sparse.then_some(true),
        };
        let more = if truncated {
            ictl_l10n::trf!(
                "\n……另有 {} 个未列出,可用 filter 缩小范围",
                "\n…{} more not listed, narrow it down with filter",
                shown.len() - limit
            )
        } else {
            String::new()
        };
        let limited = self.snapshot_note(g, &tree);
        let sparse_hint = if sparse { sparse_tree_note() } else { String::new() };
        Ok((
            if lines.is_empty() { no_elements_text(filter, els.len()) } else { lines.join("\n") }
                + &more
                + &limited
                + &sparse_hint,
            data,
        ))
    }

    /// Element on top at screen point `(x, y)`: uses native Type-6 `HIT_TEST` (no full tree walk) on iOS 27+,
    /// or falls back to bounding-box hit lookup on a fresh WDA tree (populating the element/seen caches).
    ///
    /// Note: on native iOS 27+, `HIT_TEST` queries the system-wide element at `(x, y)` and returns its raw single-node
    /// attributes without walking parent hosts, so cross-process elements hosted via `REMOTE_HOST` or rotated iPad
    /// SpringBoard views may report host- or panel-relative frames, and UIKit rows may resolve to an inner label/view.
    /// On the home screen iOS often names the icon next to the point: an answer that isn't at the point is looked up
    /// in the element tree there ([`hit_or_home_tree`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn element_at(
        &self,
        g: &mut Inner,
        x: f64,
        y: f64,
        privacy_active: bool,
        approved_task: Option<&ictl_tasks::Task>,
        control_mode: crate::protocol::ControlMode,
    ) -> crate::error::Result<(String, crate::protocol::Data)> {
        self.ensure_unlocked_for_mode(g, control_mode).await?;
        Box::pin(self.check_foreground_after_unlock(g, privacy_active, approved_task)).await?;
        let (mut hit, absence_unverified) = match self.route(g) {
            Route::Native => {
                let hit = self.native_element_at(g, x, y).await?.map(|e| hit_from_ax(&e));
                hit_or_home_tree(hit, (x, y), DaemonHomeTreeOps { daemon: self, g }).await?
            }
            Route::Wda { .. } => {
                let tree = self.tree(g, Duration::ZERO).await?;
                (wda_element_at(&tree, x, y).map(hit_from_ui), false)
            }
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        };
        if privacy_active && let Some(ref mut h) = hit {
            h.element.label = ictl_ui::redact::redact_otp(&h.element.label).text;
            h.name = ictl_ui::redact::redact_otp(&h.name).text;
            h.value = ictl_ui::redact::redact_otp(&h.value).text;
        }
        let text = format_element_at(x, y, hit.as_ref());
        Ok((text, crate::protocol::Data::Element { element: hit.map(Box::new), absence_unverified }))
    }

    /// Instant (zero-poll) element lookup on the current (or `max_age` cached) accessibility tree.
    ///
    /// Warms `g.cache.elements` via [`Self::tree`] so a subsequent `reuse_elements: true` `TapElement` can reuse the
    /// same tree without a second walk. Redacts OTPs under `privacy_active` before matching (anti-oracle) and strips
    /// `SecureTextField` values unconditionally. Sets `absence_unverified: true` whenever `element` is `None` and the
    /// tree cannot prove absence (`tree.incomplete`, `tree.elements.is_empty()`, or `tree.scope_unsure(sel, false)`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn query_element(
        &self,
        g: &mut Inner,
        text: &str,
        index: usize,
        max_age: Duration,
        selector: &crate::protocol::ElementSelector,
        privacy_active: bool,
        approved_task: Option<&ictl_tasks::Task>,
        control_mode: crate::protocol::ControlMode,
    ) -> crate::error::Result<(String, crate::protocol::Data)> {
        self.ensure_unlocked_for_mode(g, control_mode).await?;
        Box::pin(self.check_foreground_after_unlock(g, privacy_active, approved_task)).await?;
        let raw_tree = self.tree(g, max_age).await?;
        let tree = if privacy_active { raw_tree.redacted_for_output() } else { raw_tree };
        let sel = ui_selector(text, selector);
        let matched = tree.find_matching(sel).get(index).map(|e| query_hit_from_ui(e));
        let absence_reason = if matched.is_some() {
            None
        } else if tree.scope_unsure(sel, false) {
            Some(AbsenceUnverified::ScopeUnsure)
        } else if tree.incomplete || tree.elements.is_empty() {
            Some(AbsenceUnverified::IncompleteOrEmpty)
        } else {
            None
        };
        let absence_unverified = absence_reason.is_some();
        let desc = describe_selector(text, selector);
        let summary = format_query_element(&desc, index, matched.as_ref(), absence_reason);
        Ok((summary, crate::protocol::Data::Element { element: matched.map(Box::new), absence_unverified }))
    }

    /// 上一次读的元素树受了快照上限或原生无障碍截断时，接在结果后面的说明（含换行）；没有限制时为空
    pub(super) fn snapshot_note(&self, g: &mut Inner, tree: &Tree) -> String {
        let wda_note = match self.route(g) {
            Route::Wda { client: w, .. } => w.snapshot_note(),
            Route::Native | Route::Hid | Route::Unavailable => None,
        };
        wda_note.or_else(|| incomplete_note(tree)).map(|n| format!("\n{n}")).unwrap_or_default()
    }

    /// 等界面稳定，最多等 `max`：
    /// - 有元素树的界面：连续两次读到的元素一样，并且没有加载圈。轮询期间让 WDA 读树时不等界面空闲、动画冷却
    ///   （否则滑完第一次读要等惯性滚动停下再冷却 2 秒，页面加载时一次能卡好几秒，超过上限很多）
    /// - 元素很少的界面（游戏、地图，画面变化不反映在元素树里）：改看画面，连续两帧缩略图几乎一样。
    ///   截图约 0.2 秒一张，两帧之间再隔一点，避免两帧落在同一段静止的过渡里
    ///
    /// 屏幕上有弹窗时在结果里提醒（读树时顺带看，不多花时间）
    /// `may_continue`: asked between reads/frames; when it says no (daemon stopping, task paused, caller gone) the
    /// wait ends at once with a short note, since it only observes the screen and the action already happened.
    pub(crate) async fn settle(
        &self,
        g: &mut Inner,
        max: Duration,
        privacy_active: bool,
        may_continue: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<String> {
        let t0 = Instant::now();
        // 刚滑完读到的树：只作比较的起点，是不是真稳定还要看下一次读到的
        // a starting point only, confirmed or not: it still has to be read the same again
        let seed = g.cache.swiped_tree.take().filter(|s| s.at.elapsed() < SWIPED_TREE_FRESH).map(|s| s.read);
        let native_seed = g.cache.swiped_snap.take().filter(|s| s.at.elapsed() < SWIPED_TREE_FRESH).map(|s| s.read);
        if !may_continue() {
            return Ok(settle_cut_short());
        }
        let w = match self.route(g) {
            Route::Wda { client: w, .. } => w,
            Route::Native => {
                return Box::pin(self.settle_native(g, t0, max, native_seed, privacy_active, may_continue)).await;
            }
            Route::Hid | Route::Unavailable => {
                self.sleep_until_shutdown(max.min(Duration::from_millis(500))).await;
                if !may_continue() {
                    return Ok(settle_cut_short());
                }
                return Ok(ictl_l10n::tr!("WDA 不可用,等了 0.5 秒", "WDA unavailable, waited 0.5 s").into());
            }
        };
        w.begin_polling().await?;
        let r = poll_stable(w, t0, max, seed, may_continue).await;
        w.end_polling().await;
        let (msg, settled, tree) = match r? {
            Polled::FewElements(first) => {
                // 元素很少：改看画面
                let note = maybe_redact_note(alert_note(&first), privacy_active);
                let msg = self.settle_visually(g, t0, max, may_continue).await?;
                if !may_continue() {
                    return Ok(msg + &note);
                }
                let change = self.change_note(g, None).await;
                return Ok(msg + &change + &note);
            }
            Polled::Done { msg, settled, tree } => (msg, settled, tree),
        };
        // cut short (daemon stopping): no further look at the picture (`motion_note`, `change_note`) is worth waiting
        // for; the tree read so far is still the latest state and stays cached for `then=elements`
        if !may_continue() {
            let note = maybe_redact_note(alert_note(&tree), privacy_active);
            g.cache.seen.saw_tree(&tree);
            g.cache.elements = Some((Instant::now(), tree));
            return Ok(msg + &note);
        }
        let note = maybe_redact_note(alert_note(&tree), privacy_active);
        // 自己画的加载圈（不是 ActivityIndicator）不在树里，树稳定了页面可能还在加载。
        // 加载中的页面中间是空的：只在这种时候多看一眼画面（约 0.5 秒），平常不多花时间
        let msg = if settled {
            let height = match tree.screen {
                Some(s) => s.height,
                None => self.screen(g).await?.height,
            };
            if middle_is_empty(&tree, height) { msg + &self.motion_note(g).await } else { msg }
        } else {
            msg
        };
        let change = self.change_note(g, Some(&tree)).await;
        g.cache.seen.saw_tree(&tree);
        // 紧接着的 then=elements 直接用这棵树
        g.cache.elements = Some((Instant::now(), tree));
        Ok(msg + &change + &note)
    }

    /// [`Self::settle`] without WDA: the trees the phone pushes say when the screen has settled; a screen with few
    /// elements (a game, a map) is judged by its picture, as through WDA
    async fn settle_native(
        &self,
        g: &mut Inner,
        t0: Instant,
        max: Duration,
        seed: Option<ictl_device::ax::AxScreen>,
        privacy_active: bool,
        may_continue: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<String> {
        let (msg, settled, tree) = Box::pin(self.native_settle(g, max, seed, may_continue)).await?;
        let note = maybe_redact_note(alert_note(&tree), privacy_active);
        // no word from it: a screen with few elements that stay the same (a game, a map), judged by the picture
        if msg.is_empty() {
            let left = max.saturating_sub(t0.elapsed()).max(Duration::from_millis(600));
            let msg = self.settle_visually(g, Instant::now(), left, may_continue).await?;
            if !may_continue() {
                return Ok(msg + &note);
            }
            let change = self.change_note(g, None).await;
            return Ok(msg + &change + &note);
        }
        // cut short (daemon stopping): skip the extra picture look below, the tree read so far is returned as is
        // (it may be empty when the stop came before the first read: then the cache is left untouched)
        if !may_continue() {
            if !tree.elements.is_empty() {
                g.cache.seen.saw_tree(&tree);
                g.cache.elements = Some((Instant::now(), tree));
            }
            return Ok(msg + &note);
        }
        let msg = if settled {
            let height = match tree.screen {
                Some(s) => s.height,
                None => self.screen(g).await?.height,
            };
            if middle_is_empty(&tree, height) { msg + &self.motion_note(g).await } else { msg }
        } else {
            msg
        };
        let change = self.change_note(g, Some(&tree)).await;
        g.cache.seen.saw_tree(&tree);
        g.cache.elements = Some((Instant::now(), tree));
        Ok(msg + &change + &note)
    }

    /// Captures one raw PNG and computes its motion-comparison thumbnail. When `cache` is true, keeps the decoded
    /// image and thumbnail in [`crate::core::SessionCaches::screenshot`] for an immediately following
    /// `then=screenshot` (`motion_note` passes `false` so a frame caught mid-loading is never reused).
    ///
    /// Anti-leak rule (`1A`): NEVER stores a frame into shared `g.cache.screenshot` when the foreground app is
    /// protected (even if an active AI task approved it in `protected_approved`) or unidentified (`None`).
    async fn capture_thumb(&self, g: &mut Inner, cache: bool) -> crate::error::Result<Vec<u8>> {
        #[cfg(test)]
        self.test_capture_thumb_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (png, via) = self.raw_png(g).await?;
        let captured_at = Instant::now();
        if cache {
            let fg = Box::pin(self.front_app_for_privacy(g)).await;
            let cacheable_fg = (!fg.is_empty() && self.cfg.privacy_policy.match_bundle(&fg).is_none()).then_some(fg);
            if let Some(foreground_bundle) = cacheable_fg {
                let png_len = png.len();
                let (img, thumb) = decode_with_thumb(png).await?;
                g.cache.screenshot = Some(crate::core::CachedShot {
                    at: captured_at,
                    img: Arc::new(img),
                    thumb: thumb.clone(),
                    png_len,
                    via,
                    foreground_bundle: Some(foreground_bundle),
                });
                Ok(thumb)
            } else {
                // Unknown or protected foreground: never populate shared `g.cache.screenshot`.
                g.cache.screenshot = None;
                thumbnail(Arc::new(png)).await
            }
        } else {
            thumbnail(Arc::new(png)).await
        }
    }

    /// 操作做完、界面稳定后，和操作前（[`SessionCaches::before_action`](crate::core::SessionCaches::before_action)）比有没有变化，
    /// 接在 settle 结果后面的说明。`tree`：稳定时读到的元素树（看画面判断稳定时为 None，用记下的画面指纹）。
    /// 操作前只截过图、没读过元素树时，补截一张图来比（约 0.3 秒）；操作前什么都没看过就不说
    async fn change_note(&self, g: &mut Inner, tree: Option<&Tree>) -> String {
        let Some(before) = g.cache.before_action.take() else { return String::new() };
        let mut thumb = g.cache.seen.thumb.clone();
        if before.tree.as_ref().zip(tree).is_none()
            && before.thumb.is_some()
            && thumb.is_none()
            && let Ok(t) = self.capture_thumb(g, true).await
        {
            g.cache.seen.saw_thumb(t.clone());
            thumb = Some(t);
        }
        let change = compare(&before, tree, thumb.as_deref());
        let n = g.cache.repeats.settled(change);
        change_text(change) + &repeat_text(n)
    }

    /// Live HEVC screen feed when running natively with an already-open HID media stream.
    fn native_screen_feed(&self, g: &mut Inner) -> Option<ictl_device::ScreenFeed> {
        match self.route(g) {
            Route::Native => g.session.tunnel.as_mut().and_then(Tunnel::open_hid).and_then(|h| h.screen_feed()),
            Route::Wda { .. } | Route::Hid | Route::Unavailable => None,
        }
    }

    pub(super) async fn settle_visually(
        &self,
        g: &mut Inner,
        t0: Instant,
        max: Duration,
        may_continue: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<String> {
        if !may_continue() {
            return Ok(settle_cut_short());
        }
        // When native control already has an open HID media stream and `ffmpeg` is available, track
        // stillness directly from the live 60 fps HEVC feed (reusing the warm decoder) and store the
        // settled grayscale thumbnail in `seen.thumb` so `change_note` compares immediately without
        // fetching an extra 3–5 MB CoreDevice PNG.
        if let Some(feed) = self.native_screen_feed(g)
            && let Some((msg, thumb)) =
                feed_settle::settle_from_feed(&mut g.session.hid.feed_decoder, feed, t0, max, may_continue).await
        {
            g.session.hid.used = Some(Instant::now());
            g.cache.seen.saw_thumb(thumb);
            return Ok(msg);
        }
        let deadline = t0 + max;
        let mut prev: Option<Vec<u8>> = None;
        loop {
            if !may_continue() {
                return Ok(settle_cut_short());
            }
            let cur = self.capture_thumb(g, true).await?;
            // 最后一帧就是操作后的画面：和操作前比（[`Self::change_note`]），也是下一个操作的「操作前」
            g.cache.seen.saw_thumb(cur.clone());
            if let Some(p) = &prev {
                let m = imaging::thumb_motion(p, &cur);
                if m.mean < VISUAL_STILL {
                    let local = if m.max_tile >= LOCAL_MOTION && imaging::mostly_blank(&cur) {
                        ictl_l10n::tr!(
                            ";但有一小块还在动(可能是加载圈或小动画),内容可能还没加载完,要等结果用 iphone_wait_for 或稍后再截图",
                            "; but a small area is still moving (perhaps a spinner or a small animation), content may still be loading; to wait for a result use iphone_wait_for or take a screenshot later"
                        )
                    } else {
                        ""
                    };
                    return Ok(ictl_l10n::trf!(
                        "画面已静止({:.1} 秒){local}",
                        "Picture still ({:.1} s){local}",
                        t0.elapsed().as_secs_f64()
                    ));
                }
            }
            // 不够再截一张（约 0.2 秒）、隔一下再比的时间了
            if deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(300) {
                return Ok(ictl_l10n::trf!(
                    "{:.1} 秒内画面一直在动,按最后的状态返回",
                    "The picture kept moving for {:.1} s, returning the last state",
                    max.as_secs_f64()
                ));
            }
            prev = Some(cur);
            self.sleep_until_shutdown(Duration::from_millis(150)).await;
        }
    }

    /// 隔一下看两帧画面，画面还在动就返回提醒，否则返回空串；原生控制优先复用 HEVC 画面流
    pub(super) async fn motion_note(&self, g: &mut Inner) -> String {
        let moving_msg = || {
            ictl_l10n::tr!(
                ";但画面中间是空的、还有东西在动(可能还在加载),要等结果用 iphone_wait_for 或稍后再截图",
                "; but the middle of the screen is empty and something is still moving (perhaps still loading); to wait for a result use iphone_wait_for or take a screenshot later"
            )
            .into()
        };
        if let Some(feed) = self.native_screen_feed(g)
            && let Some(moving) = feed_settle::motion_from_feed(&mut g.session.hid.feed_decoder, feed).await
        {
            g.session.hid.used = Some(Instant::now());
            return if moving { moving_msg() } else { String::new() };
        }
        let mut thumbs = Vec::new();
        for i in 0..2 {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            let Ok(t) = self.capture_thumb(g, false).await else { return String::new() };
            thumbs.push(t);
        }
        let m = imaging::thumb_motion(&thumbs[0], &thumbs[1]);
        if (m.mean >= VISUAL_STILL || m.max_tile >= LOCAL_MOTION) && imaging::mostly_blank(&thumbs[1]) {
            moving_msg()
        } else {
            String::new()
        }
    }

    /// 前台是 SpringBoard 或有 SpringBoard 系统浮层时查有没有系统弹窗（权限请求等），有就返回提醒，没有返回空串。
    /// 不带 then 的操作做完后调：弹窗挡着时点击、滑动都会落在弹窗上，WDA 却照样报成功。
    /// 只报系统弹窗；App 自有的 `UIAlertController` 弹窗由带判稳的操作经 `alert_note(&tree)` 负责报告。
    /// A system alert in front: the note for the agent, and the alert's own text
    pub(crate) async fn alert_check(
        &self,
        g: &mut Inner,
        privacy_active: bool,
    ) -> crate::error::Result<(String, Option<String>)> {
        let (text, alert) = match self.route(g) {
            Route::Wda { client: w, .. } => {
                if w.active_app().await? != SPRINGBOARD {
                    (String::new(), None)
                } else {
                    match w.alert_text().await {
                        Ok(Some(text)) => (alert_msg(&text), Some(text)),
                        _ => (String::new(), None),
                    }
                }
            }
            Route::Native => Box::pin(self.native_alert(g)).await?,
            Route::Hid | Route::Unavailable => (String::new(), None),
        };
        if privacy_active {
            let redacted_alert = alert.map(|a| ictl_ui::redact::redact_otp(&a).text);
            let redacted_text = match &redacted_alert {
                Some(a) => alert_msg(a),
                None => ictl_ui::redact::redact_otp(&text).text,
            };
            return Ok((redacted_text, redacted_alert));
        }
        Ok((text, alert))
    }

    /// Wait for text (or selector match) to appear or to be absent from a successfully read screen.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn wait_for(
        &self,
        g: &mut Inner,
        text: &str,
        selector: &crate::protocol::ElementSelector,
        timeout: Duration,
        disappeared: bool,
        privacy: PrivacyCtx<'_>,
        control_mode: crate::protocol::ControlMode,
        may_continue: &mut dyn FnMut() -> bool,
    ) -> crate::error::Result<String> {
        let privacy_active = privacy.active;
        self.ensure_unlocked_for_mode(g, control_mode).await?;
        Box::pin(self.check_foreground_after_unlock(g, privacy.active, privacy.approved_task)).await?;
        let t0 = Instant::now();
        let device = g.conn.device().cloned();
        match self.route(g) {
            Route::Wda { .. } => {}
            Route::Native => {
                return Box::pin(self.native_wait_for(
                    g,
                    text,
                    selector,
                    timeout,
                    disappeared,
                    privacy_active,
                    may_continue,
                ))
                .await;
            }
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        }
        let sel = ui_selector(text, selector);
        let desc = describe_selector(text, selector);
        // Reuse a very fresh complete element tree (e.g. written milliseconds earlier by `settle`) so post-action
        // `expect_text` / zero-timeout checks avoid redundant WDA round trips.
        const WAIT_CACHE_MAX_AGE: Duration = Duration::from_millis(500);
        if let Some((at, cached)) = g.cache.elements.as_ref()
            && at.elapsed() <= WAIT_CACHE_MAX_AGE
            && g.cache.after_last_action(*at)
            && !cached.incomplete
            && (!disappeared || timeout.is_zero())
        {
            let tree = if privacy_active { cached.redacted_for_output() } else { cached.clone() };
            match wait_match(&tree, sel, &desc, disappeared, t0.elapsed()) {
                Some(result) if !disappeared => return Ok(result),
                Some(result) => {
                    let Route::Wda { client: w, .. } = self.route(g) else {
                        unreachable!("checked above");
                    };
                    match check_wda_lock(device.as_ref(), w, None, true).await {
                        Ok(c) if c.locked => return Err(wait_locked()),
                        Ok(c) if !c.uncertain => return Ok(result),
                        Ok(_) => return Err(wait_timeout(&desc, !selector.is_empty(), timeout, Waited::Covered)),
                        Err(e) => {
                            tracing::debug!("lock state while waiting for {desc:?} to disappear: {e}");
                            return Err(wait_timeout(&desc, !selector.is_empty(), timeout, Waited::Covered));
                        }
                    }
                }
                None if timeout.is_zero() => {
                    return Err(wait_timeout(
                        &desc,
                        !selector.is_empty(),
                        timeout,
                        Waited::after(&tree, sel, disappeared),
                    ));
                }
                None => {}
            }
        }
        let Route::Wda { client: w, .. } = self.route(g) else {
            unreachable!("checked above");
        };
        // 轮询时不等界面空闲：页面还在加载、播放动画时每次读树也只要约 0.2 秒
        w.begin_polling().await?;
        let r = async {
            let mut view = w.view().await?;
            let mut view_at = Instant::now();
            loop {
                if view_at.elapsed() >= Duration::from_secs(2) {
                    view = w.view().await?;
                    view_at = Instant::now();
                }
                let raw_tree = w.tree_with_view(view).await?;
                let tree = if privacy_active { raw_tree.redacted_for_output() } else { raw_tree.clone() };
                let why = match wait_match(&tree, sel, &desc, disappeared, t0.elapsed()) {
                    Some(result) if !disappeared => return Ok((result, raw_tree)),
                    // the lock screen lacks the text too: asked only when it would count as gone
                    Some(result) => match check_wda_lock(device.as_ref(), w, None, true).await {
                        Ok(c) if c.locked => return Err(wait_locked()),
                        Ok(c) if !c.uncertain => return Ok((result, raw_tree)),
                        Ok(_) => Waited::Covered,
                        // not known whether locked: not gone yet, asked again on the next read
                        Err(e) => {
                            tracing::debug!("lock state while waiting for {desc:?} to disappear: {e}");
                            Waited::Covered
                        }
                    },
                    None => Waited::after(&tree, sel, disappeared),
                };
                if t0.elapsed() >= timeout {
                    return Err(wait_timeout(&desc, !selector.is_empty(), timeout, why));
                }
                if !may_continue() {
                    return Err(wait_interrupted(&desc, t0.elapsed()));
                }
                self.sleep_until_shutdown(Duration::from_millis(300).min(timeout.saturating_sub(t0.elapsed()))).await;
                if !may_continue() {
                    return Err(wait_interrupted(&desc, t0.elapsed()));
                }
            }
        }
        .await;
        w.end_polling().await;
        match r {
            Ok((result, raw_tree)) => {
                g.cache.seen.saw_tree(&raw_tree);
                g.cache.elements = Some((Instant::now(), raw_tree));
                Ok(result)
            }
            Err(e) => Err(e),
        }
    }
}

fn maybe_redact_note(note: String, privacy_active: bool) -> String {
    if privacy_active && !note.is_empty() { ictl_ui::redact::redact_otp(&note).text } else { note }
}

/// [`Daemon::wait_for`] stopped before it was done: the task was paused or taken over, or the caller went away
pub(super) fn wait_interrupted(text: &str, waited: Duration) -> Error {
    let waited = waited.as_secs_f64();
    Error::from(ictl_l10n::trf!(
        "等「{text}」时被打断（任务暂停、被接管或调用方已离开），已等 {waited:.1} 秒",
        "Waiting for \"{text}\" was interrupted (the task was paused or taken over, or the caller went away) after {waited:.1} s"
    ))
}

pub(super) fn wait_match(
    tree: &Tree,
    sel: elements::Selector<'_>,
    desc: &str,
    disappeared: bool,
    elapsed: Duration,
) -> Option<String> {
    let matches = tree.find_shown_matching(sel);
    let elapsed = elapsed.as_secs_f64();
    if disappeared {
        if matches.is_empty() && !tree.incomplete && !tree.elements.is_empty() && !tree.scope_unsure(sel, true) {
            return Some(ictl_l10n::trf!(
                "已消失「{desc}」({elapsed:.1} 秒)",
                "Disappeared: \"{desc}\" ({elapsed:.1} s)"
            ));
        }
        return None;
    }
    matches
        .first()
        .map(|e| ictl_l10n::trf!("已出现 {}({elapsed:.1} 秒)", "Appeared: {} ({elapsed:.1} s)", e.describe()))
}

/// Why [`Daemon::wait_for`] isn't done after the last read, for its timeout to say
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Waited {
    /// Waiting for text to appear: it hasn't
    NotAppeared,
    /// Waiting for it to disappear: it was read, still there
    Present,
    /// Not seen, but the read can't tell it is gone: nothing read, or cut short ([`wait_match`])
    Unread,
    /// Not seen, but something is over the screen (notification center, control center, a lock screen not known
    /// by its marks), or whether the phone is locked couldn't be found out
    Covered,
    /// Something matches, but whether it is in the wanted row or container can't be told ([`Tree::scope_unsure`])
    ScopeUnsure,
}

impl Waited {
    /// A read where the text didn't count as appeared, or as gone ([`wait_match`] gave nothing)
    pub(super) fn after(tree: &Tree, sel: elements::Selector<'_>, disappeared: bool) -> Self {
        if tree.scope_unsure(sel, true) && tree.find_shown_matching(sel).is_empty() {
            Self::ScopeUnsure
        } else if !disappeared {
            Self::NotAppeared
        } else if tree.find_shown_matching(sel).is_empty() {
            Self::Unread
        } else {
            Self::Present
        }
    }
}

pub(super) fn wait_timeout(text: &str, composite: bool, timeout: Duration, why: Waited) -> crate::error::Error {
    let seconds = timeout.as_secs_f64();
    let target_en = if composite { text.to_owned() } else { format!("\"{text}\"") };
    match why {
        Waited::NotAppeared => {}
        Waited::Present => {
            return ictl_l10n::trf!(
                "{seconds:.1} 秒内「{text}」没消失,截图看看屏幕",
                "{target_en} did not disappear within {seconds:.1} s; take a screenshot"
            )
            .into();
        }
        Waited::Unread => {
            return ictl_l10n::trf!(
                "{seconds:.1} 秒内无法确认「{text}」已消失:界面没读到或没读全(元素太多、读得太慢),截图看看屏幕",
                "Couldn't confirm within {seconds:.1} s that {target_en} disappeared: the screen wasn't read, or not in full (too many elements, a slow read); take a screenshot"
            )
            .into();
        }
        Waited::ScopeUnsure => {
            return ictl_l10n::trf!(
                "{seconds:.1} 秒内无法确认「{text}」:有匹配的元素,但分不清它属不属于指定的容器;改用 id 或 within_kind 限定,或截图看看屏幕",
                "Couldn't confirm {target_en} within {seconds:.1} s: something matches, but whether it belongs to that container is unclear; narrow it with id or within_kind, or take a screenshot"
            )
            .into();
        }
        Waited::Covered => {
            return ictl_l10n::trf!(
                "{seconds:.1} 秒内无法确认「{text}」已消失:屏幕被通知中心、控制中心或锁屏挡着,或查不到是否锁屏,截图看看屏幕",
                "Couldn't confirm within {seconds:.1} s that {target_en} disappeared: notification center, control center or the lock screen is over the screen, or the lock state couldn't be found out; take a screenshot"
            )
            .into();
        }
    }
    if composite {
        ictl_l10n::trf!(
            "{seconds:.0} 秒内没出现匹配 {text} 的元素,截图看看屏幕",
            "No element matching {text} appeared within {seconds:.0} s; take a screenshot to look at the screen"
        )
    } else {
        ictl_l10n::trf!(
            "{seconds:.0} 秒内没出现包含 \"{text}\" 的元素,截图看看屏幕",
            "No element containing \"{text}\" appeared within {seconds:.0} s; take a screenshot to look at the screen"
        )
    }
    .into()
}

pub(super) fn wait_locked() -> crate::error::Error {
    ictl_l10n::tr!(
        "等待时手机锁屏了,无法确认文字已消失;解锁后再等",
        "The phone locked while waiting, so disappearance can't be confirmed; wait again once it is unlocked"
    )
    .into()
}

#[cfg(test)]
mod wait_tests {
    use super::*;

    #[test]
    fn disappearance_requires_a_readable_complete_screen_without_the_target() {
        let screen = ScreenSize { width: 390.0, height: 844.0 };
        let mut tree = elements::parse_tree(r#"<Button label="Clock" x="0" y="0" width="80" height="40"/>"#, screen);
        assert!(wait_match(&tree, elements::Selector::text("Clock"), "Clock", false, Duration::ZERO).is_some());
        assert!(wait_match(&tree, elements::Selector::text("Clock"), "Clock", true, Duration::ZERO).is_none());
        assert!(wait_match(&tree, elements::Selector::text("Timer"), "Timer", true, Duration::ZERO).is_some());
        tree.incomplete = true;
        assert!(wait_match(&tree, elements::Selector::text("Timer"), "Timer", true, Duration::ZERO).is_none());
        assert!(
            wait_match(&Tree::default(), elements::Selector::text("Timer"), "Timer", true, Duration::ZERO).is_none()
        );
    }

    /// The timeout says why: still there, not read in full, or not appeared
    #[test]
    fn a_timeout_tells_present_from_unread() {
        let screen = ScreenSize { width: 390.0, height: 844.0 };
        let mut tree = elements::parse_tree(r#"<Button label="Clock" x="0" y="0" width="80" height="40"/>"#, screen);
        assert_eq!(Waited::after(&tree, elements::Selector::text("Clock"), true), Waited::Present);
        assert_eq!(Waited::after(&tree, elements::Selector::text("Clock"), false), Waited::NotAppeared);
        tree.incomplete = true;
        assert_eq!(Waited::after(&tree, elements::Selector::text("Timer"), true), Waited::Unread);
        // read even though cut short: it is still there
        assert_eq!(Waited::after(&tree, elements::Selector::text("Clock"), true), Waited::Present);
        assert_eq!(Waited::after(&Tree::default(), elements::Selector::text("Timer"), true), Waited::Unread);
        let msg = |w| wait_timeout("Clock", false, Duration::from_secs(2), w).to_string();
        let all = [Waited::NotAppeared, Waited::Present, Waited::Unread, Waited::Covered].map(msg);
        assert!(all.iter().collect::<std::collections::HashSet<_>>().len() == 4, "{all:?}");
        let composite_msg = wait_timeout("kind=Button", true, Duration::from_secs(2), Waited::NotAppeared).to_string();
        assert!(
            !composite_msg.contains("\"kind=Button\""),
            "composite selector should not be double-quoted: {composite_msg}"
        );
        assert!(composite_msg.contains("kind=Button"), "{composite_msg}");
        let within_msg =
            wait_timeout("Delete, within=\"Alice\"", true, Duration::from_secs(2), Waited::NotAppeared).to_string();
        assert!(within_msg.contains("within=\"Alice\""), "{within_msg}");
    }

    #[test]
    fn typed_input_does_not_create_a_wait_scope() {
        let tree = elements::parse_tree(
            r#"<Application x="0" y="0" width="430" height="932">
            <Sheet x="10" y="180" width="410" height="400">
                <SearchField label="Alice" value="Alice" x="20" y="200" width="390" height="40"/>
                <Button label="Save" x="200" y="420" width="140" height="44"/>
            </Sheet>
        </Application>"#,
            ictl_ui::ScreenSize { width: 430.0, height: 932.0 },
        );
        for within in ["Alice", "ali"] {
            let sel = elements::Selector {
                text: "Save",
                within: Some(within),
                within_kind: Some("Sheet"),
                ..Default::default()
            };
            assert!(wait_match(&tree, sel, "Save", false, Duration::ZERO).is_none());
            assert!(wait_match(&tree, sel, "Save", true, Duration::ZERO).is_some());
        }
    }

    /// On a wide flat screen a row can't be told from another pane: the text on that line is not gone
    #[test]
    fn a_wait_for_disappearance_is_not_done_while_the_row_is_unsure() {
        let sel = elements::Selector { text: "Uploading", within: Some("Alice"), ..Default::default() };
        let read = |status: &str| {
            let xml = format!(
                r#"<Application x="0" y="0" width="932" height="430">
                <StaticText label="Alice" x="60" y="200" width="80" height="30"/>
                <StaticText label="{status}" x="200" y="200" width="90" height="30"/></Application>"#
            );
            elements::parse_tree(&xml, ScreenSize { width: 932.0, height: 430.0 })
        };
        let tree = read("Uploading");
        assert!(wait_match(&tree, sel, "Uploading", true, Duration::ZERO).is_none());
        for disappeared in [true, false] {
            assert_eq!(Waited::after(&tree, sel, disappeared), Waited::ScopeUnsure);
        }
        assert!(wait_match(&read("Done"), sel, "Uploading", true, Duration::ZERO).is_some());
    }

    #[test]
    fn wait_match_scopes_with_within_and_within_kind() {
        let screen = ScreenSize { width: 430.0, height: 932.0 };
        let xml = r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="430" height="932">
            <XCUIElementTypeTable type="XCUIElementTypeTable" x="0" y="100" width="430" height="600">
                <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="100" width="430" height="60">
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Alice" x="20" y="120" width="100" height="20"/>
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Online" x="300" y="120" width="80" height="20"/>
                </XCUIElementTypeCell>
                <XCUIElementTypeCell type="XCUIElementTypeCell" x="0" y="160" width="430" height="60">
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Bob" x="20" y="180" width="100" height="20"/>
                    <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" label="Offline" x="300" y="180" width="80" height="20"/>
                </XCUIElementTypeCell>
            </XCUIElementTypeTable>
        </XCUIElementTypeApplication>"#;
        let tree = elements::parse_tree(xml, screen);
        let alice_online = elements::Selector { text: "Online", within: Some("Alice"), ..Default::default() };
        let bob_online = elements::Selector { text: "Online", within: Some("Bob"), ..Default::default() };
        assert!(wait_match(&tree, alice_online, "Online", false, Duration::ZERO).is_some());
        assert!(wait_match(&tree, bob_online, "Online", false, Duration::ZERO).is_none());
        // Online is absent in Bob's row -> disappeared succeeds
        assert!(wait_match(&tree, bob_online, "Online", true, Duration::ZERO).is_some());
        // Online is still present in Alice's row -> disappeared stays None
        assert!(wait_match(&tree, alice_online, "Online", true, Duration::ZERO).is_none());
    }

    #[test]
    fn incomplete_note_reports_each_native_ax_cutoff_reason() {
        let mut tree = Tree::default();
        assert_eq!(incomplete_note(&tree), None);
        tree.incomplete = true;
        let generic = incomplete_note(&tree).unwrap();
        let mut seen = std::collections::HashSet::from([generic]);
        for reason in [
            elements::IncompleteReason::ElementLimit,
            elements::IncompleteReason::Timeout,
            elements::IncompleteReason::DepthLimit,
            elements::IncompleteReason::Unreadable,
            elements::IncompleteReason::OverlaysIncomplete,
        ] {
            tree.incomplete_reason = Some(reason);
            let note = incomplete_note(&tree).unwrap();
            assert!(!note.is_empty());
            seen.insert(note);
        }
        assert_eq!(seen.len(), 6, "each cutoff reason produces a distinct note");
    }
}

/// 屏幕中间（上下各去掉一段，留给导航栏、标签栏）几乎没有元素：加载中、空白页
pub(super) fn middle_is_empty(tree: &Tree, screen_h: f64) -> bool {
    let (top, bottom) = ((screen_h * 0.25) as i64, (screen_h * 0.85) as i64);
    tree.elements.iter().filter(|e| e.center.1 > top && e.center.1 < bottom).count() <= 1
}

/// Message returned when a settle was cut short by `may_continue` (daemon stopping, task paused, caller gone): the
/// screen was still being watched, the caller gets the state read so far instead of waiting out `max`.
pub(super) fn settle_cut_short() -> String {
    ictl_l10n::tr!(
        "界面还没稳定(守护进程正在停止或等待被打断),按现在的状态返回",
        "The screen had not settled yet (the daemon is stopping or the wait was interrupted), returning the current state"
    )
    .into()
}

/// 轮询元素树直到连续两次一样（位置差不超过 [`STILL_TOLERANCE`]，且没有加载圈）或到 `max`。返回第一次读到的树，以及 (结果说明, 最后的树)；
/// 第一次读到的元素很少（游戏、地图）时第二项是 None，由调用方改看画面。
/// 不中途丢弃请求：丢掉的请求手机上仍在执行，后面的请求要排在它后面
/// `may_continue` is asked between reads: when it says no the poll ends at once with [`settle_cut_short`]
pub(super) async fn poll_stable<T: ictl_wda::http::Transport>(
    w: &mut WdaClient<T>,
    t0: Instant,
    max: Duration,
    seed: Option<Tree>,
    may_continue: &mut dyn FnMut() -> bool,
) -> crate::error::Result<Polled> {
    let view = w.view().await?;
    let first = match seed {
        Some(t) => t,
        None => w.tree_with_view(view).await?,
    };
    if first.elements.len() < VISUAL_SETTLE_BELOW {
        return Ok(Polled::FewElements(first));
    }
    let mut prev = first;
    let (msg, settled) = loop {
        // stop between reads once asked to: one tree read is ~0.2 s, far less than the settle budget
        if !may_continue() {
            break (settle_cut_short(), false);
        }
        if t0.elapsed() >= max {
            let msg = if prev.loading {
                ictl_l10n::trf!(
                    "{:.1} 秒内页面一直在加载(有加载圈),按最后的状态返回;要等结果出来用 iphone_wait_for",
                    "The page kept loading for {:.1} s (spinner shown), returning the last state; to wait for the result use iphone_wait_for",
                    max.as_secs_f64()
                )
            } else {
                ictl_l10n::trf!(
                    "{:.1} 秒内界面一直在变(可能有动画),按最后的状态返回",
                    "The screen kept changing for {:.1} s (perhaps an animation), returning the last state",
                    max.as_secs_f64()
                )
            };
            break (msg, false);
        }
        // 一次读树本身约 0.2 秒，两次之间不用再多等
        tokio::time::sleep(Duration::from_millis(30)).await;
        let cur = w.tree_with_view(view).await?;
        let same = cur.close_to(&prev, STILL_TOLERANCE);
        prev = cur;
        if same && !prev.loading {
            let msg = ictl_l10n::trf!("界面已稳定({:.1} 秒)", "Screen settled ({:.1} s)", t0.elapsed().as_secs_f64());
            break (msg, true);
        }
    };
    Ok(Polled::Done { msg, settled, tree: prev })
}

/// 轮询元素树的结果
pub(super) enum Polled {
    /// 元素太少（游戏、地图），元素树看不出界面变化，要改看画面
    FewElements(Tree),
    Done {
        msg: String,
        /// 真的稳定了（不是等到上限）
        settled: bool,
        tree: Tree,
    },
}

/// 列元素一个都没列出来时的说明。带 filter 没匹配上时要说清楚，不然 agent 会以为屏幕上什么都没有
pub(super) fn no_elements_text(filter: &str, total: usize) -> String {
    if filter.is_empty() || total == 0 {
        // 与 toolkit 的返回文字一致
        ictl_l10n::tr!("没有找到带文字的元素", "No elements with text found").into()
    } else {
        ictl_l10n::trf!(
            "没有找到包含 \"{filter}\" 的元素(屏幕上另有 {total} 个带文字的元素,不带 filter 可全部列出)",
            "No element containing \"{filter}\" ({total} other elements with text on screen; leave out filter to list them all)"
        )
    }
}

/// 有人读过的界面：元素树、画面指纹（截图时记下），从上一个操作做完以后算。
/// 下一个操作开始时它就是「操作前的界面」（[`SessionCaches::before_action`](crate::core::SessionCaches::before_action)）
#[derive(Debug, Clone, Default)]
pub(crate) struct Seen {
    at: Option<Instant>,
    pub tree: Option<Tree>,
    pub thumb: Option<Vec<u8>>,
}

/// 操作前看过的界面隔了这么久就不拿来比：中间画面可能自己变了（视频、轮播、来消息）
const SEEN_FRESH: Duration = Duration::from_secs(120);

impl Seen {
    pub fn saw_tree(&mut self, tree: &Tree) {
        self.at = Some(Instant::now());
        self.tree = Some(tree.clone());
    }

    pub fn saw_thumb(&mut self, thumb: Vec<u8>) {
        self.at = Some(Instant::now());
        self.thumb = Some(thumb);
    }

    /// 拿走记下的界面；太旧或什么都没有时为 None
    pub fn take_fresh(&mut self) -> Option<Seen> {
        let s = std::mem::take(self);
        s.at.is_some_and(|t| t.elapsed() < SEEN_FRESH).then_some(s)
    }
}

/// 操作前后界面比较的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Changed,
    Same,
    /// 没有能比的：操作前没读过树也没截过图，或者前后一个是树一个是画面
    Unknown,
}

/// 先比元素树（文字、值、大小一样，位置差不超过 [`STILL_TOLERANCE`]），没有树再比画面指纹
/// （整体和每一小块都几乎没变才算一样：只有一个开关翻过来时整体平均差很小）
pub(super) fn compare(before: &Seen, tree: Option<&Tree>, thumb: Option<&[u8]>) -> Change {
    if let (Some(a), Some(b)) = (&before.tree, tree) {
        return if a.close_to(b, STILL_TOLERANCE) { Change::Same } else { Change::Changed };
    }
    if let (Some(a), Some(b)) = (&before.thumb, thumb) {
        let m = imaging::thumb_motion(a, b);
        return if m.mean < VISUAL_STILL && m.max_tile < LOCAL_MOTION { Change::Same } else { Change::Changed };
    }
    Change::Unknown
}

pub(super) fn change_text(c: Change) -> String {
    match c {
        Change::Changed => ictl_l10n::tr!(";和操作前相比界面有变化", "; the screen changed since before the action").into(),
        Change::Same => ictl_l10n::tr!(
            ";但界面和操作前一样:操作可能没生效(点在了空白处、被别的东西挡住,或 App 还没反应过来),先截图看清再决定,不要原样再做一遍",
            "; but the screen is the same as before the action: it may not have taken effect (it hit an empty spot, something covered the target, or the app hasn't reacted yet); take a screenshot before deciding, rather than repeating the same action"
        )
        .into(),
        Change::Unknown => String::new(),
    }
}

/// 同一个操作原样连续做了几次、界面都没变。操作开始时 [`Self::start`]，等界面稳定比较完 [`Self::settled`]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Repeats {
    /// 正在做的操作
    acting: Option<String>,
    /// 上一个做完界面没变的操作，和它连续没变的次数
    same: Option<(String, u32)>,
}

impl Repeats {
    /// 一个操作开始：换了操作（参数不同也算）就重新数
    pub(crate) fn start(&mut self, req: &crate::protocol::Request) {
        let sig = serde_json::to_string(req).unwrap_or_default();
        if self.same.as_ref().is_some_and(|(s, _)| *s != sig) {
            self.same = None;
        }
        self.acting = Some(sig);
    }

    /// 操作做完、和操作前比过：界面没变时返回这是连续第几次（1 起），变了或没法比时为 0
    pub(super) fn settled(&mut self, change: Change) -> u32 {
        let Some(sig) = self.acting.take() else { return 0 };
        match change {
            Change::Same => {
                let n = match &self.same {
                    Some((s, n)) if *s == sig => n + 1,
                    _ => 1,
                };
                self.same = Some((sig, n));
                n
            }
            Change::Changed => {
                self.same = None;
                0
            }
            // 没法比（操作前没看过界面）：不数这一次，也不清零
            Change::Unknown => 0,
        }
    }
}

/// 同一个操作原样做了 `n` 次界面都没变（第二次起）：明说在原地打转，要换做法
pub(super) fn repeat_text(n: u32) -> String {
    if n < 2 {
        return String::new();
    }
    ictl_l10n::trf!(
        ";这已经是连续第 {n} 次原样做这个操作、界面都没变:别再重复了,换个做法(截图看清目标在哪、换个位置或改用按名字点、先关掉挡住的东西),还不行就告诉用户卡在了哪一步",
        "; this exact action has now left the screen unchanged {n} times in a row: stop repeating it and try something else (look at a screenshot to find the target, tap elsewhere or by text, close whatever is in the way), or tell the user where it is stuck"
    )
}

/// Strips ASCII control characters other than `\n` and trims surrounding whitespace, matching `ictl_ax::node::text`.
fn clean_ax_text(s: &str) -> String {
    if s.bytes().all(|b| b >= 0x20 || b == b'\n') {
        return s.trim().to_owned();
    }
    let filtered: String = s.chars().filter(|c| *c == '\n' || u32::from(*c) >= 0x20).collect();
    let trimmed = filtered.trim();
    if trimmed.len() == filtered.len() { filtered } else { trimmed.to_owned() }
}

/// Normalizes a raw AX `(x, y, w, h)` frame to finite whole-point coordinates (matching `ictl_ax::node::node`),
/// rejecting non-finite values that would serialize as JSON `null` over IPC.
fn finite_whole_frame((x, y, w, h): (f64, f64, f64, f64)) -> Option<(f64, f64, f64, f64)> {
    (x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()).then(|| {
        let whole = |v: f64| v.round().clamp(i64::MIN as f64, i64::MAX as f64) as i64 as f64;
        (whole(x), whole(y), whole(w).max(0.0), whole(h).max(0.0))
    })
}

/// Tree hit lookup at `(x, y)` (WDA, and the home screen under native control): prefers [`elements::element_at`]
/// (smallest non-occluded element `<= 35%` of screen area), falling back to the smallest element of any size that is
/// not covered at `(x, y)` itself when only a large view (such as a full-screen `TextView` or `Image`) sits under the
/// point.
pub(super) fn wda_element_at(tree: &Tree, x: f64, y: f64) -> Option<&elements::Element> {
    elements::element_at(tree, x, y).or_else(|| elements::elements_at_upto(tree, x, y, None).into_iter().next())
}

/// Whether the frame of `hit` holds the point, give or take the 1 pt its rounding to whole points can take off
fn holds_point(hit: &crate::protocol::HitElementData, (x, y): (f64, f64)) -> bool {
    let e = &hit.element;
    e.width > 0.0
        && e.height > 0.0
        && (e.x - 1.0..=e.x + e.width + 1.0).contains(&x)
        && (e.y - 1.0..=e.y + e.height + 1.0).contains(&y)
}

/// What [`hit_or_home_tree`] asks the phone
pub(super) trait HomeTreeOps {
    /// Whether the home screen (SpringBoard) is in front; false when it can't be told
    fn home_in_front(&mut self) -> impl std::future::Future<Output = bool>;
    fn read_tree(&mut self) -> impl std::future::Future<Output = crate::error::Result<Tree>>;
}

struct DaemonHomeTreeOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl HomeTreeOps for DaemonHomeTreeOps<'_> {
    async fn home_in_front(&mut self) -> bool {
        self.daemon.native_foreground(self.g).await.is_ok_and(|b| b.eq_ignore_ascii_case(SPRINGBOARD))
    }

    async fn read_tree(&mut self) -> crate::error::Result<Tree> {
        self.daemon.tree(self.g, Duration::ZERO).await
    }
}

/// The phone's answer `hit` to a hit test at `point`, or, on the home screen, what the element tree has there when that
/// answer isn't at the point. iOS names the icon next to the one asked about for most of the home screen's icons, the
/// same one every time (14 of 20 on iPhone16,2, iOS 27.3; 15 of 19 on a virtual iPhone17,3, iOS 27.3.1), while in
/// Settings all 22 elements asked about were right.
///
/// Only on the home screen: in an app, the frame of an element another process draws may be relative to its host, so
/// one that doesn't hold the point proves nothing. Also returns whether "nothing there" comes from a tree that can't
/// prove it.
pub(super) async fn hit_or_home_tree<Ops: HomeTreeOps>(
    hit: Option<crate::protocol::HitElementData>,
    point: (f64, f64),
    mut ops: Ops,
) -> crate::error::Result<(Option<crate::protocol::HitElementData>, bool)> {
    let Some(wrong) = hit.as_ref().filter(|h| !holds_point(h, point)) else { return Ok((hit, false)) };
    if !ops.home_in_front().await {
        return Ok((hit, false));
    }
    tracing::debug!(
        "the phone names {:?} at {point:?}, which isn't there: reading the home screen",
        wrong.element.kind
    );
    let tree = ops.read_tree().await?;
    let found = wda_element_at(&tree, point.0, point.1).map(hit_from_ui);
    let unverified = found.is_none() && (tree.incomplete || tree.elements.is_empty());
    Ok((found, unverified))
}

/// Converts a raw native [`ictl_ax::Element`] returned by Type-6 `HIT_TEST` into structured [`crate::protocol::HitElementData`].
pub(super) fn hit_from_ax(e: &ictl_ax::Element) -> crate::protocol::HitElementData {
    let kind = ictl_ax::node::kind(e).to_owned();
    let label = clean_ax_text(&e.label);
    let raw_id = clean_ax_text(&e.identifier);
    let name = if raw_id.is_empty() { label.clone() } else { raw_id };
    let raw_value = clean_ax_text(&e.value);
    let value = if raw_value.is_empty() { clean_ax_text(&e.placeholder) } else { raw_value };
    let (x, y, width, height) = e.frame.and_then(finite_whole_frame).unwrap_or((0.0, 0.0, 0.0, 0.0));
    let shown_label = [&label, &name, &value].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
    crate::protocol::HitElementData {
        element: ElementData { kind, label: shown_label.chars().take(200).collect(), x, y, width, height },
        name,
        value,
        pid: e.object.map(|o| o.pid),
        object_id: e.object.map(|o| o.id),
        traits: Some(e.traits),
        enabled: Some(e.enabled),
    }
}

/// Converts a WDA [`elements::Element`] hit into structured [`crate::protocol::HitElementData`].
pub(super) fn hit_from_ui(e: &elements::Element) -> crate::protocol::HitElementData {
    crate::protocol::HitElementData {
        element: element_data(e),
        name: e.name.clone(),
        value: e.value.clone(),
        pid: None,
        object_id: None,
        traits: None,
        enabled: None,
    }
}

/// Converts a matched [`elements::Element`] for [`Daemon::query_element`] into structured
/// [`crate::protocol::HitElementData`].
///
/// Unlike [`element_data`], preserves full text (no 200-char truncation) so `read_field` can enforce its exact
/// `BATCH_MAX_VAR_CHARS` boundary instead of silently truncating long values, and unconditionally clears `value`
/// (and never falls back to `value` for `label`) when `kind` is `SecureTextField`.
pub(super) fn query_hit_from_ui(e: &elements::Element) -> crate::protocol::HitElementData {
    let is_secret = e.kind.eq_ignore_ascii_case("SecureTextField");
    let shown_label = if is_secret {
        [&e.label, &e.name].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default()
    } else {
        [&e.label, &e.name, &e.value].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default()
    };
    let (w, h) = (e.size.0 as f64, e.size.1 as f64);
    crate::protocol::HitElementData {
        element: ElementData {
            kind: e.kind.clone(),
            label: shown_label,
            x: e.center.0 as f64 - w / 2.0,
            y: e.center.1 as f64 - h / 2.0,
            width: w,
            height: h,
        },
        name: e.name.clone(),
        value: if is_secret { String::new() } else { e.value.clone() },
        pid: None,
        object_id: None,
        traits: None,
        enabled: None,
    }
}

/// Reason a zero-match [`Daemon::query_element`] cannot prove the target is absent on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AbsenceUnverified {
    IncompleteOrEmpty,
    ScopeUnsure,
}

/// Formats a concise one-line summary for [`Daemon::query_element`].
pub(super) fn format_query_element(
    desc: &str,
    index: usize,
    hit: Option<&crate::protocol::HitElementData>,
    absence_reason: Option<AbsenceUnverified>,
) -> String {
    let Some(h) = hit else {
        let base = if index > 0 {
            let ord = index + 1;
            ictl_l10n::trf!("未找到匹配 {desc} 的第 {ord} 个元素", "No element #{ord} matching {desc}")
        } else {
            ictl_l10n::trf!("未找到匹配 {desc} 的元素", "No element matching {desc}")
        };
        return match absence_reason {
            None => base,
            Some(AbsenceUnverified::ScopeUnsure) => format!(
                "{base}{}",
                ictl_l10n::tr!("（作用域不明确，无法确认不存在）", " (ambiguous container scope; absence unverified)")
            ),
            Some(AbsenceUnverified::IncompleteOrEmpty) => format!(
                "{base}{}",
                ictl_l10n::tr!(
                    "（界面未读全或为空，无法确认不存在）",
                    " (screen tree incomplete or empty; absence unverified)"
                )
            ),
        };
    };
    let el = &h.element;
    let mut parts = vec![el.kind.clone()];
    if !el.label.is_empty() {
        parts.push(format!("\"{}\"", clip_ellipsis(&el.label, 80, 60)));
    }
    if !h.name.is_empty() && !same_as_shown(&h.name, &el.label) {
        parts.push(format!("id=\"{}\"", clip_ellipsis(&h.name, 48, 40)));
    }
    if !h.value.is_empty() && !same_as_shown(&h.value, &el.label) && h.value != h.name {
        parts.push(format!("value=\"{}\"", clip_ellipsis(&h.value, 60, 60)));
    }
    let cx = (el.x + el.width / 2.0).round() as i64;
    let cy = (el.y + el.height / 2.0).round() as i64;
    let w = el.width.round() as i64;
    let height = el.height.round() as i64;
    parts.push(format!("@({cx},{cy}) {w}x{height}"));
    parts.join(" ")
}

fn clip_ellipsis(s: &str, max: usize, keep: usize) -> String {
    if s.chars().count() <= max { s.to_owned() } else { format!("{}…", s.chars().take(keep).collect::<String>()) }
}

/// Whether `full` represents the same text as `shown` (which may have been capped at 200 chars in `ElementData.label`).
fn same_as_shown(full: &str, shown: &str) -> bool {
    full == shown || (shown.chars().count() == 200 && full.starts_with(shown))
}

/// Formats a human-readable one-line summary for [`Daemon::element_at`], matching `Element::describe`'s
/// `@(cx,cy) wxh` center-point convention.
pub(super) fn format_element_at(x: f64, y: f64, hit: Option<&crate::protocol::HitElementData>) -> String {
    let Some(h) = hit else {
        return ictl_l10n::trf!("({}, {}) 处没有找到元素", "No element found at ({}, {})", fmt_g(x), fmt_g(y));
    };
    let el = &h.element;
    let mut parts = vec![el.kind.clone()];
    if !el.label.is_empty() {
        parts.push(format!("\"{}\"", clip_ellipsis(&el.label, 80, 60)));
    }
    if !h.name.is_empty() && !same_as_shown(&h.name, &el.label) {
        parts.push(format!("id=\"{}\"", clip_ellipsis(&h.name, 48, 40)));
    }
    if !h.value.is_empty() && !same_as_shown(&h.value, &el.label) && h.value != h.name {
        parts.push(format!("value=\"{}\"", clip_ellipsis(&h.value, 60, 60)));
    }
    let cx = (el.x + el.width / 2.0).round() as i64;
    let cy = (el.y + el.height / 2.0).round() as i64;
    let w = el.width.round() as i64;
    let height = el.height.round() as i64;
    parts.push(format!("@({cx},{cy}) {w}x{height}"));
    if let Some(pid) = h.pid {
        parts.push(format!("pid={pid}"));
    }
    parts.join(" ")
}

#[cfg(test)]
mod element_at_tests {
    use super::*;

    #[test]
    fn hit_from_ax_and_formatting_preserve_metadata_and_empty_case() {
        let ax_el = ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 88, id: 1234, is_app: false }),
            xc_type: 9, // Button
            label: "Wi-Fi".into(),
            identifier: "WIFI_ROW".into(),
            value: "Home".into(),
            frame: Some((16.0, 120.0, 358.0, 44.0)),
            traits: ictl_ax::tree::trait_bit::BUTTON,
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let hit = hit_from_ax(&ax_el);
        assert_eq!(hit.element.kind, "Button");
        assert_eq!(hit.element.label, "Wi-Fi");
        assert_eq!((hit.element.x, hit.element.y, hit.element.width, hit.element.height), (16.0, 120.0, 358.0, 44.0));
        assert_eq!(hit.name, "WIFI_ROW");
        assert_eq!(hit.value, "Home");
        assert_eq!(hit.pid, Some(88));
        assert_eq!(hit.object_id, Some(1234));
        assert_eq!(hit.traits, Some(ictl_ax::tree::trait_bit::BUTTON));
        assert_eq!(hit.enabled, Some(true));

        let line = format_element_at(100.0, 140.0, Some(&hit));
        assert_eq!(line, "Button \"Wi-Fi\" id=\"WIFI_ROW\" value=\"Home\" @(195,142) 358x44 pid=88");

        let empty = format_element_at(10.0, 20.0, None);
        assert!(empty.contains("10") && empty.contains("20"), "{empty}");
    }

    #[test]
    fn hit_from_ax_sanitizes_frames_control_chars_whitespace_and_long_text() {
        // Non-finite frame falls back to finite 0s so IPC JSON never emits null for f64;
        // control chars are stripped and whitespace-only identifier/value fall back to label/placeholder.
        let dirty = ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 12, id: 9, is_app: false }),
            xc_type: 49, // TextField
            label: " \x1b[31mSearch\r\0 ".into(),
            identifier: "   \t ".into(),
            value: " \r ".into(),
            placeholder: "Type here\x07".into(),
            frame: Some((f64::NAN, 10.0, 100.0, 40.0)),
            traits: ictl_ax::tree::trait_bit::TEXT_FIELD,
            enabled: true,
            ..Default::default()
        };
        let hit = hit_from_ax(&dirty);
        assert_eq!(hit.element.label, "[31mSearch");
        assert_eq!(hit.name, "[31mSearch");
        assert_eq!(hit.value, "Type here");
        assert_eq!((hit.element.x, hit.element.y, hit.element.width, hit.element.height), (0.0, 0.0, 0.0, 0.0));
        // Must survive full JSON round-trip via Data::Element without non-finite errors.
        let wire = serde_json::to_string(&crate::protocol::Data::Element {
            element: Some(Box::new(hit)),
            absence_unverified: false,
        })
        .unwrap();
        assert!(serde_json::from_str::<crate::protocol::Data>(&wire).is_ok());

        // Subpixel frames round to whole points, and a >200-char label echoed into name/value is not duplicated 3x.
        let long = "a".repeat(220);
        let long_el = ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 45, id: 1, is_app: false }),
            xc_type: 48, // StaticText
            label: long.clone(),
            value: long,
            frame: Some((41.666666666666664, 614.3333333333334, 345.6666666666667, 107.33333333333333)),
            enabled: true,
            ..Default::default()
        };
        let long_hit = hit_from_ax(&long_el);
        assert_eq!(
            (long_hit.element.x, long_hit.element.y, long_hit.element.width, long_hit.element.height),
            (42.0, 614.0, 346.0, 107.0)
        );
        let line = format_element_at(215.0, 668.0, Some(&long_hit));
        assert!(!line.contains(" id=\""), "duplicate long id must be suppressed: {line}");
        assert!(!line.contains(" value=\""), "duplicate long value must be suppressed: {line}");
        assert!(line.contains("@(215,668) 346x107 pid=45"), "{line}");
    }

    #[test]
    fn wda_element_at_falls_back_to_large_visible_element_when_no_smaller_child_matches() {
        let screen = ictl_device::ScreenSize { width: 400.0, height: 800.0 };
        let tree = elements::parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="400" height="800">
                <XCUIElementTypeTextView type="XCUIElementTypeTextView" label="Editor" value="Notes body" x="0" y="100" width="400" height="600"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Done" x="320" y="60" width="60" height="30"/>
                <XCUIElementTypeButton type="XCUIElementTypeButton" label="Find" x="50" y="480" width="200" height="80"/>
                <XCUIElementTypeKeyboard type="XCUIElementTypeKeyboard" x="0" y="530" width="400" height="270"/>
            </XCUIElementTypeApplication>"#,
            screen,
        );
        assert_eq!(wda_element_at(&tree, 350.0, 75.0).map(|e| e.label.as_str()), Some("Done"));
        // TextView covers 75% of screen area (> elements_at's 35% cap), so wda_element_at falls back to it.
        assert!(elements::element_at(&tree, 200.0, 400.0).is_none());
        assert_eq!(wda_element_at(&tree, 200.0, 400.0).map(|e| e.label.as_str()), Some("Editor"));
        assert!(wda_element_at(&tree, 50.0, 20.0).is_none());
        // The keyboard (unlabeled, so no hit itself) covers the lower part of Find: the open part of the button is
        // still the button, and the point under the keyboard is nothing at all, not the button's uncovered centre
        assert_eq!(wda_element_at(&tree, 150.0, 500.0).map(|e| e.label.as_str()), Some("Find"));
        assert!(elements::elements_at(&tree, 150.0, 550.0).is_empty());
        assert!(wda_element_at(&tree, 150.0, 550.0).is_none());
    }

    /// A home screen with the icons of the iPhone17,3 row the phone mixed up, and what was asked of it
    struct FakeHome<'a> {
        front: bool,
        tree: crate::error::Result<Tree>,
        asked: &'a mut Vec<&'static str>,
    }

    impl HomeTreeOps for FakeHome<'_> {
        async fn home_in_front(&mut self) -> bool {
            self.asked.push("front");
            self.front
        }

        async fn read_tree(&mut self) -> crate::error::Result<Tree> {
            self.asked.push("tree");
            std::mem::replace(&mut self.tree, Err("read twice".into()))
        }
    }

    fn home_row() -> Tree {
        elements::parse_tree(
            r#"<XCUIElementTypeApplication type="XCUIElementTypeApplication" x="0" y="0" width="393" height="852">
                <XCUIElementTypeIcon type="XCUIElementTypeIcon" label="FaceTime" x="23" y="276" width="74" height="91"/>
                <XCUIElementTypeIcon type="XCUIElementTypeIcon" label="Calendar" x="115" y="276" width="72" height="91"/>
            </XCUIElementTypeApplication>"#,
            ictl_device::ScreenSize { width: 393.0, height: 852.0 },
        )
    }

    fn icon(label: &str, frame: Option<(f64, f64, f64, f64)>) -> Option<crate::protocol::HitElementData> {
        Some(hit_from_ax(&ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 36, id: 7, is_app: false }),
            label: label.into(),
            frame,
            ..Default::default()
        }))
    }

    const FACETIME: (f64, f64) = (60.0, 321.0);
    const CALENDAR_FRAME: (f64, f64, f64, f64) = (115.0, 275.5, 72.0, 91.0);

    #[tokio::test]
    async fn a_neighbour_named_on_the_home_screen_is_replaced_by_the_icon_at_the_point() {
        for frame in [Some(CALENDAR_FRAME), None] {
            let mut asked = Vec::new();
            let ops = FakeHome { front: true, tree: Ok(home_row()), asked: &mut asked };
            let (hit, unverified) = hit_or_home_tree(icon("Calendar", frame), FACETIME, ops).await.unwrap();
            assert_eq!(hit.map(|h| h.element.label).as_deref(), Some("FaceTime"));
            assert!(!unverified);
            assert_eq!(asked, ["front", "tree"]);
        }
    }

    #[tokio::test]
    async fn an_answer_at_the_point_or_none_costs_no_more_requests() {
        // the second point is inside only by the 1 pt that rounding the frame can take off
        for (hit, point) in [
            (icon("Calendar", Some(CALENDAR_FRAME)), (151.0, 321.0)),
            (icon("Calendar", Some(CALENDAR_FRAME)), (187.6, 321.0)),
            (None, FACETIME),
        ] {
            let mut asked = Vec::new();
            let ops = FakeHome { front: true, tree: Ok(home_row()), asked: &mut asked };
            assert_eq!(hit_or_home_tree(hit.clone(), point, ops).await.unwrap(), (hit, false));
            assert!(asked.is_empty(), "{asked:?}");
        }
    }

    #[tokio::test]
    async fn in_an_app_a_frame_away_from_the_point_is_kept() {
        let mut asked = Vec::new();
        let hit = icon("Send", Some((0.0, 10.0, 80.0, 44.0)));
        let ops = FakeHome { front: false, tree: Ok(home_row()), asked: &mut asked };
        assert_eq!(hit_or_home_tree(hit.clone(), (200.0, 600.0), ops).await.unwrap(), (hit, false));
        assert_eq!(asked, ["front"]);
    }

    #[tokio::test]
    async fn a_wrong_answer_is_not_given_when_the_home_screen_shows_nothing_there_or_cannot_be_read() {
        // the gap between the two icons
        let gap = (106.0, 321.0);
        let mut cut_short = home_row();
        cut_short.incomplete = true;
        for (tree, unverified) in [(home_row(), false), (cut_short, true), (Tree::default(), true)] {
            let mut asked = Vec::new();
            let ops = FakeHome { front: true, tree: Ok(tree), asked: &mut asked };
            let got = hit_or_home_tree(icon("Calendar", Some(CALENDAR_FRAME)), gap, ops).await.unwrap();
            assert_eq!(got, (None, unverified));
        }
        let mut asked = Vec::new();
        let ops = FakeHome { front: true, tree: Err("no answer".into()), asked: &mut asked };
        assert!(hit_or_home_tree(icon("Calendar", Some(CALENDAR_FRAME)), gap, ops).await.is_err());
    }

    #[tokio::test]
    async fn element_at_rpc_rejects_non_finite_coordinates_and_does_not_clear_takeover_recheck() {
        assert!(
            !ictl_tasks::observes(&crate::protocol::Request::ElementAt { x: 10.0, y: 20.0 }),
            "single-point ElementAt must not clear TaskState::recheck after a human takeover"
        );
        let d = crate::core::tests::test_daemon("element-at-nan");
        for (x, y) in [(f64::NAN, 10.0), (10.0, f64::INFINITY), (f64::NEG_INFINITY, 0.0)] {
            let resp = d
                .handle(crate::protocol::Request::ElementAt { x, y }, Instant::now(), crate::core::CallCtx::default())
                .await;
            assert!(matches!(resp, Response::Error { .. }), "non-finite ({x}, {y}) must be rejected: {resp:?}");
        }
        // Unavailable device route returns a clean error rather than panicking or fabricating an empty hit.
        let unavailable = d
            .handle(
                crate::protocol::Request::ElementAt { x: 100.0, y: 200.0 },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        assert!(matches!(unavailable, Response::Error { .. }), "unavailable route must error: {unavailable:?}");
    }
}

/// An element as data: the text it shows (its label, else its name, else its value) and its box
pub(super) fn element_data(e: &elements::Element) -> ElementData {
    let text = [&e.label, &e.name, &e.value].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
    let (w, h) = (e.size.0 as f64, e.size.1 as f64);
    ElementData {
        kind: e.kind.clone(),
        label: text.chars().take(200).collect(),
        x: e.center.0 as f64 - w / 2.0,
        y: e.center.1 as f64 - h / 2.0,
        width: w,
        height: h,
    }
}

pub(super) fn alert_msg(text: &str) -> String {
    ictl_l10n::trf!(
        "\n注意:{},点击、滑动都会落在弹窗上;{TAP_ALERT}",
        "\nNote: {}, taps and swipes land on the alert; {TAP_ALERT_EN}",
        blocking(text)
    )
}

pub(super) const TAP_ALERT: &str = "先用 iphone_tap_element 点弹窗上的按钮";

pub(super) const TAP_ALERT_EN: &str = "first tap a button on the alert with iphone_tap_element";

/// 「屏幕上有系统弹窗「…」挡着」（客户端据 [`crate::protocol::Outcome::alert_reported`] 判断）
pub(super) fn blocking(text: &str) -> String {
    ictl_l10n::trf!("屏幕上有系统弹窗「{text}」挡着", "a system alert is on screen: “{text}”")
}

/// Human-readable note when a native accessibility walk (or truncated tree) stopped before the end.
pub(super) fn incomplete_note(tree: &Tree) -> Option<String> {
    if !tree.incomplete && tree.incomplete_reason.is_none() {
        return None;
    }
    Some(
        match tree.incomplete_reason {
            Some(elements::IncompleteReason::ElementLimit) => ictl_l10n::tr!(
                "注意：本次读界面触及元素数上限，后面的元素未读全；没找到目标时请截图确认",
                "Note: this screen read hit the element limit, so later elements may be missing; take a screenshot if the target is absent"
            ),
            Some(elements::IncompleteReason::Timeout) => ictl_l10n::tr!(
                "注意：本次读界面超时，只读出了一部分元素；没找到目标时请截图确认",
                "Note: this screen read timed out, so only part of the tree was read; take a screenshot if the target is absent"
            ),
            Some(elements::IncompleteReason::DepthLimit) => ictl_l10n::tr!(
                "注意：界面层级过深，深层元素未读全；没找到目标时请截图确认",
                "Note: the view hierarchy exceeded the depth limit, so nested elements may be missing; take a screenshot if the target is absent"
            ),
            Some(elements::IncompleteReason::Unreadable) => ictl_l10n::tr!(
                "注意：部分界面元素未能读出，元素树可能不完整；没找到目标时请截图确认",
                "Note: some elements could not be read, so the tree may be incomplete; take a screenshot if the target is absent"
            ),
            Some(elements::IncompleteReason::OverlaysIncomplete) => ictl_l10n::tr!(
                "注意：系统浮层（弹窗/横幅）未读全；如界面被弹窗挡住，请截图确认",
                "Note: system overlays (alerts/banners) could not be read in full; take a screenshot if a dialog may be covering the screen"
            ),
            None => ictl_l10n::tr!(
                "注意：本次界面未读全，部分元素可能遗漏；没找到目标时请截图确认",
                "Note: this screen read was incomplete, so some elements may be missing; take a screenshot if the target is absent"
            ),
        }
        .to_owned(),
    )
}

/// Bilingual hint appended to `list_elements` when the complete, unfiltered accessibility tree is sparse.
pub(super) fn sparse_tree_note() -> String {
    ictl_l10n::tr!(
        "\n提示：当前界面无障碍元素极少（可能是游戏、地图或自绘画面），请改用 iphone_screenshot（可开启 grid=true）查看画面并按坐标操作，无需重复轮询 iphone_list_elements / iphone_wait_for",
        "\nNote: this screen exposes very few accessibility elements (likely a game, map, or custom-drawn canvas); use iphone_screenshot (optionally with grid=true) to inspect the screen and tap by coordinates instead of polling iphone_list_elements / iphone_wait_for"
    )
    .to_owned()
}

/// 树里有弹窗就返回提醒
pub(super) fn alert_note(tree: &Tree) -> String {
    match tree.alert() {
        Some(a) => {
            let title = [&a.label, &a.name].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
            ictl_l10n::trf!(
                "\n注意:屏幕上有弹窗「{title}」,先点弹窗上的按钮(见元素列表或截图)",
                "\nNote: an alert “{title}” is on screen; tap a button on it first (see the element list or the screenshot)"
            )
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod shutdown_settle_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Fake WDA transport for `poll_stable`: a minimal session and a screen tree whose button's label changes on every
    /// read (so the screen never settles) or stays the same (so it settles on the second read). `sleep` in the poll
    /// loop is real, so a run that is not cut short would sleep ~30 ms per round.
    struct MovingWda {
        reads: AtomicUsize,
        changing: AtomicBool,
        tree: Mutex<String>,
        calls: Mutex<VecDeque<String>>,
    }

    impl MovingWda {
        fn new(changing: bool) -> Self {
            Self {
                reads: AtomicUsize::new(0),
                changing: AtomicBool::new(changing),
                tree: Mutex::new(String::new()),
                calls: Mutex::new(VecDeque::new()),
            }
        }
    }

    impl ictl_wda::http::Transport for &MovingWda {
        async fn send(
            &self,
            _method: &str,
            path: &str,
            _body: Option<Vec<u8>>,
            _timeout: Duration,
        ) -> std::io::Result<(u16, Vec<u8>)> {
            self.calls.lock().unwrap().push_back(path.to_owned());
            let body = if path == "/session" {
                r#"{"sessionId":"s1","value":{"sessionId":"s1"}}"#.to_owned()
            } else if path.ends_with("/appium/settings") {
                r#"{"value":{"waitForIdleTimeout":10,"animationCoolOffTimeout":2}}"#.to_owned()
            } else if path == "/wda/screen" {
                r#"{"value":{"screenSize":{"width":390,"height":844}}}"#.to_owned()
            } else if path.ends_with("/orientation") {
                r#"{"value":"PORTRAIT"}"#.to_owned()
            } else if path.starts_with("/source") {
                // a fresh label per read keeps `close_to` false, so the poll keeps going until its `max`
                let n = self.reads.fetch_add(1, Ordering::SeqCst);
                let suffix = if self.changing.load(Ordering::SeqCst) { format!(" {n}") } else { String::new() };
                // 12+ elements: fewer than `VISUAL_SETTLE_BELOW` would take the picture-based path instead
                let buttons: String = (0..14)
                    .map(|i| {
                        format!(
                            r#"<Button label="Button {i}{suffix}" x="10" y="{}" width="80" height="40"/>"#,
                            10 + i * 50
                        )
                    })
                    .collect();
                let mut xml = self.tree.lock().unwrap();
                *xml = format!(r#"<Application x="0" y="0" width="390" height="844">{buttons}</Application>"#);
                serde_json::json!({"value": *xml}).to_string()
            } else {
                r#"{"value":null}"#.to_owned()
            };
            Ok((200, body.into_bytes()))
        }
    }

    #[tokio::test]
    async fn poll_stable_returns_within_100ms_once_may_continue_says_stop() {
        let ms = Duration::from_millis;
        let phone = MovingWda::new(true);
        let mut w = WdaClient::new(&phone);
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        let mut go = || !stop.load(Ordering::SeqCst);
        let fut = poll_stable(&mut w, t0, Duration::from_secs(3), None, &mut go);
        tokio::pin!(fut);
        // the first read has happened: now shutdown arrives
        tokio::select! {
            r = &mut fut => { let _ = r; panic!("settle must not have finished before it was asked to stop"); }
            () = async {
                while phone.reads.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(ms(2)).await;
                }
            } => {}
        }
        let asked = Instant::now();
        stop.store(true, Ordering::SeqCst);
        let Polled::Done { msg, settled, .. } = fut.await.unwrap() else { panic!("expected Done") };
        assert!(asked.elapsed() < ms(100), "poll_stable must stop within 100 ms, took {:?}", asked.elapsed());
        assert!(!settled, "cut short is not settled");
        assert!(msg.contains("not settled") || msg.contains("还没稳定"), "{msg}");
        let reads = phone.reads.load(Ordering::SeqCst);
        assert!(reads >= 2, "it had already read the screen more than once: {reads}");
        assert!(t0.elapsed() < ms(1500), "must be far below the 3 s max: {:?}", t0.elapsed());
    }

    #[tokio::test]
    async fn poll_stable_waits_out_max_when_may_continue_always_says_yes() {
        // unchanged behaviour for callers that never stop: a moving screen runs until `max`
        let phone = MovingWda::new(true);
        let mut w = WdaClient::new(&phone);
        let t0 = Instant::now();
        let r = poll_stable(&mut w, t0, Duration::from_millis(200), None, &mut || true).await.unwrap();
        let Polled::Done { msg, settled, .. } = r else { panic!("expected Done") };
        assert!(!settled);
        assert!(t0.elapsed() >= Duration::from_millis(200), "{:?}", t0.elapsed());
        assert!(msg.contains("kept changing") || msg.contains("一直在变"), "{msg}");
    }

    #[tokio::test]
    async fn may_continue_stops_being_true_once_the_daemon_shutdown_token_is_cancelled() {
        let d = crate::core::tests::test_daemon("may-continue-shutdown");
        assert!(!d.shutting_down(), "not shutting down before SIGTERM");
        d.bg.cancel();
        assert!(d.shutting_down(), "bg.cancel() (serve() right after SIGTERM) makes may_continue stop waits at once");
    }

    #[tokio::test]
    async fn settle_native_sparse_skips_change_note_png_when_cut_short() {
        let d = crate::core::tests::test_daemon("settle-native-sparse-shutdown");
        let app_el = ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 42, id: 1, is_app: true }),
            label: "Game".into(),
            xc_type: 2,
            frame: Some((0.0, 0.0, 390.0, 844.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let btn_el = ictl_ax::Element {
            object: Some(ictl_ax::ObjectRef { pid: 42, id: 2, is_app: false }),
            parent: Some(0),
            label: "Play".into(),
            xc_type: 9,
            frame: Some((100.0, 400.0, 190.0, 44.0)),
            enabled: true,
            visible: true,
            ..Default::default()
        };
        let seed = ictl_device::ax::AxScreen {
            app: vec![app_el, btn_el],
            app_complete: true,
            app_cutoff: None,
            overlays: Vec::new(),
            overlays_complete: true,
            overlays_cutoff: None,
            app_pid: 42,
            springboard_front: false,
            at: Instant::now(),
        };

        let mut g = d.inner.lock().await;
        g.conn.info = Some(ictl_device::DeviceInfo {
            udid: "TEST-NATIVE-SPARSE-SHUTDOWN".into(),
            name: "iPhone".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.3".into(),
        });
        g.cache.sparse_pid = Some((Instant::now(), 42));
        g.cache.before_action = Some(Seen { at: Some(Instant::now()), tree: None, thumb: Some(vec![7u8; 64]) });
        g.cache.seen.thumb = None;

        // First two checks inside `native_settle` return true so `is_known_sparse` returns `msg == ""` and enters
        // `settle_native`'s `if msg.is_empty()` branch; then shutdown arrives before `settle_visually` grabs a frame.
        let checks = AtomicUsize::new(0);
        let mut go = || checks.fetch_add(1, Ordering::SeqCst) < 2;
        let msg =
            d.settle_native(&mut g, Instant::now(), Duration::from_secs(3), Some(seed), false, &mut go).await.unwrap();
        assert!(msg.contains("not settled") || msg.contains("还没稳定"), "expected cut-short message, got {msg:?}");
        assert_eq!(
            d.test_capture_thumb_calls.load(Ordering::SeqCst),
            0,
            "cut-short sparse settle_native must skip change_note and never capture a full PNG"
        );
        assert!(
            g.cache.before_action.is_some(),
            "change_note must not be invoked once settle_visually returned due to !may_continue()"
        );
        drop(g);

        // `Daemon::native_settle` itself wires `DaemonNativeSettleOps::sleep` to `sleep_until_shutdown`:
        // cancelling `bg` mid-`react_wait` (300 ms) wakes immediately with 0 AX calls and an empty tree.
        let shutdown = d.bg.token();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            shutdown.cancel();
        });
        let mut g = d.inner.lock().await;
        g.cache.sparse_pid = None;
        g.cache.acted_at = Some(Instant::now());
        let t0 = Instant::now();
        let (cut_msg, settled, tree) =
            d.native_settle(&mut g, Duration::from_secs(3), None, &mut || !d.shutting_down()).await.unwrap();
        drop(g);
        stopper.await.unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(150),
            "Daemon::native_settle react_wait must wake promptly on bg.cancel(), took {:?}",
            t0.elapsed()
        );
        assert!(!settled);
        assert!(cut_msg.contains("not settled") || cut_msg.contains("还没稳定"), "{cut_msg:?}");
        assert!(tree.elements.is_empty());
    }
}
