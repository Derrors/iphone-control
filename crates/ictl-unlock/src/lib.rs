//! 锁屏自动解锁（默认关闭，需显式配置密码文件）。
//!
//! 规则来自 toolkit 实测，之后按 iOS 26/27 的 iPhone、iPad 真机补充（以下是现行规则）：
//! 1. 先读 `/wda/locked`，没锁直接返回；WDA 不可用也直接返回（交给后面的调用去报错）
//! 2. 每轮固定：按 Home → 等 1.0s → 底部上滑 → 等 1.5s。不以「树里有键盘」判断：键盘收起时按键元素也常驻树中。
//!    有 Touch ID 的机型上滑后是「触控 ID」提示，先点「使用密码」再等 1.5s 调出键盘。
//!    有 Home 键的 iPhone（iOS 27 原生控制）锁屏有通知时上滑会拉出通知中心，第 2 轮起仍无键盘和密码栏时经 HID 键盘按空格再等 1.5s 调出。
//!    数字键的位置排不成电话键盘（坐标换算错了）就当没有键盘，一位都不按
//! 3. 读密码栏「共N位数，已输入M位」：总位数和配置不符一位都不输；有残留输入先用右下角删除键逐位删到 0
//!    （iOS 27 上 Home 不会清空残留），删不掉就下一轮
//! 4. 每位一个独立 W3C 手势（按下 80ms），按完核对已输入位数正好 +1，不符立即停——确定没凑满整串的不算输错；
//!    多记一下凑满、密码栏归零或消失，按「可能已提交」去确认。多位合成一个手势会漏键；`/wda/tap` 在锁屏上每次约 2.9 秒，太慢
//! 5. 解锁期间 waitForIdleTimeout=1、animationCoolOffTimeout=0.2（0 会唤醒失败），结束后恢复
//! 6. 第一位没生效可以重来（最多 3 轮）。从第 2 位起先写这台设备的停用记录（落盘后才输，`disable.rs`），确认解开
//!    或确认没凑满才撤掉：整串输完仍锁着、中途出错、进程被杀、断电都保持停用，直到人工清除。只停用出错的那台。
//!    确认结果时核对出错一律当仍锁着。仅在明确某位被吞（密码栏停在 n-1 位、确定未提交）且成功撤掉停用记录时，
//!    清掉残留并从第 1 位重试最多 1 次（重试的第 2 位前仍先落盘停用记录）；多记一下、不确定或输错绝不重试
//! 7. 只支持纯数字；开机后首次解锁（BFU）永远需要人工

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ictl_ui as elements;

mod disable;

pub use disable::{DeviceFlag, DisableStore, Migration, Reset};

/// Why a step on the screen didn't happen. Each holds the error as it came (WDA's, the daemon's), shown as it is
#[derive(Debug, thiserror::Error)]
pub enum ScreenError {
    /// The phone can't be reached to look (WDA down, no tunnel): unlocking takes it for not locked and leaves the
    /// error to the next call
    #[error(transparent)]
    Unavailable(Box<dyn std::error::Error + Send + Sync>),
    /// A step failed (a press, a swipe, a read): unlocking tries another round
    #[error(transparent)]
    Step(Box<dyn std::error::Error + Send + Sync>),
    /// Anything else: unlocking stops with it
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

pub type ScreenResult<T> = std::result::Result<T, ScreenError>;

/// [`Screen::check_lock`]'s answer
#[derive(Debug)]
pub struct LockCheck {
    pub locked: bool,
    /// Can't tell: a lock-screen-like screen the phone says isn't locked (the notification center, or a Touch ID
    /// phone's lock screen with notifications). `locked` is false; a caller that can unlock treats it as maybe locked
    pub uncertain: bool,
    /// The tree read for the check (none when it wasn't read), so unlocking needn't read it again
    pub tree: Option<elements::Source>,
    /// The view `tree` was read in, when fresher than the round's `view()` (e.g. the phone turned between waking and
    /// reading the lock screen)
    pub view: Option<elements::View>,
}

/// What unlocking needs of the phone. WebDriverAgent implements it (`wda.rs`); the daemon's native path (iOS 27
/// without WDA: HID, remoteAXService, lockdown) implements it too. Each says what its errors are ([`ScreenError`])
#[allow(async_fn_in_trait)]
pub trait Screen {
    /// The waits [`Self::quick_waits`] changed, to restore
    type Waits;
    /// Whether the phone says it is locked, cheaply (WDA: `/wda/locked`)
    async fn reports_locked(&mut self) -> ScreenResult<bool>;
    /// Whether a "not locked" from [`Self::reports_locked`] can be believed without a look at the screen
    fn lock_state_trusted(&self) -> bool;
    /// The lock state checked against the screen, with the element tree it read (WDA: `WdaClient::check_lock`)
    async fn check_lock(&mut self, reported: Option<bool>, strict: bool) -> ScreenResult<LockCheck>;
    /// Shorter waits for the duration of unlocking; returns what to restore
    async fn quick_waits(&mut self) -> ScreenResult<Option<Self::Waits>>;
    async fn restore_waits(&mut self, to: Self::Waits) -> ScreenResult<()>;
    /// Home, to wake the screen. `round` counts the attempts: WDA alternates two ways of pressing it
    async fn press_home(&mut self, round: u32) -> ScreenResult<()>;
    /// Space on a hardware keyboard. On a Home-button iPhone with notifications on the lock screen, the swipe up opens
    /// Notification Center and the next Home press only closes it (iPhone SE 3, iOS 27.2.1); a keyboard key brings up the
    /// keypad. Returns `true` when Space was sent, or `false` where there is no keyboard (WDA default) so the caller
    /// skips the settle wait and follow-up element read
    async fn key_space(&mut self) -> ScreenResult<bool> {
        Ok(false)
    }
    async fn view(&mut self) -> ScreenResult<elements::View>;
    async fn swipe(&mut self, from: (f64, f64), to: (f64, f64), ms: u64) -> ScreenResult<()>;
    async fn tap(&mut self, x: f64, y: f64, press_ms: u64) -> ScreenResult<()>;
    async fn elements(&mut self) -> ScreenResult<Vec<elements::Element>>;
    /// The passcode field's (total, entered) digits
    async fn passcode_field(&mut self) -> ScreenResult<Option<(u32, u32)>>;
    /// Reading the screen is cheap even while it animates: after the swipe up the keypad is looked for every 0.2 s
    /// instead of waiting [`Timing::swipe_settle`] out. Not through WDA, whose queries wait for the animations (#3)
    fn reads_cheaply(&self) -> bool {
        false
    }
    /// Whether middle digits (`d2..d(len-1)`) may be tapped together in one batch with a single confirmation read
    /// afterward before tapping the final digit individually (Batch 2b / E-1). Enabled only on iOS 27+ native control
    /// (unless disabled via `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS=0`), where every confirmation read must close and
    /// reopen the HID media stream; WDA never enables this.
    fn merges_leading_digits(&self) -> bool {
        false
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UnlockError {
    #[error("{}", ictl_l10n::tr!("手机已锁屏，且没有配置锁屏密码，需要人工解锁", "The phone is locked and no passcode is configured; unlock it by hand"))]
    NoPasscode,
    #[error("{}", ictl_l10n::tr!("自动解锁只支持至少 4 位的纯数字锁屏密码", "Auto-unlock only supports numeric passcodes of at least 4 digits"))]
    NotDigits,
    #[error("{}", ictl_l10n::tr!("手机已锁屏；自动解锁之前失败过已停用，请人工解锁、核对密码后运行 iphone-control unlock-reset", "The phone is locked; auto-unlock was disabled after an earlier failure. Unlock it by hand, check the passcode, then run iphone-control unlock-reset"))]
    Disabled,
    #[error(
        "{}", ictl_l10n::tr!("调不出锁屏密码键盘（一位都没输进去），需要人工解锁；iPhone 横放充电时会进入待机显示，那个界面调不出键盘，可在「设置 → 待机显示」里关掉", "Couldn't bring up the passcode keypad (not a single digit was entered); unlock it by hand. An iPhone charging on its side shows StandBy, where the keypad can't be opened; turn it off in Settings → StandBy")
    )]
    NoKeypad,
    /// The keypad is up, but none of the elements reads as the passcode field, so digits couldn't be checked (#471)
    #[error(
        "{}", ictl_l10n::tr!("锁屏密码键盘已调出，但认不出密码栏（一位都没输进去），需要人工解锁；可能是手机的系统语言或密码类型（如「自定数字密码」）还不支持，请设 ICTL_LOG=info,ictl_unlock=debug 重现一次，把日志附到 GitHub issue", "The passcode keypad is up, but its passcode field wasn't recognized (not a single digit was entered); unlock it by hand. The phone's language or passcode type (such as a Custom Numeric Code) may not be supported yet: reproduce it with ICTL_LOG=info,ictl_unlock=debug and attach the log to a GitHub issue")
    )]
    NoPasscodeField,
    /// 输入不完整，不算输错
    #[error("{}", ictl_l10n::trf!("第 {0} 位没按上，已停止（输入不完整不算输错），稍后再试", "Digit {0} didn't register, stopped (an incomplete entry is not a wrong attempt); try again later", .0))]
    Incomplete(u32),
    #[error("{}", ictl_l10n::trf!("手机要求 {expected} 位密码，配置的是 {configured} 位，一位都没输", "The phone asks for a {expected}-digit passcode but {configured} digits are configured; nothing was entered"))]
    LengthMismatch { expected: u32, configured: u32 },
    /// 整串输完仍锁着：已写停用标记
    #[error("{}", ictl_l10n::tr!("整串密码输完手机仍锁着，自动解锁已停用（防止输错次数累计）", "The phone is still locked after entering the whole passcode; auto-unlock is now disabled (so wrong attempts don't pile up)"))]
    WrongPasscode,
    /// 第 2 位之后出错，不知道密码是否已提交：停用标记留着
    #[error("{}", ictl_l10n::trf!("输入密码途中出错（{0}），无法确认是否已提交，自动解锁已停用（防止输错次数累计）", "Error while entering the passcode ({0}); can't tell whether it was submitted, so auto-unlock is now disabled (so wrong attempts don't pile up)", .0))]
    Uncertain(String),
    #[error(transparent)]
    Screen(#[from] ScreenError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, UnlockError>;

/// 各步等待时长。默认值是实测可靠的；单测里设为 0
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub wake_settle: Duration,
    pub swipe_settle: Duration,
    pub key_press_ms: u64,
    pub key_confirm: Duration,
    pub unlock_confirm: Duration,
    pub poll: Duration,
    /// Pause between consecutive distinct digits inside a merged native prefix batch (`d2..d(len-1)`).
    pub merged_key_gap: Duration,
    /// Wider pause when two consecutive digits inside a merged native prefix batch press the same key (e.g. `1-1`).
    pub merged_same_key_gap: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            wake_settle: Duration::from_millis(1000),
            swipe_settle: Duration::from_millis(1500),
            key_press_ms: 80,
            key_confirm: Duration::from_millis(1500),
            unlock_confirm: Duration::from_secs(5),
            poll: Duration::from_millis(300),
            merged_key_gap: Duration::from_millis(150),
            merged_same_key_gap: Duration::from_millis(240),
        }
    }
}

pub const FIRST_DIGIT_ROUNDS: u32 = 3;
/// At most one full retry (clear residual digits and start again from digit 1) when a digit from digit 2
/// onward is confirmed swallowed (`entered == n - 1`, not submitted). Never used on double-register,
/// uncertain, or wrong attempts.
pub const SWALLOWED_RETRIES: u32 = 1;

pub struct UnlockConfig {
    pub passcode_file: PathBuf,
    /// This device's record of auto-unlock disabled after a failure
    pub disabled: DeviceFlag,
    pub timing: Timing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 本来就没锁，或 WDA 不可用（不处理）
    NotLocked,
    Unlocked,
}

impl UnlockConfig {
    pub fn enabled(&self) -> bool {
        self.passcode_file.is_file()
    }

    pub fn disabled_by_failure(&self) -> bool {
        self.disabled.is_disabled()
    }
}

/// 未锁屏直接返回；否则按规则解锁
pub async fn ensure_unlocked<D: Screen>(wda: &mut D, cfg: &UnlockConfig) -> Result<Outcome> {
    // 先只问 WDA：确定没锁就直接返回，日常操作不多发请求
    let reported = match wda.reports_locked().await {
        Ok(v) => v,
        Err(ScreenError::Unavailable(_)) => return Ok(Outcome::NotLocked),
        Err(e) => return Err(e.into()),
    };
    if !reported && wda.lock_state_trusted() {
        return Ok(Outcome::NotLocked);
    }
    let code = passcode(cfg);
    // WDA 说锁了且能自动解锁：不先核对（熄屏锁屏时第一个无障碍查询要等约 8 秒），直接进解锁流程——第一步按 Home
    // 唤醒屏幕；若其实是通知中心（WDA 误报），Home 会收起它，随后核对为未锁屏，一位都不输。
    // 其余情况先核对，不动等待设置：不能自动解锁时免得把通知中心报成「需要人工解锁」，WDA 说没锁时确认一次就可信了。
    // 核对也拿不准（锁屏样式的界面，WDA 说没锁）时：能自动解锁就进解锁流程，理由同上；不能就按没锁处理
    if !(reported && code.is_ok()) {
        match wda.check_lock(Some(reported), false).await {
            Ok(c) if !c.locked && !(c.uncertain && code.is_ok()) => return Ok(Outcome::NotLocked),
            Ok(_) => {}
            Err(ScreenError::Unavailable(_)) => return Ok(Outcome::NotLocked),
            Err(e) => return Err(e.into()),
        }
    }
    let code = code?;
    let restore = wda.quick_waits().await?;
    let r = unlock(wda, cfg, code.as_bytes()).await;
    if let Some(restore) = restore
        && let Err(e) = wda.restore_waits(restore).await
    {
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!("恢复 WDA 等待设置失败：{e}", "Restoring the WDA wait settings failed: {e}")
        );
    }
    r
}

/// 可用的密码；不能自动解锁时给出原因（停用、没配、不是纯数字）
fn passcode(cfg: &UnlockConfig) -> Result<String> {
    if cfg.disabled_by_failure() {
        return Err(UnlockError::Disabled);
    }
    let code = std::fs::read_to_string(&cfg.passcode_file).map_err(|_| UnlockError::NoPasscode)?.trim().to_owned();
    // as `passcode set` takes it: an iPhone's passcode has at least 4 digits, and entering one relies on that (the
    // first digit never completes it); a file edited by hand to fewer isn't used
    if code.len() < 4 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UnlockError::NotDigits);
    }
    Ok(code)
}

async fn press<D: Screen>(wda: &mut D, at: (i64, i64), t: &Timing) -> Result<()> {
    Ok(wda.tap(at.0 as f64, at.1 as f64, t.key_press_ms).await?)
}

async fn read_passcode_field<D: Screen>(wda: &mut D, els: &[elements::Element]) -> ScreenResult<Option<(u32, u32)>> {
    match elements::passcode_field(els) {
        Some(f) => Ok(Some(f)),
        None => wda.passcode_field().await,
    }
}

/// 用删除键把 `entered` 位残留删到 0；找不到删除键或某次没删掉返回 false（这轮作废，一位没输）
async fn clear_residual<D: Screen>(
    wda: &mut D,
    delete: Option<(i64, i64)>,
    entered: u32,
    t: &Timing,
    retried: bool,
) -> Result<bool> {
    let Some(del) = delete else { return Ok(false) };
    for left in (0..entered).rev() {
        if tap_key(wda, del, left as i64 + 1, t, "delete", left + 1, entered, retried).await? != left as i64 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// 按一下键（数字或删除），等密码栏已输入位数离开 `before`；返回最后读到的位数（读不到密码栏为 -1）。
/// 只认「变了」不认方向：删除键是变少，数字键是变多，按键被记成两下时会多变一位
#[allow(clippy::too_many_arguments)]
async fn tap_key<D: Screen>(
    wda: &mut D,
    at: (i64, i64),
    before: i64,
    t: &Timing,
    step: &'static str,
    digit: u32,
    total: u32,
    retried: bool,
) -> Result<i64> {
    let tap_t0 = Instant::now();
    press(wda, at, t).await?;
    let press_ms = tap_t0.elapsed().as_millis();
    let confirm_t0 = Instant::now();
    let deadline = tokio::time::Instant::now() + t.key_confirm;
    let mut polls = 0u32;
    loop {
        polls += 1;
        let got = wda.passcode_field().await?.map(|f| f.1 as i64).unwrap_or(-1);
        // 读不到密码栏可能只是动画中，等到超时再算
        if (got >= 0 && got != before) || tokio::time::Instant::now() >= deadline {
            tracing::debug!(
                "unlock step={step} digit={digit}/{total} retried={retried} before={before} got={got} press_ms={press_ms} confirm_ms={} polls={polls} total_ms={}",
                confirm_t0.elapsed().as_millis(),
                tap_t0.elapsed().as_millis()
            );
            return Ok(got);
        }
        tokio::time::sleep(t.poll.min(Duration::from_millis(150))).await;
    }
}

/// 第 2 位起输入的结果
enum Verdict {
    Unlocked,
    /// 第 n 位被吞：密码栏明确停在 n - 1 位（确定未凑满、未提交），可撤掉停用记录、清残留后从第 1 位重试一次
    Swallowed(u32),
    /// 第 n 位多记了一下但未凑满（n < got < len）：确定未提交，但不重试（再次多记可能凑满算输错）
    NotSubmitted(u32),
    /// 凑满整串后仍锁着
    Wrong,
}

/// 单次完整输入尝试的结果
enum Attempt {
    Unlocked,
    /// 第 n 位确认被吞且停用记录已撤掉，允许清掉残留后重试一次
    Swallowed(u32),
}

async fn unlock<D: Screen>(wda: &mut D, cfg: &UnlockConfig, code: &[u8]) -> Result<Outcome> {
    let unlock_t0 = Instant::now();
    let mut retries_left = SWALLOWED_RETRIES;
    let mut attempt = 0u32;
    let len = code.len() as u32;
    loop {
        let retried = attempt > 0;
        match unlock_once(wda, cfg, code, attempt).await? {
            Attempt::Unlocked => {
                tracing::debug!(
                    "unlock attempt={attempt} retried={retried}: result=unlocked total_ms={}",
                    unlock_t0.elapsed().as_millis()
                );
                return Ok(Outcome::Unlocked);
            }
            Attempt::Swallowed(n) if retries_left > 0 => {
                retries_left -= 1;
                tracing::debug!(
                    "unlock attempt={attempt} retried={retried}: result=swallowed digit={n}/{len} retries_left={retries_left} elapsed_ms={}",
                    unlock_t0.elapsed().as_millis()
                );
                tracing::info!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "第 {n} 位没生效（密码栏停在 {} 位，未提交），清空残留后从第 1 位重试一次",
                        "Digit {n} didn't register (field stayed at {}, not submitted); clearing residual digits and retrying once from digit 1",
                        n - 1
                    )
                );
                attempt += 1;
            }
            Attempt::Swallowed(n) => {
                tracing::debug!(
                    "unlock attempt={attempt} retried={retried}: result=incomplete digit={n}/{len} total_ms={}",
                    unlock_t0.elapsed().as_millis()
                );
                return Err(UnlockError::Incomplete(n));
            }
        }
    }
}

async fn unlock_once<D: Screen>(wda: &mut D, cfg: &UnlockConfig, code: &[u8], attempt: u32) -> Result<Attempt> {
    let t = &cfg.timing;
    let digit = |i: usize| (code[i] - b'0') as usize;
    let len = code.len() as u32;
    let retried = attempt > 0;

    let mut keys = None;
    // the last round that read the lock screen had the keypad, but no passcode field
    let mut field_unknown = false;
    for round in 0..FIRST_DIGIT_ROUNDS {
        let round_t0 = Instant::now();
        // Home 唤醒（键盘已打开时 iOS 27 只是把键收起，半截输入还在，下面用删除键处理）
        // 熄屏锁屏刚唤醒时上滑偶尔卡十几秒后报 `point.x != INFINITY`（WDA 还拿不到界面尺寸）：一位没输，算这轮落空重来。
        // 唤醒后才问方向（iPad 横竖屏的上滑位置、键位换算都靠它）：熄屏时的第一个无障碍查询要等约 8 秒
        let woke = async {
            wda.press_home(round).await?;
            tokio::time::sleep(t.wake_settle).await;
            let view = wda.view().await?;
            let (cx, h) = (view.screen.width / 2.0, view.screen.height);
            wda.swipe((cx, h - 8.0), (cx, h * 0.45), 250).await?;
            Ok::<_, ScreenError>(view)
        }
        .await;
        let view = match woke {
            Ok(v) => v,
            Err(e @ ScreenError::Step(_)) => {
                tracing::info!(
                    "{}",
                    ictl_l10n::log_trf!(
                        "唤醒/上滑失败，重来一轮：{e}",
                        "Wake/swipe up failed, trying another round: {e}"
                    )
                );
                continue;
            }
            Err(other) => return Err(other.into()),
        };
        tracing::debug!(
            "unlock round={round} retried={retried}: phase=wake_swipe ms={}",
            round_t0.elapsed().as_millis()
        );
        let first_keys_t0 = Instant::now();
        let mut cheap_els = None;
        let mut cheap_polls = 0u32;
        if wda.reads_cheaply() {
            let deadline = tokio::time::Instant::now() + t.swipe_settle;
            loop {
                tokio::time::sleep(t.poll.min(Duration::from_millis(200))).await;
                cheap_polls += 1;
                let els = wda.elements().await?;
                let ready = elements::keypad(&els).is_some() && elements::passcode_field(&els).is_some();
                cheap_els = Some(els);
                if ready || tokio::time::Instant::now() >= deadline {
                    break;
                }
            }
        } else {
            tokio::time::sleep(t.swipe_settle).await;
        }
        let check_lock_t0 = Instant::now();
        let check = wda.check_lock(None, false).await?;
        let check_lock_ms = check_lock_t0.elapsed().as_millis();
        // 按过 Home、上滑之后还是认不出的锁屏样式界面：不算解开，接着找键盘（找不到就重来一轮）
        if !check.locked && !check.uncertain {
            tracing::debug!(
                "unlock round={round} retried={retried}: phase=first_keys result=unlocked ms={} check_lock_ms={check_lock_ms} polls={cheap_polls}",
                first_keys_t0.elapsed().as_millis()
            );
            return Ok(Attempt::Unlocked);
        }
        // 核对时已取到元素树就直接用，密码栏也从树里读。那棵树是上滑后马上取的，键盘有时还没进树：
        // 缺键盘或密码栏时再取一次（真机上这样省掉一整轮，约 4.5 秒）。
        // `reads_cheaply()` 路线（原生）在上面轮询里已拿到完整键盘+密码栏且刚确认仍锁着时直接复用，
        // 避免再读一次锁屏树并二次推迟 `HID_REOPEN_GAP`。
        let mut reused_cheap = false;
        let mut els = match (&check.tree, cheap_els) {
            (_, Some(els)) if elements::keypad(&els).is_some() && elements::passcode_field(&els).is_some() => {
                reused_cheap = true;
                els
            }
            (Some(src), _) => {
                let els = elements::Tree::of(src, check.view.unwrap_or(view)).elements;
                if elements::keypad(&els).is_none() || elements::passcode_field(&els).is_none() {
                    wda.elements().await?
                } else {
                    els
                }
            }
            (None, _) => wda.elements().await?,
        };
        tracing::debug!(
            "unlock round={round} retried={retried}: phase=first_keys locked=true ms={} check_lock_ms={check_lock_ms} polls={cheap_polls} reused_cheap={reused_cheap} tree_from_check={}",
            first_keys_t0.elapsed().as_millis(),
            check.tree.is_some()
        );
        // Touch ID 机型：点「使用密码」调出键盘。不是数字键，点了不会算输错
        if elements::keypad(&els).is_none()
            && let Some(at) = elements::use_passcode_button(&els)
        {
            press(wda, at, t).await?;
            tokio::time::sleep(t.swipe_settle).await;
            els = wda.elements().await?;
        }
        // 有 Home 键的 iPhone（iOS 27 原生控制）：锁屏上有通知时，上滑拉出的是通知中心（「按下主屏幕按钮以解锁」），
        // 下一轮的 Home 只把它收起、上滑又拉出来，轮轮都没有键盘和密码栏；硬件键盘按一下空格可以调出（iPhone SE 3、
        // iOS 27.2.1 实测）。锁屏干净时第 2 轮的 Home 本身就调出键盘，所以第 1 轮不按，免得多等（实测每次多约 3.5 秒）。
        // 密码栏已经在屏幕上时也不按（避免向已有密码栏送入按键），只在既没键盘也没密码栏时按空格
        let mut field = read_passcode_field(wda, &els).await?;
        if round > 0 && elements::keypad(&els).is_none() && field.is_none() {
            match wda.key_space().await {
                Ok(true) => {
                    tracing::debug!("unlock round {round}: no keypad or passcode field, pressed keyboard Space");
                    tokio::time::sleep(t.swipe_settle).await;
                    els = wda.elements().await?;
                    field = read_passcode_field(wda, &els).await?;
                }
                Ok(false) => {}
                Err(e @ ScreenError::Step(_)) => {
                    tracing::info!(
                        "{}",
                        ictl_l10n::log_trf!(
                            "按空格调出锁屏密码键盘失败，重来一轮：{e}",
                            "Pressing Space to open the passcode keypad failed, trying another round: {e}"
                        )
                    );
                    continue;
                }
                Err(other) => return Err(other.into()),
            }
        }
        let pad = elements::keypad(&els);
        field_unknown = pad.is_some() && field.is_none();
        let (Some(pad), Some((total, entered))) = (pad, field) else {
            tracing::debug!(
                "unlock round {round}: keypad {}, passcode field {field:?} among {} elements",
                if pad.is_some() { "found" } else { "not found" },
                els.len()
            );
            if field_unknown {
                tracing::debug!(
                    "unlock round {round}: elements besides the digit keys: {}",
                    elements::passcode_field_clues(&els)
                );
            }
            continue;
        };
        if total != len {
            return Err(UnlockError::LengthMismatch { expected: total, configured: len });
        }
        // 有残留输入：iOS 27 上 Home 不会清空，用右下角「删除」逐位删掉，每删一位核对一次
        if entered != 0 && !clear_residual(wda, elements::delete_key(&els, &pad), entered, t, retried).await? {
            continue;
        }
        // 第一位不可能凑满整串（至少 4 位），出什么情况都不算输错
        match tap_key(wda, pad[digit(0)], 0, t, "digit", 1, len, retried).await? {
            1 => {
                keys = Some(pad);
                break;
            }
            n if n > 1 => return Err(UnlockError::Incomplete(1)),
            n => {
                tracing::debug!("unlock round {round}: the first digit didn't register (field reads {n})");
                continue;
            }
        }
    }
    let pad = keys.ok_or(if field_unknown { UnlockError::NoPasscodeField } else { UnlockError::NoKeypad })?;

    // 从第 2 位起，任何一下都可能凑满整串让 iOS 判定一次（按键被记成两下、最后一位）。先写停用标记，
    // 确认解开或确认没凑满才撤掉；中途出错、进程被杀都会留下标记，绝不会把同一个错误密码再输一遍
    cfg.disabled.disable(
        ictl_l10n::tr!(
            "正在输入密码，未确认结果（若长期存在：上次输入中途出错或进程退出）",
            "entering the passcode, result not confirmed (if this persists: the last attempt failed midway or the process exited)"
        ),
    )?;
    let verdict = enter_rest(wda, cfg, &pad, code, attempt).await;
    let clear = || match cfg.disabled.clear() {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "撤掉停用记录时出错，没有确认落盘（这台可能已恢复，也可能仍停用，下次启动会核对）：{e}",
                    "Removing the disabled record failed before it was confirmed on disk (this device may be enabled or still disabled; checked again at the next start): {e}"
                )
            );
            false
        }
    };
    match verdict {
        Ok(Verdict::Unlocked) => {
            clear();
            Ok(Attempt::Unlocked)
        }
        Ok(Verdict::Swallowed(n)) => {
            if clear() {
                Ok(Attempt::Swallowed(n))
            } else {
                Err(UnlockError::Incomplete(n))
            }
        }
        Ok(Verdict::NotSubmitted(n)) => {
            clear();
            Err(UnlockError::Incomplete(n))
        }
        Ok(Verdict::Wrong) => {
            let _ = cfg
                .disabled
                .disable(ictl_l10n::tr!("整串密码输完仍是锁屏状态", "still locked after entering the whole passcode"));
            Err(UnlockError::WrongPasscode)
        }
        Err(e) => {
            let why = ictl_l10n::trf!(
                "输入过程中出错，无法确认密码是否已提交：{e}",
                "Error while typing, can't tell whether the passcode was submitted: {e}"
            );
            let _ = cfg.disabled.disable(&why);
            Err(UnlockError::Uncertain(e.to_string()))
        }
    }
}

/// 输第 2 位到最后一位并确认结果。出错直接返回（调用方保留停用标记）
async fn enter_rest<D: Screen>(
    wda: &mut D,
    cfg: &UnlockConfig,
    pad: &[(i64, i64); 10],
    code: &[u8],
    attempt: u32,
) -> Result<Verdict> {
    let t = &cfg.timing;
    let len = code.len() as u32;
    let retried = attempt > 0;
    let key = |i: usize| pad[(code[i] - b'0') as usize];
    let merge_prefix = !retried && wda.merges_leading_digits() && len >= 4;
    let mut last_pressed = true;
    if merge_prefix {
        // Batch 2b (E-1): tap middle digits `d2..d(len-1)` in one HID session (each `wda.tap` still validates live
        // rotation via `live_rotation + pin.for_tap`), then confirm once that the passcode field reached `len - 1`.
        let batch_t0 = Instant::now();
        let batch_count = len - 2;
        let expected_after = (len - 1) as i64;
        for idx in 1..(code.len() - 1) {
            if idx > 1 {
                let gap = if code[idx] == code[idx - 1] { t.merged_same_key_gap } else { t.merged_key_gap };
                tokio::time::sleep(gap).await;
            }
            press(wda, key(idx), t).await?;
        }
        let batch_press_ms = batch_t0.elapsed().as_millis();
        let confirm_t0 = Instant::now();
        let deadline = tokio::time::Instant::now() + t.key_confirm;
        let mut polls = 0u32;
        let got = loop {
            polls += 1;
            let got = wda.passcode_field().await?.map(|f| f.1 as i64).unwrap_or(-1);
            if got == expected_after || tokio::time::Instant::now() >= deadline {
                break got;
            }
            tokio::time::sleep(t.poll.min(Duration::from_millis(150))).await;
        };
        tracing::debug!(
            "unlock step=merged_prefix count={batch_count} total={len} retried={retried} before=1 expected={expected_after} got={got} press_ms={batch_press_ms} confirm_ms={} polls={polls} total_ms={}",
            confirm_t0.elapsed().as_millis(),
            batch_t0.elapsed().as_millis()
        );
        if got == expected_after {
            // All middle digits registered cleanly; tap final digit individually below.
        } else if got == expected_after - 1 {
            // Under <= 2 registrations per tap across `m = len - 2` keys from `before = 1`, any submission consumes
            // `len` digits and leaves at most `1 + 2m - len = m - 1 = expected_after - 2` digits. Only
            // `got == expected_after - 1` mathematically proves no submission occurred: clear disabled marker, clear
            // residual digits, and retry strictly digit-by-digit (`retried = true`).
            return Ok(Verdict::Swallowed(len - 1));
        } else {
            // Every other outcome (`got <= expected_after - 2`, `got >= len`, or unreadable `-1`) cannot rule out an
            // earlier submission: skip the final digit, confirm strictly, and keep `DisableStore` disabled if locked.
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "合并输入前 {expected_after} 位后密码栏显示 {got} 位，可能已提交，确认结果",
                    "After entering the first {expected_after} digits together the passcode field shows {got} digits; it may have been submitted, checking the result"
                )
            );
            last_pressed = false;
        }
    } else {
        for n in 2..len {
            let got = tap_key(wda, key(n as usize - 1), n as i64 - 1, t, "digit", n, len, retried).await?;
            if got == n as i64 {
                continue;
            }
            // 被吞（明确停在 n-1 位）：确定没提交，可清残留后重试一次
            if got == n as i64 - 1 {
                return Ok(Verdict::Swallowed(n));
            }
            // 多记一下但没满：确定没提交，但不重试（再按一次若再多记可能凑满算输错）
            if got > n as i64 && got < len as i64 {
                return Ok(Verdict::NotSubmitted(n));
            }
            // 归零、密码栏消失等：可能已经凑满提交了，按提交处理去确认
            tracing::warn!(
                "{}",
                ictl_l10n::log_trf!(
                    "第 {n} 位按后密码栏变成 {got} 位，可能已提交，确认结果",
                    "After digit {n} the passcode field shows {got} digits; it may have been submitted, checking the result"
                )
            );
            last_pressed = false;
            break;
        }
    }
    let last_t0 = Instant::now();
    if last_pressed {
        press(wda, key(code.len() - 1), t).await?;
    }
    let last_press_ms = if last_pressed { last_t0.elapsed().as_millis() } else { 0 };
    let confirm_t0 = Instant::now();
    let deadline = tokio::time::Instant::now() + t.unlock_confirm;
    let mut confirm_polls = 0u32;
    loop {
        tokio::time::sleep(t.poll).await;
        confirm_polls += 1;
        // 严格判断：核对出错一律当仍锁着继续等，宁可多停用一次也不把错误密码当成解开
        if let Ok(c) = wda.check_lock(None, true).await
            && !c.locked
        {
            tracing::debug!(
                "unlock final digit={len}/{len} retried={retried} last_pressed={last_pressed} result=unlocked last_press_ms={last_press_ms} confirm_ms={} polls={confirm_polls}",
                confirm_t0.elapsed().as_millis()
            );
            return Ok(Verdict::Unlocked);
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
    }
    // 仍锁着。最后一位被吞时密码栏停在 len-1 位，说明根本没提交，不算输错，可清残留后重试一次。
    // 原生路线在确认期间不关 HID，此处首次读密码栏刚关完 HID 可能瞬态返回 None；仅在此处做有界短重试
    // （不放进共享 `passcode_field()`），并在重试期间复查严格锁屏状态，接住晚到的解锁。
    if last_pressed {
        let field_t0 = Instant::now();
        let field_deadline = tokio::time::Instant::now() + t.key_confirm;
        let mut field_polls = 0u32;
        loop {
            field_polls += 1;
            match wda.passcode_field().await {
                Ok(Some((_, e))) => {
                    let result = if e == len - 1 { "swallowed" } else { "wrong" };
                    tracing::debug!(
                        "unlock final digit={len}/{len} retried={retried} result={result} last_press_ms={last_press_ms} confirm_ms={} polls={confirm_polls} field_got={e} field_ms={} field_polls={field_polls}",
                        confirm_t0.elapsed().as_millis(),
                        field_t0.elapsed().as_millis()
                    );
                    if e == len - 1 {
                        return Ok(Verdict::Swallowed(len));
                    }
                    break;
                }
                Ok(None) => {
                    if let Ok(c) = wda.check_lock(None, true).await
                        && !c.locked
                    {
                        tracing::debug!(
                            "unlock final digit={len}/{len} retried={retried} result=late_unlocked last_press_ms={last_press_ms} confirm_ms={} polls={confirm_polls} field_got=-1 field_ms={} field_polls={field_polls}",
                            confirm_t0.elapsed().as_millis(),
                            field_t0.elapsed().as_millis()
                        );
                        return Ok(Verdict::Unlocked);
                    }
                    if tokio::time::Instant::now() >= field_deadline {
                        tracing::debug!(
                            "unlock final digit={len}/{len} retried={retried} result=wrong last_press_ms={last_press_ms} confirm_ms={} polls={confirm_polls} field_got=-1 field_ms={} field_polls={field_polls}",
                            confirm_t0.elapsed().as_millis(),
                            field_t0.elapsed().as_millis()
                        );
                        break;
                    }
                    tokio::time::sleep(t.poll.min(Duration::from_millis(150))).await;
                }
                Err(_) => {
                    tracing::debug!(
                        "unlock final digit={len}/{len} retried={retried} result=wrong_field_err last_press_ms={last_press_ms} confirm_ms={} polls={confirm_polls} field_ms={} field_polls={field_polls}",
                        confirm_t0.elapsed().as_millis(),
                        field_t0.elapsed().as_millis()
                    );
                    break;
                }
            }
        }
    }
    Ok(Verdict::Wrong)
}

#[cfg(test)]
mod tests;
