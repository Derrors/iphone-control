//! 守护进程核心：唯一持有设备的进程。共享状态、请求分发、快照。
//!
//! 并发模型（全部跑在主循环的 LocalSet 里，单线程协作）：
//! - 设备相关的状态在 `Inner` 里，一把锁串行访问：HID 会话、WDA 会话只能有一个持有者，
//!   也不会出现 toolkit 那种「长请求期间被巡检误判 WDA 挂了」的问题
//! - 每个控制请求一个任务，拿到锁才执行；巡检（`crate::supervise`）拿不到锁就跳过这一轮
//! - 耗时的事不持锁：启动 WDA（含挂开发者镜像，最长约 2 分钟）、重签、会话检查在后台跑，做完再持锁写结果
//! - `status` 读发布出来的快照（watch 通道），不碰锁
//! - 改变手机状态的请求排队超过 [`STALE`] 就放弃，免得点击落到已经变了的屏幕上
//!
//! 分在几个文件里：这里是状态和设备会话的基本操作，`persist` 是存到 `state.json` 的状态和签名描述文件，`dispatch` 是
//! 请求的分流、准入和执行

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ictl_device::{AppInfo, Device, DeviceError, DeviceInfo, Endpoint, Link, Rotation, ScreenSize, Tunnel};
use ictl_unlock::UnlockConfig;
use ictl_wda::{WdaClient, WdaRunner, http::DeviceTransport};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::eventlog::EventLog;
use crate::machine::{Backoff, DeviceState, Misses};
use crate::notify::{self, Dedup, Event};
use crate::protocol::{Delivery, FailureStage, Request, Response};
use crate::supervise::StartOutcome;
use crate::watchdog::Heartbeat;

pub const TICK: Duration = Duration::from_secs(10);
/// 改变手机状态的请求排队超过这么久就放弃
pub const STALE: Duration = Duration::from_secs(30);
/// 长按、滑动的时长上限（秒）：HID 拖动按时长换算采样点，不设上限一个请求就能占住设备很久
pub const MAX_GESTURE_SECONDS: f64 = ictl_protocol::MAX_GESTURE_SECONDS;
/// 等界面稳定、等元素出现的上限（毫秒）：持着设备锁等，不能太久
pub const MAX_WAIT_MS: u64 = 30_000;
/// Longest a JavaScript evaluation in a page may take (`WebEval`)
pub const MAX_WEB_EVAL_MS: u64 = 60_000;

pub(crate) mod conn;
pub(crate) use conn::ConnectionState;
mod dispatch;
pub(crate) use dispatch::{acquire_inner, admit as dispatch_admit, response_device_pub};
pub(crate) mod locks;
mod persist;
pub(crate) use persist::backup_corrupt_file;
#[cfg(test)]
pub(crate) mod tests;
mod unlock;

pub(crate) use dispatch::{TaskCheck, checks_endpoint, checks_screen_gen, in_background};
pub use ictl_protocol::DaemonSnapshot as Snapshot;
pub(crate) use ictl_protocol::{DisplayGeometry, Elsewhere, InstanceIdentity};
pub use persist::DeviceProfile;
#[cfg(test)]
pub(crate) use persist::ResignRecord;
pub(crate) use persist::{ButtonWays, Persisted, wda_profile};

/// 一次请求的附带条件（来自请求里的 [`ictl_protocol::CANCEL_ON_CLOSE`]、[`ictl_protocol::EXPECT_UDID`]）
#[derive(Default)]
pub struct CallCtx {
    /// 调用方断开时收到信号。还在排队等设备锁的请求就不执行了；
    /// 已经开始执行的照常做完（中途打断会留下改了一半的 WDA 设置）
    pub gone: Option<tokio::sync::oneshot::Receiver<()>>,
    /// 正在控制的不是这台就不执行
    pub expect_udid: Option<String>,
    /// The endpoint generation observed at the start of a client operation.
    pub expect_endpoint: Option<String>,
    /// Identity of the measured display used for this coordinate.
    pub expect_view: Option<String>,
    /// Expected foreground app bundle ID (`iphone_batch` with `stop_on_app_change=true`): checked before the user is
    /// asked about a scoped task's action, and again under the device lock before dispatching.
    pub expect_app: Option<String>,
    /// Expected daemon `screen_gen` (`ictl_protocol::EXPECT_SCREEN_GEN`): verified under the device lock right before
    /// dispatching (and re-verified after interactive confirmation).
    pub expect_screen_gen: Option<u64>,
    /// Caller-requested progressive safety control mode (`ictl_protocol::CONTROL_MODE`, via `mode_guarded` envelope).
    pub control_mode: Option<crate::protocol::ControlMode>,
    /// The token of the task this request belongs to ([`ictl_protocol::TASK`])
    pub task: Option<String>,
    /// The task's step it belongs to ([`ictl_protocol::TASK_STEP`])
    pub task_step: Option<u64>,
    /// The process that sent it (the socket's peer), when the system says
    pub peer: Option<u32>,
    /// A poll that gives way to actions ([`ictl_protocol::BACKGROUND`])
    pub background: bool,
    /// A screen stream for a page in low-bandwidth mode ([`ictl_protocol::LOW_BANDWIDTH`])
    pub low_bandwidth: bool,
    /// Someone watches the screen ([`ictl_protocol::WATCHED`])
    pub watched: bool,
}

/// How long an existing verified display geometry may survive a transient incomplete passive sample
/// (e.g. a temporary timeout during a drag) when the observed fields still agree.
pub(crate) const DISPLAY_SAMPLE_GRACE: Duration = Duration::from_secs(30);

/// Where a live interface rotation observation came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RotationSource {
    /// SpringBoard lockdown query (`Device::interface_rotation`)
    SpringBoard,
    /// WebDriverAgent `GET /rotation` (or `WdaClient::display_sample`)
    Wda,
}

/// Records an observed rotation. The coordinates of a tap made in another one no longer say where it landed
fn note_rotation(g: &mut Inner, rotation: Rotation) {
    if g.dev.last_rotation().is_some_and(|(_, old)| old != rotation) {
        g.cache.last_tap = None;
    }
    g.dev.set_last_rotation(rotation);
}

pub(crate) fn update_display_geometry(
    current: &mut Option<DisplayGeometry>,
    measurement: Option<(ScreenSize, Rotation)>,
) -> bool {
    let Some((size, rotation)) = measurement else { return current.take().is_some() };
    let width = size.width;
    let height = size.height;
    let rotation = rotation.degrees();
    if current.as_ref().is_some_and(|v| (v.width, v.height, v.rotation) == (width, height, rotation)) {
        return false;
    }
    *current = Some(DisplayGeometry { id: uuid::Uuid::new_v4().to_string(), width, height, rotation });
    true
}

/// What [`commit_display`] committed: whether the published display geometry changed, and whether a finger was down
/// (its HID session still has to be closed by [`close_hid`], which awaits the phone)
pub(crate) fn commit_display(g: &mut Inner, sample: Option<(ScreenSize, Rotation)>) -> (bool, bool) {
    let had_display = g.dev.display.is_some();
    g.dev.display_verified_at = sample.map(|_| Instant::now());
    if !update_display_geometry(&mut g.dev.display, sample) {
        return (false, false);
    }
    // Only bump screen_gen when an already-measured display geometry changes or clears;
    // initial lazy measurement (`None -> Some(...)`) observes the unchanged screen.
    if had_display {
        g.bump_screen_gen();
    }
    // the touch is retired here, without awaiting the phone: a drag's next Move/Up must be refused as soon as the
    // display changed, even when the read that noticed it is preempted before the HID session is closed
    let touch = g.session.hid.touch_rotation.is_some();
    if touch {
        g.session.hid.clear_active();
    } else if let Some((size, _)) = sample
        && let Some(hid) = g.session.tunnel.as_mut().and_then(Tunnel::open_hid)
    {
        hid.screen = size;
    }
    (true, touch)
}

/// What is known about the device being controlled. Replaced as a whole when that device goes away or changes
/// ([`Daemon::forget_device`]), so a new field can't be left holding the previous device's value.
///
/// Session-scoped screen/action caches live in [`SessionCaches`] (`Inner::cache`) and active HID/touch state
/// lives in [`HidState`] (`SessionState::hid`), so reconnects and HID teardowns reset them as a unit.
#[derive(Default)]
pub(crate) struct PerDevice {
    pub display: Option<DisplayGeometry>,
    /// Last complete measurement; passive partial samples never extend this window.
    pub display_verified_at: Option<Instant>,
    /// 这台手机上的 WDA 描述文件
    pub device_profile: DeviceProfile,
    /// 那份描述文件里没有本机签名私钥的证书（Some(true)）：WDA 是别的机器、旧的数据目录签的，或本机的证书是后来才
    /// 新建的。这时 WDA 起不来多半是签它的证书被吊销了，用本机的证书重签就好（[`Daemon::heal_certificate`]）。
    /// None：不知道（没读到描述文件、本机还没签过名）
    pub foreign_wda: Option<bool>,
    /// 最近一次由 WDA 或 SpringBoard 确认的界面旋转及读取时间。只在短暂掉线时给 HID 使用，不持久化。
    /// 模块私有：外部只读（[`Self::last_rotation`]），写入一律经 [`Daemon::observe_rotation`] /
    /// [`Daemon::record_display_sample`]，确保新方向与已发布 `display` 冲突时立刻作废旧视图令牌。
    last_rotation: Option<(Instant, Rotation)>,
    /// 开发者镜像连续挂载失败次数，到 3 次清缓存重新下载
    pub ddi_failures: u32,
    /// 原生控制就绪后，上次查开发者镜像和无障碍服务还在不在的时间，和接连几次没查成（[`crate::supervise::native::Liveness`]）
    pub alive_checked: Option<Instant>,
    pub alive_misses: u32,
    /// 最近一次经本进程锁屏的时间（自动解锁要等锁屏过渡走完，见 [`crate::tools::LOCK_SETTLE`]）
    pub last_lock: Option<Instant>,
    /// 已缓存的已安装 App 列表（`false` 用户 / `true` 系统），所有读写与清空收口到 [`PerDevice`] 方法，避免绕过刷新冷却
    apps: HashMap<bool, Arc<[AppInfo]>>,
    /// Log capture for `AppLogs` (developer tools), started by the first request
    pub log_capture: Option<crate::devtools::Capture>,
    /// HID 粘贴前存下的剪贴板和粘贴的时间，等着写回（[`Daemon::restore_pasteboard`]）
    pub pending_paste: Option<(Instant, ictl_device::PendingRestore)>,
    /// 原生控制：`axauditd` 重启冷却状态（区分超时不应答与空树，见 [`AxRestartCooldown`]）
    pub ax_restart: AxRestartCooldown,
    /// Whether taking over the WDA another instance left on this device was tried ([`Daemon::take_over_wda`]): once
    /// per device connection
    pub wda_takeover_tried: bool,
    /// How long the request being handled spent unlocking the phone first ([`Daemon::ensure_unlocked`]); taken by
    /// [`Daemon::dispatch`], which says so in the answer
    pub unlocked: Option<Duration>,
    /// 原生控制：进程号 → Bundle ID（前台 App 由无障碍服务给进程号）
    pub bundles: PidCache<String>,
    /// 原生控制：未知前台进程触发 App 列表全量刷新的冷却状态，防止不在 `installation_proxy` 清单里的系统界面进程
    /// （如 `CoreAuthUI`）反复清空并重拉 App 列表
    apps_refresh_cooldown: AppsRefreshCooldown,
    /// `resolve_app` 按归一化查询名的短负缓存（B8）：首次未知名称仍立即重拉，重拉后仍不存在则在短冷却期内直接报未找到，
    /// 避免重复打爆 `list_apps(true)`；安装/卸载/重连调用 [`PerDevice::invalidate_apps`] 时清空
    resolve_misses: AppResolveMissCache,
    /// 原生控制：进程号 → 是不是网页内容进程（WebKit WebContent，网页的元素来自它）
    pub web_pids: PidCache<bool>,
    /// 原生控制（`IPHONE_CONTROL_TYPE_KEYS`）：本设备按键输入读回不符的累计次数；到 3 次改回全部粘贴，切设备或重连时清零
    pub key_misses: u32,
}

impl PerDevice {
    /// Most recently observed interface rotation and when it was read.
    pub(crate) fn last_rotation(&self) -> Option<(Instant, Rotation)> {
        self.last_rotation
    }

    fn set_last_rotation(&mut self, rotation: Rotation) {
        self.last_rotation = Some((Instant::now(), rotation));
    }

    pub(crate) fn cached_apps(&self, include_system: bool) -> Option<&[AppInfo]> {
        self.apps.get(&include_system).map(Arc::as_ref)
    }

    pub(crate) fn has_cached_apps(&self) -> bool {
        !self.apps.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn insert_apps(&mut self, include_system: bool, apps: Vec<AppInfo>) {
        self.apps.insert(include_system, Arc::from(apps));
    }

    #[cfg(test)]
    pub(crate) fn cached_app_buckets(&self) -> usize {
        self.apps.len()
    }

    /// Returns cached apps for `include_system`, or calls `fetch` once and caches the result.
    pub(crate) async fn ensure_apps<F>(&mut self, include_system: bool, fetch: F) -> crate::error::Result<&[AppInfo]>
    where
        F: AsyncFnOnce(bool) -> crate::error::Result<Vec<AppInfo>>,
    {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.apps.entry(include_system) {
            let fetched = fetch(include_system).await?;
            entry.insert(Arc::from(fetched));
        }
        Ok(self.apps.get(&include_system).map(Arc::as_ref).unwrap_or(&[]))
    }

    /// Like [`Self::ensure_apps`], returning a cheaply cloned `Arc<[AppInfo]>` so callers can hold user and system
    /// lists together without cloning every `AppInfo`.
    pub(crate) async fn ensure_apps_arc<F>(
        &mut self,
        include_system: bool,
        fetch: F,
    ) -> crate::error::Result<Arc<[AppInfo]>>
    where
        F: AsyncFnOnce(bool) -> crate::error::Result<Vec<AppInfo>>,
    {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.apps.entry(include_system) {
            let fetched = fetch(include_system).await?;
            entry.insert(Arc::from(fetched));
        }
        Ok(self.apps.get(&include_system).map(Arc::clone).unwrap_or_else(|| Arc::from([])))
    }

    /// Clears cached installed-app lists, the miss-refresh cooldown, and negative name-resolution entries
    /// (called after install, uninstall, or reconnect so newly installed apps resolve immediately).
    pub(crate) fn invalidate_apps(&mut self) {
        self.apps.clear();
        self.apps_refresh_cooldown.clear();
        self.resolve_misses.clear();
    }

    /// Clears only the cached installed-app lists before a single `resolve_app` miss refresh, preserving negative
    /// resolution entries for other names and `apps_refresh_cooldown`.
    pub(crate) fn clear_cached_apps_only(&mut self) {
        self.apps.clear();
    }

    pub(crate) fn is_resolve_miss_cached(&self, app: &str, now: Instant) -> bool {
        self.resolve_misses.is_fresh(app, now)
    }

    pub(crate) fn record_resolve_miss(&mut self, app: &str, now: Instant) {
        self.resolve_misses.record(app, now);
    }

    pub(crate) fn clear_resolve_miss(&mut self, app: &str) {
        self.resolve_misses.remove(app);
    }

    #[cfg(test)]
    pub(crate) fn resolve_miss_count(&self) -> usize {
        self.resolve_misses.len()
    }

    /// Clears cached app lists for a single miss-triggered refresh if [`AppsRefreshCooldown::REFRESH_COOLDOWN`] has
    /// elapsed, preserving the newly recorded cooldown timestamp so repeated misses stay throttled.
    #[cfg(test)]
    pub(crate) fn try_refresh_apps(&mut self, now: Instant) -> bool {
        self.try_refresh_apps_buckets(now, true, true)
    }

    /// Clears only the stale app buckets (`clear_user`, `clear_system`) for a single miss-triggered refresh if
    /// [`AppsRefreshCooldown::REFRESH_COOLDOWN`] has elapsed, preserving any bucket just fetched fresh in the same call.
    pub(crate) fn try_refresh_apps_buckets(&mut self, now: Instant, clear_user: bool, clear_system: bool) -> bool {
        if (!clear_user && !clear_system) || !self.apps_refresh_cooldown.try_start_refresh(now) {
            return false;
        }
        if clear_user {
            self.apps.remove(&false);
        }
        if clear_system {
            self.apps.remove(&true);
        }
        true
    }
}

/// Short bounded negative cache for confirmed `resolve_app` misses (B8).
///
/// Keyed by `app.to_lowercase()` (matching `apps::resolve`'s case-insensitive substring comparison without collapsing
/// leading/trailing spaces that `apps::resolve` distinguishes), bounded to [`Self::MAX_ENTRIES`] entries, and cleared
/// whenever [`PerDevice::invalidate_apps`] runs. Only confirmed `Ok(None)` misses are recorded — transport errors are
/// never cached.
#[derive(Debug, Default)]
pub(crate) struct AppResolveMissCache {
    entries: HashMap<String, Instant>,
}

impl AppResolveMissCache {
    pub(crate) const TTL: Duration = Duration::from_secs(10);
    pub(crate) const MAX_ENTRIES: usize = 64;

    fn normalize(app: &str) -> String {
        app.to_lowercase()
    }

    pub(crate) fn is_fresh(&self, app: &str, now: Instant) -> bool {
        let key = Self::normalize(app);
        self.entries.get(&key).is_some_and(|&ts| now.saturating_duration_since(ts) < Self::TTL)
    }

    pub(crate) fn record(&mut self, app: &str, now: Instant) {
        let key = Self::normalize(app);
        self.entries.retain(|_, &mut ts| now.saturating_duration_since(ts) < Self::TTL);
        if !self.entries.contains_key(&key)
            && self.entries.len() >= Self::MAX_ENTRIES
            && let Some(oldest) = self.entries.iter().min_by_key(|(_, ts)| **ts).map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(key, now);
    }

    pub(crate) fn remove(&mut self, app: &str) {
        self.entries.remove(&Self::normalize(app));
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Bounded cooldown on miss-triggered app-list refreshes so non-listed system UI helpers (e.g. `CoreAuthUI`) cannot
/// trigger repeated `installation_proxy` storms while newly installed apps are picked up within at most
/// [`Self::REFRESH_COOLDOWN`] (or immediately after [`PerDevice::invalidate_apps`]).
#[derive(Debug, Default)]
pub(crate) struct AppsRefreshCooldown {
    last_apps_clear: Option<Instant>,
}

impl AppsRefreshCooldown {
    pub(crate) const REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

    /// Returns `true` and records `now` if refreshing the app cache is permitted outside [`Self::REFRESH_COOLDOWN`].
    pub(crate) fn try_start_refresh(&mut self, now: Instant) -> bool {
        if self.last_apps_clear.is_some_and(|t| now.saturating_duration_since(t) < Self::REFRESH_COOLDOWN) {
            return false;
        }
        self.last_apps_clear = Some(now);
        true
    }

    pub(crate) fn clear(&mut self) {
        self.last_apps_clear = None;
    }
}

/// Cooldown state for restarting `axauditd` on the phone (`AX_RESTART_EVERY`):
/// - For [`ictl_device::AxStuckKind::Unanswered`] (timeout/no reply): if at least one AX call succeeded since the
///   previous restart, `axauditd` clearly recovered and a new timeout is a fresh deadlock, so restarting again is
///   allowed immediately; consecutive unanswered failures without an intervening success still wait out `cooldown`.
/// - For [`ictl_device::AxStuckKind::EmptyTree`] (`nothing_read`): always enforces `cooldown` even if SpringBoard or
///   `frontmost_app` reads succeeded in between, preventing restart loops in iOS's "all apps read empty" failure mode.
#[derive(Debug, Default)]
pub struct AxRestartCooldown {
    last_restart: Option<Instant>,
    answered_since_restart: bool,
}

impl AxRestartCooldown {
    /// Checks whether restarting `axauditd` is allowed under `cooldown` and, if so, atomically records the restart
    /// timestamp and clears `answered_since_restart` so callers cannot check without recording.
    pub(crate) fn try_restart(&mut self, kind: ictl_device::AxStuckKind, now: Instant, cooldown: Duration) -> bool {
        let allowed = match self.last_restart {
            None => true,
            Some(t) if now.saturating_duration_since(t) >= cooldown => true,
            Some(_) => match kind {
                ictl_device::AxStuckKind::Unanswered | ictl_device::AxStuckKind::HandshakeUnanswered => {
                    self.answered_since_restart
                }
                ictl_device::AxStuckKind::EmptyTree => false,
            },
        };
        if allowed {
            self.last_restart = Some(now);
            self.answered_since_restart = false;
        }
        allowed
    }

    pub(crate) fn record_success(&mut self) {
        self.answered_since_restart = true;
    }
}

/// What a process of the phone is, by its number, for a while ([`PidCache::FOR`]). A number is given to another
/// process only once the phone has gone through all of them (iOS: up to 99999), which takes far longer than that; kept
/// for good, an entry could name an app that is long gone, and a task's scope would go by it (a daemon runs for weeks)
#[derive(Debug)]
pub struct PidCache<V> {
    entries: HashMap<i64, (Instant, V)>,
}

impl<V> Default for PidCache<V> {
    fn default() -> Self {
        Self { entries: HashMap::new() }
    }
}

impl<V> PidCache<V> {
    pub const FOR: Duration = Duration::from_secs(10 * 60);
    /// More than this and it starts again (processes come and go)
    const MAX: usize = 200;

    pub fn get(&self, pid: i64) -> Option<&V> {
        self.get_at(pid, Instant::now())
    }

    fn get_at(&self, pid: i64, now: Instant) -> Option<&V> {
        self.entries.get(&pid).filter(|(at, _)| now.saturating_duration_since(*at) < Self::FOR).map(|(_, v)| v)
    }

    pub fn insert(&mut self, pid: i64, v: V) {
        self.insert_at(pid, v, Instant::now());
    }

    fn insert_at(&mut self, pid: i64, v: V, now: Instant) {
        // an entry renewed takes no room
        if self.entries.len() >= Self::MAX && !self.entries.contains_key(&pid) {
            self.entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < Self::FOR);
            if self.entries.len() >= Self::MAX {
                self.entries.clear();
            }
        }
        self.entries.insert(pid, (now, v));
    }

    pub fn remove(&mut self, pid: i64) {
        self.entries.remove(&pid);
    }
}

/// What preparing a phone for native control gives: the developer disk image's version if it was mounted just now,
/// what became of the WDA launched in the background earlier (if one was recorded for it), and an already-open tunnel
/// to reuse when the DDI was already mounted; failed, whether it was the mount itself.
pub(crate) type Prepared = std::result::Result<
    (Option<String>, Option<(String, crate::detached::StoppedWda)>, Option<Box<Tunnel>>),
    (DeviceError, bool),
>;

/// The last decoded screenshot captured while waiting for the screen to settle ([`SessionCaches::screenshot`]):
/// reused by a following `then=screenshot` within its `max_age_ms` window to avoid both a second full-screen fetch
/// and a second PNG decode + thumbnail pass
#[derive(Clone)]
pub(crate) struct CachedShot {
    pub at: Instant,
    pub img: Arc<ictl_imaging::DecodedImage>,
    pub thumb: Vec<u8>,
    pub png_len: usize,
    pub via: &'static str,
    /// Confirmed foreground bundle ID at capture time; `None` if unidentified. Never populated for protected apps,
    /// and restricted callers refuse to reuse entries whose `foreground_bundle` is `None` or protected (`1A`).
    pub foreground_bundle: Option<String>,
}

/// A read taken as a swiped list stopped ([`SessionCaches::swiped_tree`])
pub(crate) struct Swiped<T> {
    pub at: Instant,
    pub read: T,
    /// Two reads in a row agreed the list stood still. A screen with few elements isn't waited for: its single read
    /// only serves as a starting point for waiting, not as the screen now
    pub still: bool,
}

impl<T> Swiped<T> {
    pub fn now(read: T, still: bool) -> Self {
        Self { at: Instant::now(), read, still }
    }
}

/// Ephemeral state bound to the active CoreDevice tunnel's HID media stream and in-progress touch gestures.
///
/// Cross-session recovery ledgers ([`SessionState::hid_orphans`], [`SessionState::hid_lost_here`],
/// [`SessionState::lost_contact`]) deliberately live outside this struct so [`Self::clear_active`] and
/// [`Self::reset`] never discard recovery records needed when the device reconnects.
#[derive(Default)]
pub(crate) struct HidState {
    /// HID 会话最近一次使用的时间；空闲超过 [`crate::supervise::HID_IDLE`] 就关掉（它持有屏幕媒体流）
    pub used: Option<Instant>,
    /// When [`close_hid`] last closed an open HID session, or a lock-screen read made with it closed ended: the next
    /// session isn't opened before [`HID_REOPEN_GAP`]
    pub closed_at: Option<Instant>,
    /// The marker of the HID session open now ([`crate::hidmark`]), removed when it closes properly
    pub marker: Option<std::path::PathBuf>,
    /// The orientation of the finger the web viewer is moving (`Request::Touch`), worked out when it touched down
    pub touch_rotation: Option<Rotation>,
    /// Device id of the active `Request::Touch` finger
    pub touch_device_id: Option<u32>,
    /// Short-idle keepalive `ffmpeg` thumbnail decoder bound to the current HID `ScreenFeed`
    pub feed_decoder: Option<crate::tools::feed_settle::FeedDecoder>,
}

impl HidState {
    /// Clears state tied to an active HID media stream / touch gesture while the underlying tunnel may remain open
    /// ([`close_hid`]). Preserves [`Self::closed_at`] (for [`HID_REOPEN_GAP`] on the same tunnel) and
    /// [`Self::marker`] (taken by [`hid_closed`] once close confirmation is known).
    pub(crate) fn clear_active(&mut self) {
        self.feed_decoder = None;
        self.touch_rotation = None;
        self.touch_device_id = None;
        self.used = None;
    }

    /// Full reset when the tunnel or session is torn down ([`close_tunnel_only`], [`Daemon::drop_session`]):
    /// clears active HID/touch state and [`Self::closed_at`] (the next session will run on a new tunnel).
    /// Preserves [`Self::marker`] until [`hid_closed`] consumes it.
    pub(crate) fn reset(&mut self) {
        self.clear_active();
        self.closed_at = None;
    }
}

/// Active transport and control sessions (CoreDevice tunnel, WDA, HID, AX, background bring-up, screen viewers).
pub(crate) struct SessionState {
    /// HID 和截图用的隧道（HID 会话归它所有）
    pub tunnel: Option<Tunnel>,
    pub runner: Option<WdaRunner>,
    pub wda: Option<WdaClient<DeviceTransport>>,
    /// Timestamp when `WdaRunner::attach` / `attach_for_pid` just confirmed `/status` ready; consumed once by
    /// `Daemon::online` within 1 s to skip a duplicate same-second `GET /status`.
    pub wda_attached_at: Option<Instant>,
    /// 后台启动 WDA 的任务（含挂开发者镜像），巡检里收结果
    pub starting: Option<JoinHandle<StartOutcome>>,
    /// 原生控制：后台挂开发者镜像（结果：挂上的版本，已挂载为 None；失败时带上「是不是挂载这一步」）
    pub preparing: Option<JoinHandle<Prepared>>,
    pub wda_misses: Misses,
    pub backoff: Backoff,
    /// Ephemeral HID media/touch state for the current tunnel
    pub hid: HidState,
    /// Phones an earlier daemon left "viewed remotely" (it ended with a HID session open), and the tries at clearing
    /// that so far ([`crate::hidmark`]). Cross-session ledger: survives [`HidState::reset`] and [`Daemon::forget_device`].
    pub hid_orphans: HashMap<String, u32>,
    /// Of [`Self::hid_orphans`], the phones this daemon left so: a session it couldn't stop (the connection was gone
    /// at a handoff, an unplug or `wifi off`), not an earlier daemon's exit. Said differently when cleared
    pub hid_lost_here: HashSet<String>,
    /// One or more fingers left down by a HID session lost with its connection (their release never arrived), by
    /// phone, in HID coordinates `(identity, x, y)`: their gesture is finished when the next session opens
    /// ([`ictl_device::HidSession::finish_contacts`]).
    /// Cross-session ledger: survives [`HidState::reset`] and [`Daemon::forget_device`].
    pub lost_contact: Option<LostContacts>,
    /// 原生控制：无障碍会话最近一次使用的时间；空闲超过 [`crate::supervise::AX_IDLE`] 就关掉
    pub ax_used: Option<Instant>,
    /// Control pages watching the screen media stream (`screen.rs`): while there are any, the HID session (which owns
    /// the stream) stays open however long it is idle
    pub screen_viewers: usize,
    /// Of those, the pages in low-bandwidth mode ([`ictl_protocol::LOW_BANDWIDTH`]): while there are any, the HID
    /// session's video is capped at [`ictl_device::LOW_BANDWIDTH_BITRATE`]
    pub low_bandwidth_viewers: usize,
}

/// Device UDID and confirmed HID contacts `(identity, x, y)` left down when a HID session dropped unexpectedly.
pub(crate) type LostContacts = (String, Vec<(u8, u16, u16)>);

/// Short-lived screen, observation, unlock-TTL, and sparse-app caches invalidated together on session teardown,
/// wireless sleep, or app uninstall ([`Self::reset`]).
#[derive(Default)]
pub(crate) struct SessionCaches {
    /// 最近一次读到的元素树。只在调用方允许（max_age_ms）时复用；改变界面的操作做完就清掉
    pub elements: Option<(Instant, ictl_ui::Tree)>,
    /// 最近一次等稳定时拉回来的原始 PNG 截图。只在调用方允许（max_age_ms）时复用；操作开始或会话重置时清掉
    pub screenshot: Option<CachedShot>,
    /// 最近一次成功点击、长按的落点（单位：点，含按名字点击），供 `iphone_screenshot(mark_last_tap=true)` 标注。只对落点
    /// 所在的界面有意义：下一个会改变界面的操作开始时（[`dispatch::leaves_last_tap`] 除外）、界面旋转、锁屏、解锁、
    /// 换设备时清除
    pub last_tap: Option<(f64, f64)>,
    /// 滑动等列表停下时最后读到的树（[`crate::tools`] 的 `settle` 拿来当比较的起点）
    pub swiped_tree: Option<Swiped<ictl_ui::Tree>>,
    /// The same under native control: the frontmost app's last read once the list stopped, without what SpringBoard
    /// shows over it (that is read once by whoever uses it)
    pub swiped_snap: Option<Swiped<ictl_device::ax::AxScreen>>,
    /// 原生控制：已确认只有极少无障碍元素（游戏、地图等）的前台非 SpringBoard 进程号与确认时间（按 [`PidCache::FOR`] 过期）；
    /// 后续判稳确认仍是这个进程且元素仍很少时跳过 300 毫秒二次复核，保留 App 与 SpringBoard 弹窗并直接进入画面判稳
    pub sparse_pid: Option<(Instant, i64)>,
    /// Last confirmed unlocked time for short-TTL unlock check deduplication (cleared on lock/reconnect/error)
    pub unlocked_at: Option<Instant>,
    /// 上一个操作做完以后读过的界面（元素树、截图的指纹）
    pub seen: crate::tools::Seen,
    /// 最近一个操作开始前的界面：操作做完、界面稳定时和它比，告诉调用方界面变没变（`Daemon::settle`）。
    /// 按名字点击会在点之前读树，用那棵树
    pub before_action: Option<crate::tools::Seen>,
    /// 最近一个操作原样是什么（请求的 JSON），和它连续几次做完界面都没变：同一个操作原样重做、界面还是不变，
    /// 结果里说是第几次了（[`crate::tools::Repeats`]）
    pub repeats: crate::tools::Repeats,
    /// 最近一个操作开始的时间：原生控制等界面稳定时，从这之后的推送算起
    pub acted_at: Option<Instant>,
    /// When the last action finished going out: a tree cached before it was read while the action was still being
    /// sent, so it is of the screen before that action (see [`Self::after_last_action`])
    pub acted_sent_at: Option<Instant>,
    /// Native control with `IPHONE_CONTROL_TAP_KNOWN`: the last read of the app in front. Unlike `elements` it
    /// outlives the actions that follow: a tap by text whose target is in it, and checks out alone and on top, goes by
    /// it instead of reading the screen (`known_target`). Forgotten when another app is launched or a URL opened
    pub read: Option<LastRead>,
    /// Native control with `IPHONE_CONTROL_TYPE_KEYS`: the text field the last tap by text was on, or the last
    /// typing went into, and when. Typing that follows asks that field alone whether it is being edited (waiting for it
    /// a moment after a tap) instead of reading the screen. Forgotten with any other action
    pub typing_into: Option<(Instant, ictl_ax::ObjectRef)>,
}

/// A read of the app in front ([`SessionCaches::read`], also kept for `IPHONE_CONTROL_TYPE_KEYS`): its tree, and its elements with the references to ask them
/// again by, from the same read
pub(crate) struct LastRead {
    pub at: Instant,
    pub tree: ictl_ui::Tree,
    pub refs: Vec<ictl_ax::node::ElementRef>,
    /// The process of the app read
    pub pid: i64,
}

impl SessionCaches {
    /// Resets every session-scoped cache field to its default empty state.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether a tree read at `at` can be taken as the screen as it is after the last action. An action reads the
    /// screen it taps by name before it sends anything: that tree is newer than `acted_at` and still of the screen
    /// before the action, so it is only good for a reuse the caller asked for by `max_age_ms`, not for an implicit
    /// post-action wait.
    pub(crate) fn after_last_action(&self, at: Instant) -> bool {
        self.acted_at.is_none_or(|acted| at >= acted) && self.acted_sent_at.is_none_or(|sent| at >= sent)
    }
}

/// Background signing health, automatic re-signing cadence, and notification deduplication.
pub(crate) struct UpkeepState {
    pub dedup: Dedup,
    /// 各设备证书自愈冷却截止时刻（按大写 UDID，换设备、重插也记着）：拿到确定结论（证书健康或决定重签）后冷却
    /// [`crate::supervise::resign::CERT_HEAL_EVERY`]，联网查不到时短冷却 [`crate::supervise::resign::CERT_HEAL_RETRY_AFTER_UNKNOWN`]
    pub cert_heals: HashMap<String, Instant>,
    /// 本机的签名证书还在不在团队里，和查的时间（会话检查、自动重签前联网查；doctor 显示它，不在持锁时联网）
    pub own_cert: Option<(Instant, bool)>,
    pub next_resign: Instant,
}

pub(crate) struct Inner {
    pub persisted: Persisted,
    pub dev: PerDevice,
    pub conn: ConnectionState,
    pub session: SessionState,
    pub cache: SessionCaches,
    pub upkeep: UpkeepState,
    /// Monotonically increasing screen-observation generation (starts at 1, never resets to 0).
    /// Bumped on every state-mutating action (unless confirmed `Delivery::NotSent`), unlock/lock transition,
    /// display/rotation geometry change, device switch, or session/tunnel reset.
    pub(crate) screen_gen: u64,
}

impl Inner {
    /// True while switching links or holding a briefly missing wireless phone in its grace window.
    pub(crate) fn waiting(&self) -> bool {
        self.conn.handoff.is_some() || (self.conn.device().is_some() && self.conn.missing.is_some())
    }

    /// Advances [`Self::screen_gen`] monotonically and returns the new generation.
    pub(crate) fn bump_screen_gen(&mut self) -> u64 {
        self.screen_gen = self.screen_gen.saturating_add(1).max(1);
        self.screen_gen
    }
}

pub struct Daemon {
    pub cfg: Config,
    pub log: EventLog,
    pub(crate) inner: locks::InnerLock,
    snap: watch::Sender<Snapshot>,
    /// Replacing the published WDA route also ends the viewer streams using the old session.
    pub(crate) mjpeg_route: watch::Sender<Option<crate::mjpeg::PublishedRoute>>,
    pub(crate) mux_session: watch::Sender<u64>,
    /// The kept Web Inspector connection (developer tools), separate from `inner` so a slow page doesn't hold up
    /// taps and screenshots; see [`crate::web`]
    pub(crate) web: Mutex<Option<crate::web::WebConn>>,
    pub(crate) heartbeat: crate::watchdog::Heartbeat,
    /// AI tasks: who may act on the phone while one runs (see [`ictl_tasks`])
    pub(crate) tasks: ictl_tasks::Tasks,
    /// Realtime viewer screen-annotation hub (`2E`): broadcasts validated, redacted overlay events in `< 5 ms`.
    pub(crate) annotations: crate::annotate::AnnotationHub,
    /// A supervision round is due now, not at the next [`TICK`]: starting WDA finished, so its outcome is taken
    /// (ready seconds sooner after a restart or a hang)
    pub(crate) wake: Arc<tokio::sync::Notify>,
    /// Actions waiting for the device lock: a background check doesn't start while there are any
    /// ([`ictl_protocol::BACKGROUND`])
    pub(crate) waiting: std::sync::atomic::AtomicUsize,
    /// An action started waiting: a background check that runs gives the phone up
    give_way: tokio::sync::Notify,
    /// When the last action was done: background checks wait for a quiet moment (`dispatch::quiet_before`)
    last_action: std::sync::Mutex<Option<Instant>>,
    /// Details of devices other than the controlled one, read in the background (a lockdown query can take up to
    /// 15 s, which the device lock shouldn't wait for); taken into [`ConnectionState::infos`] at the next round
    pub(crate) probed: crate::devices::Probed,
    /// Shared interface-rotation sampler for screen video viewers ([`crate::screen::RotationWatcher`])
    pub(crate) rotation: Arc<crate::screen::RotationWatcher>,
    /// Last time a non-WouldBlock maintenance lock error was recorded in the event log (rate-limited to avoid spam)
    pub(crate) maintenance_err_logged: std::sync::Mutex<Option<Instant>>,
    /// New at every start ([`InstanceIdentity::boot_id`])
    pub(crate) boot_id: String,
    /// Work on the device without the device lock, and switching devices ([`crate::admission`])
    pub(crate) gate: Arc<crate::admission::Gate>,
    /// A re-signing/install thread is currently running (cleared via RAII [`crate::supervise::resign::ResignGuard`],
    /// even if the requesting future is cancelled or the blocking task panics).
    pub(crate) resigning: Arc<std::sync::atomic::AtomicBool>,
    /// Devices with an in-flight `heal_certificate` check/run (normalized uppercase UDID); deduplicates concurrent
    /// heal tasks without burning the 6-hour `cert_heals` cooldown before a re-sign is actually initiated.
    pub(crate) cert_healing: std::sync::Mutex<HashSet<String>>,
    /// Held while the selected device changes, and while a task is opened (docs/dev/multi-instance-plan.md 4.1):
    /// private to [`locks`] so callers only acquire it through the `select_latch -> inner` entry points.
    pub(super) select_lock: locks::SelectLock,
    /// Background probe-lease retry coordinator ([`crate::claim::Claimer`]).
    pub(crate) claimer: Arc<crate::claim::Claimer>,
    /// Monotonic sequence counter for `Request::AppLogs` entries across log-capture restarts (`2B`).
    pub(crate) next_log_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Highest publicly visible `AppLogs` cursor exposed to restricted callers (anti-side-channel ceiling for
    /// `cursor_reset` across idle capture restarts without leaking protected-process log counts).
    pub(crate) exposed_public_log_cursor: Arc<std::sync::atomic::AtomicU64>,
    /// At most this many other devices' details are read at once
    pub(crate) probes: Arc<tokio::sync::Semaphore>,
    /// The `wda-bridge` connections open ([`crate::forward`])
    pub(crate) forwards: Arc<crate::forward::Forwards>,
    /// Tasks being opened now ([`Snapshot::task_opening`])
    pub(crate) task_opening: std::sync::atomic::AtomicUsize,
    /// Counts the selections written since the start ([`InstanceIdentity::selection_generation`])
    pub(crate) selection_generation: std::sync::atomic::AtomicU64,
    /// Owned Wi-Fi Bonjour discovery and heartbeat supervisor (started lazily when any Wi-Fi device is enrolled).
    pub(crate) discovery: std::sync::Mutex<Option<ictl_device::discovery::Discovery>>,
    /// Multi-instance registry scanner separating fresh disk reads (`fresh_scan`) from stat-cached hot reads (`cached_scan`).
    pub(crate) registry: crate::registry::Registry,
    /// Unified shutdown cancellation token and managed background task groups ([`crate::bg::BackgroundTasks`]).
    pub(crate) bg: crate::bg::BackgroundTasks,
    /// Unit-test stand-in for host lockdown pairing records (see `switch::has_pairing_record`)
    #[cfg(test)]
    pub(crate) test_paired_udids: std::sync::Mutex<Vec<String>>,
    /// Test-only async barrier/resolver for `uninstall_target_of` so unit tests can pause/takeover/stop a task while
    /// app resolution is in flight and assert no uninstall request reaches the simulated device.
    #[cfg(test)]
    pub(crate) test_uninstall_resolve: std::sync::Mutex<Option<UninstallResolveHook>>,
    /// Test-only mock device sink capturing `install:<path>` / `uninstall:<bid>` calls right at device submission.
    #[cfg(test)]
    pub(crate) test_device_ops: std::sync::Mutex<Option<Arc<std::sync::Mutex<Vec<String>>>>>,
    /// Test-only Web Inspector backend (`list_pages` + `evaluate`) so unit tests exercise the full production
    /// `Lane::Web` + `Daemon::web_eval` (`pick`, task confirmation gate, anti-TOCTOU check, and result formatting)
    /// without a real Web Inspector device.
    #[cfg(test)]
    pub(crate) test_web_eval: std::sync::Mutex<Option<TestWebBackend>>,
    /// Test-only interceptor for `Daemon::check_own_certificate` so cert-heal cooldown tests run without network calls.
    #[cfg(test)]
    pub(crate) test_check_own_cert: std::sync::Mutex<Option<TestCheckOwnCertHook>>,
    /// Test-only notifier fired right before `select_admitted` awaits `select_latch`.
    #[cfg(test)]
    pub(crate) test_select_entering_latch: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Test-only hook for [`Daemon::native_rotation`] (SpringBoardServices `interface_rotation`).
    #[cfg(test)]
    pub(crate) test_interface_rotation: std::sync::Mutex<Option<TestInterfaceRotationHook>>,
    /// Test-only log of device UDIDs evaluated by [`Daemon::maybe_block_identity`].
    #[cfg(test)]
    pub(crate) test_identity_checks: std::sync::Mutex<Vec<String>>,
    /// Generation counter coalescing debounced full-bitrate HID upgrades when low-bandwidth viewers exit (A6-b).
    pub(crate) low_bw_upgrade_gen: std::sync::atomic::AtomicU64,
    /// Generation counter coalescing debounced HID teardown when the last viewer exits under `audio_only` mode (2C).
    pub(crate) media_downgrade_gen: std::sync::atomic::AtomicU64,
    /// Test-only I/O backend for `doctor` (`list_endpoints` + `Device::wifi_connections`) so unit tests exercise the
    /// full production `Lane::Doctor` lock segmentation, lease handling, and generation verification without real USB
    /// or Wi-Fi devices.
    #[cfg(test)]
    pub(crate) test_doctor: std::sync::Mutex<Option<TestDoctorBackend>>,
    /// Test-only simulation flag for a lower-bitrate open HID session in `screen.rs` debounce tests (A6-b).
    #[cfg(test)]
    pub(crate) test_hid_bitrate_below_full: std::sync::atomic::AtomicBool,
    /// Test-only counter of full-bitrate upgrade `close_hid` triggers executed by `Viewer::drop` (A6-b).
    #[cfg(test)]
    pub(crate) test_low_bw_upgrade_closes: std::sync::atomic::AtomicUsize,
    /// Test-only simulation flag for an open full-video HID session in `audio_only` downgrade debounce tests (2C).
    #[cfg(test)]
    pub(crate) test_hid_full_media_open: std::sync::atomic::AtomicBool,
    /// Test-only simulation flag for an active finger-down HID contact in `audio_only` downgrade debounce tests (2C).
    #[cfg(test)]
    pub(crate) test_hid_contact_down: std::sync::atomic::AtomicBool,
    /// Test-only counter of `audio_only` downgrade `close_hid` triggers executed by `Viewer::drop` (2C).
    #[cfg(test)]
    pub(crate) test_media_downgrade_closes: std::sync::atomic::AtomicUsize,
    /// Test-only simulation flag treating the native HID session as open in `WaitAuth` Phase 1 tests (`1E` M20).
    #[cfg(test)]
    pub(crate) test_wait_auth_hid_open: std::sync::atomic::AtomicBool,
    /// Test-only counter of `WaitAuth` Phase 1 `close_hid` calls (`1E` M20).
    #[cfg(test)]
    pub(crate) test_wait_auth_hid_closes: std::sync::atomic::AtomicUsize,
    /// Test-only scripted `(Tree, Option<AxScreen>)` queue for `Daemon::search_scroll_with` so `tap_element(scroll)`
    /// unit tests exercise real post-scroll settling, overlay attachment, and foreground-PID verification.
    #[cfg(test)]
    pub(crate) test_search_scroll: std::sync::Mutex<std::collections::VecDeque<TestScrollStep>>,
    /// Serializes off-lock `Lane::Apart` AFC file transfers (`AfcPull` / `AfcPush`) without blocking `self.inner`.
    pub(crate) afc_lock: tokio::sync::Mutex<()>,
    /// Test-only crash-report backend (`list` + `read`) so unit tests exercise `Lane::Apart` + `Daemon::crash_reports`
    /// privacy filtering, `.ips` header `bundleID` checks, and OTP redaction without a real USB device.
    #[cfg(test)]
    pub(crate) test_crash_reports: std::sync::Mutex<Option<TestCrashBackend>>,
    /// Test-only AFC transport backend so unit tests exercise `Lane::Apart`, host sandbox containment, SHA-256, and
    /// `scope_check` without a physical USB/Wi-Fi device.
    #[cfg(test)]
    pub(crate) test_afc: std::sync::Mutex<Option<crate::afc::TestAfcBackend>>,
    /// Test-only hook for [`Daemon::native_ax_press`] (`2D-2`).
    #[cfg(test)]
    pub(crate) test_ax_press: std::sync::Mutex<Option<TestAxPressHook>>,
    /// Test-only counter of [`Daemon::capture_thumb`] invocations (verifies shutdown short-circuits skip PNG capture).
    #[cfg(test)]
    pub(crate) test_capture_thumb_calls: std::sync::atomic::AtomicUsize,
    /// Test-only environment secret resolver for `iphone_fill_secret` so concurrent tests never mutate process env.
    #[cfg(test)]
    pub(crate) test_secret_lookup: std::sync::Mutex<Option<crate::tools::secret::TestSecretLookup>>,
    /// Test-only counter of [`Daemon::scrub_secret_pasteboard`] invocations (verifies shutdown & due_only scrubbing).
    #[cfg(test)]
    pub(crate) test_secret_scrub_calls: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
pub(crate) type TestAxPressHook = Arc<dyn Fn(ictl_ax::ObjectRef) -> ictl_device::Result<()> + Send + Sync>;

#[cfg(test)]
pub(crate) type TestScrollStep = crate::error::Result<(ictl_ui::Tree, Option<ictl_device::ax::AxScreen>)>;

#[cfg(test)]
pub(crate) struct TestWaiting<'a>(&'a Daemon);

#[cfg(test)]
impl Drop for TestWaiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) type TestDoctorEndpointsFn = dyn Fn() -> Result<Vec<Endpoint>, String> + Send + Sync;

#[cfg(test)]
pub(crate) type TestDoctorWifiProbeFn = dyn Fn(Device) -> std::pin::Pin<Box<dyn std::future::Future<Output = ictl_device::Result<bool>> + Send>>
    + Send
    + Sync;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestDoctorBackend {
    pub(crate) endpoints: Arc<TestDoctorEndpointsFn>,
    pub(crate) wifi_connections: Arc<TestDoctorWifiProbeFn>,
}

#[cfg(test)]
pub(crate) type TestWebListPagesFn =
    dyn Fn() -> crate::error::Result<(Vec<ictl_webinspector::App>, Vec<ictl_webinspector::Page>)> + Send + Sync;

#[cfg(test)]
pub(crate) type TestWebEvalFn = dyn Fn(&ictl_webinspector::Page, &str, Duration) -> Result<ictl_webinspector::Eval, ictl_webinspector::Error>
    + Send
    + Sync;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestWebBackend {
    pub(crate) list_pages: Arc<TestWebListPagesFn>,
    pub(crate) evaluate: Arc<TestWebEvalFn>,
}

#[cfg(test)]
pub(crate) type TestCrashListFn = dyn Fn() -> crate::error::Result<Vec<String>> + Send + Sync;

#[cfg(test)]
pub(crate) type TestCrashReadFn = dyn Fn(&str) -> crate::error::Result<Vec<u8>> + Send + Sync;

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestCrashBackend {
    pub(crate) list: Arc<TestCrashListFn>,
    pub(crate) read: Arc<TestCrashReadFn>,
}

#[cfg(test)]
pub(crate) type TestCheckOwnCertHook = Arc<dyn Fn() -> Option<bool> + Send + Sync>;

#[cfg(test)]
pub(crate) type TestInterfaceRotationHook = Arc<dyn Fn() -> Option<Rotation> + Send + Sync>;

#[cfg(test)]
pub(crate) struct UninstallResolveHook {
    pub(crate) entered: Arc<tokio::sync::Notify>,
    pub(crate) release: Arc<tokio::sync::Notify>,
    pub(crate) bundle_id: String,
}

impl Daemon {
    /// Returns a cloned handle to this daemon's owned Wi-Fi discovery supervisor, if running.
    pub(crate) fn discovery(&self) -> Option<ictl_device::discovery::Discovery> {
        self.discovery.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Lists usbmuxd endpoints merged with any Wi-Fi phones kept alive by this daemon's own discovery.
    pub(crate) async fn list_endpoints(&self) -> ictl_device::Result<Vec<Endpoint>> {
        let discovery = self.discovery();
        ictl_device::list_endpoints_with(discovery.as_ref()).await
    }

    /// Configured `IPHONE_CONTROL_DISPLAY` selection for tunnels opened by this daemon.
    pub(crate) fn display_wish(&self) -> ictl_device::display::DisplayWish {
        ictl_device::display::DisplayWish::parse(self.cfg.display.as_deref())
    }

    /// Creates a [`Device`] handle for `ep`, carrying any cached Wi-Fi pairing record from this daemon's discovery.
    pub(crate) fn device_from_endpoint(&self, ep: &Endpoint) -> Device {
        let discovery = self.discovery();
        Device::from_endpoint_with(ep, discovery.as_ref())
            .with_display_wish(self.display_wish())
            .with_ax_request_timeout(self.cfg.ax_request_timeout)
    }

    /// Whether any foreground action is currently queued waiting for the device lock.
    pub(crate) fn has_waiting_action(&self) -> bool {
        self.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    #[cfg(test)]
    pub(crate) fn begin_waiting_for_test(&self) -> TestWaiting<'_> {
        self.waiting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.give_way.notify_waiters();
        TestWaiting(self)
    }

    /// Runs a read-only background WDA HTTP probe `fut`, cancelling ONLY `fut` immediately if a foreground action
    /// queues up waiting for the device lock (`self.waiting > 0` / `self.give_way`). Returns `None` when yielded so
    /// callers skip state updates (never counting `unanswered` and never passing empty samples to
    /// `record_display_sample`).
    ///
    /// Both input and return futures are boxed trait objects so callers (`Daemon::online`, `Daemon::xctest_stalled`,
    /// `Daemon::sample_display_with`) do not add `tokio::select!` or concrete probe future nesting layers to rustc's
    /// layout query depth on Windows.
    pub(crate) fn run_unless_waiting<'a, T: 'a>(
        &'a self,
        fut: std::pin::Pin<Box<dyn std::future::Future<Output = T> + 'a>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<T>> + 'a>> {
        Box::pin(async move {
            let action = self.give_way.notified();
            tokio::pin!(action);
            action.as_mut().enable();
            if self.has_waiting_action() {
                return None;
            }
            tokio::select! {
                biased;
                _ = &mut action => None,
                v = fut => Some(v),
            }
        })
    }

    /// Whether an action was done in the last `within`, or one waits for the device lock: slow background requests
    /// to WDA wait for a quiet moment ([`ictl_protocol::BACKGROUND`], the screen size in `sample_display`)
    pub(crate) fn acting_now(&self, within: Duration) -> bool {
        self.has_waiting_action()
            || self.last_action.lock().unwrap_or_else(|p| p.into_inner()).is_some_and(|t| t.elapsed() < within)
    }

    /// Records that a device action just completed and wakes any idle-backed-off rotation sampler.
    pub(crate) fn record_action(&self) {
        *self.last_action.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        self.rotation.wake();
    }

    /// Rate-limits persistent maintenance lock error logging in `daemon.log` to at most once every 5 minutes.
    pub(crate) fn maintenance_err_due(&self) -> bool {
        const INTERVAL: Duration = Duration::from_secs(300);
        let mut last = self.maintenance_err_logged.lock().unwrap_or_else(|p| p.into_inner());
        if last.is_none_or(|t| t.elapsed() >= INTERVAL) {
            *last = Some(Instant::now());
            true
        } else {
            false
        }
    }
}

/// 停掉 HID 会话（屏幕媒体流），隧道保留。媒体流不停的话手机一直以为「配对的电脑」在看屏幕：
/// 灵动岛常驻图标、不会自动锁屏，本进程退出、拔插数据线都清不掉（iOS 27 真机）
pub(crate) async fn close_hid(g: &mut Inner) -> bool {
    g.session.hid.clear_active();
    let contacts = g.session.tunnel.as_ref().map(Tunnel::hid_contacts).unwrap_or_default();
    let was_open = g.session.tunnel.as_ref().is_some_and(Tunnel::hid_open);
    let confirmed = match g.session.tunnel.as_mut() {
        Some(t) => t.close_hid().await,
        None => false,
    };
    if was_open {
        g.session.hid.closed_at = Some(Instant::now());
    }
    hid_closed(g, confirmed, contacts);
    confirmed
}

/// A HID session opened right after the last one closed may lose its first touch: native auto-unlock reads the lock
/// screen with the session closed, and over Wi-Fi the passcode key after it then didn't register, at the 3rd, 4th or
/// 5th digit, 4 unlocks in 4 (iPhone 15 Pro Max, iOS 27.2.1), once the queries before a tap came off kept connections
/// in a few milliseconds. On new connections they had kept about 0.45 s between the end of the read and the reopen,
/// and unlocking worked. Counted from [`HidState::closed_at`]: the close, or the end of a lock-screen read made with
/// the session closed
pub(crate) const HID_REOPEN_GAP: Duration = Duration::from_millis(450);

/// How much longer to wait before opening a HID session, `since` the last open one was closed
pub(crate) fn hid_reopen_in(since: Option<Duration>) -> Option<Duration> {
    HID_REOPEN_GAP.checked_sub(since?).filter(|d| !d.is_zero())
}

/// Release the marker only on an acknowledged stop. Otherwise the next session must recover it, and finish the gesture
/// of any fingers `contacts` left down
pub(crate) fn hid_closed(g: &mut Inner, confirmed: bool, contacts: Vec<(u8, u16, u16)>) {
    if let Some(p) = g.session.hid.marker.take() {
        if let Some(udid) = p.file_name().and_then(|n| n.to_str()) {
            let key = udid.to_ascii_uppercase();
            if !confirmed {
                tracing::warn!("HID stop for {key} was not confirmed; keeping the recovery marker");
                g.session.hid_orphans.entry(key.clone()).or_default();
                g.session.hid_lost_here.insert(key.clone());
                if !contacts.is_empty() {
                    g.session.lost_contact = Some((key, contacts));
                }
                return;
            }
            g.session.hid_orphans.remove(&key);
            g.session.hid_lost_here.remove(&key);
        }
        crate::hidmark::remove_path(&p);
    }
}

/// The fingers a lost session left down on `udid` ([`SessionState::lost_contact`]), taken
pub(crate) fn take_lost_contacts(g: &mut Inner, udid: &str) -> Vec<(u8, u16, u16)> {
    let Some((u, _)) = g.session.lost_contact.as_ref() else {
        return Vec::new();
    };
    if !u.eq_ignore_ascii_case(udid) {
        return Vec::new();
    }
    g.session.lost_contact.take().map(|(_, c)| c).unwrap_or_default()
}

/// Closes only the CoreDevice tunnel (stopping HID media first) without touching WDA session state or waking
/// supervision. Prefer [`Daemon::drop_tunnel`] when WDA over Wi-Fi may be riding on the tunnel.
pub(crate) async fn close_tunnel_only(g: &mut Inner) {
    g.session.hid.reset();
    g.cache.unlocked_at = None;
    let contacts = g.session.tunnel.as_ref().map(Tunnel::hid_contacts).unwrap_or_default();
    let confirmed = match g.session.tunnel.take() {
        Some(t) => Box::pin(t.close()).await,
        None => false,
    };
    hid_closed(g, confirmed, contacts);
    g.bump_screen_gen();
}

/// Aborts or reaps a background WDA start task, closing any `Tunnel` it already returned so its TUN adapter shuts down
/// cleanly. When `wait` is true (caller does not hold `self.inner`), awaits the aborted handle as well.
pub(crate) async fn close_starting(h: tokio::task::JoinHandle<crate::supervise::StartOutcome>, wait: bool) {
    if h.is_finished() || wait {
        if !h.is_finished() {
            h.abort();
        }
        if let Ok(crate::supervise::StartOutcome::Ready { tunnel: Some(t), .. }) = h.await {
            Box::pin(t.close()).await;
        }
    } else {
        h.abort();
    }
}

/// Aborts or reaps a background native-prepare task, closing any `Tunnel` it already returned.
/// When `wait` is true (caller does not hold `self.inner`), awaits the aborted handle as well.
pub(crate) async fn close_preparing(h: tokio::task::JoinHandle<Prepared>, wait: bool) {
    if h.is_finished() || wait {
        if !h.is_finished() {
            h.abort();
        }
        if let Ok(Ok((_, _, Some(t)))) = h.await {
            Box::pin(t.close()).await;
        }
    } else {
        h.abort();
    }
}

/// 一台设备的简短说明：`名字(型号 iOS 版本,UDID)`，英文是 `name (model iOS version, UDID)`；读不到名字时只有 UDID
pub fn device_label(i: &DeviceInfo) -> String {
    if i.name.is_empty() && i.product_type.is_empty() {
        i.udid.clone()
    } else {
        let (name, model, version, udid) = (&i.name, &i.product_type, &i.product_version, &i.udid);
        ictl_l10n::trf!("{name}({model} iOS {version},{udid})", "{name} ({model} iOS {version}, {udid})")
    }
}

/// WDA 不可用时的说明。HID 后备路线靠 iOS 27 起才有的 CoreDevice 屏幕服务，低版本不能说「照常用」
pub(crate) fn wda_down(state: &DeviceState, info: Option<&DeviceInfo>) -> String {
    // 没接设备时 WDA 不会自己起来，也没有 HID 后备
    if matches!(state, DeviceState::Absent) {
        return ictl_l10n::tr!(
            "WDA 不可用(手机未连接);接上设备后守护进程会自动拉起 WDA",
            "WDA unavailable (phone not connected); the daemon starts WDA once a device is plugged in"
        )
        .into();
    }
    // 原生控制（iOS 27 起不用 WDA）：只是还没准备好
    if let DeviceState::Preparing { .. } = state {
        return ictl_l10n::trf!(
            "手机还没准备好({}),通常几秒到半分钟;截图、点击、滑动、按键可照常用",
            "The phone isn't ready yet ({}), usually a few seconds to half a minute; screenshots, taps, swipes and buttons still work",
            state.describe()
        );
    }
    let fallback = if hid_supported(info) {
        ictl_l10n::tr!("截图/点击/滑动/按键可照常用", "screenshots/taps/swipes/buttons still work")
    } else {
        ictl_l10n::tr!(
            "这台手机 iOS 低于 27,没有 HID 后备路线,WDA 恢复前截图、点击等操作都用不了",
            "this phone runs iOS below 27 and has no HID fallback, so screenshots, taps etc. don't work until WDA is back"
        )
    };
    // 状态还是「就绪」：WDA 在两次巡检之间刚掉线，下一轮巡检才会发现并重新拉起
    let why = if *state == DeviceState::Ready {
        ictl_l10n::tr!("刚掉线", "just dropped").to_owned()
    } else {
        state.describe()
    };
    ictl_l10n::trf!(
        "WDA 不可用({why}),守护进程一般 1~2 分钟内会拉起;{fallback}",
        "WDA unavailable ({why}), the daemon usually restarts it within 1-2 minutes; {fallback}"
    )
}

/// Fallback path when WDA turns out unreachable (`WdaError::Unavailable`) mid-call on a fallback-capable action
/// (taps, swipes, typing, buttons, screenshots). Carried inside [`Route::Wda`] so fallback chains decide routing once
/// via [`Daemon::route`] instead of interleaving separate `wda` / `native` / `hid_supported` checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum After {
    /// Full native control (iOS 27+ configured to run natively)
    Native,
    /// HID-only fallback (iOS 27+ configured to use WDA, or unknown version)
    Hid,
    /// No fallback available (below iOS 27)
    None,
}

impl After {
    /// Whether the phone has CoreDevice / HID operations available (`Native` or `Hid`).
    pub(crate) fn has_hid(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// How an action reaches the device in use, decided once per action ([`Daemon::route`]). Every action matches all four
/// variants (no `_`), including fallback chains via [`Route::Wda`]'s `then: After`: a new action always has to say
/// what it does on WDA, natively, on HID fallback, and when WDA is down without HID.
pub(crate) enum Route<'a> {
    /// WDA is up (`then` names the fallback if WDA turns out unreachable mid-call)
    Wda { client: &'a mut WdaClient<DeviceTransport>, then: After },
    /// iOS 27 and later driven natively, without WDA
    Native,
    /// WDA is down on a device that has the HID fallback (iOS 27 and later set to use WDA): screenshots, touches and
    /// buttons go over HID
    Hid,
    /// WDA is down and there is no HID fallback (below iOS 27)
    Unavailable,
}

/// The error for an action that needs WDA while it is down ([`wda_down`])
pub(crate) fn wda_unavailable(g: &Inner) -> crate::error::Error {
    wda_down(&g.conn.state, g.conn.info.as_ref()).into()
}

/// HID 后备路线（免 WDA 截图、点击）只有 iOS 27 起能用；不知道版本时照常尝试
pub(crate) fn hid_supported(info: Option<&DeviceInfo>) -> bool {
    info.is_none_or(|i| matches!(i.major_version(), 0 | 27..))
}

impl Daemon {
    /// Creates a daemon, failing startup if an existing `state.json` cannot be read (non-`NotFound` I/O error) or
    /// if a corrupt `state.json` cannot be backed up safely, so the daemon never silently overwrites user state.
    pub fn try_new(cfg: Config) -> std::io::Result<Arc<Self>> {
        let persisted = Persisted::load_checked(&cfg.state_file())?;
        Ok(Self::with_persisted(cfg, persisted))
    }

    #[cfg(test)]
    pub fn new(cfg: Config) -> Arc<Self> {
        let persisted = Persisted::load(&cfg.state_file());
        Self::with_persisted(cfg, persisted)
    }

    fn with_persisted(cfg: Config, mut persisted: Persisted) -> Arc<Self> {
        let log = EventLog::new(&cfg.logs());
        unlock::migrate_unlock_disabled(&cfg, &log);
        // Eagerly migrate legacy `detached_*` entries from `state.json` into `<data root>/wda-adopt/`
        // (atomic create_new + fsync) before cleaning `state.json` under the daemon's lifecycle lock.
        // Only save when at least one entry was drained (migrated or skipped as already present) so
        // stopped legacy PIDs cannot resurrect on the next restart; if every entry failed, leave the
        // file on disk untouched.
        let migration =
            persisted.migrate_legacy_detached_wdas(&cfg.adopt_dir(), &cfg.instance_id, cfg.instance.is_none());
        if migration.drained_any()
            && let Err(e) = persisted.try_save(&cfg.state_file())
        {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "迁移旧后台 WDA 记录后清理 state.json 失败：{e}",
                    "Cleaning up state.json after migrating legacy background WDA records failed: {e}"
                )
            );
        }
        let now = Instant::now();
        let inner = Inner {
            persisted,
            dev: PerDevice::default(),
            conn: ConnectionState::new(now),
            session: SessionState {
                tunnel: None,
                runner: None,
                wda: None,
                wda_attached_at: None,
                starting: None,
                preparing: None,
                wda_misses: Misses::default(),
                backoff: Backoff::default(),
                hid: HidState::default(),
                hid_orphans: crate::hidmark::left_over(&cfg.hid_marker_dir()),
                hid_lost_here: HashSet::new(),
                lost_contact: None,
                ax_used: None,
                screen_viewers: 0,
                low_bandwidth_viewers: 0,
            },
            cache: SessionCaches::default(),
            upkeep: UpkeepState {
                dedup: Dedup::default(),
                cert_heals: HashMap::new(),
                own_cert: None,
                // 启动一分钟后再做第一次重签检查和会话验证，先让设备就绪
                next_resign: now + Duration::from_secs(60),
            },
            screen_gen: 1,
        };
        let first = Snapshot {
            version: Some(env!("CARGO_PKG_VERSION").into()),
            pid: Some(std::process::id()),
            maintenance: None,
            state: DeviceState::Absent,
            state_reason: None,
            device: None,
            devices: Vec::new(),
            link: None,
            endpoint_id: None,
            handoff: None,
            connection_issue: None,
            links: Default::default(),
            display: None,
            pinned: cfg.udid.clone().or_else(|| inner.persisted.selected_udid.clone()),
            pinned_by_env: cfg.udid.is_some(),
            persisted: inner.persisted.to_wire(),
            device_profile: DeviceProfile::NotChecked,
            native: false,
            auto_unlock: false,
            unlock_disabled: cfg
                .unlock_disabled()
                .device(cfg.udid.as_deref().or(inner.persisted.selected_udid.as_deref()).unwrap_or(unlock::NO_DEVICE))
                .is_disabled(),
            notify_configured: cfg.notify.any(),
            log_tail: Vec::new(),
            instance: None,
            task_opening: 0,
            elsewhere: Default::default(),
            no_auto: false,
            no_switch: false,
            legacy_without_handoff: false,
        };
        let (snap, _) = watch::channel(first);
        let tasks = ictl_tasks::Tasks::load(Some(cfg.data_dir.join("tasks")))
            .with_confirm_timeout(cfg.confirm_timeout)
            .with_privacy_policy(cfg.privacy_policy.clone());
        Arc::new(Self {
            cfg,
            log,
            inner: locks::InnerLock::new(inner),
            snap,
            mjpeg_route: watch::channel(None).0,
            mux_session: watch::channel(0).0,
            web: Mutex::new(None),
            heartbeat: Heartbeat::new(),
            tasks,
            annotations: crate::annotate::AnnotationHub::new(),
            wake: Arc::default(),
            waiting: std::sync::atomic::AtomicUsize::new(0),
            give_way: tokio::sync::Notify::new(),
            last_action: std::sync::Mutex::new(None),
            probed: Default::default(),
            rotation: Arc::default(),
            maintenance_err_logged: std::sync::Mutex::new(None),
            boot_id: uuid::Uuid::new_v4().to_string(),
            gate: Arc::default(),
            resigning: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cert_healing: std::sync::Mutex::new(HashSet::new()),
            select_lock: locks::SelectLock::default(),
            claimer: Arc::default(),
            next_log_seq: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            exposed_public_log_cursor: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            probes: Arc::new(tokio::sync::Semaphore::new(crate::devices::PROBES_AT_ONCE)),
            forwards: Arc::default(),
            task_opening: std::sync::atomic::AtomicUsize::new(0),
            selection_generation: std::sync::atomic::AtomicU64::new(0),
            discovery: std::sync::Mutex::new(None),
            registry: crate::registry::Registry::default(),
            bg: crate::bg::BackgroundTasks::default(),
            low_bw_upgrade_gen: std::sync::atomic::AtomicU64::new(0),
            media_downgrade_gen: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            test_paired_udids: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            test_uninstall_resolve: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_device_ops: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_web_eval: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_check_own_cert: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_select_entering_latch: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_interface_rotation: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_identity_checks: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            test_doctor: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_hid_bitrate_below_full: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_low_bw_upgrade_closes: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_hid_full_media_open: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_hid_contact_down: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_media_downgrade_closes: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_wait_auth_hid_open: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_wait_auth_hid_closes: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_search_scroll: std::sync::Mutex::new(std::collections::VecDeque::new()),
            afc_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_crash_reports: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_afc: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_ax_press: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_capture_thumb_calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_secret_lookup: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_secret_scrub_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub(crate) fn endpoint_id(&self) -> String {
        format!("{}:{}", self.boot_id, self.gate.generation())
    }

    /// Whether a background re-signing/install thread is currently active.
    pub(crate) fn is_resigning(&self) -> bool {
        self.resigning.load(std::sync::atomic::Ordering::Acquire)
    }

    /// No request, task observation or detached work on the old attachment may cross this boundary.
    pub(crate) fn connection_changed(&self, g: &mut Inner, udid: &str) -> conn::AttachmentBoundary {
        g.conn.mark_boundary(udid, &self.gate, &self.tasks)
    }

    /// Which daemon this is, as `Request::Daemon` reports it
    pub fn identity(&self) -> InstanceIdentity {
        InstanceIdentity {
            name: self.cfg.instance_name().to_owned(),
            id: self.cfg.instance_id.clone(),
            data_dir: self.cfg.data_dir.clone(),
            root: self.cfg.root.clone(),
            registry: self.cfg.registry_dir(),
            socket: self.cfg.socket.clone(),
            boot_id: self.boot_id.clone(),
            selection_generation: self.selection_generation.load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// 选定的设备：`IPHONE_UDID` 优先，其次是运行中选的
    pub(crate) fn pinned(&self, g: &Inner) -> Option<String> {
        self.cfg.udid.clone().or_else(|| g.persisted.selected_udid.clone())
    }

    /// 接着的全部设备，读不到名字的只有 UDID
    pub(crate) fn connected_infos(&self, g: &Inner) -> Vec<DeviceInfo> {
        g.conn
            .connected
            .iter()
            .map(|d| {
                g.conn
                    .infos
                    .get(&d.udid)
                    .and_then(|entry| entry.value.clone())
                    .unwrap_or_else(|| DeviceInfo { udid: d.udid.clone(), ..Default::default() })
            })
            .collect()
    }

    pub(crate) fn notify(&self, g: &mut Inner, e: Event) {
        if !g.upkeep.dedup.should_send(&e, Instant::now()) {
            return;
        }
        // 通知和事件日志按守护进程自己的语言：触发它的可能是另一种语言的请求（例如自动解锁失败）
        // the device it is about; one that went offline has lost its details, so the one kept then
        let target = match (&e, &g.conn.offline_target) {
            (Event::WifiOffline { .. } | Event::DeviceOffline { .. }, Some(t)) => t.clone(),
            _ => ictl_l10n::in_own_lang(|| notify::Target::of(g.conn.info.as_ref())),
        };
        let (title, body) = ictl_l10n::in_own_lang(|| e.title_body(&target));
        self.log.log(&ictl_l10n::log_trf!("通知：{title}", "Notification: {title}"));
        let cfg = self.cfg.notify.clone();
        if cfg.any() {
            // Bounded-drain group: notifications emitted before or during shutdown get up to `NOTIFY_DRAIN` (2 s).
            self.bg.spawn_drain(async move {
                notify::send(&cfg, &title, &body).await;
            });
        }
    }

    pub(crate) fn set_state(&self, g: &mut Inner, s: DeviceState) {
        // Once the new endpoint is ready, fails with a visible error, or needs user intervention, clear handoff.
        if !matches!(
            s,
            DeviceState::Absent
                | DeviceState::Preparing { last_error: None }
                | DeviceState::WdaStarting { last_error: None }
        ) {
            let ended_handoff = g.conn.finish_handoff(&self.gate);
            // A non-handoff transition to `Ready` (e.g. `Preparing` / `WdaStarting` -> `Ready`) happens on the
            // same attachment: `endpoint_id()` intentionally stays unchanged so queued actions remain valid, while
            // `connected_at` still refreshes for `doctor`'s 10 s sustained-connectivity check.
            if ended_handoff || (s == DeviceState::Ready && s != g.conn.state) {
                g.conn.connected_at = Instant::now();
            }
        }
        let cleared_reason = g.conn.state_reason.take().is_some();
        if g.conn.state != s || cleared_reason {
            self.log.log(&ictl_l10n::log_trf!("状态：{}", "State: {}", ictl_l10n::in_own_lang(|| s.describe())));
            g.conn.state = s;
        }
    }

    pub(crate) fn state_describe(&self, g: &Inner) -> String {
        g.conn.state.describe()
    }

    /// 重读这台手机上的 WDA 描述文件（misagent，一次约几十毫秒）
    pub(crate) async fn refresh_device_profile(&self, g: &mut Inner) {
        let Some(d) = g.conn.device().cloned() else {
            g.dev.device_profile = DeviceProfile::NotChecked;
            return;
        };
        let Some(bundle) = g.persisted.wda_bundle.clone() else {
            g.dev.device_profile = DeviceProfile::Missing;
            return;
        };
        g.dev.foreign_wda = None;
        g.dev.device_profile = match d.installed_profiles().await {
            Ok(ps) => match wda_profile(&ps, g.persisted.team_id.as_deref(), &bundle, &d.udid) {
                Some(p) => {
                    let keys = self.account().local_public_keys();
                    g.dev.foreign_wda = (!keys.is_empty()).then(|| !p.signed_with_any(&keys));
                    DeviceProfile::Expires(p.expires.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
                }
                None => DeviceProfile::Missing,
            },
            Err(e) => {
                tracing::warn!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "读手机上的描述文件失败，按签名记录算：{e}",
                        "Reading the provisioning profiles on the phone failed, going by the signing record: {e}"
                    )
                );
                DeviceProfile::Unknown(e.to_string())
            }
        };
    }

    /// Single write entry point for live interface rotation observations outside a full `(size, rotation)` display
    /// sample.
    ///
    /// Updates [`PerDevice::last_rotation`]. If a published `display` view exists whose rotation disagrees with
    /// `rotation`, invalidates `display` (releasing any active viewer drag via [`close_hid`]) and wakes the
    /// rotation sampler so stale `expect_view` tokens cannot act on the rotated screen.
    /// Returns `true` if `display` was invalidated.
    pub(crate) async fn observe_rotation(&self, g: &mut Inner, rotation: Rotation, source: RotationSource) -> bool {
        note_rotation(g, rotation);
        if let Some(prev) = g.dev.display.as_ref().map(|v| v.rotation)
            && prev != rotation.degrees()
        {
            tracing::debug!(
                "rotation changed via {source:?} ({prev}° -> {}°); invalidating cached display view",
                rotation.degrees()
            );
            let changed = self.update_display(g, None).await;
            if changed {
                self.rotation.wake();
            }
            return changed;
        }
        false
    }

    /// Records an already-measured native rotation into the published display state (same semantics as
    /// [`Self::sample_display`] under [`Route::Native`], without a duplicate lockdown query).
    pub(crate) async fn record_native_display(
        &self,
        g: &mut Inner,
        rotation: Option<Rotation>,
        gesture_start: bool,
    ) -> (Option<Rotation>, bool) {
        let udid = g.conn.device().map(|d| d.udid.as_str());
        let size = g.persisted.screen_for(udid);
        let changed = self.record_display_sample(g, size, rotation, gesture_start, RotationSource::SpringBoard).await;
        (rotation, changed)
    }

    /// Records a (possibly partial) `(size, rotation)` display measurement into `PerDevice::display` and
    /// `PerDevice::last_rotation`. Returns `true` if the published `display` changed.
    pub(crate) async fn record_display_sample(
        &self,
        g: &mut Inner,
        size: Option<ScreenSize>,
        rotation: Option<Rotation>,
        gesture_start: bool,
        source: RotationSource,
    ) -> bool {
        // Other clients use the last known size for HID even on WDA versions without /rotation.
        if let (Some(size), Some(device)) = (size, g.conn.device()) {
            let udid = device.udid.clone();
            if g.persisted.record_screen(&udid, size) {
                g.persisted.save_async(self.cfg.state_file()).await;
            }
        }
        if let Some((size, r)) = size.zip(rotation) {
            note_rotation(g, r);
            return self.update_display(g, Some((size, r))).await;
        }
        if let Some(r) = rotation
            && self.observe_rotation(g, r, source).await
        {
            return true;
        }
        if !gesture_start
            && g.dev.display_verified_at.is_some_and(|at| at.elapsed() < DISPLAY_SAMPLE_GRACE)
            && let Some(view) = &g.dev.display
            && size.is_none_or(|s| (s.width, s.height) == (view.width, view.height))
            && rotation.is_none_or(|r| r.degrees() == view.rotation)
        {
            return false;
        }
        self.update_display(g, None).await
    }

    pub(crate) async fn update_display(&self, g: &mut Inner, sample: Option<(ScreenSize, Rotation)>) -> bool {
        let (changed, touch) = commit_display(g, sample);
        if touch {
            close_hid(g).await;
        }
        changed
    }

    /// Clears the active WDA session, its published MJPEG route, measured display state,
    /// session caches, and consecutive miss counter. Callers decide whether to abort in-flight
    /// background start/prepare tasks ([`Self::drop_session`]) or preserve them ([`Self::drop_tunnel`]).
    pub(crate) fn clear_wda_session(&self, g: &mut Inner) {
        self.mjpeg_route.send_replace(None);
        if let Some(r) = g.session.runner.take() {
            r.stop();
        }
        g.session.wda = None;
        g.session.wda_attached_at = None;
        g.dev.display = None;
        g.dev.display_verified_at = None;
        g.cache.reset();
        g.session.wda_misses.reset();
        g.bump_screen_gen();
    }

    /// 丢掉整个会话：runner、WDA 客户端、正在后台启动的任务、隧道（先停 HID 媒体流）
    pub(crate) async fn drop_session(&self, g: &mut Inner) {
        if let Some(h) = g.session.starting.take() {
            close_starting(h, false).await;
        }
        if let Some(h) = g.session.preparing.take() {
            close_preparing(h, false).await;
        }
        self.clear_wda_session(g);
        close_tunnel_only(g).await;
    }

    /// Drops the CoreDevice tunnel (stopping HID media first). Over Wi-Fi WDA is reached through it (D20): its session
    /// and the control page's MJPEG route go with it, and WDA is started again at once rather than looking ready on a
    /// dead connection until three health checks have failed. Over USB WDA doesn't depend on it and stays
    pub(crate) async fn drop_tunnel(&self, g: &mut Inner) {
        let wda_through_tunnel = g.session.wda.as_ref().is_some_and(|w| w.transport().rides_tunnel());
        if !wda_through_tunnel {
            return close_tunnel_only(g).await;
        }
        self.clear_wda_session(g);
        close_tunnel_only(g).await;
        if g.conn.state == DeviceState::Ready {
            self.set_state(g, DeviceState::WdaStarting { last_error: None });
        }
        self.wake.notify_one();
    }

    /// Blocks Wi-Fi immediately if the active wireless attachment failed TLS identity verification.
    pub(crate) async fn maybe_block_identity(&self, g: &mut Inner) -> bool {
        #[cfg(test)]
        if let Some(udid) = g.conn.device().map(|d| d.udid.clone()) {
            self.test_identity_checks.lock().unwrap_or_else(|p| p.into_inner()).push(udid);
        }
        if let Some(udid) =
            g.conn.device().filter(|d| d.link() == Link::Wifi && d.identity_failed()).map(|d| d.udid.clone())
        {
            self.block_wifi(g, &udid).await;
            return true;
        }
        false
    }

    pub(crate) async fn ensure_tunnel<'a>(
        &self,
        g: &'a mut Inner,
        device: &Device,
    ) -> Result<&'a mut Tunnel, DeviceError> {
        if g.session.tunnel.as_ref().is_some_and(Tunnel::is_closed) {
            tracing::info!("cached CoreDevice tunnel adapter is closed; dropping and reopening");
            self.drop_tunnel(g).await;
        }
        if g.session.tunnel.is_none() {
            // boxed: the tunnel's handshake is a large future (about 35 KB), and nearly every tool may open one
            let mut t = Box::pin(device.open_tunnel()).await?;
            t.set_display_wish(self.display_wish());
            g.session.tunnel = Some(t);
        }
        Ok(g.session.tunnel.as_mut().expect("刚建好"))
    }

    /// 不再控制当前这台（断开、重新接入、换设备）：停掉它的会话，清掉关于它的一切
    pub(crate) async fn forget_device(&self, g: &mut Inner) {
        self.annotations.clear_device(g.conn.device().map(|d| d.udid.as_str()));
        // 还连着就先把 HID 粘贴前的剪贴板写回去：之后就没人管它了
        if g.dev.pending_paste.is_some() && g.session.tunnel.is_some() {
            self.restore_pasteboard(g, false).await;
        }
        self.drop_session(g).await;
        g.dev = PerDevice::default();
    }

    /// WDA 可用就返回客户端（本进程 runner 存活）。模块外统一走 [`Self::route`]
    fn wda<'a>(&self, g: &'a mut Inner) -> Option<&'a mut WdaClient<DeviceTransport>> {
        if g.session.runner.as_ref().is_some_and(|r| r.alive()) { g.session.wda.as_mut() } else { None }
    }

    /// True once shutdown has begun: `serve()` cancels `bg` right after SIGTERM/SIGINT, before the 3 s
    /// `SHUTDOWN_CONN_DRAIN` window, and [`Daemon::shutdown`] cancels it again (idempotent). Post-action waits that
    /// only observe the screen end as soon as this is true, so the in-flight request returns at once and the HID
    /// screen media stream (which iOS blacks camera frames behind) drops ~20 ms after the signal instead of after
    /// the request's settle/expect waits: measured 555-1064 ms (median 758 ms, once 2790 ms) on iPhone 15 Pro Max,
    /// iOS 27.2.1, native control, versus ~20 ms when the daemon was idle.
    pub(crate) fn shutting_down(&self) -> bool {
        self.bg.token().is_cancelled()
    }

    /// Sleeps up to `dur`, returning immediately once daemon shutdown begins (`self.bg.token().cancelled()`).
    pub(crate) async fn sleep_until_shutdown(&self, dur: Duration) {
        if dur.is_zero() || self.shutting_down() {
            return;
        }
        let shutdown = self.bg.token();
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {}
            () = tokio::time::sleep(dur) => {}
        }
    }

    /// Fallback route when WDA is absent or turns out unreachable ([`After`])
    pub(crate) fn after_wda(&self, g: &Inner) -> After {
        if self.native(g) {
            After::Native
        } else if hid_supported(g.conn.info.as_ref()) {
            After::Hid
        } else {
            After::None
        }
    }

    /// How an action reaches the device in use now ([`Route`])
    pub(crate) fn route<'a>(&self, g: &'a mut Inner) -> Route<'a> {
        let then = self.after_wda(g);
        match self.wda(g) {
            Some(client) => Route::Wda { client, then },
            None => match then {
                After::Native => Route::Native,
                After::Hid => Route::Hid,
                After::None => Route::Unavailable,
            },
        }
    }

    pub(crate) fn account(&self) -> ictl_sign::AccountDir {
        self.cfg.account()
    }

    /// The device being controlled, from the last published snapshot (no lock)
    pub(crate) fn controlled_udid(&self) -> Option<String> {
        let snapshot = self.snap.borrow();
        if snapshot.handoff.is_some()
            || (snapshot.device.is_some() && snapshot.link.is_none() && snapshot.connection_issue.is_some())
        {
            return None;
        }
        snapshot.device.as_ref().map(|d| d.udid.clone()).filter(|u| !u.is_empty())
    }

    /// Returns once the daemon no longer controls `udid` (another device was selected, or this one went away)
    pub(crate) async fn controlled_changes_from(&self, udid: &str) {
        let mut snap = self.snap.subscribe();
        loop {
            let now = snap.borrow_and_update().device.as_ref().map(|d| d.udid.clone()).filter(|u| !u.is_empty());
            if !now.is_some_and(|u| u.eq_ignore_ascii_case(udid)) || snap.changed().await.is_err() {
                return;
            }
        }
    }

    /// Tests: pretend the daemon controls `udid`
    #[cfg(test)]
    pub(crate) fn fake_controlled(&self, udid: &str) {
        self.snap.send_modify(|s| s.device = Some(DeviceInfo { udid: udid.into(), ..Default::default() }));
    }

    /// 发布快照给不拿锁的读者（`status`）。日志尾巴在读的时候再取
    pub(crate) fn publish(&self, g: &Inner) {
        self.heartbeat.beat();
        self.tasks.device_is(g.conn.device().map(|d| d.udid.as_str()));
        let unlock = self.unlock_cfg(g.conn.device().map(|d| d.udid.as_str()));
        let pinned = self.pinned(g);
        let devices = self.connected_infos(g);
        // USB identity is available even when lockdown refuses the metadata connection.
        let device = g.conn.device().map(|selected| {
            g.conn
                .info
                .as_ref()
                .or_else(|| devices.iter().find(|info| info.udid.eq_ignore_ascii_case(&selected.udid)))
                .cloned()
                .unwrap_or_else(|| DeviceInfo { udid: selected.udid.clone(), ..Default::default() })
        });
        self.snap.send_replace(Snapshot {
            version: Some(env!("CARGO_PKG_VERSION").into()),
            pid: Some(std::process::id()),
            maintenance: None,
            state: g.conn.state.clone(),
            state_reason: g.conn.state_reason.map(str::to_owned),
            device,
            devices,
            endpoint_id: g
                .conn
                .device()
                .filter(|_| !g.waiting() && !self.usb_route_invalidated(g))
                .map(|_| self.endpoint_id()),
            link: g.conn.device().filter(|_| g.conn.missing.is_none()).map(Device::link),
            links: g.conn.links.clone(),
            handoff: g.conn.handoff,
            connection_issue: self.connection_issue(g),
            display: g.dev.display.clone(),
            pinned,
            pinned_by_env: self.cfg.udid.is_some(),
            persisted: g.persisted.to_wire(),
            device_profile: g.dev.device_profile.clone(),
            native: self.native(g),
            auto_unlock: unlock.enabled(),
            unlock_disabled: unlock.disabled_by_failure(),
            notify_configured: self.cfg.notify.any(),
            log_tail: Vec::new(),
            instance: None,
            task_opening: 0,
            elsewhere: Default::default(),
            no_auto: false,
            no_switch: false,
            legacy_without_handoff: false,
        });
    }

    pub async fn shutdown(&self) {
        // ① Refuse new device work irreversibly and cancel abort-group background tasks (drain-group notifications
        //    stay open until ⑥).
        let shutdown = self.gate.close_for_shutdown();
        self.bg.cancel();
        // ② End active screen/MJPEG streams immediately.
        self.gate.revoke_streams();
        // ③ Abort background controllers and abort-group tasks; intentionally detached `spawn_blocking` threads
        //    (e.g. in-flight re-signing) continue running and keep their moved `Pass` / `ResignGuard` / maintenance lock.
        self.claimer.cancel_unless(None);
        self.rotation.stop();
        self.bg.shutdown_abort().await;
        // ④ Wait for admitted short operations within the exit budget (systemd/launchd allow 30 s). Long work
        //    (re-signing) is not waited for: the process exits and the kernel releases the lease with it.
        if let Err(left) = self.gate.drain(crate::switch::EXIT_DRAIN).await {
            tracing::warn!("exiting with {left} operations on the device still under way");
        }
        // ⑤ Tear down active device log capture, scrub any pending pasteboard restore while the tunnel is still up,
        //    and drop the session (HID media, runner, tunnel) under `inner`.
        let lease = {
            let mut g = self.inner.lock().await;
            self.log.log(ictl_l10n::log_tr!("收到停止信号,退出", "Received stop signal, exiting"));
            g.dev.log_capture = None;
            if g.dev.pending_paste.is_some() && g.session.tunnel.is_some() {
                self.restore_pasteboard(&mut g, false).await;
            }
            g.dev.pending_paste = None;
            self.drop_session(&mut g).await;
            g.conn.take_lease_for_shutdown(shutdown)
        };
        // ⑥ Give in-flight and shutdown-time notifications a bounded window to flush before aborting.
        self.bg.shutdown_drain(crate::bg::NOTIFY_DRAIN).await;
        // ⑦ Flush and close queued task/event logs within their bounded shutdown budgets before exiting.
        self.tasks.shutdown();
        self.log.shutdown();
        // The lease stays held until the process ends, and the kernel lets go of it: a re-signing's thread may still be
        // installing on the device after this returns (docs/dev/multi-instance-plan.md 10.5).
        if let Some(l) = lease {
            std::mem::forget(l);
        }
    }
}
