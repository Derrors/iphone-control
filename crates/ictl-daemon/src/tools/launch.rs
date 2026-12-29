//! Apps: listing, resolving a name to a bundle ID, launching, quitting, opening links

use super::native::{AlertProbe, LaunchOutcome};
use super::*;

const SPRINGBOARD: &str = "com.apple.springboard";

/// Alert-reporting and switch-confirmation flags attached to `Request::LaunchApp` / `Request::OpenUrl` `Outcome`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LaunchFlags {
    pub(crate) alert_reported: bool,
    pub(crate) alert_checked: bool,
    pub(crate) app_switch_unconfirmed: bool,
    pub(crate) foreground_app: Option<String>,
}

impl LaunchFlags {
    fn from_outcome(outcome: &LaunchOutcome, destination: &str) -> Self {
        let alert_reported = matches!(outcome.launch, Launch::Blocked(_));
        let confirmed = matches!(outcome.launch, Launch::Foreground);
        let destination = destination.trim();
        let foreground_app = (confirmed && !destination.is_empty()).then(|| destination.to_owned());
        Self {
            alert_reported,
            alert_checked: !alert_reported && outcome.alert_checked,
            app_switch_unconfirmed: foreground_app.is_none(),
            foreground_app,
        }
    }
}

/// Injectable operations for [`run_launch_app`] so production code and unit tests share one state machine.
pub(super) trait LaunchOps {
    fn frontmost(&mut self) -> impl std::future::Future<Output = Option<String>>;
    fn alert(&mut self) -> impl std::future::Future<Output = crate::error::Result<AlertProbe>>;
    fn launch(&mut self) -> impl std::future::Future<Output = crate::error::Result<LaunchOutcome>>;
}

/// Runs `launch` unless `bundle_id` is already in the foreground (never for SpringBoard, and never for `open_url`).
/// Returns `(outcome, already_foreground)`. When short-circuiting, only succeeds when the blocking alert check returns
/// `Ok(AlertProbe { alert: None, .. })` (marking `alert_checked` only when the alert probe was complete); alert query
/// errors fall through to `launch` rather than reporting unverified success.
pub(super) async fn run_launch_app<Ops: LaunchOps>(
    bundle_id: &str,
    ops: &mut Ops,
) -> crate::error::Result<(LaunchOutcome, bool)> {
    if !bundle_id.eq_ignore_ascii_case(SPRINGBOARD)
        && ops.frontmost().await.is_some_and(|front| front.eq_ignore_ascii_case(bundle_id))
    {
        match ops.alert().await {
            Ok(AlertProbe { alert: Some(text), .. }) => {
                return Ok((LaunchOutcome { launch: Launch::Blocked(text), alert_checked: false }, true));
            }
            Ok(AlertProbe { alert: None, complete }) => {
                return Ok((LaunchOutcome { launch: Launch::Foreground, alert_checked: complete }, true));
            }
            Err(e) => {
                tracing::debug!("launch short-circuit alert check failed for {bundle_id}: {e}; launching normally");
            }
        }
    }
    Ok((ops.launch().await?, false))
}

struct WdaLaunchOps<'a> {
    client: &'a mut WdaClient<DeviceTransport>,
    bundle_id: &'a str,
}

impl LaunchOps for WdaLaunchOps<'_> {
    async fn frontmost(&mut self) -> Option<String> {
        self.client.active_app().await.ok().filter(|s| !s.is_empty())
    }

    async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
        Ok(AlertProbe { alert: self.client.alert_text().await?, complete: true })
    }

    async fn launch(&mut self) -> crate::error::Result<LaunchOutcome> {
        // WDA `launch_app` does not check for system alerts after reaching foreground; never mark `alert_checked`.
        Ok(LaunchOutcome { launch: Box::pin(self.client.launch_app(self.bundle_id)).await?, alert_checked: false })
    }
}

struct NativeLaunchOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    bundle_id: &'a str,
}

impl LaunchOps for NativeLaunchOps<'_> {
    async fn frontmost(&mut self) -> Option<String> {
        Box::pin(self.daemon.native_foreground(self.g)).await.ok()
    }

    async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
        let r = Box::pin(self.daemon.native_alert_report(self.g)).await?;
        Ok(AlertProbe { alert: r.alert, complete: r.complete })
    }

    async fn launch(&mut self) -> crate::error::Result<LaunchOutcome> {
        Box::pin(self.daemon.native_launch(self.g, self.bundle_id, None)).await
    }
}

impl Daemon {
    pub(crate) async fn list_apps(&self, g: &mut Inner, include_system: bool) -> crate::error::Result<Arc<[AppInfo]>> {
        let device = g.conn.device().cloned();
        g.dev
            .ensure_apps_arc(include_system, async |sys| {
                let device = device.ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
                Ok(device.list_apps(sys).await?)
            })
            .await
    }

    pub(crate) async fn resolve_app(&self, g: &mut Inner, app: &str) -> crate::error::Result<String> {
        let device = g.conn.device().cloned();
        resolve_app_with(&mut g.dev, app, std::time::Instant::now, |sys| {
            let device = device.clone();
            async move {
                let device = device.ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
                Ok(device.list_apps(sys).await?)
            }
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn resolve_cached(&self, g: &mut Inner, app: &str) -> crate::error::Result<Option<String>> {
        let device = g.conn.device().cloned();
        resolve_cached_with(&mut g.dev, app, |sys| {
            let device = device.clone();
            async move {
                let device = device.ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
                Ok(device.list_apps(sys).await?)
            }
        })
        .await
    }

    pub(crate) async fn launch_app(&self, g: &mut Inner, app: &str) -> crate::error::Result<(String, LaunchFlags)> {
        let bid = self.resolve_app(g, app).await.map_err(Error::preflight)?;
        self.ensure_unlocked(g).await.map_err(Error::preflight)?;
        let (outcome, already_foreground) = match self.route(g) {
            Route::Wda { client: w, .. } => {
                let mut ops = WdaLaunchOps { client: w, bundle_id: &bid };
                run_launch_app(&bid, &mut ops).await?
            }
            Route::Native => {
                let mut ops = NativeLaunchOps { daemon: self, g, bundle_id: &bid };
                run_launch_app(&bid, &mut ops).await?
            }
            Route::Hid | Route::Unavailable => return Err(Error::preflight(wda_unavailable(g))),
        };
        let flags = LaunchFlags::from_outcome(&outcome, &bid);
        let text = match outcome.launch {
            Launch::Foreground if already_foreground => {
                ictl_l10n::trf!("已启动 {bid}（已在前台）", "Launched {bid} (already in foreground)")
            }
            Launch::Foreground => ictl_l10n::trf!("已启动 {bid}", "Launched {bid}"),
            Launch::Blocked(text) => {
                ictl_l10n::trf!(
                    "已启动 {bid},但{};{TAP_ALERT}",
                    "Launched {bid}, but {}; {TAP_ALERT_EN}",
                    blocking(&text)
                )
            }
            Launch::Slow => ictl_l10n::trf!(
                "已启动 {bid},但 8 秒内没到前台(可能启动慢),先截图确认",
                "Launched {bid}, but it didn't come to the foreground within 8 s (maybe slow to start); check with a screenshot"
            ),
        };
        Ok((text, flags))
    }

    /// Returns the answer and the bundle ID `app` stands for
    pub(crate) async fn terminate_app(&self, g: &mut Inner, app: &str) -> crate::error::Result<(String, String)> {
        let bid = self.resolve_app(g, app).await.map_err(Error::preflight)?;
        self.ensure_unlocked(g).await.map_err(Error::preflight)?;
        match self.route(g) {
            Route::Wda { client: w, .. } => w.terminate_app(&bid).await?,
            Route::Native => {
                if !Box::pin(self.native_terminate(g, &bid)).await? {
                    return Ok((ictl_l10n::trf!("{bid} 没在运行", "{bid} wasn't running"), bid));
                }
            }
            Route::Hid | Route::Unavailable => return Err(Error::preflight(wda_unavailable(g))),
        }
        Ok((ictl_l10n::trf!("已结束 {bid}", "Terminated {bid}"), bid))
    }

    /// The app that comes to the front once `quit`, which was there, has ended. For a moment after that the phone still
    /// names `quit`, or natively a process that is gone; `None` when nothing else shows up within [`HOME_SETTLE`]
    pub(crate) async fn foreground_after_quitting(&self, g: &mut Inner, quit: &str) -> Option<String> {
        let deadline = Instant::now() + HOME_SETTLE;
        loop {
            if let Ok(app) = self.foreground_app_now(g).await
                && !app.eq_ignore_ascii_case(quit)
            {
                return Some(app);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    pub(crate) async fn open_url(&self, g: &mut Inner, url: &str) -> crate::error::Result<(String, LaunchFlags)> {
        if let ictl_tasks::UrlSchemeClass::Blocked { scheme, malformed } = ictl_tasks::classify_url_scheme(url) {
            return Err(crate::error::Error::preflight(ictl_tasks::blocked_url_message(&scheme, malformed)));
        }
        self.ensure_unlocked(g).await.map_err(Error::preflight)?;
        let (outcome, app) = match self.route(g) {
            Route::Wda { client: w, .. } => {
                let (launch, app) = Box::pin(w.open_url(url)).await?;
                // WDA `open_url` does not check for system alerts after reaching foreground; never mark `alert_checked`.
                (LaunchOutcome { launch, alert_checked: false }, app)
            }
            Route::Native => {
                // the app the link is for, launched with it
                let bid = Box::pin(self.native_app_for_url(g, url)).await.map_err(Error::preflight)?;
                let outcome = Box::pin(self.native_launch(g, &bid, Some(url))).await?;
                let app = match outcome.launch {
                    Launch::Slow => Box::pin(self.native_foreground(g)).await.unwrap_or_default(),
                    _ => bid,
                };
                (outcome, app)
            }
            Route::Hid | Route::Unavailable => return Err(Error::preflight(wda_unavailable(g))),
        };
        let flags = LaunchFlags::from_outcome(&outcome, &app);
        let text = match outcome.launch {
            Launch::Foreground => ictl_l10n::trf!("已打开 {url}(前台 {app})", "Opened {url} (foreground {app})"),
            Launch::Blocked(text) => {
                ictl_l10n::trf!(
                    "已打开 {url},但{};{TAP_ALERT}",
                    "Opened {url}, but {}; {TAP_ALERT_EN}",
                    blocking(&text)
                )
            }
            Launch::Slow => ictl_l10n::trf!(
                "已打开 {url},但 8 秒内没有 App 到前台(前台还是 {app}),先截图确认",
                "Opened {url}, but no app came to the foreground within 8 s (still {app}); check with a screenshot"
            ),
        };
        Ok((text, flags))
    }
}

/// Resolves `app` against cached user + system app lists, populating any missing bucket via `fetch`.
async fn resolve_cached_with<F, Fut>(
    dev: &mut crate::core::PerDevice,
    app: &str,
    mut fetch: F,
) -> crate::error::Result<Option<String>>
where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = crate::error::Result<Vec<AppInfo>>>,
{
    // 先只查用户 App；列系统 App 要好几秒，只在找不到时才去取
    let user = dev.ensure_apps_arc(false, async |sys| fetch(sys).await).await?;
    if let Some(b) = user.iter().find(|a| !a.hidden && a.name == app) {
        return Ok(Some(b.bundle_id.clone()));
    }
    let system = dev.ensure_apps_arc(true, async |sys| fetch(sys).await).await?;
    Ok(apps::resolve(app, [&user[..], &system[..]]))
}

/// Resolves an app name (or pass-through bundle ID) using cached lists plus a one-shot refresh for newly installed
/// apps, guarded by a short per-name negative cache (`AppResolveMissCache`, B8) so repeated lookups of a non-existent
/// name cannot trigger `installation_proxy` storms.
///
/// Only confirmed `Ok(None)` misses are recorded in the negative cache; transport or lookup errors propagate via `?`
/// without poisoning the negative cache.
pub(super) async fn resolve_app_with<F, Fut, C>(
    dev: &mut crate::core::PerDevice,
    app: &str,
    mut now: C,
    mut fetch: F,
) -> crate::error::Result<String>
where
    F: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = crate::error::Result<Vec<AppInfo>>>,
    C: FnMut() -> std::time::Instant,
{
    if apps::looks_like_bundle_id(app) {
        return Ok(app.to_owned());
    }
    let not_found = || -> crate::error::Error {
        ictl_l10n::trf!(
            "找不到名为 \"{app}\" 的 App,用 iphone_list_apps 查看",
            "No app named \"{app}\"; see iphone_list_apps"
        )
        .into()
    };
    let had_cached = dev.has_cached_apps();
    if let Some(b) = resolve_cached_with(dev, app, &mut fetch).await? {
        dev.clear_resolve_miss(app);
        return Ok(b);
    }
    let ts = now();
    if !had_cached {
        // Cold cache: `resolve_cached_with` just fetched fresh user + system lists from the device, so a second
        // round-trip cannot discover anything newer; record the confirmed miss directly.
        dev.record_resolve_miss(app, ts);
        return Err(not_found());
    }
    if dev.is_resolve_miss_cached(app, ts) {
        return Err(not_found());
    }
    // 守护进程启动后新装的 App 不在缓存里：只清掉已缓存的应用列表刷新一次再找，保留其它名称的负缓存条目
    dev.clear_cached_apps_only();
    if let Some(b) = resolve_cached_with(dev, app, &mut fetch).await? {
        dev.clear_resolve_miss(app);
        return Ok(b);
    }
    dev.record_resolve_miss(app, now());
    Err(not_found())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    fn fake_app(name: &str, bundle_id: &str) -> AppInfo {
        AppInfo {
            name: name.into(),
            bundle_id: bundle_id.into(),
            executable: name.into(),
            path: format!("/Applications/{name}.app"),
            schemes: Vec::new(),
            hidden: false,
        }
    }

    /// B8: a newly installed app still resolves via immediate refresh on a warm cache, repeated misses for the same
    /// name (including case variants) are throttled within `AppResolveMissCache::TTL`, whitespace-distinct queries do
    /// not cross-poison each other, `invalidate_apps()` clears the negative cache, and TTL expiry restores refresh.
    #[tokio::test]
    async fn resolve_app_refreshes_immediately_for_newly_installed_app_and_throttles_repeated_misses() {
        let mut dev = crate::core::PerDevice::default();
        dev.insert_apps(false, vec![fake_app("WeChat", "com.tencent.xin")]);
        dev.insert_apps(true, vec![fake_app("Settings", "com.apple.Preferences")]);

        let now = Cell::new(Instant::now());
        let user_apps =
            std::cell::RefCell::new(vec![fake_app("WeChat", "com.tencent.xin"), fake_app("Foo", "com.example.foo")]);
        let sys_apps = vec![fake_app("Settings", "com.apple.Preferences")];
        let fetches = Cell::new(0usize);
        let mut fetch = |include_system: bool| {
            fetches.set(fetches.get() + 1);
            let list = if include_system { sys_apps.clone() } else { user_apps.borrow().clone() };
            async move { Ok(list) }
        };

        // 1. Warm cache misses newly installed `Foo` -> immediate refresh resolves it in 1 user-list fetch.
        let bid = resolve_app_with(&mut dev, "Foo", || now.get(), &mut fetch).await.unwrap();
        assert_eq!(bid, "com.example.foo");
        assert_eq!(fetches.get(), 1, "exact user match after refresh should not even fetch system apps");

        // Ensure both user and system buckets are warm before testing repeated misses.
        dev.insert_apps(true, sys_apps.clone());
        fetches.set(0);

        // 2. Repeated misses for "NonExistent" (and case variants) refresh only once within TTL.
        for query in ["NonExistent", "nonexistent", "NONEXISTENT", "NonExistent", "nOnExIsTeNt"] {
            assert!(resolve_app_with(&mut dev, query, || now.get(), &mut fetch).await.is_err());
        }
        assert_eq!(fetches.get(), 2, "5 repeated misses must trigger only 1 refresh (user + system)");
        assert_eq!(dev.resolve_miss_count(), 1);

        // 3. Whitespace-padded miss must NOT poison the unpadded name (matches `apps::resolve` semantics).
        fetches.set(0);
        assert!(resolve_app_with(&mut dev, "  Bar  ", || now.get(), &mut fetch).await.is_err());
        assert_eq!(fetches.get(), 2);
        user_apps.borrow_mut().push(fake_app("Bar", "com.example.bar"));
        fetches.set(0);
        let bid = resolve_app_with(&mut dev, "Bar", || now.get(), &mut fetch).await.unwrap();
        assert_eq!(bid, "com.example.bar");
        assert_eq!(fetches.get(), 1);

        // 4. Still throttled right before TTL boundary; expires exactly at TTL and allows refresh again.
        dev.insert_apps(true, sys_apps.clone());
        fetches.set(0);
        now.set(now.get() + crate::core::AppResolveMissCache::TTL - Duration::from_millis(1));
        assert!(resolve_app_with(&mut dev, "NonExistent", || now.get(), &mut fetch).await.is_err());
        assert_eq!(fetches.get(), 0, "miss must stay throttled before TTL elapses");

        now.set(now.get() + Duration::from_millis(1));
        assert!(resolve_app_with(&mut dev, "NonExistent", || now.get(), &mut fetch).await.is_err());
        assert_eq!(fetches.get(), 2, "expired miss must refresh once at TTL boundary");

        // 5. Explicit `invalidate_apps()` (install/uninstall/reconnect) clears negative cache immediately.
        user_apps.borrow_mut().push(fake_app("NonExistent", "com.example.newly"));
        dev.invalidate_apps();
        assert_eq!(dev.resolve_miss_count(), 0);
        fetches.set(0);
        let bid = resolve_app_with(&mut dev, "NonExistent", || now.get(), &mut fetch).await.unwrap();
        assert_eq!(bid, "com.example.newly");
        assert_eq!(fetches.get(), 1);
    }

    /// B8: cold-cache misses do not double-fetch, transport errors never poison the negative cache, and capacity is
    /// bounded to `AppResolveMissCache::MAX_ENTRIES` by purging expired entries first and then evicting the oldest.
    #[tokio::test]
    async fn resolve_app_negative_cache_never_caches_transport_errors_and_bounds_capacity() {
        let mut dev = crate::core::PerDevice::default();
        let t0 = Instant::now();
        let now = Cell::new(t0);

        // 1. Cold cache miss fetches fresh user + system once (no redundant second refresh) and caches the miss.
        let fetches = Cell::new(0usize);
        let mut ok_fetch = |_: bool| {
            fetches.set(fetches.get() + 1);
            async { Ok(vec![fake_app("WeChat", "com.tencent.xin")]) }
        };
        assert!(resolve_app_with(&mut dev, "Ghost", || now.get(), &mut ok_fetch).await.is_err());
        assert_eq!(fetches.get(), 2, "cold cache miss must fetch user + system once, not twice");
        assert_eq!(dev.resolve_miss_count(), 1);
        assert!(resolve_app_with(&mut dev, "ghost", || now.get(), &mut ok_fetch).await.is_err());
        assert_eq!(fetches.get(), 2, "subsequent lookup must hit negative cache with zero fetches");

        // 2. Transport error on initial lookup (cold) or refresh (warm) is NEVER cached.
        let mut dev_err = crate::core::PerDevice::default();
        let mut failing = |_: bool| async { Err(crate::error::Error::from("installation_proxy timeout")) };
        let err = resolve_app_with(&mut dev_err, "Transient", || now.get(), &mut failing).await.unwrap_err();
        assert!(err.to_string().contains("installation_proxy timeout"));
        assert_eq!(dev_err.resolve_miss_count(), 0, "initial transport error must never be cached");

        dev_err.insert_apps(false, vec![fake_app("WeChat", "com.tencent.xin")]);
        dev_err.insert_apps(true, vec![fake_app("Settings", "com.apple.Preferences")]);
        let err = resolve_app_with(&mut dev_err, "Transient", || now.get(), &mut failing).await.unwrap_err();
        assert!(err.to_string().contains("installation_proxy timeout"));
        assert_eq!(dev_err.resolve_miss_count(), 0, "refresh transport error must never be cached");

        // 3. Capacity cap (`MAX_ENTRIES = 64`): evicts oldest when all entries are fresh, and purges expired first.
        let mut dev_cap = crate::core::PerDevice::default();
        for i in 0..crate::core::AppResolveMissCache::MAX_ENTRIES {
            dev_cap.record_resolve_miss(&format!("miss-{i}"), t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(dev_cap.resolve_miss_count(), crate::core::AppResolveMissCache::MAX_ENTRIES);
        let t_evict = t0 + Duration::from_millis(crate::core::AppResolveMissCache::MAX_ENTRIES as u64);
        dev_cap.record_resolve_miss("miss-overflow", t_evict);
        assert_eq!(dev_cap.resolve_miss_count(), crate::core::AppResolveMissCache::MAX_ENTRIES);
        assert!(!dev_cap.is_resolve_miss_cached("miss-0", t_evict), "oldest entry must be evicted when full");
        assert!(dev_cap.is_resolve_miss_cached("miss-1", t_evict));
        assert!(dev_cap.is_resolve_miss_cached("miss-overflow", t_evict));

        // After all earlier entries expire, recording one new entry purges all expired entries.
        let t_later = t_evict + crate::core::AppResolveMissCache::TTL;
        dev_cap.record_resolve_miss("fresh-only", t_later);
        assert_eq!(dev_cap.resolve_miss_count(), 1);
        assert!(dev_cap.is_resolve_miss_cached("fresh-only", t_later));
    }

    /// B8 end-to-end on `Daemon::resolve_app`: when both app buckets are warm and a name is in the negative cache,
    /// `Daemon::resolve_app` returns the not-found error without attempting to contact a device; `invalidate_apps()`
    /// clears that negative cache so the next call attempts a device refresh.
    #[tokio::test]
    async fn daemon_resolve_app_uses_negative_cache_without_touching_device() {
        let daemon = crate::core::tests::test_daemon("resolve-app-neg-cache");
        let mut g = daemon.inner.lock().await;
        g.dev.insert_apps(false, vec![fake_app("WeChat", "com.tencent.xin")]);
        g.dev.insert_apps(true, vec![fake_app("Settings", "com.apple.Preferences")]);
        g.dev.record_resolve_miss("MissingApp", Instant::now());

        let err = daemon.resolve_app(&mut g, "missingapp").await.unwrap_err().to_string();
        assert!(err.contains("missingapp"), "expected not-found error from negative cache, got: {err}");

        g.dev.invalidate_apps();
        let err = daemon.resolve_app(&mut g, "missingapp").await.unwrap_err().to_string();
        assert!(
            !err.contains("missingapp"),
            "after invalidate_apps, should attempt device fetch and report not connected: {err}"
        );
    }

    struct FakeLaunchOps {
        front: Option<String>,
        alert: crate::error::Result<AlertProbe>,
        launch_alert_checked: bool,
        launched: bool,
    }

    impl LaunchOps for FakeLaunchOps {
        async fn frontmost(&mut self) -> Option<String> {
            self.front.clone()
        }

        async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
            match &self.alert {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(e.to_string().into()),
            }
        }

        async fn launch(&mut self) -> crate::error::Result<LaunchOutcome> {
            self.launched = true;
            Ok(LaunchOutcome { launch: Launch::Foreground, alert_checked: self.launch_alert_checked })
        }
    }

    #[tokio::test]
    async fn launch_short_circuits_when_target_already_foreground_without_alert() {
        let mut ops = FakeLaunchOps {
            front: Some("com.apple.MobileSlideshow".into()),
            alert: Ok(AlertProbe { alert: None, complete: true }),
            launch_alert_checked: false,
            launched: false,
        };
        let (out, already) = run_launch_app("com.apple.mobileslideshow", &mut ops).await.unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: true });
        assert_eq!(
            LaunchFlags::from_outcome(&out, "com.apple.mobileslideshow"),
            LaunchFlags {
                alert_reported: false,
                alert_checked: true,
                app_switch_unconfirmed: false,
                foreground_app: Some("com.apple.mobileslideshow".into()),
            }
        );
        assert!(already);
        assert!(!ops.launched);

        // Incomplete overlay read on short-circuit must leave `alert_checked: false` so MCP still checks alerts.
        let mut incomplete = FakeLaunchOps {
            front: Some("com.apple.MobileSlideshow".into()),
            alert: Ok(AlertProbe { alert: None, complete: false }),
            launch_alert_checked: true,
            launched: false,
        };
        let (out, already) = run_launch_app("com.apple.mobileslideshow", &mut incomplete).await.unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: false });
        assert!(already);
        assert!(!incomplete.launched);
    }

    #[tokio::test]
    async fn launch_short_circuit_reports_blocking_alert_without_relaunching() {
        let mut ops = FakeLaunchOps {
            front: Some("com.apple.Preferences".into()),
            alert: Ok(AlertProbe { alert: Some("Allow access?".into()), complete: true }),
            launch_alert_checked: false,
            launched: false,
        };
        let (out, already) = run_launch_app("com.apple.Preferences", &mut ops).await.unwrap();
        assert!(matches!(&out.launch, Launch::Blocked(msg) if msg == "Allow access?"));
        assert_eq!(
            LaunchFlags::from_outcome(&out, "com.apple.Preferences"),
            LaunchFlags {
                alert_reported: true,
                alert_checked: false,
                app_switch_unconfirmed: true,
                foreground_app: None,
            }
        );
        assert!(already);
        assert!(!ops.launched);
    }

    #[tokio::test]
    async fn launch_falls_through_when_alert_check_fails() {
        let mut ops = FakeLaunchOps {
            front: Some("com.apple.Preferences".into()),
            alert: Err("AX timeout".into()),
            launch_alert_checked: false,
            launched: false,
        };
        let (out, already) = run_launch_app("com.apple.Preferences", &mut ops).await.unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: false });
        assert!(!already);
        assert!(ops.launched, "alert query error must fall through to launch rather than claiming success");
    }

    #[tokio::test]
    async fn launch_runs_normally_when_other_app_unknown_or_springboard() {
        let mut other = FakeLaunchOps {
            front: Some("com.apple.Preferences".into()),
            alert: Ok(AlertProbe { alert: None, complete: true }),
            launch_alert_checked: false,
            launched: false,
        };
        let (out, already) = run_launch_app("com.apple.mobileslideshow", &mut other).await.unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: false });
        assert!(!already);
        assert!(other.launched);

        let mut unknown = FakeLaunchOps {
            front: None,
            alert: Ok(AlertProbe { alert: None, complete: true }),
            launch_alert_checked: true,
            launched: false,
        };
        let (out, already) = run_launch_app("com.apple.mobileslideshow", &mut unknown).await.unwrap();
        assert!(out.alert_checked);
        assert!(!already);
        assert!(unknown.launched);

        let mut sb = FakeLaunchOps {
            front: Some(SPRINGBOARD.into()),
            alert: Ok(AlertProbe { alert: None, complete: true }),
            launch_alert_checked: true,
            launched: false,
        };
        let (_, already) = run_launch_app(SPRINGBOARD, &mut sb).await.unwrap();
        assert!(!already);
        assert!(sb.launched);
    }

    /// Top-level cold-cache RPC-count verification across the full `resolve_app_with` + `run_launch_app` +
    /// `run_native_launch` + `resolve_bundle_for_exe` + `resolve_app_for_url_with` + `terminate_pids_for_bundle`
    /// native pipeline (Option A: preserves foreground precheck while eliminating System fetches and post-launch
    /// process/app lookups via `launched_pid` direct matching and User-first lazy loading).
    #[tokio::test]
    async fn native_launch_open_url_and_terminate_cold_cache_rpc_counts() {
        use super::native::{
            NativeLaunchOps, resolve_app_for_url_with, resolve_bundle_for_exe, run_native_launch,
            terminate_pids_for_bundle,
        };

        #[derive(Default)]
        struct RpcCounters {
            user_fetches: usize,
            system_fetches: usize,
            process_fetches: usize,
            launches: usize,
            alerts: usize,
        }

        struct SimDevice {
            dev: crate::core::PerDevice,
            user_apps: Vec<AppInfo>,
            system_apps: Vec<AppInfo>,
            procs: Vec<(u64, String)>,
            front_pid: i64,
            launch_pid: u64,
            alert_probe: AlertProbe,
            counts: RpcCounters,
        }

        impl SimDevice {
            fn new() -> Self {
                let mut demo = fake_app("Demo", "com.example.demo");
                demo.path = "/var/containers/Bundle/Application/1111/Demo.app".into();
                demo.schemes = vec!["demo".into()];
                let mut settings = fake_app("Settings", "com.apple.Preferences");
                settings.path = "/Applications/Preferences.app".into();
                settings.schemes = vec!["prefs".into()];
                let mut safari = fake_app("Safari", "com.apple.mobilesafari");
                safari.path = "/Applications/MobileSafari.app".into();
                Self {
                    dev: crate::core::PerDevice::default(),
                    user_apps: vec![demo],
                    system_apps: vec![settings, safari],
                    procs: vec![
                        (10, apps::SPRINGBOARD_EXECUTABLE.into()),
                        (200, "/Applications/Preferences.app/Preferences".into()),
                    ],
                    front_pid: 10,
                    launch_pid: 700,
                    alert_probe: AlertProbe { alert: None, complete: true },
                    counts: RpcCounters::default(),
                }
            }

            async fn bundle_of_pid(&mut self, pid: i64) -> Option<String> {
                if let Some(b) = self.dev.bundles.get(pid) {
                    return Some(b.clone());
                }
                self.counts.process_fetches += 1;
                let exe = self.procs.iter().find(|(p, _)| *p as i64 == pid).map(|(_, e)| e.clone())?;
                let user_apps = self.user_apps.clone();
                let system_apps = self.system_apps.clone();
                let counts = &mut self.counts;
                resolve_bundle_for_exe(&mut self.dev, pid, &exe, Instant::now(), async |sys| {
                    if sys {
                        counts.system_fetches += 1;
                        Ok(system_apps.clone())
                    } else {
                        counts.user_fetches += 1;
                        Ok(user_apps.clone())
                    }
                })
                .await
                .ok()
            }
        }

        struct SimNativeLaunchOps<'a> {
            sim: &'a mut SimDevice,
            base: Instant,
            elapsed: Duration,
        }

        impl super::native::LeaveOps for SimNativeLaunchOps<'_> {
            async fn close_ax(&mut self) {}
            async fn sleep(&mut self, dur: Duration) {
                self.elapsed += dur;
            }
        }

        impl NativeLaunchOps for SimNativeLaunchOps<'_> {
            async fn launch_foreground(&mut self) -> crate::error::Result<u64> {
                self.sim.counts.launches += 1;
                let pid = self.sim.launch_pid;
                self.sim.front_pid = pid as i64;
                Ok(pid)
            }

            async fn frontmost_pid(&mut self) -> crate::error::Result<i64> {
                Ok(self.sim.front_pid)
            }

            fn record_bundle_pid(&mut self, pid: i64, bundle_id: &str) {
                self.sim.dev.bundles.insert(pid, bundle_id.to_owned());
            }

            async fn bundle_of_pid(&mut self, pid: i64) -> Option<String> {
                self.sim.bundle_of_pid(pid).await
            }

            async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
                self.sim.counts.alerts += 1;
                Ok(self.sim.alert_probe.clone())
            }

            fn now(&self) -> Instant {
                self.base + self.elapsed
            }
        }

        struct SimTopLaunchOps<'a> {
            sim: &'a mut SimDevice,
            bundle_id: String,
        }

        impl LaunchOps for SimTopLaunchOps<'_> {
            async fn frontmost(&mut self) -> Option<String> {
                let pid = self.sim.front_pid;
                self.sim.bundle_of_pid(pid).await
            }

            async fn alert(&mut self) -> crate::error::Result<AlertProbe> {
                self.sim.counts.alerts += 1;
                Ok(self.sim.alert_probe.clone())
            }

            async fn launch(&mut self) -> crate::error::Result<LaunchOutcome> {
                run_native_launch(
                    &self.bundle_id,
                    SimNativeLaunchOps { sim: self.sim, base: Instant::now(), elapsed: Duration::ZERO },
                )
                .await
            }
        }

        // 1. Cold-cache `open_url("https://example.com")`: 0 User fetches, 0 System fetches, 0 process-list RPCs.
        let mut sim = SimDevice::new();
        let user = sim.user_apps.clone();
        let sys = sim.system_apps.clone();
        let bid = resolve_app_for_url_with(&mut sim.dev, "https://example.com", async |include_system| {
            if include_system {
                sim.counts.system_fetches += 1;
                Ok(sys.clone())
            } else {
                sim.counts.user_fetches += 1;
                Ok(user.clone())
            }
        })
        .await
        .unwrap();
        assert_eq!(bid, "com.apple.mobilesafari");
        let out = run_native_launch(
            &bid,
            SimNativeLaunchOps { sim: &mut sim, base: Instant::now(), elapsed: Duration::ZERO },
        )
        .await
        .unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: true });
        assert_eq!(sim.counts.user_fetches, 0);
        assert_eq!(sim.counts.system_fetches, 0);
        assert_eq!(sim.counts.process_fetches, 0);
        assert_eq!(sim.counts.launches, 1);
        assert_eq!(sim.counts.alerts, 1);
        assert_eq!(sim.dev.bundles.get(700).map(String::as_str), Some("com.apple.mobilesafari"));

        // 2. Cold-cache `open_url("demo://page")` (User scheme) fetches ONLY User bucket; invalid URL fetches 0.
        let mut sim_url = SimDevice::new();
        assert!(
            resolve_app_for_url_with(&mut sim_url.dev, "not-a-url", async |include_system| {
                if include_system {
                    sim_url.counts.system_fetches += 1;
                    Ok(sys.clone())
                } else {
                    sim_url.counts.user_fetches += 1;
                    Ok(user.clone())
                }
            })
            .await
            .is_err()
        );
        assert_eq!((sim_url.counts.user_fetches, sim_url.counts.system_fetches), (0, 0));

        let bid = resolve_app_for_url_with(&mut sim_url.dev, "demo://page", async |include_system| {
            if include_system {
                sim_url.counts.system_fetches += 1;
                Ok(sys.clone())
            } else {
                sim_url.counts.user_fetches += 1;
                Ok(user.clone())
            }
        })
        .await
        .unwrap();
        assert_eq!(bid, "com.example.demo");
        assert_eq!((sim_url.counts.user_fetches, sim_url.counts.system_fetches), (1, 0));

        // System URL scheme lazily fetches System bucket (reusing cached User); unknown scheme errors without re-fetching.
        let sys_bid = resolve_app_for_url_with(&mut sim_url.dev, "prefs:root=WIFI", async |include_system| {
            if include_system {
                sim_url.counts.system_fetches += 1;
                Ok(sys.clone())
            } else {
                sim_url.counts.user_fetches += 1;
                Ok(user.clone())
            }
        })
        .await
        .unwrap();
        assert_eq!(sys_bid, "com.apple.Preferences");
        assert_eq!((sim_url.counts.user_fetches, sim_url.counts.system_fetches), (1, 1));
        assert!(
            resolve_app_for_url_with(&mut sim_url.dev, "unknownscheme://x", async |include_system| {
                if include_system {
                    sim_url.counts.system_fetches += 1;
                    Ok(sys.clone())
                } else {
                    sim_url.counts.user_fetches += 1;
                    Ok(user.clone())
                }
            })
            .await
            .is_err()
        );
        assert_eq!((sim_url.counts.user_fetches, sim_url.counts.system_fetches), (1, 1));

        // 3. Top-level `launch_app` from SpringBoard on cold cache:
        //    - By bundle ID: 0 app fetches, 1 process fetch (precheck hits SpringBoard fast path; post-launch hits `launched_pid`).
        let mut sim_sb = SimDevice::new();
        let mut top = SimTopLaunchOps { sim: &mut sim_sb, bundle_id: "com.example.demo".into() };
        let (out, already) = run_launch_app("com.example.demo", &mut top).await.unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: true });
        assert!(!already);
        assert_eq!(sim_sb.counts.user_fetches, 0);
        assert_eq!(sim_sb.counts.system_fetches, 0);
        assert_eq!(sim_sb.counts.process_fetches, 1);
        assert_eq!(sim_sb.counts.launches, 1);
        assert_eq!(sim_sb.counts.alerts, 1);

        //    - By display name ("Demo") from SpringBoard on cold cache: 1 User fetch (resolve_app_with), 0 System fetches.
        let mut sim_name = SimDevice::new();
        let bid = resolve_app_with(&mut sim_name.dev, "Demo", Instant::now, |include_system| {
            let list = if include_system {
                sim_name.counts.system_fetches += 1;
                sys.clone()
            } else {
                sim_name.counts.user_fetches += 1;
                user.clone()
            };
            async move { Ok(list) }
        })
        .await
        .unwrap();
        let mut top = SimTopLaunchOps { sim: &mut sim_name, bundle_id: bid.clone() };
        let (out, already) = run_launch_app(&bid, &mut top).await.unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: true });
        assert!(!already);
        assert_eq!(sim_name.counts.user_fetches, 1);
        assert_eq!(sim_name.counts.system_fetches, 0);
        assert_eq!(sim_name.counts.process_fetches, 1);

        // 4. Top-level `launch_app` when User app is ALREADY in foreground on cold cache (Option A short-circuit):
        //    1 process fetch + 1 User fetch + 0 System fetches + 0 launches + 1 alert check (`alert_checked=true`).
        let mut sim_fg = SimDevice::new();
        sim_fg.procs.push((700, "/var/containers/Bundle/Application/1111/Demo.app/Demo".into()));
        sim_fg.front_pid = 700;
        let mut top = SimTopLaunchOps { sim: &mut sim_fg, bundle_id: "com.example.demo".into() };
        let (out, already) = run_launch_app("com.example.demo", &mut top).await.unwrap();
        assert_eq!(out, LaunchOutcome { launch: Launch::Foreground, alert_checked: true });
        assert!(already);
        assert_eq!(sim_fg.counts.user_fetches, 1);
        assert_eq!(sim_fg.counts.system_fetches, 0);
        assert_eq!(sim_fg.counts.process_fetches, 1);
        assert_eq!(sim_fg.counts.launches, 0);
        assert_eq!(sim_fg.counts.alerts, 1);

        // 5. Cold-cache `native_terminate` (`terminate_pids_for_bundle`):
        //    - Stopped User app: fetches User (1), skips System (0), returns empty PIDs!
        let mut sim_term = SimDevice::new();
        let procs = sim_term.procs.clone();
        let user = sim_term.user_apps.clone();
        let sys = sim_term.system_apps.clone();
        let pids = terminate_pids_for_bundle(&mut sim_term.dev, &procs, "com.example.demo", async |include_system| {
            if include_system {
                sim_term.counts.system_fetches += 1;
                Ok(sys.clone())
            } else {
                sim_term.counts.user_fetches += 1;
                Ok(user.clone())
            }
        })
        .await
        .unwrap();
        assert!(pids.is_empty(), "stopped user app must return no PIDs");
        assert_eq!(
            (sim_term.counts.user_fetches, sim_term.counts.system_fetches),
            (1, 0),
            "stopped user app present in User bucket must NOT fetch System apps"
        );

        //    - Running User app: hits cached User (0 new fetches), skips System (0), returns its PID.
        let mut procs_running = procs.clone();
        procs_running.push((700, "/var/containers/Bundle/Application/1111/Demo.app/Demo".into()));
        let pids =
            terminate_pids_for_bundle(&mut sim_term.dev, &procs_running, "com.example.demo", async |include_system| {
                if include_system {
                    sim_term.counts.system_fetches += 1;
                    Ok(sys.clone())
                } else {
                    sim_term.counts.user_fetches += 1;
                    Ok(user.clone())
                }
            })
            .await
            .unwrap();
        assert_eq!(pids, vec![700]);
        assert_eq!((sim_term.counts.user_fetches, sim_term.counts.system_fetches), (1, 0));

        //    - SpringBoard on cold cache: 0 app fetches.
        let mut sim_sb_term = SimDevice::new();
        let sb_pids = terminate_pids_for_bundle(&mut sim_sb_term.dev, &procs, SPRINGBOARD, async |include_system| {
            if include_system {
                sim_sb_term.counts.system_fetches += 1;
                Ok(sim_sb_term.system_apps.clone())
            } else {
                sim_sb_term.counts.user_fetches += 1;
                Ok(sim_sb_term.user_apps.clone())
            }
        })
        .await
        .unwrap();
        assert_eq!(sb_pids, vec![10]);
        assert_eq!((sim_sb_term.counts.user_fetches, sim_sb_term.counts.system_fetches), (0, 0));

        //    - System app on cold cache: fetches User (1) + System (1) and finds running PID 200.
        let mut sim_sys_term = SimDevice::new();
        let sys_pids =
            terminate_pids_for_bundle(&mut sim_sys_term.dev, &procs, "com.apple.Preferences", async |include_system| {
                if include_system {
                    sim_sys_term.counts.system_fetches += 1;
                    Ok(sim_sys_term.system_apps.clone())
                } else {
                    sim_sys_term.counts.user_fetches += 1;
                    Ok(sim_sys_term.user_apps.clone())
                }
            })
            .await
            .unwrap();
        assert_eq!(sys_pids, vec![200]);
        assert_eq!((sim_sys_term.counts.user_fetches, sim_sys_term.counts.system_fetches), (1, 1));
    }

    /// Covers `#468` mutation gaps (b) & (c) end-to-end through `Daemon::handle` -> `Daemon::dispatch`:
    /// - `WdaLaunchOps::launch` (not already foreground) leaves `outcome.alert_checked == false`
    /// - `WdaLaunchOps` already-foreground short-circuit propagates `alert_checked == true` (clean) and
    ///   `alert_reported == true, alert_checked == false` (blocked) into `Response::Text { outcome }`
    /// - WDA `open_url` leaves `outcome.alert_checked == false` on `Foreground` and sets `alert_reported == true`
    ///   on `Blocked`, both propagated through `Daemon::dispatch`
    #[tokio::test]
    async fn dispatch_and_wda_launch_or_open_url_propagate_alert_checked_and_reported_flags() {
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let active_app = Arc::new(Mutex::new("com.example.demo".to_owned()));
        let alert_text = Arc::new(Mutex::new(Option::<String>::None));
        let launch_target = Arc::new(Mutex::new(Option::<String>::None));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = {
            let active_app = active_app.clone();
            let alert_text = alert_text.clone();
            let launch_target = launch_target.clone();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let active_app = active_app.clone();
                    let alert_text = alert_text.clone();
                    let launch_target = launch_target.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 2048];
                        loop {
                            let header_end = loop {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                                match s.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            };
                            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                            let mut lines = head.lines();
                            let req_line = lines.next().unwrap_or("");
                            let mut parts = req_line.split_whitespace();
                            let method = parts.next().unwrap_or("GET").to_owned();
                            let path = parts.next().unwrap_or("/").to_owned();
                            let content_len: usize = lines
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                                })
                                .unwrap_or(0);
                            while buf.len() < header_end + content_len {
                                match s.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            let body_bytes = buf[header_end..header_end + content_len].to_vec();
                            buf.drain(..header_end + content_len);

                            let (status, resp_body) = if path == "/status" {
                                (200, r#"{"value":{"ready":true},"sessionId":"s1"}"#.to_owned())
                            } else if path == "/session" {
                                (200, r#"{"value":{"sessionId":"s1"}}"#.to_owned())
                            } else if path == "/wda/activeAppInfo" {
                                let app = active_app.lock().unwrap().clone();
                                (200, format!(r#"{{"value":{{"bundleId":{}}}}}"#, serde_json::to_string(&app).unwrap()))
                            } else if path == "/wda/apps/launchUnattached" {
                                let v: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
                                if let Some(bid) = v["bundleId"].as_str() {
                                    *active_app.lock().unwrap() = bid.to_owned();
                                }
                                (200, r#"{"value":{}}"#.to_owned())
                            } else if path.ends_with("/url") && method == "POST" {
                                if let Some(next) = launch_target.lock().unwrap().clone() {
                                    *active_app.lock().unwrap() = next;
                                }
                                (200, r#"{"value":{}}"#.to_owned())
                            } else if path.ends_with("/alert/text") {
                                match alert_text.lock().unwrap().clone() {
                                    Some(txt) => {
                                        (200, format!(r#"{{"value":{}}}"#, serde_json::to_string(&txt).unwrap()))
                                    }
                                    None => {
                                        (404, r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_owned())
                                    }
                                }
                            } else if path.starts_with("/source") {
                                (200, r#"{"value":"<XCUIElementTypeApplication/>"}"#.to_owned())
                            } else {
                                panic!("unexpected mock WDA request: {method} {path}");
                            };
                            let reason = if status == 200 { "OK" } else { "Not Found" };
                            let http = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            if s.write_all(http.as_bytes()).await.is_err() || s.flush().await.is_err() {
                                return;
                            }
                        }
                    });
                }
            })
        };

        let d = crate::core::tests::test_daemon("dispatch-launch-flags");
        {
            let mut g = d.inner.lock().await;
            let ep = ictl_device::Endpoint {
                udid: "00008020-00BB00BB00BB00BB".into(),
                device_id: 9,
                link: ictl_device::Link::Usb,
                network_address: None,
            };
            g.conn.set_device_for_test(Some(ictl_device::Device::from_endpoint(&ep)));
            g.conn.state = crate::protocol::DeviceState::Ready;
            g.cache.unlocked_at = Some(Instant::now());
            let (runner, wda, _) =
                ictl_wda::WdaRunner::attach(DeviceTransport::for_test_tcp(addr), Duration::from_secs(2), None)
                    .await
                    .unwrap();
            g.session.runner = Some(runner);
            g.session.wda = Some(wda);
        }
        let refresh_unlock = || async {
            d.inner.lock().await.cache.unlocked_at = Some(Instant::now());
        };

        // 1. Request::LaunchApp — already foreground, no alert -> dispatch sets outcome.alert_checked = true.
        *active_app.lock().unwrap() = "com.example.demo".into();
        *alert_text.lock().unwrap() = None;
        let r = d
            .handle(
                crate::protocol::Request::LaunchApp { app: "com.example.demo".into() },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        match r {
            Response::Text { outcome: Some(o), .. } => {
                assert!(o.alert_checked, "already-foreground clean LaunchApp must set alert_checked=true: {o:?}");
                assert!(!o.alert_reported, "{o:?}");
            }
            other => panic!("expected Response::Text with outcome, got {other:?}"),
        }

        // 2. Request::LaunchApp — already foreground, blocking alert -> alert_reported = true, alert_checked = false.
        refresh_unlock().await;
        *alert_text.lock().unwrap() = Some("Allow Notifications?".into());
        let r = d
            .handle(
                crate::protocol::Request::LaunchApp { app: "com.example.demo".into() },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        match r {
            Response::Text { outcome: Some(o), .. } => {
                assert!(o.alert_reported, "blocked LaunchApp must set alert_reported=true: {o:?}");
                assert!(!o.alert_checked, "blocked LaunchApp must keep alert_checked=false: {o:?}");
            }
            other => panic!("expected Response::Text with outcome, got {other:?}"),
        }

        // 3. Request::LaunchApp — fresh WDA launch (another app in front) -> WdaLaunchOps::launch MUST leave alert_checked=false.
        refresh_unlock().await;
        *active_app.lock().unwrap() = "com.apple.Preferences".into();
        *alert_text.lock().unwrap() = None;
        let r = d
            .handle(
                crate::protocol::Request::LaunchApp { app: "com.example.demo".into() },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        match r {
            Response::Text { outcome: Some(o), .. } => {
                assert!(!o.alert_checked, "WDA launch_app does not check alerts post-launch: {o:?}");
                assert!(!o.alert_reported, "{o:?}");
            }
            other => panic!("expected Response::Text with outcome, got {other:?}"),
        }

        // 4. Request::OpenUrl — WDA foreground open -> MUST leave alert_checked=false, alert_reported=false.
        refresh_unlock().await;
        *active_app.lock().unwrap() = "com.example.demo".into();
        *launch_target.lock().unwrap() = Some("com.apple.mobilesafari".into());
        *alert_text.lock().unwrap() = None;
        let r = d
            .handle(
                crate::protocol::Request::OpenUrl { url: "https://example.com".into() },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        match r {
            Response::Text { outcome: Some(o), .. } => {
                assert!(!o.alert_checked, "WDA open_url does not check alerts post-launch: {o:?}");
                assert!(!o.alert_reported, "{o:?}");
            }
            other => panic!("expected Response::Text with outcome, got {other:?}"),
        }

        // 5. Request::OpenUrl — WDA blocked by system alert -> alert_reported=true, alert_checked=false.
        refresh_unlock().await;
        *active_app.lock().unwrap() = SPRINGBOARD.into();
        *launch_target.lock().unwrap() = None;
        *alert_text.lock().unwrap() = Some("Open in App?".into());
        let r = d
            .handle(
                crate::protocol::Request::OpenUrl { url: "demo://item".into() },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        match r {
            Response::Text { outcome: Some(o), .. } => {
                assert!(o.alert_reported, "blocked OpenUrl must set alert_reported=true: {o:?}");
                assert!(!o.alert_checked, "blocked OpenUrl must keep alert_checked=false: {o:?}");
            }
            other => panic!("expected Response::Text with outcome, got {other:?}"),
        }

        // 6. App Store `itms-apps://` link is NOT blocked and passes through normally.
        refresh_unlock().await;
        *active_app.lock().unwrap() = SPRINGBOARD.into();
        *launch_target.lock().unwrap() = Some("com.apple.AppStore".into());
        *alert_text.lock().unwrap() = None;
        let r = d
            .handle(
                crate::protocol::Request::OpenUrl {
                    url: "itms-apps://apps.apple.com/cn/app/id414478124?action=write-review".into(),
                },
                Instant::now(),
                crate::core::CallCtx::default(),
            )
            .await;
        assert!(matches!(r, Response::Text { .. }), "itms-apps:// must stay allowed: {r:?}");

        server.abort();
    }

    /// 1B defense-in-depth: dangerous and obfuscated URL schemes fail preflight (`Delivery::NotSent`,
    /// `FailureStage::Preflight`) across standalone MCP and AI tasks without touching the device lock, dropping
    /// healthy caches, unlocking the phone, or prompting the user; direct `Daemon::open_url` also refuses before
    /// `ensure_unlocked`.
    #[tokio::test]
    async fn blocked_url_schemes_fail_preflight_without_unlock_cache_loss_or_prompt() {
        let d = crate::core::tests::test_daemon("blocked-url-preflight");
        {
            let mut g = d.inner.lock().await;
            g.cache.elements = Some((Instant::now(), ictl_ui::Tree::default()));
        }

        let bad_urls = [
            "javascript:alert(1)",
            "JaVaScRiPt:1",
            "java\tscript:1",
            "\tjavascript:1",
            "\nhttps://example.com",
            "java script:1",
            "\x01javascript:1",
            "data:text/html,<script>",
            "file:///etc/passwd",
            "blob:https://example.com/1",
            "vbscript:msgbox(1)",
            "shortcuts://run-shortcut?name=x",
            "workflow://run-workflow?name=x",
            "itms-services://?action=download-manifest&url=https://x",
        ];

        let expected_blocked_msg = |url: &str| {
            let ictl_tasks::UrlSchemeClass::Blocked { scheme, malformed } = ictl_tasks::classify_url_scheme(url) else {
                panic!("test URL {url:?} must classify as Blocked");
            };
            ictl_tasks::blocked_url_message(&scheme, malformed)
        };
        let assert_blocked = |resp: &Response, req: &crate::protocol::Request, expected: &str, label: &str| {
            match resp {
                Response::Error { message, .. } => assert_eq!(message, expected, "{label}: unexpected error message"),
                other => panic!("{label}: expected Response::Error, got {other:?}"),
            }
            assert_eq!(resp.delivery(req), crate::protocol::Delivery::NotSent, "{label}");
            assert_eq!(resp.failure_stage(), Some(crate::protocol::FailureStage::Preflight), "{label}");
        };

        // 1. Lock-free fast-fail invariant (`check_request`): even while `d.inner` is held exclusively, a blocked
        //    `OpenUrl` returns immediately without waiting for the device lock.
        {
            let _held = d.inner.lock().await;
            let req = crate::protocol::Request::OpenUrl { url: "javascript:alert(1)".into() };
            let r_locked = tokio::time::timeout(
                Duration::from_secs(1),
                d.handle(req.clone(), Instant::now(), crate::core::CallCtx::default()),
            )
            .await
            .expect("blocked OpenUrl must fail lock-free in check_request without waiting on d.inner");
            assert_blocked(&r_locked, &req, &expected_blocked_msg("javascript:alert(1)"), "lock-free check_request");
        }

        // 2. Standalone MCP (no active task): `check_request` refuses with `blocked_url_message` and preserves healthy
        //    caches; direct `Daemon::open_url` also refuses before `ensure_unlocked`.
        for bad in bad_urls {
            let req = crate::protocol::Request::OpenUrl { url: bad.into() };
            let expected = expected_blocked_msg(bad);

            let r_free = d.handle(req.clone(), Instant::now(), crate::core::CallCtx::default()).await;
            assert_blocked(&r_free, &req, &expected, &format!("standalone MCP {bad:?}"));

            let mut g = d.inner.lock().await;
            assert!(g.cache.elements.is_some(), "blocked OpenUrl preflight must not drop healthy element cache");
            let err = d.open_url(&mut g, bad).await.expect_err("direct open_url must reject blocked URL");
            let resp = err.response();
            assert_blocked(&resp, &req, &expected, &format!("direct open_url {bad:?}"));
        }

        // 3. Active AI task: refuses immediately with `blocked_url_message`, zero confirmation prompts, and keeps cache.
        let (task, token) =
            d.tasks.open("测链接拦截", "test", Some("00008020-00BB00BB00BB00BB"), Vec::new(), None).unwrap();
        for bad in bad_urls {
            let req = crate::protocol::Request::OpenUrl { url: bad.into() };
            let expected = expected_blocked_msg(bad);
            let ctx = crate::core::CallCtx { task: Some(token.clone()), ..Default::default() };
            let r_task = d.handle(req.clone(), Instant::now(), ctx).await;
            assert_blocked(&r_task, &req, &expected, &format!("AI task {bad:?}"));
        }

        assert!(d.inner.lock().await.cache.elements.is_some(), "AI-task blocked OpenUrl must keep healthy cache");
        let state = d.tasks.infos().into_iter().find(|t| t.id == task.id()).map(|t| t.state).unwrap_or_default();
        assert_eq!(state, "running");
        let sub = task.subscribe().await;
        assert!(!sub.events.iter().any(|(_, e)| e.event == "confirm"), "blocked URLs must never emit confirm events");
    }

    /// 1B end-to-end daemon check: an unscoped AI task opening a sensitive scheme (`prefs:`) prompts once with the
    /// configured confirmation timeout and fails closed (`Delivery::NotSent`, `FailureStage::Preflight`) when
    /// unanswered, returning the task to `running`.
    #[tokio::test(start_paused = true)]
    async fn daemon_unscoped_task_sensitive_url_prompts_and_times_out_fail_closed() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let mut cfg = crate::config::Config::for_test(dir.path());
                cfg.confirm_timeout = Some(Duration::from_secs(15));
                let d = crate::core::Daemon::new(cfg);

                let (task, token) = d
                    .tasks
                    .open("测敏感链接超时", "test", Some("00008020-00BB00BB00BB00BB"), Vec::new(), None)
                    .unwrap();
                let req = crate::protocol::Request::OpenUrl { url: "prefs:root=General".into() };
                let ctx = crate::core::CallCtx { task: Some(token), ..Default::default() };

                let call = {
                    let d = d.clone();
                    let req = req.clone();
                    tokio::task::spawn_local(async move { d.handle(req, Instant::now(), ctx).await })
                };

                // Let the spawned call enter `Waiting` and emit the confirm prompt.
                tokio::task::yield_now().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                let state =
                    d.tasks.infos().into_iter().find(|t| t.id == task.id()).map(|t| t.state).unwrap_or_default();
                assert_eq!(state, "waiting");

                // Remaining 14 s -> auto-denies fail-closed.
                tokio::time::sleep(Duration::from_secs(14)).await;
                let resp = call.await.unwrap();
                assert!(matches!(resp, Response::Error { .. }), "{resp:?}");
                assert_eq!(resp.delivery(&req), crate::protocol::Delivery::NotSent);
                assert_eq!(resp.failure_stage(), Some(crate::protocol::FailureStage::Preflight));
                let state =
                    d.tasks.infos().into_iter().find(|t| t.id == task.id()).map(|t| t.state).unwrap_or_default();
                assert_eq!(state, "running");
                let sub = task.subscribe().await;
                let confirm = sub.events.iter().find(|(_, e)| e.event == "confirm").expect("confirm event");
                assert_eq!(confirm.1.data["timeout_secs"].as_u64(), Some(15));
                assert!(
                    sub.events
                        .iter()
                        .any(|(_, e)| e.event == "confirm_timeout" && e.data["after_secs"].as_u64() == Some(15)),
                    "confirm_timeout event must be emitted"
                );
            })
            .await;
    }
}
