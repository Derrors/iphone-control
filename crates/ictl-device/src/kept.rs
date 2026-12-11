//! The lockdown connections kept for the two queries made before every touch of the control page and every tap:
//! whether the phone is locked ([`Device::passcode_locked`]) and its interface orientation
//! ([`Device::interface_rotation`]). Each is a few bytes, but a new connection is a TCP connection and one or two
//! paired TLS handshakes: over Wi-Fi about 0.2 and 0.45 s, so a touch down on the control page took 0.56–0.95 s
//! (iPhone 15 Pro Max, iOS 27.2.1) where its up took 3 ms. Kept, a query is one round trip.
//!
//! A kept connection is used again for [`KEEP_FOR`] after its last answer. Both queries only read, so one that fails
//! on a kept connection (closed by the phone, the link changed) is asked again on a new one, within the query's
//! usual time limit. Two queries at once each get a connection: the one put back last is kept.

use std::time::{Duration, Instant};

use idevice::IdeviceService;
use idevice::lockdown::LockdownClient;
use idevice::springboardservices::{InterfaceOrientation, SpringBoardServicesClient};

use crate::{Device, DeviceError, Result, Rotation, limit, rotation_from_interface};

/// A kept connection is asked again for this long after its last answer; older ones are closed.
/// Aligned with the daemon's default `HID_IDLE` (120 s) so normal AI think intervals don't drop and
/// re-handshake the lockdown / SpringBoardServices TLS sessions on every step.
pub(crate) const KEEP_FOR: Duration = Duration::from_secs(120);
/// What a kept connection gets to answer before a new one is made. Healthy warm queries finish in
/// ~7 ms over USB and tens of milliseconds over Wi-Fi; capping the probe at 400 ms is precautionary
/// insurance against a silently dropped Wi-Fi socket stalling for 1.5 s (real unplugged iOS 27.2.1
/// battery doze tests up to 105 s still kept the lockdown connection alive).
const KEPT_TRY: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(crate) struct Kept {
    lockdown: Option<Held<LockdownClient>>,
    springboard: Option<Held<SpringBoardServicesClient>>,
}

pub(crate) struct Held<C> {
    pub(crate) client: C,
    pub(crate) used: Instant,
}

impl<C> Held<C> {
    pub(crate) fn new(client: C) -> Self {
        Self { client, used: Instant::now() }
    }

    pub(crate) fn fresh(&self) -> bool {
        self.fresh_at(Instant::now())
    }

    pub(crate) fn fresh_at(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.used) < KEEP_FOR
    }
}

impl Kept {
    /// Closes the connections not used for [`KEEP_FOR`]
    fn drop_idle(&mut self) {
        if self.lockdown.as_ref().is_some_and(|h| !h.fresh()) {
            self.lockdown = None;
        }
        if self.springboard.as_ref().is_some_and(|h| !h.fresh()) {
            self.springboard = None;
        }
    }
}

/// Runs a read-only query against a kept connection if a fresh one is held (bounded by [`KEPT_TRY`]), falling back to
/// `fresh` on cold/expired/failed/timed-out attempts and keeping the resulting connection on success.
async fn query_kept<C, T, FF>(
    mut take: impl FnMut() -> Option<Held<C>>,
    mut put: impl FnMut(Held<C>),
    now: impl Fn() -> Instant,
    try_kept: impl AsyncFnOnce(&mut C) -> Option<T>,
    fresh: impl FnOnce() -> FF,
) -> Result<T>
where
    FF: std::future::Future<Output = Result<(C, T)>>,
{
    let held = take().filter(|h| h.fresh_at(now()));
    if let Some(mut h) = held
        && let Ok(Some(val)) = tokio::time::timeout(KEPT_TRY, try_kept(&mut h.client)).await
    {
        h.used = now();
        put(h);
        return Ok(val);
    }
    let (client, val) = fresh().await?;
    put(Held { client, used: now() });
    Ok(val)
}

impl Device {
    /// The kept connections, locked only to take one out or put one back (never across a query)
    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.provider.kept.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the phone is locked: lockdown's `PasswordProtected`, true while it needs its passcode (iOS 27's
    /// developer disk image doesn't implement CoreDevice's lock state). A phone without a passcode never reads as
    /// locked. The session is kept for the next time
    pub async fn passcode_locked(&self) -> Result<bool> {
        query_kept(
            || self.kept().lockdown.take(),
            |h| self.kept().lockdown = Some(h),
            Instant::now,
            async |client| client.get_value(Some("PasswordProtected"), None).await.ok()?.as_boolean(),
            || {
                limit(ictl_l10n::text!("查锁屏状态", "check the lock state"), Duration::from_secs(5), async {
                    let mut lockdown = LockdownClient::connect(&*self.provider).await?;
                    // asked without a session, lockdown answers "this request was prohibited"
                    let pairing = idevice::provider::IdeviceProvider::get_pairing_file(&*self.provider).await?;
                    lockdown.start_session(&pairing).await?;
                    let v = lockdown.get_value(Some("PasswordProtected"), None).await?;
                    let locked =
                        v.as_boolean().ok_or_else(|| DeviceError::Idevice(format!("PasswordProtected: {v:?}")))?;
                    Ok((lockdown, locked))
                })
            },
        )
        .await
    }

    /// SpringBoard reports the four interface orientations separately, even when WDA lacks /rotation. The connection is
    /// kept for the next time
    pub async fn interface_rotation(&self) -> Result<Option<Rotation>> {
        let o: InterfaceOrientation = query_kept(
            || self.kept().springboard.take(),
            |h| self.kept().springboard = Some(h),
            Instant::now,
            async |client| client.get_interface_orientation().await.ok(),
            || {
                limit(ictl_l10n::text!("读界面方向", "read interface orientation"), Duration::from_secs(2), async {
                    let mut springboard = SpringBoardServicesClient::connect(&*self.provider).await?;
                    let o = springboard.get_interface_orientation().await?;
                    Ok((springboard, o))
                })
            },
        )
        .await?;
        Ok(rotation_from_interface(o))
    }

    /// Closes the kept query connections not used for 120 s (one taken out for a query isn't there to close)
    pub fn close_idle_queries(&self) {
        self.kept().drop_idle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct TrackedClient {
        id: usize,
        drops: Arc<Mutex<Vec<usize>>>,
    }

    impl Drop for TrackedClient {
        fn drop(&mut self) {
            self.drops.lock().unwrap().push(self.id);
        }
    }

    #[test]
    fn kept_query_connection_stays_fresh_for_keep_for() {
        let t0 = Instant::now();
        let h = Held { client: (), used: t0 };
        assert!(h.fresh_at(t0 + Duration::from_secs(25)), "25 s AI think gap stays warm");
        assert!(h.fresh_at(t0 + Duration::from_secs(90)), "90 s AI think gap stays warm");
        assert!(h.fresh_at(t0 + KEEP_FOR - Duration::from_millis(1)));
        assert!(!h.fresh_at(t0 + KEEP_FOR));
    }

    #[tokio::test]
    async fn query_kept_cold_miss_stores_client_and_warm_hit_reuses_and_refreshes_timestamp() {
        let slot: Mutex<Option<Held<TrackedClient>>> = Mutex::new(None);
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let clock = Mutex::new(t0);
        let now = || *clock.lock().unwrap();

        // Cold miss opens client #1 and stores it in the slot.
        let mut fresh_calls = 0usize;
        let v1 = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_| -> Option<usize> { panic!("cold slot must not call try_kept") },
            || {
                fresh_calls += 1;
                let drops = drops.clone();
                async move { Ok((TrackedClient { id: 1, drops }, 101)) }
            },
        )
        .await
        .unwrap();
        assert_eq!((v1, fresh_calls), (101, 1));
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(1));

        // 60 s later (< KEEP_FOR): warm hit reuses client #1 without opening a new one and refreshes `used`.
        *clock.lock().unwrap() = t0 + Duration::from_secs(60);
        let v2 = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| Some(c.id * 1000),
            || async { panic!("warm hit must not open fresh connection") },
        )
        .await
        .unwrap();
        assert_eq!(v2, 1000);
        assert!(drops.lock().unwrap().is_empty(), "warm client stayed alive");

        // At t0 + 60 s + (KEEP_FOR - 1 s) (> t0 + KEEP_FOR!): still warm because the previous hit refreshed `used`.
        *clock.lock().unwrap() = t0 + Duration::from_secs(60) + KEEP_FOR - Duration::from_secs(1);
        let v3 = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| Some(c.id * 2000),
            || async { panic!("refreshed warm client must still be fresh") },
        )
        .await
        .unwrap();
        assert_eq!(v3, 2000);
    }

    #[tokio::test]
    async fn query_kept_discards_expired_client_without_querying_it_and_opens_fresh() {
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let slot: Mutex<Option<Held<TrackedClient>>> =
            Mutex::new(Some(Held { client: TrackedClient { id: 1, drops: drops.clone() }, used: t0 }));
        let clock = Mutex::new(t0 + KEEP_FOR);
        let now = || *clock.lock().unwrap();

        let mut dropped_before_fresh = Vec::new();
        let val = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_| -> Option<usize> { panic!("expired client must never be queried") },
            || {
                dropped_before_fresh = drops.lock().unwrap().clone();
                let drops = drops.clone();
                async move { Ok((TrackedClient { id: 2, drops }, 202)) }
            },
        )
        .await
        .unwrap();
        assert_eq!(val, 202);
        assert_eq!(dropped_before_fresh, vec![1], "expired client dropped before opening fresh");
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn query_kept_falls_back_on_error_and_kept_try_timeout_dropping_old_client_first() {
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let slot: Mutex<Option<Held<TrackedClient>>> =
            Mutex::new(Some(Held { client: TrackedClient { id: 1, drops: drops.clone() }, used: t0 }));
        let now = || t0;

        // 1) Kept query returns None (e.g. broken pipe / non-bool plist): drops client #1 before fresh opens #2.
        let mut dropped_before_fresh = Vec::new();
        let v1 = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_| -> Option<usize> { None },
            || {
                dropped_before_fresh = drops.lock().unwrap().clone();
                let drops = drops.clone();
                async move { Ok((TrackedClient { id: 2, drops }, 22)) }
            },
        )
        .await
        .unwrap();
        assert_eq!(v1, 22);
        assert_eq!(dropped_before_fresh, vec![1]);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(2));

        // 2) Kept query stalls past KEPT_TRY (400 ms virtual clock): aborts probe, drops #2, falls back to #3.
        let start = tokio::time::Instant::now();
        let mut dropped_before_fresh_2 = Vec::new();
        let v2 = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_| -> Option<usize> { std::future::pending().await },
            || {
                dropped_before_fresh_2 = drops.lock().unwrap().clone();
                let drops = drops.clone();
                async move { Ok((TrackedClient { id: 3, drops }, 33)) }
            },
        )
        .await
        .unwrap();
        assert_eq!(v2, 33);
        assert!(
            start.elapsed() >= KEPT_TRY && start.elapsed() < KEPT_TRY * 2,
            "must wait KEPT_TRY before abandoning kept probe: {:?}",
            start.elapsed()
        );
        assert_eq!(dropped_before_fresh_2, vec![1, 2]);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(3));

        // 3) Both kept probe and fresh fail: propagates fresh error and leaves slot empty.
        let err = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_| -> Option<usize> { None },
            || async { Err::<(TrackedClient, usize), _>(DeviceError::Idevice("fresh failed".into())) },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("fresh failed"), "{err}");
        assert!(slot.lock().unwrap().is_none(), "failed fresh query must leave slot empty");
    }

    #[tokio::test]
    async fn query_kept_allows_concurrent_queries_without_holding_slot_and_keeps_last_returned() {
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let slot = Arc::new(Mutex::new(Some(Held { client: TrackedClient { id: 1, drops: drops.clone() }, used: t0 })));
        let entered_a = Arc::new(tokio::sync::Notify::new());
        let release_a = Arc::new(tokio::sync::Notify::new());

        let slot_a = slot.clone();
        let entered_a2 = entered_a.clone();
        let release_a2 = release_a.clone();
        let task_a = tokio::spawn(async move {
            query_kept(
                || slot_a.lock().unwrap().take(),
                |h| *slot_a.lock().unwrap() = Some(h),
                || t0,
                async move |c| {
                    entered_a2.notify_one();
                    release_a2.notified().await;
                    Some(c.id)
                },
                || async { panic!("task A took warm client #1") },
            )
            .await
            .unwrap()
        });

        // Wait until task A has taken #1 out and is parked inside try_kept.
        entered_a.notified().await;

        // Task B runs concurrently without blocking on A: sees empty slot, opens #2, finishes first and stores #2.
        let drops_b = drops.clone();
        let v_b = query_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            || t0,
            async |_| -> Option<usize> { panic!("slot is empty while A holds #1") },
            || async move { Ok((TrackedClient { id: 2, drops: drops_b }, 2)) },
        )
        .await
        .unwrap();
        assert_eq!(v_b, 2);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(2));

        // Unpark task A: finishes last and replaces #2 in the slot with #1 (dropping #2).
        release_a.notify_one();
        assert_eq!(task_a.await.unwrap(), 1);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(1));
        assert_eq!(*drops.lock().unwrap(), vec![2], "last returned client stays kept; earlier one dropped");
    }
}
