//! 存到 `state.json` 的状态（不含秘密），以及 WDA 签名描述文件还剩多久

use std::path::Path;
use std::time::SystemTime;

pub use ictl_protocol::{ButtonWays, DetachedWda, DeviceProfile, Persisted, ResignRecord};

/// Daemon-local persistence and screen-size adapter methods for [`Persisted`].
pub(crate) trait PersistedIo: Sized {
    fn load(path: &Path) -> Self;
    fn save(&self, path: &Path);
    async fn save_async(&self, path: std::path::PathBuf);
    async fn try_save_async(&self, path: std::path::PathBuf) -> std::io::Result<()>;
    fn screen_size_for(&self, udid: Option<&str>) -> Option<ictl_device::ScreenSize>;
    fn record_screen_size(&mut self, udid: &str, size: ictl_device::ScreenSize) -> bool;
}

impl PersistedIo for Persisted {
    fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else { return Self::default() };
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            // 损坏时按空状态启动（会显示「WDA 还没签名」），但要留痕
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "state.json 解析失败，按空状态启动：{e}",
                    "Parsing state.json failed, starting with an empty state: {e}"
                )
            );
            Self::default()
        })
    }

    fn save(&self, path: &Path) {
        if let Err(e) = self.try_save(path) {
            tracing::warn!("{}", ictl_l10n::log_trf!("保存 state.json 失败：{e}", "Saving state.json failed: {e}"));
        }
    }

    async fn save_async(&self, path: std::path::PathBuf) {
        if let Err(e) = self.try_save_async(path).await {
            tracing::warn!("{}", ictl_l10n::log_trf!("保存 state.json 失败：{e}", "Saving state.json failed: {e}"));
        }
    }

    async fn try_save_async(&self, path: std::path::PathBuf) -> std::io::Result<()> {
        let snapshot = self.clone();
        tokio::task::spawn_blocking(move || snapshot.try_save(&path)).await.map_err(std::io::Error::other)?
    }

    fn screen_size_for(&self, udid: Option<&str>) -> Option<ictl_device::ScreenSize> {
        self.screen_for(udid).map(|s| ictl_device::ScreenSize { width: s.width, height: s.height })
    }

    fn record_screen_size(&mut self, udid: &str, size: ictl_device::ScreenSize) -> bool {
        self.record_screen(udid, ictl_protocol::ScreenSize { width: size.width, height: size.height })
    }
}

/// 从手机上的描述文件（原始内容）里挑 WDA 的：app-id 是「团队 ID.WDA Bundle ID」（不知道团队 ID 时只看 Bundle ID）、
/// 设备列表里有这台手机，取最晚到期的那份。装过几次会留下几份，旧的过期了也还在
pub fn wda_profile(profiles: &[Vec<u8>], team: Option<&str>, bundle: &str, udid: &str) -> Option<ictl_sign::Profile> {
    profiles
        .iter()
        .filter_map(|p| ictl_sign::Profile::parse(p))
        .filter(|p| {
            p.application_identifier
                .split_once('.')
                .is_some_and(|(t, b)| b == bundle && team.is_none_or(|team| t == team))
                && p.devices.iter().any(|d| d.eq_ignore_ascii_case(udid))
        })
        .max_by_key(|p| p.expires)
}

pub fn wda_profile_expiry(profiles: &[Vec<u8>], team: Option<&str>, bundle: &str, udid: &str) -> Option<SystemTime> {
    wda_profile(profiles, team, bundle, udid).map(|p| p.expires)
}
