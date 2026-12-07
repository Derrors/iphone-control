//! [`ictl_unlock::Screen`] through WebDriverAgent. Its errors: unavailable is [`ScreenError::Unavailable`], a step WDA refused is
//! [`ScreenError::Step`], the rest [`ScreenError::Other`]

use ictl_ui as elements;
use ictl_unlock::{LockCheck, Screen, ScreenError, ScreenResult};

use crate::{IdleSettings, WdaClient, WdaError, http::Transport, swipe_steps, tap_steps};

impl From<WdaError> for ScreenError {
    fn from(e: WdaError) -> Self {
        match e {
            WdaError::Unavailable(_) => Self::Unavailable(Box::new(e)),
            WdaError::Remote { .. } => Self::Step(Box::new(e)),
            e => Self::Other(Box::new(e)),
        }
    }
}

impl From<crate::client::LockCheck> for LockCheck {
    fn from(c: crate::client::LockCheck) -> Self {
        Self { locked: c.locked, uncertain: c.uncertain, tree: c.tree }
    }
}

impl<T: Transport> Screen for WdaClient<T> {
    type Waits = IdleSettings;

    async fn reports_locked(&mut self) -> ScreenResult<bool> {
        Ok(self.wda_reports_locked().await?)
    }
    fn lock_state_trusted(&self) -> bool {
        WdaClient::lock_state_trusted(self)
    }
    async fn check_lock(&mut self, reported: Option<bool>, strict: bool) -> ScreenResult<LockCheck> {
        Ok(WdaClient::check_lock(self, reported, strict).await?.into())
    }
    async fn quick_waits(&mut self) -> ScreenResult<Option<IdleSettings>> {
        // 解锁期间等待上限调小（不能是 0：唤醒会失败），做完恢复成平时的值。
        // 上次异常退出没恢复的话读到的是调小的值，baseline 会按 WDA 默认值算
        let restore = self.baseline().await?;
        self.set_idle_settings(IdleSettings::QUICK).await?;
        Ok(Some(restore))
    }
    async fn restore_waits(&mut self, to: IdleSettings) -> ScreenResult<()> {
        Ok(self.set_idle_settings(to).await?)
    }
    async fn press_home(&mut self, round: u32) -> ScreenResult<()> {
        // XCTest 的 home 和 IOHID 的 Home 轮流用：iPhone 12 mini（iOS 26.4.1）上 XCTest 的 home 点不亮熄灭的屏幕，
        // IOHID 的能；iOS 27 上一直用的是 XCTest 的，第一轮还是它
        if round.is_multiple_of(2) {
            self.press_button("home").await?
        } else {
            self.press_home_hid().await?
        }
        Ok(())
    }
    async fn view(&mut self) -> ScreenResult<elements::View> {
        Ok(WdaClient::view(self).await?)
    }
    async fn swipe(&mut self, from: (f64, f64), to: (f64, f64), ms: u64) -> ScreenResult<()> {
        Ok(self.actions(&swipe_steps(from, to, ms)).await?)
    }
    async fn tap(&mut self, x: f64, y: f64, press_ms: u64) -> ScreenResult<()> {
        Ok(self.actions(&tap_steps(x, y, press_ms)).await?)
    }
    async fn elements(&mut self) -> ScreenResult<Vec<elements::Element>> {
        Ok(WdaClient::elements(self).await?)
    }
    async fn passcode_field(&mut self) -> ScreenResult<Option<(u32, u32)>> {
        Ok(WdaClient::passcode_field(self).await?)
    }
}

#[cfg(test)]
mod fake;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use ictl_ui as elements;
    use ictl_unlock::{
        DisableStore, LockCheck, Outcome, Screen, ScreenResult, Timing, UnlockConfig, UnlockError, ensure_unlocked,
    };

    use super::*;
    use fake::FakeLockScreen;

    fn cfg(passcode: Option<&str>) -> (UnlockConfig, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ictl-unlock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(p) = passcode {
            std::fs::write(dir.join("passcode"), p).unwrap();
        }
        let timing = Timing {
            wake_settle: Duration::ZERO,
            swipe_settle: Duration::ZERO,
            key_press_ms: 80,
            key_confirm: Duration::from_millis(20),
            unlock_confirm: Duration::from_millis(20),
            poll: Duration::from_millis(1),
        };
        // the daemon's layout: the records and the shadow in different directories. Side by side they would be one
        // name on a case-insensitive file system (macOS)
        let store = DisableStore::new(dir.join("secrets/unlock-disabled"), dir.join("logs/UNLOCK-DISABLED"));
        (UnlockConfig { passcode_file: dir.join("passcode"), disabled: store.device("TEST-DEVICE"), timing }, dir)
    }

    #[tokio::test]
    async fn a_screen_read_cheaply_finds_the_keypad_without_waiting_it_out() {
        /// The fake WDA, read as cheaply as natively (`reads_cheaply`)
        struct Cheap<'a, T: Transport>(&'a mut WdaClient<T>);
        impl<T: Transport> Screen for Cheap<'_, T> {
            type Waits = IdleSettings;
            async fn reports_locked(&mut self) -> ScreenResult<bool> {
                Screen::reports_locked(self.0).await
            }
            fn lock_state_trusted(&self) -> bool {
                Screen::lock_state_trusted(self.0)
            }
            async fn check_lock(&mut self, r: Option<bool>, s: bool) -> ScreenResult<LockCheck> {
                Screen::check_lock(self.0, r, s).await
            }
            async fn quick_waits(&mut self) -> ScreenResult<Option<IdleSettings>> {
                Screen::quick_waits(self.0).await
            }
            async fn restore_waits(&mut self, to: IdleSettings) -> ScreenResult<()> {
                Screen::restore_waits(self.0, to).await
            }
            async fn press_home(&mut self, round: u32) -> ScreenResult<()> {
                Screen::press_home(self.0, round).await
            }
            async fn key_space(&mut self) -> ScreenResult<bool> {
                Screen::key_space(self.0).await
            }
            async fn view(&mut self) -> ScreenResult<elements::View> {
                Screen::view(self.0).await
            }
            async fn swipe(&mut self, f: (f64, f64), t: (f64, f64), ms: u64) -> ScreenResult<()> {
                Screen::swipe(self.0, f, t, ms).await
            }
            async fn tap(&mut self, x: f64, y: f64, ms: u64) -> ScreenResult<()> {
                Screen::tap(self.0, x, y, ms).await
            }
            async fn elements(&mut self) -> ScreenResult<Vec<elements::Element>> {
                Screen::elements(self.0).await
            }
            async fn passcode_field(&mut self) -> ScreenResult<Option<(u32, u32)>> {
                Screen::passcode_field(self.0).await
            }
            fn reads_cheaply(&self) -> bool {
                true
            }
        }
        let fake = FakeLockScreen::new("123456");
        let (cfg, dir) = cfg(Some("123456\n"));
        let mut wda = WdaClient::new(&fake);
        assert_eq!(ensure_unlocked(&mut Cheap(&mut wda), &cfg).await.unwrap(), Outcome::Unlocked);
        assert!(!fake.state().locked);
        assert!(!cfg.disabled_by_failure());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn correct_passcode_unlocks_and_restores_idle_settings() {
        let fake = FakeLockScreen::new("123456");
        let (cfg, dir) = cfg(Some("123456\n"));
        let mut wda = WdaClient::new(&fake);
        assert_eq!(ensure_unlocked(&mut wda, &cfg).await.unwrap(), Outcome::Unlocked);
        let s = fake.state();
        assert!(!s.locked);
        assert_eq!(s.idle, (10.0, 2.0), "结束后要恢复原来的等待设置");
        assert!(s.idle_during_unlock.iter().all(|i| *i == (1.0, 0.2)));
        assert_eq!(s.presses_per_action_max, 1, "每位一个独立手势");
        assert!(!cfg.disabled_by_failure());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn not_locked_does_nothing() {
        let fake = FakeLockScreen::new("123456");
        fake.unlock_now();
        let (cfg, dir) = cfg(None);
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::NotLocked);
        assert_eq!(fake.state().requests_to_actions, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn wrong_passcode_counts_once_and_disables() {
        let fake = FakeLockScreen::new("123456");
        let (cfg, dir) = cfg(Some("654321"));
        let mut wda = WdaClient::new(&fake);
        assert!(matches!(ensure_unlocked(&mut wda, &cfg).await, Err(UnlockError::WrongPasscode)));
        assert_eq!(fake.state().failed_attempts, 1);
        assert!(cfg.disabled_by_failure());
        // 停用后不再尝试
        assert!(matches!(ensure_unlocked(&mut wda, &cfg).await, Err(UnlockError::Disabled)));
        assert_eq!(fake.state().failed_attempts, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn length_mismatch_types_nothing() {
        let fake = FakeLockScreen::new("123456");
        let (cfg, dir) = cfg(Some("1234"));
        let r = ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await;
        assert!(matches!(r, Err(UnlockError::LengthMismatch { expected: 6, configured: 4 })), "{r:?}");
        assert_eq!(fake.state().digits_typed, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 回归用例 #1：键盘收起时按键仍在树里。第一次上滑没调出键盘（按键落空），不算输错，下一轮重来
    #[tokio::test]
    async fn keypad_in_tree_but_not_shown_retries_without_counting() {
        let fake = FakeLockScreen::new("123456");
        fake.swipes_ignored(1);
        let (cfg, dir) = cfg(Some("123456"));
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(fake.state().failed_attempts, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 键盘上留着别人按的半截（可能是错的）：先删干净再输，不能接在后面凑成一次输错
    #[tokio::test]
    async fn residual_input_is_deleted_before_typing() {
        let fake = FakeLockScreen::new("123456");
        fake.leave_residual(&[9, 9]);
        let (cfg, dir) = cfg(Some("123456"));
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(fake.state().failed_attempts, 0);
        assert!(!cfg.disabled_by_failure());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn swipe_error_right_after_wake_retries_round() {
        let fake = FakeLockScreen::new("123456");
        fake.swipe_errors(1);
        let (cfg, dir) = cfg(Some("123456"));
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(fake.state().failed_attempts, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// iPhone 12 mini（iOS 26.4.1）：熄屏锁屏时 XCTest 的 home 点不亮屏幕，第二轮改用 IOHID 的 Home
    #[tokio::test]
    async fn dark_screen_is_woken_by_hid_home_when_xctest_home_is_dead() {
        let fake = FakeLockScreen::new("123456");
        fake.asleep(true);
        let (cfg, dir) = cfg(Some("123456"));
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
        let s = fake.state();
        assert_eq!((s.failed_attempts, s.hid_events), (0, 1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// XCTest 的 home 能点亮屏幕时（iOS 27）第一轮就解开，不发 IOHID
    #[tokio::test]
    async fn dark_screen_woken_by_xctest_home_needs_no_hid() {
        let fake = FakeLockScreen::new("123456");
        fake.asleep(false);
        let (cfg, dir) = cfg(Some("123456"));
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
        assert_eq!(fake.state().hid_events, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// iPad mini 5（iPadOS 26.6.1）横屏：上滑后是「触控 ID」提示，点「使用密码」调出键盘；树是竖屏坐标，换算后按对键
    #[tokio::test]
    async fn ipad_touch_id_landscape_taps_use_passcode_then_unlocks() {
        let fake = FakeLockScreen::ipad_touch_id("123456", "LANDSCAPE");
        let (cfg, dir) = cfg(Some("123456"));
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
        let s = fake.state();
        assert_eq!((s.failed_attempts, s.digits_typed, s.stray_taps), (0, 6, 0));
        assert!(!cfg.disabled_by_failure());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// iPad mini 5 真机：WDA 在锁屏时启动（一直报没锁），熄屏、有通知的锁屏上又没有锁的标记，认不出是锁屏。
    /// 以前会因此认定 WDA 可信、永远不自动解锁；现在能自动解锁就进解锁流程
    #[tokio::test]
    async fn unmarked_ipad_lock_screen_with_stale_wda_is_unlocked() {
        let fake = FakeLockScreen::ipad_lock_screen_without_hint("123456", "LANDSCAPE");
        fake.stale_wda_lock();
        let (cfg, dir) = cfg(Some("123456"));
        let mut wda = WdaClient::new(&fake);
        assert_eq!(ensure_unlocked(&mut wda, &cfg).await.unwrap(), Outcome::Unlocked);
        let s = fake.state();
        assert_eq!((s.locked, s.failed_attempts, s.digits_typed), (false, 0, 6));
        // 解开后在主屏上确认过，之后 WDA 说没锁就直接信
        assert!(wda.lock_state_trusted());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 同上但没配密码：拿不准时按没锁处理，不报「需要人工解锁」（可能只是通知中心），也不认定 WDA 可信
    #[tokio::test]
    async fn unmarked_lock_screen_without_passcode_is_not_reported_locked() {
        let fake = FakeLockScreen::ipad_lock_screen_without_hint("123456", "LANDSCAPE");
        fake.stale_wda_lock();
        let (cfg, dir) = cfg(None);
        let mut wda = WdaClient::new(&fake);
        assert_eq!(ensure_unlocked(&mut wda, &cfg).await.unwrap(), Outcome::NotLocked);
        assert!(!wda.lock_state_trusted());
        assert_eq!(fake.state().digits_typed, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 另一个横屏方向（Home 键在左）：WDA 照样报 `LANDSCAPE`，按状态栏的位置换算，按对键
    #[tokio::test]
    async fn ipad_touch_id_landscape_home_left_unlocks() {
        let fake = FakeLockScreen::ipad_touch_id_home_left("123456", "LANDSCAPE");
        let (cfg, dir) = cfg(Some("123456"));
        assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
        let s = fake.state();
        assert_eq!((s.failed_attempts, s.digits_typed, s.stray_taps), (0, 6, 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 方向报错（树是竖屏坐标却当成不用转）：键位排不成电话键盘，一位数字都不按
    #[tokio::test]
    async fn ipad_landscape_with_wrong_orientation_types_nothing() {
        let fake = FakeLockScreen::ipad_touch_id("123456", "PORTRAIT");
        let (cfg, dir) = cfg(Some("123456"));
        assert!(matches!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await, Err(UnlockError::NoKeypad)));
        let s = fake.state();
        assert_eq!((s.failed_attempts, s.digits_typed), (0, 0));
        assert!(!cfg.disabled_by_failure());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn keypad_never_shows_is_no_keypad_not_wrong() {
        let fake = FakeLockScreen::new("123456");
        fake.swipes_ignored(99);
        let (cfg, dir) = cfg(Some("123456"));
        assert!(matches!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await, Err(UnlockError::NoKeypad)));
        assert!(!cfg.disabled_by_failure());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 回归用例 #4 / #332：中间某位被吞（键盘没接住）：一次被吞时清掉残留并重试一次解开；重试再被吞则停止、不提交、不算输错
    #[tokio::test]
    async fn dropped_middle_digit_stops_without_submitting() {
        // 单次被吞：清空 2 位残留并重试一次，成功解锁且未输错
        {
            let fake = FakeLockScreen::new("123456");
            fake.drop_press(3);
            let (cfg, dir) = cfg(Some("123456"));
            assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
            assert_eq!(fake.state().failed_attempts, 0);
            assert!(!cfg.disabled_by_failure());
            std::fs::remove_dir_all(dir).unwrap();
        }
        // 重试时第 3 位再次被吞（第 3、6 次按键）：停止、不提交、不算输错、不停用
        {
            let fake = FakeLockScreen::new("123456");
            fake.drop_press(3);
            fake.drop_press(6);
            let (cfg, dir) = cfg(Some("123456"));
            assert!(matches!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await, Err(UnlockError::Incomplete(3))));
            assert_eq!(fake.state().failed_attempts, 0);
            assert!(!cfg.disabled_by_failure());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// 最后一位被吞：没提交，不算输错，也不停用（单次被吞会清残留重试一次，两次都被吞停在 Incomplete(6)）
    #[tokio::test]
    async fn dropped_last_digit_is_not_a_wrong_attempt() {
        {
            let fake = FakeLockScreen::new("123456");
            fake.drop_press(6);
            let (cfg, dir) = cfg(Some("123456"));
            assert_eq!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await.unwrap(), Outcome::Unlocked);
            assert_eq!(fake.state().failed_attempts, 0);
            assert!(!cfg.disabled_by_failure());
            std::fs::remove_dir_all(dir).unwrap();
        }
        {
            let fake = FakeLockScreen::new("123456");
            fake.drop_press(6);
            fake.drop_press(12);
            let (cfg, dir) = cfg(Some("123456"));
            assert!(matches!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg).await, Err(UnlockError::Incomplete(6))));
            assert_eq!(fake.state().failed_attempts, 0);
            assert!(!cfg.disabled_by_failure());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// 某一下被记成两下、凑满了整串：iOS 判了一次，必须当作输错停用
    #[tokio::test]
    async fn double_press_that_fills_the_entry_disables() {
        let fake = FakeLockScreen::new("123456");
        fake.double_press(5);
        let (cfg, dir) = cfg(Some("123456"));
        let mut wda = WdaClient::new(&fake);
        assert!(matches!(ensure_unlocked(&mut wda, &cfg).await, Err(UnlockError::WrongPasscode)));
        assert_eq!(fake.state().failed_attempts, 1);
        assert!(matches!(ensure_unlocked(&mut wda, &cfg).await, Err(UnlockError::Disabled)));
        assert_eq!(fake.state().failed_attempts, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 第 2 位之后出错：不知道是否提交了，停用标记必须留着，下一次不能再输
    #[tokio::test]
    async fn error_after_second_digit_keeps_auto_unlock_disabled() {
        let fake = FakeLockScreen::new("123456");
        fake.broken_after_press(3);
        let (cfg, dir) = cfg(Some("123456"));
        let mut wda = WdaClient::new(&fake);
        assert!(matches!(ensure_unlocked(&mut wda, &cfg).await, Err(UnlockError::Uncertain(_))));
        assert!(cfg.disabled_by_failure());
        assert!(matches!(ensure_unlocked(&mut wda, &cfg).await, Err(UnlockError::Disabled)));
        assert_eq!(fake.state().failed_attempts, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// WDA 在锁屏时启动（/wda/locked 一直报 false），输错后取元素树又失败：
    /// 确认阶段不能按 WDA 的 false 当成解开了
    #[tokio::test]
    async fn stale_wda_lock_state_cannot_turn_a_wrong_entry_into_unlocked() {
        let fake = FakeLockScreen::new("123456");
        fake.stale_wda_lock();
        fake.broken_after_press(6);
        let (cfg, dir) = cfg(Some("654321"));
        let mut wda = WdaClient::new(&fake);
        assert!(matches!(ensure_unlocked(&mut wda, &cfg).await, Err(UnlockError::WrongPasscode)));
        assert_eq!(fake.state().failed_attempts, 1);
        assert!(cfg.disabled_by_failure());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 上次异常退出没恢复等待设置：恢复成 WDA 默认值，而不是把解锁用的值当成原值
    #[tokio::test]
    async fn stuck_unlock_idle_settings_are_restored_to_defaults() {
        // 解锁用的值，或轮询、滑动用的值（之前漏判了这个）
        for stuck in [IdleSettings::QUICK, IdleSettings::NO_COOL_OFF] {
            let fake = FakeLockScreen::new("123456");
            let (cfg, dir) = cfg(Some("123456"));
            let mut wda = WdaClient::new(&fake);
            wda.set_idle_settings(stuck).await.unwrap();
            assert_eq!(ensure_unlocked(&mut wda, &cfg).await.unwrap(), Outcome::Unlocked);
            assert_eq!(fake.state().idle, (10.0, 2.0), "{stuck:?}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn missing_or_non_digit_passcode() {
        let fake = FakeLockScreen::new("123456");
        let (cfg_none, d1) = cfg(None);
        assert!(matches!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg_none).await, Err(UnlockError::NoPasscode)));
        let (cfg_alpha, d2) = cfg(Some("abc123"));
        assert!(matches!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg_alpha).await, Err(UnlockError::NotDigits)));
        let (cfg_short, d3) = cfg(Some("123"));
        assert!(matches!(ensure_unlocked(&mut WdaClient::new(&fake), &cfg_short).await, Err(UnlockError::NotDigits)));
        std::fs::remove_dir_all(d1).unwrap();
        std::fs::remove_dir_all(d2).unwrap();
        std::fs::remove_dir_all(d3).unwrap();
    }
}
