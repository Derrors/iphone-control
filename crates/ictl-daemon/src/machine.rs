//! 状态机的纯逻辑部分：设备状态、WDA 启动退避、usbmuxd 漏设备判定。可单测，不碰设备。

use std::time::{Duration, Instant};

pub use ictl_protocol::DeviceState;

/// WDA 启动失败退避：60s 起翻倍，上限 300s；等自动化密码时固定 [`PIN_RETRY`]；手机重新连上时重置
#[derive(Debug, Clone)]
pub struct Backoff {
    next_at: Option<Instant>,
    delay: Duration,
}

pub const BACKOFF_START: Duration = Duration::from_secs(60);
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);
/// Short: the prompt only comes up while WDA is being launched (see `supervise::PIN_ATTEMPT`)
pub const PIN_RETRY: Duration = Duration::from_secs(5);
/// 手机锁着、建不了隧道时多久再试（不用等 60 秒那么久：用户解锁后很快就能起来）
pub const UNLOCK_RETRY: Duration = Duration::from_secs(20);

impl Default for Backoff {
    fn default() -> Self {
        Self { next_at: None, delay: BACKOFF_START }
    }
}

impl Backoff {
    pub fn ready(&self, now: Instant) -> bool {
        self.next_at.is_none_or(|t| now >= t)
    }

    pub fn failed(&mut self, now: Instant) {
        self.next_at = Some(now + self.delay);
        self.delay = (self.delay * 2).min(BACKOFF_MAX);
    }

    pub fn waiting_for_pin(&mut self, now: Instant) {
        self.retry_after(now, PIN_RETRY);
    }

    /// 等用户在手机上操作（输密码、解锁）：固定间隔重试，不翻倍，用户弄好后很快就能起来
    pub fn retry_after(&mut self, now: Instant, d: Duration) {
        self.next_at = Some(now + d);
        self.delay = BACKOFF_START;
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub fn current_delay(&self) -> Duration {
        self.delay
    }
}

/// 接着几台设备时控制哪一台，返回在 `udids` 里的下标：
/// - 选定了（`IPHONE_UDID` 或运行中选的）：只认那一台，没接就是没有（不换成别的，免得操作、自动解锁落到另一台上）
/// - 没选定：正在控制的那台还接着就继续用它，不因 usbmuxd 列表顺序变化换台；没有正在控制的才取第一台
pub fn pick_device(udids: &[&str], pinned: Option<&str>, current: Option<&str>) -> Option<usize> {
    let pos = |u: &str| udids.iter().position(|d| d.eq_ignore_ascii_case(u));
    match pinned {
        Some(p) => pos(p),
        None => current.and_then(pos).or(if udids.is_empty() { None } else { Some(0) }),
    }
}

/// WDA 连续几次探测不通才算挂（避免一次慢请求就重启它）
#[derive(Debug, Default)]
pub struct Misses(u32);

impl Misses {
    pub const LIMIT: u32 = 3;

    pub fn hit(&mut self) -> bool {
        self.0 += 1;
        self.0 >= Self::LIMIT
    }

    pub fn reset(&mut self) {
        self.0 = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_cap_and_resets() {
        let t = Instant::now();
        let mut b = Backoff::default();
        assert!(b.ready(t));
        let delays: Vec<_> = (0..5)
            .map(|_| {
                b.failed(t);
                b.next_at.unwrap() - t
            })
            .collect();
        assert_eq!(delays.iter().map(|d| d.as_secs()).collect::<Vec<_>>(), [60, 120, 240, 300, 300]);
        assert!(!b.ready(t + Duration::from_secs(10)));
        b.reset();
        assert!(b.ready(t));
    }

    /// 手机锁着、建不了隧道：固定间隔再试，不翻倍（用户解锁后很快就能起来）
    #[test]
    fn unlock_wait_retries_at_fixed_interval() {
        let t = Instant::now();
        let mut b = Backoff::default();
        for _ in 0..3 {
            b.retry_after(t, UNLOCK_RETRY);
            assert!(!b.ready(t + UNLOCK_RETRY - Duration::from_secs(1)));
            assert!(b.ready(t + UNLOCK_RETRY));
        }
        assert_eq!(b.current_delay(), BACKOFF_START);
    }

    /// 回归用例 #8：等自动化密码时固定间隔（[`PIN_RETRY`]，很短）重试，不指数退避
    #[test]
    fn pin_wait_retries_soon_without_backing_off() {
        let t = Instant::now();
        let mut b = Backoff::default();
        b.failed(t);
        b.failed(t);
        b.waiting_for_pin(t);
        assert!(!b.ready(t + PIN_RETRY - Duration::from_millis(1)));
        assert!(b.ready(t + PIN_RETRY));
        assert!(PIN_RETRY <= Duration::from_secs(10), "the prompt only shows while WDA is being launched");
        assert_eq!(b.current_delay(), BACKOFF_START);
    }

    #[test]
    fn device_pick_is_pinned_or_sticky() {
        let (a, b) = ("00008130-AAAA", "00008020-BBBB");
        // 没选定：第一台；正在控制 B 时列表顺序变了也还是 B
        assert_eq!(pick_device(&[a, b], None, None), Some(0));
        assert_eq!(pick_device(&[a, b], None, Some(b)), Some(1));
        // 正在控制的拔了：换成还在的
        assert_eq!(pick_device(&[a], None, Some(b)), Some(0));
        // 选定了 B：只认 B（大小写不敏感），B 没接就没有，不换成 A
        assert_eq!(pick_device(&[a, b], Some("00008020-bbbb"), Some(a)), Some(1));
        assert_eq!(pick_device(&[a], Some(b), Some(a)), None);
        assert_eq!(pick_device(&[], None, None), None);
    }

    #[test]
    fn misses_need_three_in_a_row() {
        let mut m = Misses::default();
        assert!(!m.hit());
        assert!(!m.hit());
        m.reset();
        assert!(!m.hit());
        assert!(!m.hit());
        assert!(m.hit());
    }

    #[test]
    fn state_serializes_with_tag() {
        let s = serde_json::to_string(&DeviceState::WdaStarting { last_error: None }).unwrap();
        assert_eq!(s, r#"{"state":"wda_starting","last_error":null}"#);
    }
}
