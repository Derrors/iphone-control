//! 状态机的纯逻辑部分：设备状态、WDA 启动退避、usbmuxd 漏设备判定。可单测，不碰设备。

use std::time::{Duration, Instant};

pub use ictl_protocol::DeviceState;

/// 准备手机、启动 WDA 失败后的退避：60s 起翻倍，上限 300s；等自动化密码时固定 [`PIN_RETRY`]；手机重新连上时重置，
/// 刚连上那一阵连不通先按 [`LINK_RETRY`] 重试
#[derive(Debug, Clone)]
pub struct Backoff {
    next_at: Option<Instant>,
    delay: Duration,
    /// What is left of [`LINK_RETRY`] for this connection
    link: &'static [Duration],
}

pub const BACKOFF_START: Duration = Duration::from_secs(60);
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);
/// Short: the prompt only comes up while WDA is being launched (see `supervise::PIN_ATTEMPT`)
pub const PIN_RETRY: Duration = Duration::from_secs(5);
/// 手机锁着、建不了隧道时多久再试（不用等 60 秒那么久：用户解锁后很快就能起来）
pub const UNLOCK_RETRY: Duration = Duration::from_secs(20);
/// The waits between tries while a connection just made can't be used yet: right after the cable is pulled, the
/// phone's Wi-Fi side may not answer for a few seconds (macOS, iPhone19,7), and [`BACKOFF_START`] made that 68 s
pub const LINK_RETRY: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

impl Default for Backoff {
    fn default() -> Self {
        Self { next_at: None, delay: BACKOFF_START, link: &[] }
    }
}

impl Backoff {
    pub fn ready(&self, now: Instant) -> bool {
        self.next_at.is_none_or(|t| now >= t)
    }

    pub fn failed(&mut self, now: Instant) {
        self.next_at = Some(now + self.delay);
        self.delay = (self.delay * 2).min(BACKOFF_MAX);
        self.link = &[];
    }

    /// The phone was just connected, or changed links: tried at once, with [`LINK_RETRY`] to settle
    pub fn connected(&mut self) {
        *self = Self { link: LINK_RETRY, ..Self::default() };
    }

    /// The connection couldn't be used. While it is new, how soon it is tried again; `None` once those tries are
    /// used up or it has worked before, and then it is a failure like any other ([`Self::failed`])
    pub fn link_failed(&mut self, now: Instant) -> Option<Duration> {
        let Some((&wait, rest)) = self.link.split_first() else {
            self.failed(now);
            return None;
        };
        self.link = rest;
        if rest.is_empty() {
            // these tries took half of it: a link that takes longer still isn't noticed later than without them
            self.delay = BACKOFF_START / 2;
        }
        self.next_at = Some(now + wait);
        Some(wait)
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

    /// Regression case 334: a connection just made is tried again within seconds, a limited number of times, and only
    /// until it has worked or failed for another reason
    #[test]
    fn a_new_connection_is_retried_soon_before_backing_off() {
        let t = Instant::now();
        let mut b = Backoff::default();
        assert_eq!(b.link_failed(t), None, "nothing was just connected");
        assert!(!b.ready(t + BACKOFF_START - Duration::from_secs(1)));

        b.connected();
        assert!(b.ready(t), "a new connection is tried at once");
        let mut at = t;
        for &wait in LINK_RETRY {
            assert_eq!(b.link_failed(at), Some(wait));
            assert!(!b.ready(at + wait - Duration::from_millis(1)) && b.ready(at + wait));
            at += wait;
        }
        assert!(LINK_RETRY[0] <= Duration::from_secs(1) && at - t <= BACKOFF_START / 2);
        assert_eq!(b.link_failed(at), None, "used up");
        assert!(!b.ready(at + Duration::from_secs(29)), "backing off now");
        assert!(b.ready(t + BACKOFF_START), "never later than a first failure without these tries");
        assert_eq!(b.link_failed(at), None);
        assert!(!b.ready(at + BACKOFF_START - Duration::from_secs(1)) && b.ready(at + BACKOFF_START), "and as usual");

        for end in [Backoff::reset as fn(&mut Backoff), |b| b.failed(Instant::now())] {
            b.connected();
            end(&mut b);
            assert_eq!(b.link_failed(t), None, "worked, or failed for another reason: no longer new");
        }
        // waiting for the user to unlock isn't about the connection
        b.connected();
        b.retry_after(t, UNLOCK_RETRY);
        assert_eq!(b.link_failed(t), Some(LINK_RETRY[0]));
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
