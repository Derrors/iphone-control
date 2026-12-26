//! Apps: listing, resolving a name to a bundle ID, launching, quitting, opening links

use super::*;

const SPRINGBOARD: &str = "com.apple.springboard";

/// Injectable operations for [`run_launch_app`] so production code and unit tests share one state machine.
pub(super) trait LaunchOps {
    fn frontmost(&mut self) -> impl std::future::Future<Output = Option<String>>;
    fn alert(&mut self) -> impl std::future::Future<Output = crate::error::Result<Option<String>>>;
    fn launch(&mut self) -> impl std::future::Future<Output = crate::error::Result<Launch>>;
}

/// Runs `launch` unless `bundle_id` is already in the foreground (never for SpringBoard, and never for `open_url`).
/// Returns `(outcome, already_foreground)`. When short-circuiting, only succeeds when the blocking alert check returns
/// `Ok(None)`; alert query errors fall through to `launch` rather than reporting unverified success.
pub(super) async fn run_launch_app<Ops: LaunchOps>(
    bundle_id: &str,
    ops: &mut Ops,
) -> crate::error::Result<(Launch, bool)> {
    if !bundle_id.eq_ignore_ascii_case(SPRINGBOARD)
        && ops.frontmost().await.is_some_and(|front| front.eq_ignore_ascii_case(bundle_id))
    {
        match ops.alert().await {
            Ok(Some(text)) => return Ok((Launch::Blocked(text), true)),
            Ok(None) => return Ok((Launch::Foreground, true)),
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

    async fn alert(&mut self) -> crate::error::Result<Option<String>> {
        Ok(self.client.alert_text().await?)
    }

    async fn launch(&mut self) -> crate::error::Result<Launch> {
        Ok(self.client.launch_app(self.bundle_id).await?)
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

    async fn alert(&mut self) -> crate::error::Result<Option<String>> {
        Box::pin(self.daemon.native_alert(self.g)).await.map(|(_, a)| a)
    }

    async fn launch(&mut self) -> crate::error::Result<Launch> {
        Box::pin(self.daemon.native_launch(self.g, self.bundle_id, None)).await
    }
}

impl Daemon {
    pub(crate) async fn list_apps(&self, g: &mut Inner, include_system: bool) -> crate::error::Result<Vec<AppInfo>> {
        let device = g.conn.device().cloned();
        Ok(g.dev
            .ensure_apps(include_system, async |sys| {
                let device = device.ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
                Ok(device.list_apps(sys).await?)
            })
            .await?
            .to_vec())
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

    pub(crate) async fn launch_app(&self, g: &mut Inner, app: &str) -> crate::error::Result<(String, bool)> {
        let bid = self.resolve_app(g, app).await?;
        self.ensure_unlocked(g).await?;
        let (r, already_foreground) = match self.route(g) {
            Route::Wda { client: w, .. } => {
                let mut ops = WdaLaunchOps { client: w, bundle_id: &bid };
                run_launch_app(&bid, &mut ops).await?
            }
            Route::Native => {
                let mut ops = NativeLaunchOps { daemon: self, g, bundle_id: &bid };
                run_launch_app(&bid, &mut ops).await?
            }
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        };
        let blocked = matches!(r, Launch::Blocked(_));
        let text = match r {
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
        Ok((text, blocked))
    }

    pub(crate) async fn terminate_app(&self, g: &mut Inner, app: &str) -> crate::error::Result<String> {
        let bid = self.resolve_app(g, app).await?;
        self.ensure_unlocked(g).await?;
        match self.route(g) {
            Route::Wda { client: w, .. } => w.terminate_app(&bid).await?,
            Route::Native => {
                if !Box::pin(self.native_terminate(g, &bid)).await? {
                    return Ok(ictl_l10n::trf!("{bid} 没在运行", "{bid} wasn't running"));
                }
            }
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        }
        Ok(ictl_l10n::trf!("已结束 {bid}", "Terminated {bid}"))
    }

    pub(crate) async fn open_url(&self, g: &mut Inner, url: &str) -> crate::error::Result<(String, bool)> {
        self.ensure_unlocked(g).await?;
        let (r, app) = match self.route(g) {
            Route::Wda { client: w, .. } => w.open_url(url).await?,
            Route::Native => {
                // the app the link is for, launched with it
                let bid = Box::pin(self.native_app_for_url(g, url)).await?;
                let r = Box::pin(self.native_launch(g, &bid, Some(url))).await?;
                let app = match r {
                    Launch::Slow => Box::pin(self.native_foreground(g)).await.unwrap_or_default(),
                    _ => bid,
                };
                (r, app)
            }
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        };
        let blocked = matches!(r, Launch::Blocked(_));
        let text = match r {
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
        Ok((text, blocked))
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
    let user = dev.ensure_apps(false, async |sys| fetch(sys).await).await?.to_vec();
    if let Some(b) = user.iter().find(|a| !a.hidden && a.name == app) {
        return Ok(Some(b.bundle_id.clone()));
    }
    let system = dev.ensure_apps(true, async |sys| fetch(sys).await).await?.to_vec();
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
        alert: crate::error::Result<Option<String>>,
        launched: bool,
    }

    impl LaunchOps for FakeLaunchOps {
        async fn frontmost(&mut self) -> Option<String> {
            self.front.clone()
        }

        async fn alert(&mut self) -> crate::error::Result<Option<String>> {
            match &self.alert {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(e.to_string().into()),
            }
        }

        async fn launch(&mut self) -> crate::error::Result<Launch> {
            self.launched = true;
            Ok(Launch::Foreground)
        }
    }

    #[tokio::test]
    async fn launch_short_circuits_when_target_already_foreground_without_alert() {
        let mut ops =
            FakeLaunchOps { front: Some("com.apple.MobileSlideshow".into()), alert: Ok(None), launched: false };
        let (r, already) = run_launch_app("com.apple.mobileslideshow", &mut ops).await.unwrap();
        assert!(matches!(r, Launch::Foreground));
        assert!(already);
        assert!(!ops.launched);
    }

    #[tokio::test]
    async fn launch_short_circuit_reports_blocking_alert_without_relaunching() {
        let mut ops = FakeLaunchOps {
            front: Some("com.apple.Preferences".into()),
            alert: Ok(Some("Allow access?".into())),
            launched: false,
        };
        let (r, already) = run_launch_app("com.apple.Preferences", &mut ops).await.unwrap();
        assert!(matches!(r, Launch::Blocked(msg) if msg == "Allow access?"));
        assert!(already);
        assert!(!ops.launched);
    }

    #[tokio::test]
    async fn launch_falls_through_when_alert_check_fails() {
        let mut ops = FakeLaunchOps {
            front: Some("com.apple.Preferences".into()),
            alert: Err("AX timeout".into()),
            launched: false,
        };
        let (r, already) = run_launch_app("com.apple.Preferences", &mut ops).await.unwrap();
        assert!(matches!(r, Launch::Foreground));
        assert!(!already);
        assert!(ops.launched, "alert query error must fall through to launch rather than claiming success");
    }

    #[tokio::test]
    async fn launch_runs_normally_when_other_app_unknown_or_springboard() {
        let mut other = FakeLaunchOps { front: Some("com.apple.Preferences".into()), alert: Ok(None), launched: false };
        let (r, already) = run_launch_app("com.apple.mobileslideshow", &mut other).await.unwrap();
        assert!(matches!(r, Launch::Foreground));
        assert!(!already);
        assert!(other.launched);

        let mut unknown = FakeLaunchOps { front: None, alert: Ok(None), launched: false };
        let (_, already) = run_launch_app("com.apple.mobileslideshow", &mut unknown).await.unwrap();
        assert!(!already);
        assert!(unknown.launched);

        let mut sb = FakeLaunchOps { front: Some(SPRINGBOARD.into()), alert: Ok(None), launched: false };
        let (_, already) = run_launch_app(SPRINGBOARD, &mut sb).await.unwrap();
        assert!(!already);
        assert!(sb.launched);
    }
}
