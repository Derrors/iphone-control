//! Native lock-state checks and the `ictl_unlock::Screen` adapter.

use ictl_ui::View;
use ictl_unlock::{LockCheck, Screen, ScreenError, ScreenResult};

use super::super::*;
use super::ax::{SpringBoardRotation, turn_springboard};

/// After Home, how long the screen takes to wake before the swipe up (WDA's 1 s covers its slow queries)
const NATIVE_WAKE_SETTLE: Duration = Duration::from_millis(500);
/// After unlocking, the lock screen slides away for about half a second
const UNLOCK_SETTLE: Duration = Duration::from_millis(700);

impl Daemon {
    /// Whether the phone is locked (lockdown's `PasswordProtected`)
    pub(crate) async fn native_locked(&self, g: &mut Inner) -> crate::error::Result<bool> {
        let device = g.conn.device().cloned().ok_or(ictl_l10n::tr!("手机未连接", "Phone not connected"))?;
        Ok(device.passcode_locked().await?)
    }

    /// Unlocks natively, with the same rules and guards as through WDA (`ictl_unlock`)
    pub(crate) async fn native_unlock(
        &self,
        g: &mut Inner,
        cfg: &ictl_unlock::UnlockConfig,
    ) -> ictl_unlock::Result<ictl_unlock::Outcome> {
        // Home wakes a dark screen within about 0.3 s; the keypad is looked for as it comes (`reads_cheaply`)
        let cfg = ictl_unlock::UnlockConfig {
            passcode_file: cfg.passcode_file.clone(),
            disabled: cfg.disabled.clone(),
            timing: ictl_unlock::Timing { wake_settle: NATIVE_WAKE_SETTLE, ..cfg.timing },
        };
        let total_t0 = Instant::now();
        let mut screen = NativeScreen {
            d: self,
            g,
            pin: RotationPin::default(),
            merge_digits: self.cfg.unlock_merge_digits,
            #[cfg(test)]
            read_keys_calls: 0,
        };
        let r = Box::pin(ictl_unlock::ensure_unlocked(&mut screen, &cfg)).await;
        let unlock_ms = total_t0.elapsed().as_millis();
        let hid_still_open = g.session.tunnel.as_ref().is_some_and(ictl_device::Tunnel::hid_open);
        let mut settle_ms = 0u128;
        if matches!(r, Ok(ictl_unlock::Outcome::Unlocked)) {
            let settle_t0 = Instant::now();
            // the lock screen is still sliding away: a tap now is lost (a tap by text right after unlocking did
            // nothing on the phone)
            tokio::time::sleep(UNLOCK_SETTLE).await;
            settle_ms = settle_t0.elapsed().as_millis();
        }
        let outcome = match &r {
            Ok(ictl_unlock::Outcome::NotLocked) => "not_locked",
            Ok(ictl_unlock::Outcome::Unlocked) => "unlocked",
            Err(_) => "error",
        };
        tracing::debug!(
            "native unlock finished: outcome={outcome} unlock_ms={unlock_ms} settle_ms={settle_ms} total_ms={} hid_still_open={hid_still_open}",
            total_t0.elapsed().as_millis()
        );
        r
    }
}

/// The phone as [`ictl_unlock`] sees it, driven natively
pub(super) struct NativeScreen<'a> {
    pub(super) d: &'a Daemon,
    pub(super) g: &'a mut Inner,
    /// The rotation the keys of the last read that could give the keypad are in: taps go by it
    pub(super) pin: RotationPin,
    /// Whether middle passcode digits (`d2..d(len-1)`) are merged into one HID session (`IPHONE_CONTROL_UNLOCK_MERGE_DIGITS`)
    pub(super) merge_digits: bool,
    #[cfg(test)]
    pub(super) read_keys_calls: usize,
}

/// The lock screen read put in screen points, as taps take them; returns the screen size it is in then.
///
/// On an iPhone held sideways the accessibility service gives SpringBoard's elements in the panel's portrait points:
/// the passcode keypad came out turned a quarter, 1 2 3 up a column and 0 to the right of 8 (foldable iPhone19,4,
/// inner display, iOS 27.2.1, SpringBoard's rotation measured as the screen showed it). Taps take screen points and
/// turn them back by SpringBoard's rotation ([`Daemon::native_tap_with_rotation`]), so read as it came the keypad
/// failed the phone keypad check (no key pressed), and a key tapped where the tree had it would have missed.
/// Turned here by the same rotation, the keypad is a phone keypad again and each tap goes back to its key.
/// iPads and a foldable's inner display are turned in `ax_render` already (`turned_in_render`); another app in front
/// gives screen points; upright needs nothing.
/// Read turned the wrong way, the keypad doesn't pass `ictl_ui::keypad`, so no key is pressed
pub(super) fn lock_screen_on_screen(
    src: &mut elements::Source,
    size: ScreenSize,
    rotation: Rotation,
    turned_in_render: bool,
    springboard_front: bool,
) -> ScreenSize {
    if turned_in_render || !springboard_front || rotation == Rotation::Portrait {
        return size;
    }
    let screen = rotation.orient(size);
    turn_springboard(src, rotation, screen);
    screen
}

/// SpringBoard's rotation that the keys a tap may go to were read in ([`lock_screen_on_screen`]).
///
/// Unlocking reads the keypad once and taps every digit at the points of that read, with the passcode field read
/// between the taps. Only a read the keypad may come from sets it ([`Self::keys_read`], from
/// `NativeScreen::read_keys`); a field read (`NativeScreen::read_turned`) doesn't, or a turn between two digits would
/// be taken for the keys' rotation, and the next digit's point, still in the old rotation's screen points, would go to
/// another key
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum RotationPin {
    /// No keypad read has run yet
    #[default]
    Unset,
    /// The last keypad read had this rotation (its points are in this rotation's screen points)
    Pinned(Rotation),
    /// The last keypad read could not measure rotation, so neither `ax_render_with_rotation` nor
    /// `lock_screen_on_screen` turned the tree: its points are unturned (panel portrait points), so only a `Portrait`
    /// screen matches them
    Unturned,
}

impl RotationPin {
    /// A read whose elements may give the keypad: its points are in `rotation`'s screen points (`None`: unturned)
    pub(super) fn keys_read(&mut self, rotation: Option<Rotation>) {
        *self = match rotation {
            Some(r) => Self::Pinned(r),
            None => Self::Unturned,
        };
    }

    /// The rotation a tap goes by: the one the keys were read in. An error, no touch, when the screen has turned since
    /// or its rotation can't be read now: the keys aren't where the read had them, and a tap off its key may type
    /// another digit. When the read was [`Self::Unturned`], only `Portrait` is accepted so unturned portrait
    /// coordinates are never transformed as landscape
    pub(super) fn for_tap(self, now: Option<Rotation>) -> Result<Option<Rotation>, String> {
        match (self, now) {
            (Self::Pinned(r), Some(n)) if r == n => Ok(Some(r)),
            (Self::Pinned(r), Some(n)) => {
                Err(format!("the screen turned since the lock screen was read ({r:?}, now {n:?}), no touch sent"))
            }
            (Self::Pinned(r), None) => {
                Err(format!("the screen's rotation can't be read now (the lock screen was read {r:?}), no touch sent"))
            }
            (Self::Unturned, Some(Rotation::Portrait)) => Ok(Some(Rotation::Portrait)),
            (Self::Unturned, Some(n)) => Err(format!(
                "the lock screen was read without a rotation (unturned), but the screen is {n:?} now, no touch sent"
            )),
            (Self::Unturned, None) => Err(
                "the screen's rotation can't be read now (the lock screen was read without a rotation), no touch sent"
                    .to_owned(),
            ),
            (Self::Unset, n) => Ok(n),
        }
    }

    /// Whether the last keypad read had no rotation and left the tree unturned
    pub(super) fn is_unturned(self) -> bool {
        matches!(self, Self::Unturned)
    }
}

/// A touch sent over HID doesn't count when its session closes right after it: the passcode keypad came up, but no
/// key went down and the field stayed at 0 digits, so unlocking failed with "couldn't bring up the keypad" (or
/// stopped at the 2nd or 3rd digit). Not every time: the same phone unlocked with no wait for hours, then lost
/// every key. Unlocks while it lost them, by how long the session stayed open after the touch (iPhone19,7,
/// iOS 27.2.1, one daemon, the waits taken in turn): 0 ms 0 of 9, 50 ms 0 of 3, 100 ms 0 of 3, 150 ms 1 of 3,
/// 200 ms 3 of 4, 250 ms 5 of 5, 350 ms 3 of 3. An unlock takes about 1.5 s longer for it (8.3 s without)
///
/// Counted from when the phone has the touch ([`touch_arrived`]), not from when it was sent. With that and the answer
/// waited for when the session opens, unlocks over Wi-Fi lost a key once in 46, without 7 times in 44 (iPhone16,2,
/// iOS 27.2.1, the same evening). Why the phone drops them isn't known: the lost touches were sent and closed at the
/// same times as the others, and holding touch and close back to arrive together lost none of 36 over USB
pub(super) const TOUCH_LANDS: Duration = Duration::from_millis(350);

/// Waits until the phone has the touch just sent, and counts [`TOUCH_LANDS`] from then
async fn touch_arrived(g: &mut Inner) {
    if let Some(h) = g.session.tunnel.as_mut().and_then(ictl_device::Tunnel::open_hid) {
        h.wait_arrived().await;
        g.session.hid.used = Some(Instant::now());
    }
}

/// How much longer the HID session has to stay open for the last touch sent over it to count, `since` it arrived
pub(super) fn touch_lands_in(since: Option<Duration>) -> Option<Duration> {
    TOUCH_LANDS.checked_sub(since?).filter(|d| !d.is_zero())
}

/// How long after the HID session closes the lock screen's elements may take to come back
const LOCK_SCREEN_BACK: Duration = Duration::from_secs(3);

/// A step that failed: unlocking tries another round
fn step(e: impl std::error::Error + Send + Sync + 'static) -> ScreenError {
    ScreenError::Step(Box::new(e))
}

/// The phone can't be looked at: unlocking takes it for not locked, the next call says why
fn unavailable(e: impl std::error::Error + Send + Sync + 'static) -> ScreenError {
    ScreenError::Unavailable(Box::new(e))
}

impl NativeScreen<'_> {
    /// Measures SpringBoard's live rotation (retrying once after 100 ms on a missed lockdown reply) and records it so
    /// [`Daemon::screen`] and [`Daemon::ax_render_with_rotation`] see the fresh orientation.
    async fn live_rotation(&mut self) -> Option<Rotation> {
        let t0 = Instant::now();
        let mut rotation = self.d.native_rotation(self.g).await;
        let mut retried = false;
        if rotation.is_none() {
            retried = true;
            // lockdown missed one answer: once more before leaving the tree unturned or refusing a tap
            tokio::time::sleep(Duration::from_millis(100)).await;
            rotation = self.d.native_rotation(self.g).await;
        }
        if let Some(r) = rotation {
            self.d.observe_rotation(self.g, r, crate::core::RotationSource::SpringBoard).await;
        }
        tracing::debug!(
            "native unlock live_rotation: ms={} retried={retried} ok={}",
            t0.elapsed().as_millis(),
            rotation.is_some()
        );
        rotation
    }

    /// A read the keypad may come from (`elements`): [`Self::read_turned`], and the rotation taps go
    /// by pinned to it ([`RotationPin`])
    async fn read_keys(&mut self) -> crate::error::Result<(elements::Source, ScreenSize)> {
        #[cfg(test)]
        {
            self.read_keys_calls += 1;
        }
        let (src, size, rotation) = self.read_turned().await?;
        self.pin.keys_read(rotation);
        Ok((src, size))
    }

    /// Reads the lock screen in screen points ([`lock_screen_on_screen`]), measuring SpringBoard's rotation once for
    /// both [`Daemon::ax_render_with_rotation`] and [`lock_screen_on_screen`] / [`RotationPin`].
    ///
    /// With the HID session's screen stream open, the phone hides the lock screen and its passcode keypad from
    /// accessibility (one element, the app's, for every session; iPhone 15 Pro Max, iOS 27.2.1), so the session is
    /// closed first (not before the last touch has landed, [`TOUCH_LANDS`]), and the elements come back a moment after.
    /// Leaves the pin alone: the passcode field read between digits uses this, the keys tapped next being the ones
    /// read before.
    async fn read_turned(&mut self) -> crate::error::Result<(elements::Source, ScreenSize, Option<Rotation>)> {
        let was_open = self.g.session.tunnel.as_ref().is_some_and(ictl_device::Tunnel::hid_open);
        let lands_t0 = Instant::now();
        if was_open && let Some(left) = touch_lands_in(self.g.session.hid.used.map(|t| t.elapsed())) {
            tokio::time::sleep(left).await;
        }
        let touch_lands_ms = lands_t0.elapsed().as_millis();
        let close_t0 = Instant::now();
        crate::core::close_hid(self.g).await;
        let close_hid_ms = close_t0.elapsed().as_millis();
        let t0 = Instant::now();
        let is_ipad = self.g.conn.info.as_ref().is_some_and(|i| i.product_type.starts_with("iPad"));
        let mut ax_polls = 0u32;
        loop {
            ax_polls += 1;
            let snap = Box::pin(self.d.ax_snapshot(self.g, Duration::from_secs(3), true)).await?;
            // While the lock screen is still coming back after closing HID, a bare app element with no children or
            // overlays cannot produce > 1 node — wait before spending a lockdown rotation query.
            if snap.app.len() <= 1 && snap.overlays.is_empty() && was_open && t0.elapsed() < LOCK_SCREEN_BACK {
                tokio::time::sleep(Duration::from_millis(150)).await;
                continue;
            }
            let rot_t0 = Instant::now();
            let rotation = self.live_rotation().await;
            let rot_ms = rot_t0.elapsed().as_millis();
            let render_t0 = Instant::now();
            let (mut src, size, _) =
                Box::pin(self.d.ax_render_with_rotation(self.g, &snap, SpringBoardRotation::Measured(rotation)))
                    .await?;
            let render_ms = render_t0.elapsed().as_millis();
            let shown = src.nodes().nth(1).is_some();
            if shown || !was_open || t0.elapsed() >= LOCK_SCREEN_BACK {
                tracing::debug!(
                    "native unlock read_turned: was_open={was_open} touch_lands_ms={touch_lands_ms} close_hid_ms={close_hid_ms} ax_wait_ms={} ax_polls={ax_polls} rot_ms={rot_ms} render_ms={render_ms} shown={shown}",
                    t0.elapsed().as_millis()
                );
                // the next touch reopens HID no sooner than the gap after this read, as it used to (the read can take
                // from 0.1 to 3 s)
                self.g.session.hid.closed_at = Some(Instant::now());
                // turned in `ax_render_with_rotation` already: an iPad, and a foldable's inner display
                // (`turns_like_an_ipad`). Should `live_rotation` miss, `rotation` is None so neither turns it
                let turned_in_render = is_ipad
                    || self.g.session.tunnel.as_ref().is_some_and(|t| {
                        super::ax::turns_like_an_ipad(t.current_display().and_then(|d| d.points), t.display_sizes())
                    });
                let size = match rotation {
                    Some(r) => lock_screen_on_screen(&mut src, size, r, turned_in_render, snap.springboard_front),
                    None => size,
                };
                return Ok((src, size, rotation));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
}

impl Screen for NativeScreen<'_> {
    // nothing to set: no waits as WDA's
    type Waits = ();

    async fn reports_locked(&mut self) -> ScreenResult<bool> {
        self.d.native_locked(self.g).await.map_err(unavailable)
    }

    fn lock_state_trusted(&self) -> bool {
        // lockdown knows: no lock-screen-looking notification center to tell apart
        true
    }

    async fn check_lock(&mut self, _reported: Option<bool>, strict: bool) -> ScreenResult<LockCheck> {
        let t0 = Instant::now();
        let locked = self.d.native_locked(self.g).await.map_err(unavailable)?;
        tracing::debug!("native unlock check_lock: strict={strict} locked={locked} ms={}", t0.elapsed().as_millis());
        // Lockdown's `PasswordProtected` is authoritative (`lock_state_trusted() == true`) without needing a tree read:
        // - In strict mode (post-final-digit confirmation in `enter_rest`), skipping `read_keys()` avoids closing HID
        //   while waiting for unlock, so the first post-unlock action hits a warm HID session.
        // - In non-strict mode, `unlock_once` already polled `elements()` in its `reads_cheaply()` loop and reuses it
        //   (or falls back to `elements()` if incomplete), and `ensure_unlocked`'s pre-check discards `tree`.
        Ok(LockCheck { locked, uncertain: false, tree: None, view: None })
    }

    async fn quick_waits(&mut self) -> ScreenResult<Option<()>> {
        Ok(None)
    }

    async fn restore_waits(&mut self, _: ()) -> ScreenResult<()> {
        Ok(())
    }

    async fn press_home(&mut self, round: u32) -> ScreenResult<()> {
        let t0 = Instant::now();
        let was_hid_open = self.g.session.tunnel.as_ref().is_some_and(ictl_device::Tunnel::hid_open);
        self.d.hid_do(self.g, |h| Box::pin(h.press(Button::Home))).await.map_err(step)?;
        tracing::debug!(
            "native unlock press_home: round={round} was_hid_open={was_hid_open} ms={}",
            t0.elapsed().as_millis()
        );
        Ok(())
    }

    async fn key_space(&mut self) -> ScreenResult<bool> {
        self.d.hid_do(self.g, |h| Box::pin(h.type_ascii(" "))).await.map_err(step)?;
        Ok(true)
    }

    async fn view(&mut self) -> ScreenResult<View> {
        let rot = self.live_rotation().await;
        let size = self.d.screen(self.g).await.map_err(unavailable)?;
        Ok(View::from(rot.map_or(size, |r| r.orient(size))))
    }

    async fn swipe(&mut self, from: (f64, f64), to: (f64, f64), ms: u64) -> ScreenResult<()> {
        let t0 = Instant::now();
        let was_hid_open = self.g.session.tunnel.as_ref().is_some_and(ictl_device::Tunnel::hid_open);
        let seconds = ms as f64 / 1000.0;
        self.d.hid_do_rotated(self.g, None, move |h| Box::pin(h.drag(from, to, seconds))).await.map_err(step)?;
        let arrived_t0 = Instant::now();
        touch_arrived(self.g).await;
        tracing::debug!(
            "native unlock swipe: was_hid_open={was_hid_open} arrived_ms={} total_ms={}",
            arrived_t0.elapsed().as_millis(),
            t0.elapsed().as_millis()
        );
        Ok(())
    }

    async fn tap(&mut self, x: f64, y: f64, _press_ms: u64) -> ScreenResult<()> {
        let t0 = Instant::now();
        let was_hid_open = self.g.session.tunnel.as_ref().is_some_and(ictl_device::Tunnel::hid_open);
        let rot_t0 = Instant::now();
        let now = match self.live_rotation().await {
            Some(r) => Some(r),
            None if self.pin.is_unturned() => self.d.hid_touch_rotation(self.g).await.ok(),
            None => None,
        };
        let rot_ms = rot_t0.elapsed().as_millis();
        let rotation = self.pin.for_tap(now).map_err(|e| step(std::io::Error::other(e)))?;
        let open_hid_ms = if rotation.is_some() {
            let open_t0 = Instant::now();
            let _ = self.d.hid(self.g).await.map_err(step)?;
            open_t0.elapsed().as_millis()
        } else {
            0
        };
        let send_t0 = Instant::now();
        self.d.native_tap_with_rotation(self.g, x, y, rotation).await.map_err(step)?;
        let send_ms = send_t0.elapsed().as_millis();
        let arrived_t0 = Instant::now();
        touch_arrived(self.g).await;
        let arrived_ms = arrived_t0.elapsed().as_millis();
        tracing::debug!(
            "native unlock tap: was_hid_open={was_hid_open} rot_ms={rot_ms} open_hid_ms={open_hid_ms} send_ms={send_ms} arrived_ms={arrived_ms} total_ms={}",
            t0.elapsed().as_millis()
        );
        Ok(())
    }

    async fn elements(&mut self) -> ScreenResult<Vec<elements::Element>> {
        let (src, size) = self.read_keys().await.map_err(step)?;
        Ok(Tree::of(&src, size).elements)
    }

    async fn passcode_field(&mut self) -> ScreenResult<Option<(u32, u32)>> {
        // between digits: the keys tapped next are still the ones read before, so this read doesn't pin
        let (src, size, _) = self.read_turned().await.map_err(step)?;
        Ok(elements::passcode_field(&Tree::of(&src, size).elements))
    }

    fn reads_cheaply(&self) -> bool {
        // a read of the lock screen takes about 0.1 s
        true
    }

    fn merges_leading_digits(&self) -> bool {
        self.merge_digits
    }
}
