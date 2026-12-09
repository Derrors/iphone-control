//! Apps: listing, resolving a name to a bundle ID, launching, quitting, opening links

use super::*;

impl Daemon {
    pub(crate) async fn list_apps(&self, g: &mut Inner, include_system: bool) -> crate::error::Result<Vec<AppInfo>> {
        if let Some(a) = g.dev.apps.get(&include_system) {
            return Ok(a.clone());
        }
        let device = g.conn.device.clone().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        let a = device.list_apps(include_system).await?;
        g.dev.apps.insert(include_system, a.clone());
        Ok(a)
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

    pub(super) async fn resolve_cached(&self, g: &mut Inner, app: &str) -> crate::error::Result<Option<String>> {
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
        let r = match self.route(g) {
            Route::Wda { client: w, .. } => w.launch_app(&bid).await?,
            Route::Native => Box::pin(self.native_launch(g, &bid, None)).await?,
            Route::Hid | Route::Unavailable => return Err(wda_unavailable(g)),
        };
        let blocked = matches!(r, Launch::Blocked(_));
        let text = match r {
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
