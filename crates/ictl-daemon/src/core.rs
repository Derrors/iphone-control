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
pub const MAX_GESTURE_SECONDS: f64 = 10.0;
/// 等界面稳定、等元素出现的上限（毫秒）：持着设备锁等，不能太久
pub const MAX_WAIT_MS: u64 = 30_000;
/// Longest a JavaScript evaluation in a page may take (`WebEval`)
pub const MAX_WEB_EVAL_MS: u64 = 60_000;

mod dispatch;
pub(crate) use dispatch::admit as dispatch_admit;
mod persist;
pub(crate) use persist::backup_corrupt_file;
#[cfg(test)]
pub(crate) mod tests;
mod unlock;

pub(crate) use dispatch::{TaskCheck, checks_endpoint, in_background};
pub use ictl_protocol::DaemonSnapshot as Snapshot;
pub(crate) use ictl_protocol::{DisplayGeometry, Elsewhere, InstanceIdentity};
pub use persist::DeviceProfile;
pub(crate) use persist::{ButtonWays, Persisted, wda_profile};
#[cfg(test)]
pub(crate) use persist::{DetachedWda, ResignRecord};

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
    apps: HashMap<bool, Vec<AppInfo>>,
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
    /// 原生控制：进程号 → 是不是网页内容进程（WebKit WebContent，网页的元素来自它）
    pub web_pids: PidCache<bool>,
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
        self.apps.get(&include_system).map(Vec::as_slice)
    }

    pub(crate) fn has_cached_apps(&self) -> bool {
        !self.apps.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn insert_apps(&mut self, include_system: bool, apps: Vec<AppInfo>) {
        self.apps.insert(include_system, apps);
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
            entry.insert(fetched);
        }
        Ok(self.apps.get(&include_system).map(Vec::as_slice).unwrap_or(&[]))
    }

    /// Clears both the cached installed-app lists and the miss-refresh cooldown
    /// (called after install, uninstall, or an explicit app-resolution miss so newly installed apps resolve immediately).
    pub(crate) fn invalidate_apps(&mut self) {
        self.apps.clear();
        self.apps_refresh_cooldown.clear();
    }

    /// Clears cached app lists for a single miss-triggered refresh if [`AppsRefreshCooldown::REFRESH_COOLDOWN`] has
    /// elapsed, preserving the newly recorded cooldown timestamp so repeated misses stay throttled.
    pub(crate) fn try_refresh_apps(&mut self, now: Instant) -> bool {
        if self.apps_refresh_cooldown.try_start_refresh(now) {
            self.apps.clear();
            true
        } else {
            false
        }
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
                ictl_device::AxStuckKind::Unanswered => self.answered_since_restart,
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
    pub img: Arc<image::DynamicImage>,
    pub thumb: Vec<u8>,
    pub png_len: usize,
    pub via: &'static str,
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

/// Controlled device attachment, link inventory, lease, handoff, and offline grace tracking.
pub(crate) struct ConnectionState {
    pub state: DeviceState,
    pub state_reason: Option<&'static str>,
    pub device: Option<Device>,
    pub info: Option<DeviceInfo>,
    /// 最近一轮巡检时 USB 上接着的全部设备
    pub connected: Vec<Endpoint>,
    /// usbmuxd Listen generation under which the current USB attachment was selected.
    pub usb_mux_generation: u64,
    pub links: HashMap<String, Vec<Link>>,
    /// The previous attachment while waiting for this phone to reappear.
    pub missing: Option<crate::devices::Missing>,
    pub handoff: Option<Link>,
    /// Next retry deadline and consecutive timeout count after [`Daemon::drain_for_handoff`] timed out waiting on
    /// in-flight short work, preventing back-to-back 5 s gate closures and stream revocations.
    pub handoff_backoff: Option<(Instant, u32)>,
    pub offline_wifi: bool,
    /// Wall-clock timestamp when the current attachment became ready (used for doctor's sustained Wi-Fi duration check).
    pub connected_at: Instant,
    /// The lease of the device this instance controls or is to control (docs/dev/multi-instance-plan.md 4.1)
    pub lease: Option<crate::lease::Lease>,
    /// 每次 USB 接入的设备信息；字段不齐时限制重试频率
    pub infos: HashMap<String, crate::devices::CachedInfo>,
    /// 连续列不出设备的次数（usbmuxd 抖一下不立刻当成离线）
    pub list_errors: u32,
    pub offline_since: Option<Instant>,
    /// The device that went offline, for the notification once it has been gone long enough (its details are gone)
    pub offline_target: Option<crate::notify::Target>,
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
    /// A finger left down by a HID session lost with its connection (its release never arrived), by phone, in HID
    /// coordinates: its gesture is finished when the next session opens ([`ictl_device::HidSession::finish_at`]).
    /// Cross-session ledger: survives [`HidState::reset`] and [`Daemon::forget_device`].
    pub lost_contact: Option<(String, (u16, u16))>,
    /// 原生控制：无障碍会话最近一次使用的时间；空闲超过 [`crate::supervise::AX_IDLE`] 就关掉
    pub ax_used: Option<Instant>,
    /// Control pages watching the screen media stream (`screen.rs`): while there are any, the HID session (which owns
    /// the stream) stays open however long it is idle
    pub screen_viewers: usize,
    /// Of those, the pages in low-bandwidth mode ([`ictl_protocol::LOW_BANDWIDTH`]): while there are any, the HID
    /// session's video is capped at [`ictl_device::LOW_BANDWIDTH_BITRATE`]
    pub low_bandwidth_viewers: usize,
}

/// Short-lived screen, observation, unlock-TTL, and sparse-app caches invalidated together on session teardown,
/// wireless sleep, or app uninstall ([`Self::reset`]).
#[derive(Default)]
pub(crate) struct SessionCaches {
    /// 最近一次读到的元素树。只在调用方允许（max_age_ms）时复用；改变界面的操作做完就清掉
    pub elements: Option<(Instant, ictl_ui::Tree)>,
    /// 最近一次等稳定时拉回来的原始 PNG 截图。只在调用方允许（max_age_ms）时复用；操作开始或会话重置时清掉
    pub screenshot: Option<CachedShot>,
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
}

impl SessionCaches {
    /// Resets every session-scoped cache field to its default empty state.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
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
}

impl Inner {
    /// True while switching links or holding a briefly missing wireless phone in its grace window.
    pub(crate) fn waiting(&self) -> bool {
        self.conn.handoff.is_some() || (self.conn.device.is_some() && self.conn.missing.is_some())
    }
}

pub struct Daemon {
    pub cfg: Config,
    pub log: EventLog,
    pub(crate) inner: Mutex<Inner>,
    snap: watch::Sender<Snapshot>,
    /// Replacing the published WDA route also ends the viewer streams using the old session.
    pub(crate) mjpeg_route: watch::Sender<Option<crate::mjpeg::PublishedRoute>>,
    pub(crate) mux_session: watch::Sender<u64>,
    /// The kept Web Inspector connection (developer tools), separate from `inner` so a slow page doesn't hold up
    /// taps and screenshots; see [`crate::web`]
    pub(crate) web: Mutex<Option<crate::web::WebConn>>,
    pub(crate) heartbeat: crate::watchdog::Heartbeat,
    /// AI tasks: who may act on the phone while one runs (see [`crate::tasks`])
    pub(crate) tasks: crate::tasks::Tasks,
    /// A supervision round is due now, not at the next [`TICK`]: starting WDA finished, so its outcome is taken
    /// (ready seconds sooner after a restart or a hang)
    pub(crate) wake: Arc<tokio::sync::Notify>,
    /// Actions waiting for the device lock: a background check doesn't start while there are any
    /// ([`ictl_protocol::BACKGROUND`])
    waiting: std::sync::atomic::AtomicUsize,
    /// An action started waiting: a background check that runs gives the phone up
    give_way: tokio::sync::Notify,
    /// When the last action was done: background checks wait for a quiet moment (`dispatch::quiet_before`)
    last_action: std::sync::Mutex<Option<Instant>>,
    /// Details of devices other than the controlled one, read in the background (a lockdown query can take up to
    /// 15 s, which the device lock shouldn't wait for); taken into [`ConnectionState::infos`] at the next round
    pub(crate) probed: crate::devices::Probed,
    /// The interface rotation (degrees) for the pages watching the screen video, sampled once for all of them
    /// while any watches (see [`crate::screen`])
    pub(crate) rotation: watch::Sender<Option<u32>>,
    /// The rotation sampler is running
    pub(crate) rotation_sampling: std::sync::atomic::AtomicBool,
    /// Wakes the idle-backed-off rotation sampler immediately when an action finishes
    pub(crate) rotation_wake: tokio::sync::Notify,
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
    /// waited for before taking the device lock. Supervision checks this latch before taking `inner`.
    pub(crate) select_latch: tokio::sync::Mutex<()>,
    /// A lease taken in the background after a probe let go of it, for the next round ([`crate::lease`])
    pub(crate) claimed: std::sync::Mutex<Option<crate::lease::Lease>>,
    /// The device that background claim is for; another chosen meanwhile cancels it (what it gets is let go of)
    pub(crate) claim_for: std::sync::Mutex<Option<String>>,
    /// That background claim is under way
    pub(crate) claiming: std::sync::atomic::AtomicBool,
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
    /// Stat-validated cache of `instance::scan(&cfg.registry_dir())` for hot read paths (`Request::Daemon`, `tick`).
    pub(crate) registry_cache: std::sync::Mutex<RegistryCache>,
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
    /// Test-only interceptor for `Daemon::web_eval` so unit tests can exercise `Lane::Web` through `Daemon::handle`
    /// without a real Web Inspector device.
    #[cfg(test)]
    pub(crate) test_web_eval: std::sync::Mutex<Option<TestWebEvalHook>>,
    /// Test-only interceptor for `Daemon::check_own_certificate` so cert-heal cooldown tests run without network calls.
    #[cfg(test)]
    pub(crate) test_check_own_cert: std::sync::Mutex<Option<TestCheckOwnCertHook>>,
    /// Test-only notifier fired right before `select_admitted` awaits `select_latch`.
    #[cfg(test)]
    pub(crate) test_select_entering_latch: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Test-only hook for [`Daemon::native_rotation`] (SpringBoardServices `interface_rotation`).
    #[cfg(test)]
    pub(crate) test_interface_rotation: std::sync::Mutex<Option<TestInterfaceRotationHook>>,
}

#[cfg(test)]
pub(crate) type TestWebEvalHook =
    Arc<dyn Fn(&str, &str, Option<&str>) -> Result<String, crate::web::EvalError> + Send + Sync>;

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

/// Stat-validated cache for the multi-instance registry directory.
/// Uses a Git-style racy-mtime guard (`RACY_WINDOW`) so rapid file creation/edits within the same coarse OS
/// filesystem timestamp tick never return stale results, while steady-state hot polls (`Request::Daemon`, `tick`)
/// collapse to a single `stat()` syscall.
#[derive(Default)]
pub(crate) struct RegistryCache {
    dir: std::path::PathBuf,
    stamp: Option<DirStamp>,
    observed_wall: Option<std::time::SystemTime>,
    observed_at: Option<Instant>,
    scan: crate::instance::Scan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

impl DirStamp {
    fn from_meta(m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mtime_sec: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime_sec: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }
}

impl Daemon {
    /// Cached scan of `self.cfg.registry_dir()`, validated against directory `(dev, ino, mtime, ctime)` with a
    /// racy-mtime guard (`RACY_WINDOW`) and a bounded fallback TTL (`MAX_CACHE_AGE`) so in-place `.env` overwrites
    /// cannot stay stale indefinitely.
    pub(crate) fn registry_scan(&self) -> std::io::Result<crate::instance::Scan> {
        const RACY_WINDOW: Duration = Duration::from_millis(50);
        const MAX_CACHE_AGE: Duration = Duration::from_secs(30);
        let dir = self.cfg.registry_dir();
        let meta = match std::fs::metadata(&dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Single-instance fast path: 1 stat syscall, no read_dir.
                let mut cache = self.registry_cache.lock().unwrap_or_else(|p| p.into_inner());
                cache.stamp = None;
                cache.observed_at = None;
                return Ok(crate::instance::Scan::default());
            }
            Err(e) => return Err(e),
        };
        if !meta.is_dir() {
            // Preserve exact ENOTDIR behavior of `instance::scan`.
            return crate::instance::scan(&dir);
        }
        let stamp = DirStamp::from_meta(&meta);
        let mtime = meta.modified().ok();
        {
            let cache = self.registry_cache.lock().unwrap_or_else(|p| p.into_inner());
            let settled = match (cache.observed_wall, mtime) {
                (Some(obs), Some(mt)) => obs.duration_since(mt).is_ok_and(|age| age >= RACY_WINDOW),
                _ => false,
            };
            let fresh = cache.observed_at.is_some_and(|at| at.elapsed() < MAX_CACHE_AGE);
            if cache.dir == dir && cache.stamp == Some(stamp) && settled && fresh {
                return Ok(cache.scan.clone());
            }
        }
        let scan = crate::instance::scan(&dir)?;
        let mut cache = self.registry_cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.dir = dir;
        cache.stamp = Some(stamp);
        cache.observed_wall = Some(std::time::SystemTime::now());
        cache.observed_at = Some(Instant::now());
        cache.scan = scan.clone();
        Ok(scan)
    }

    /// Returns a cloned handle to this daemon's owned Wi-Fi discovery supervisor, if running.
    pub(crate) fn discovery(&self) -> Option<ictl_device::discovery::Discovery> {
        self.discovery.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Lists usbmuxd endpoints merged with any Wi-Fi phones kept alive by this daemon's own discovery.
    pub(crate) async fn list_endpoints(&self) -> ictl_device::Result<Vec<Endpoint>> {
        let discovery = self.discovery();
        ictl_device::list_endpoints_with(discovery.as_ref()).await
    }

    /// Creates a [`Device`] handle for `ep`, carrying any cached Wi-Fi pairing record from this daemon's discovery.
    pub(crate) fn device_from_endpoint(&self, ep: &Endpoint) -> Device {
        let discovery = self.discovery();
        Device::from_endpoint_with(ep, discovery.as_ref())
    }

    /// Whether an action was done in the last `within`, or one waits for the device lock: slow background requests
    /// to WDA wait for a quiet moment ([`ictl_protocol::BACKGROUND`], the screen size in `sample_display`)
    pub(crate) fn acting_now(&self, within: Duration) -> bool {
        self.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0
            || self.last_action.lock().unwrap_or_else(|p| p.into_inner()).is_some_and(|t| t.elapsed() < within)
    }

    /// Records that a device action just completed and wakes any idle-backed-off rotation sampler.
    pub(crate) fn record_action(&self) {
        *self.last_action.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        self.rotation_wake.notify_one();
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
    let contact = g.session.tunnel.as_ref().and_then(Tunnel::hid_contact);
    let was_open = g.session.tunnel.as_ref().is_some_and(Tunnel::hid_open);
    let confirmed = match g.session.tunnel.as_mut() {
        Some(t) => t.close_hid().await,
        None => false,
    };
    if was_open {
        g.session.hid.closed_at = Some(Instant::now());
    }
    hid_closed(g, confirmed, contact);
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
/// of a finger `contact` left down
pub(crate) fn hid_closed(g: &mut Inner, confirmed: bool, contact: Option<(u16, u16)>) {
    if let Some(p) = g.session.hid.marker.take() {
        if let Some(udid) = p.file_name().and_then(|n| n.to_str()) {
            let key = udid.to_ascii_uppercase();
            if !confirmed {
                tracing::warn!("HID stop for {key} was not confirmed; keeping the recovery marker");
                g.session.hid_orphans.entry(key.clone()).or_default();
                g.session.hid_lost_here.insert(key.clone());
                if let Some(c) = contact {
                    g.session.lost_contact = Some((key, c));
                }
                return;
            }
            g.session.hid_orphans.remove(&key);
            g.session.hid_lost_here.remove(&key);
        }
        let _ = std::fs::remove_file(p);
    }
}

/// The finger a lost session left down on `udid` ([`SessionState::lost_contact`]), taken
pub(crate) fn take_lost_contact(g: &mut Inner, udid: &str) -> Option<(u16, u16)> {
    let (u, _) = g.session.lost_contact.as_ref()?;
    if !u.eq_ignore_ascii_case(udid) {
        return None;
    }
    g.session.lost_contact.take().map(|(_, c)| c)
}

/// Closes only the CoreDevice tunnel (stopping HID media first) without touching WDA session state or waking
/// supervision. Prefer [`Daemon::drop_tunnel`] when WDA over Wi-Fi may be riding on the tunnel.
pub(crate) async fn close_tunnel_only(g: &mut Inner) {
    g.session.hid.reset();
    g.cache.unlocked_at = None;
    let contact = g.session.tunnel.as_ref().and_then(Tunnel::hid_contact);
    let confirmed = match g.session.tunnel.take() {
        Some(t) => Box::pin(t.close()).await,
        None => false,
    };
    hid_closed(g, confirmed, contact);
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

    fn with_persisted(cfg: Config, persisted: Persisted) -> Arc<Self> {
        let log = EventLog::new(&cfg.logs());
        unlock::migrate_unlock_disabled(&cfg, &log);
        let now = Instant::now();
        let inner = Inner {
            persisted,
            dev: PerDevice::default(),
            conn: ConnectionState {
                state: DeviceState::Absent,
                state_reason: None,
                device: None,
                info: None,
                connected: Vec::new(),
                usb_mux_generation: 0,
                links: HashMap::new(),
                missing: None,
                handoff: None,
                handoff_backoff: None,
                offline_wifi: false,
                connected_at: now,
                lease: None,
                infos: HashMap::new(),
                list_errors: 0,
                offline_since: Some(now),
                offline_target: None,
            },
            session: SessionState {
                tunnel: None,
                runner: None,
                wda: None,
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
        let tasks = crate::tasks::Tasks::load(Some(cfg.data_dir.join("tasks")));
        Arc::new(Self {
            cfg,
            log,
            inner: Mutex::new(inner),
            snap,
            mjpeg_route: watch::channel(None).0,
            mux_session: watch::channel(0).0,
            web: Mutex::new(None),
            heartbeat: Heartbeat::new(),
            tasks,
            wake: Arc::default(),
            waiting: std::sync::atomic::AtomicUsize::new(0),
            give_way: tokio::sync::Notify::new(),
            last_action: std::sync::Mutex::new(None),
            probed: Default::default(),
            rotation: watch::channel(None).0,
            rotation_sampling: std::sync::atomic::AtomicBool::new(false),
            rotation_wake: tokio::sync::Notify::new(),
            maintenance_err_logged: std::sync::Mutex::new(None),
            boot_id: uuid::Uuid::new_v4().to_string(),
            gate: Arc::default(),
            resigning: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cert_healing: std::sync::Mutex::new(HashSet::new()),
            select_latch: tokio::sync::Mutex::new(()),
            claimed: std::sync::Mutex::new(None),
            claim_for: std::sync::Mutex::new(None),
            claiming: std::sync::atomic::AtomicBool::new(false),
            probes: Arc::new(tokio::sync::Semaphore::new(crate::devices::PROBES_AT_ONCE)),
            forwards: Arc::default(),
            task_opening: std::sync::atomic::AtomicUsize::new(0),
            selection_generation: std::sync::atomic::AtomicU64::new(0),
            discovery: std::sync::Mutex::new(None),
            registry_cache: std::sync::Mutex::new(RegistryCache::default()),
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
    pub(crate) fn connection_changed(&self, g: &mut Inner, udid: &str) {
        g.conn.connected_at = Instant::now();
        g.conn.handoff_backoff = None;
        self.gate.advance_attachment();
        self.gate.revoke_streams();
        self.tasks.connection_changed(udid);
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
            tokio::spawn(async move {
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
            let ended_handoff = g.conn.handoff.take().is_some();
            if ended_handoff {
                // Handoff hid `endpoint_id` (`g.waiting() == true`); advance the attachment generation when
                // clearing it so actions queued during the handoff cannot run on the newly ready link.
                self.gate.advance_attachment();
            }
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
        let Some(d) = g.conn.device.clone() else {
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
        g.dev.set_last_rotation(rotation);
        if let Some(prev) = g.dev.display.as_ref().map(|v| v.rotation)
            && prev != rotation.degrees()
        {
            tracing::debug!(
                "rotation changed via {source:?} ({prev}° -> {}°); invalidating cached display view",
                rotation.degrees()
            );
            let changed = self.update_display(g, None).await;
            if changed {
                self.rotation_wake.notify_one();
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
        let udid = g.conn.device.as_ref().map(|d| d.udid.as_str());
        let size = g.persisted.screen_size_for(udid);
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
        if let (Some(size), Some(device)) = (size, &g.conn.device) {
            let udid = device.udid.clone();
            if g.persisted.record_screen_size(&udid, size) {
                g.persisted.save_async(self.cfg.state_file()).await;
            }
        }
        if let Some((size, r)) = size.zip(rotation) {
            g.dev.set_last_rotation(r);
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
        g.dev.display_verified_at = sample.map(|_| Instant::now());
        if !update_display_geometry(&mut g.dev.display, sample) {
            return false;
        }
        if g.session.hid.touch_rotation.is_some() {
            close_hid(g).await;
        } else if let Some((size, _)) = sample
            && let Some(hid) = g.session.tunnel.as_mut().and_then(Tunnel::open_hid)
        {
            hid.screen = size;
        }
        true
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
        g.dev.display = None;
        g.dev.display_verified_at = None;
        g.cache.reset();
        g.session.wda_misses.reset();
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
        if let Some(udid) =
            g.conn.device.as_ref().filter(|d| d.link() == Link::Wifi && d.identity_failed()).map(|d| d.udid.clone())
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
        if g.session.tunnel.is_none() {
            // boxed: the tunnel's handshake is a large future (about 35 KB), and nearly every tool may open one
            g.session.tunnel = Some(Box::pin(device.open_tunnel()).await?);
        }
        Ok(g.session.tunnel.as_mut().expect("刚建好"))
    }

    /// 不再控制当前这台（断开、重新接入、换设备）：停掉它的会话，清掉关于它的一切
    pub(crate) async fn forget_device(&self, g: &mut Inner) {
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
        self.tasks.device_is(g.conn.device.as_ref().map(|d| d.udid.as_str()));
        let unlock = self.unlock_cfg(g.conn.device.as_ref().map(|d| d.udid.as_str()));
        let pinned = self.pinned(g);
        let devices = self.connected_infos(g);
        // USB identity is available even when lockdown refuses the metadata connection.
        let device = g.conn.device.as_ref().map(|selected| {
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
                .device
                .as_ref()
                .filter(|_| !g.waiting() && !self.usb_route_invalidated(g))
                .map(|_| self.endpoint_id()),
            link: g.conn.device.as_ref().filter(|_| g.conn.missing.is_none()).map(Device::link),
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
        // what was let in on the device ends first, within the exit's budget (systemd allows 30 s): new work is
        // refused, the streams end, the rest is waited for. Long work (a re-signing) isn't: the process ends, and the
        // kernel lets go of the lease with it, after the work's own threads
        self.gate.close();
        self.gate.revoke_streams();
        if let Err(left) = self.gate.drain(crate::switch::EXIT_DRAIN).await {
            tracing::warn!("exiting with {left} operations on the device still under way");
        }
        let mut g = self.inner.lock().await;
        self.log.log(ictl_l10n::log_tr!("收到停止信号,退出", "Received stop signal, exiting"));
        // 停 HID 媒体流、runner（经系统的 usbmuxd）
        self.drop_session(&mut g).await;
        // Flush and close queued task/event logs within their bounded shutdown budgets before exiting.
        self.tasks.shutdown();
        self.log.shutdown();
        // the lease stays held until the process ends, and the kernel lets go of it: a re-signing's thread may still be
        // installing on the device after this returns (docs/dev/multi-instance-plan.md 10.5)
        if let Some(l) = g.conn.lease.take() {
            std::mem::forget(l);
        }
    }
}
