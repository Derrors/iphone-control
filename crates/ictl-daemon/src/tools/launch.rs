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
        if apps::looks_like_bundle_id(app) {
            return Ok(app.to_owned());
        }
        if let Some(b) = self.resolve_cached(g, app).await? {
            return Ok(b);
        }
        // 守护进程启动后新装的 App 不在缓存里：刷新一次再找
        g.dev.invalidate_apps();
        self.resolve_cached(g, app).await?.ok_or_else(|| {
            ictl_l10n::trf!(
                "找不到名为 \"{app}\" 的 App,用 iphone_list_apps 查看",
                "No app named \"{app}\"; see iphone_list_apps"
            )
            .into()
        })
    }

    pub(crate) async fn resolve_cached(&self, g: &mut Inner, app: &str) -> crate::error::Result<Option<String>> {
        // 先只查用户 App；列系统 App 要好几秒，只在找不到时才去取
        let user = self.list_apps(g, false).await?;
        if let Some(b) = user.iter().find(|a| !a.hidden && a.name == app) {
            return Ok(Some(b.bundle_id.clone()));
        }
        let system = self.list_apps(g, true).await?;
        Ok(apps::resolve(app, [&user[..], &system[..]]))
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

#[cfg(test)]
mod tests {
    use super::*;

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
