//! The lockdown and SpringBoardServices connections kept warm for [`KEEP_FOR`] across repeated queries and
//! service starts.
//!
//! Each cold lockdown connection is a TCP connect, `ProductVersion` lookup (USB), `StartSession`, and a paired
//! TLS handshake (~0.2 s over Wi-Fi; starting a service adds a second TCP+TLS handshake, ~0.45 s total). Keeping
//! the authenticated [`LockdownClient`] session warm lets:
//! - read-only lockdown queries ([`Device::passcode_locked`], [`Device::wifi_connections`], Wi-Fi [`Device::info`])
//!   finish in a single round trip; and
//! - lockdown-started services (`springboardservices`, `amfi`, `misagent`, `CoreDeviceProxy`, `installation_proxy`,
//!   `crashreportmover`, `crashreportcopymobile`, `webinspector`, `os_trace_relay`) skip the lockdown connect and
//!   TLS handshake via [`LockdownClient::start_service`] before opening the service socket and TLS session outside
//!   the lockdown timeout.
//!
//! [`Device::interface_rotation`] additionally keeps its [`SpringBoardServicesClient`] connection warm directly
//! so repeated orientation checks before every touch take one round trip without touching lockdown at all.
//!
//! A kept connection is used again for [`KEEP_FOR`] after its last answer (and dropped periodically by
//! [`Device::close_idle_queries`] or immediately on [`Device::disconnect_wifi`]). Taking a connection out of the
//! slot before awaiting makes every operation cancellation-safe and lock-free across I/O; concurrent callers each
//! get their own connection and the one returned last stays kept.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use idevice::lockdown::LockdownClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::IdeviceProvider;
use idevice::springboardservices::{InterfaceOrientation, SpringBoardServicesClient};
use idevice::{Idevice, IdeviceError, IdeviceService};

use crate::{Device, DeviceError, Result, Rotation, limit, rotation_from_interface};

/// A kept connection is asked again for this long after its last answer; older ones are closed.
/// Aligned with the daemon's default `HID_IDLE` (120 s) so normal AI think intervals don't drop and
/// re-handshake the lockdown / SpringBoardServices TLS sessions on every step.
pub(crate) const KEEP_FOR: Duration = Duration::from_secs(120);
/// What a kept connection gets to answer a single read-only query before a new one is made. Healthy warm queries
/// finish in ~7 ms over USB and tens of milliseconds over Wi-Fi; capping the probe at 400 ms is precautionary
/// insurance against a silently dropped Wi-Fi socket stalling for 1.5 s (real unplugged iOS 27.2.1 battery doze
/// tests up to 105 s still kept the lockdown connection alive).
pub(crate) const KEPT_TRY: Duration = Duration::from_millis(400);
/// What a kept [`LockdownClient`] gets to answer a single `StartService` RPC before we treat the idle lockdown socket
/// as stalled and fall back to a fresh lockdown session.
///
/// The subsequent TCP connect and service TLS handshake run *after* returning the healthy lockdown session to
/// [`Kept::lockdown`], so a slow service TLS handshake (e.g. `com.apple.webinspector`) never evicts a healthy lockdown
/// session or triggers a duplicate `StartService` RPC. 1 s avoids false timeouts on healthy Wi-Fi while leaving >= 1 s
/// inside the tightest caller budget (`interface_rotation`'s 2 s) for a fresh lockdown fallback.
const KEPT_SERVICE_TRY: Duration = Duration::from_secs(1);

/// An authenticated lockdown session (`LockdownClient::connect` + `start_session`) kept warm for subsequent
/// read-only queries and [`LockdownClient::start_service`] calls.
pub(crate) struct KeptLockdown {
    pub(crate) client: LockdownClient,
    pub(crate) legacy: bool,
}

#[derive(Default)]
pub(crate) struct Kept {
    lockdown: Option<Held<KeptLockdown>>,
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
        self.drop_idle_at(Instant::now());
    }

    fn drop_idle_at(&mut self, now: Instant) {
        if self.lockdown.as_ref().is_some_and(|h| !h.fresh_at(now)) {
            self.lockdown = None;
        }
        if self.springboard.as_ref().is_some_and(|h| !h.fresh_at(now)) {
            self.springboard = None;
        }
    }

    /// Drops all kept connections immediately (e.g. when a Wi-Fi attachment is disconnected).
    pub(crate) fn clear(&mut self) {
        self.lockdown = None;
        self.springboard = None;
    }

    /// Drops only the kept lockdown session (e.g. before iOS 17–18 legacy `ImageMounter` connects).
    pub(crate) fn clear_lockdown(&mut self) {
        self.lockdown = None;
    }

    pub(crate) fn take_lockdown(&mut self, now: Instant) -> Option<KeptLockdown> {
        self.lockdown.take().filter(|h| h.fresh_at(now)).map(|h| h.client)
    }

    pub(crate) fn put_lockdown(&mut self, kept: KeptLockdown, now: Instant) {
        self.lockdown = Some(Held { client: kept, used: now });
    }
}

/// How [`start_service_kept`] handles an error returned by [`LockdownClient::start_service_stream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptServiceErrorAction {
    /// Clean device-state rejection delivered over a healthy, synchronized lockdown TLS stream (e.g. phone
    /// locked, developer mode off, or service absent): keep the warm lockdown session and return immediately.
    KeepAndFail,
    /// Security, pairing, or detached-device error: drop the lockdown session and return immediately without
    /// retrying.
    DropAndFail,
    /// Likely stale / closed / expired lockdown session or transient transport error: drop the old lockdown
    /// session and retry once on a fresh authenticated lockdown session.
    DropAndRetry,
}

/// Classifies an [`IdeviceError`] from [`LockdownClient::start_service_stream`].
fn classify_kept_service_error(err: &IdeviceError) -> KeptServiceErrorAction {
    match err {
        IdeviceError::DeviceIdentityVerification
        | IdeviceError::UnencryptedNetworkService
        | IdeviceError::InvalidHostID
        | IdeviceError::DeviceNotFound
        | IdeviceError::PairingDialogResponsePending
        | IdeviceError::UserDeniedPairing => KeptServiceErrorAction::DropAndFail,

        IdeviceError::PasswordProtected
        | IdeviceError::DeviceLocked
        | IdeviceError::DeveloperModeNotEnabled
        | IdeviceError::ServiceNotFound => KeptServiceErrorAction::KeepAndFail,

        IdeviceError::UnknownErrorType(msg) if msg == "InvalidService" || msg.starts_with("InvalidService ") => {
            KeptServiceErrorAction::KeepAndFail
        }

        _ => KeptServiceErrorAction::DropAndRetry,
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

/// Starts a lockdown service stream on a kept authenticated lockdown session when fresh (bounded by
/// [`KEPT_SERVICE_TRY`]), falling back to `open_fresh` on cold/expired/stale/timed-out attempts while respecting
/// [`classify_kept_service_error`] for non-retryable security and device-state rejections.
async fn start_service_kept<C, S, OpenFut>(
    mut take: impl FnMut() -> Option<Held<C>>,
    mut put: impl FnMut(Held<C>),
    now: impl Fn() -> Instant,
    mut try_start: impl AsyncFnMut(&mut C) -> std::result::Result<S, IdeviceError>,
    open_fresh: impl FnOnce() -> OpenFut,
) -> Result<S>
where
    OpenFut: std::future::Future<Output = Result<C>>,
{
    let held = take().filter(|h| h.fresh_at(now()));
    if let Some(mut h) = held {
        match tokio::time::timeout(KEPT_SERVICE_TRY, try_start(&mut h.client)).await {
            Ok(Ok(stream)) => {
                h.used = now();
                put(h);
                return Ok(stream);
            }
            Ok(Err(e)) => match classify_kept_service_error(&e) {
                KeptServiceErrorAction::KeepAndFail => {
                    h.used = now();
                    put(h);
                    return Err(e.into());
                }
                KeptServiceErrorAction::DropAndFail => {
                    drop(h);
                    return Err(e.into());
                }
                KeptServiceErrorAction::DropAndRetry => {
                    tracing::debug!("lockdown start_service_stream on kept session failed, reconnecting: {e}");
                    drop(h);
                }
            },
            Err(_) => {
                tracing::debug!(
                    "lockdown start_service_stream on kept session timed out after {} ms, reconnecting",
                    KEPT_SERVICE_TRY.as_millis()
                );
                drop(h);
            }
        }
    }

    let mut client = open_fresh().await?;
    match try_start(&mut client).await {
        Ok(stream) => {
            put(Held { client, used: now() });
            Ok(stream)
        }
        Err(e) => {
            if classify_kept_service_error(&e) == KeptServiceErrorAction::KeepAndFail {
                put(Held { client, used: now() });
            }
            Err(e.into())
        }
    }
}

pub(crate) async fn open_paired_lockdown_on(
    provider: &dyn IdeviceProvider,
    pairing: &PairingFile,
) -> Result<KeptLockdown> {
    let mut client = LockdownClient::connect(provider).await?;
    let legacy = client.start_session(pairing).await?;
    Ok(KeptLockdown { client, legacy })
}

/// Maps an error from a lockdown-started service's TLS handshake (`Idevice::start_session`). When `preserve_tls_io` is
/// `true`, peer-closed / transport [`IdeviceError::Socket`] errors (other than tunnel/network-unreachable closures) are
/// preserved as [`DeviceError::Io`] so callers such as [`Device::web_inspector`] can distinguish a service closing its
/// own TLS connection (e.g. Web Inspector disabled on iPadOS 26) from lockdown/usbmuxd errors.
fn map_service_tls_error(err: IdeviceError, preserve_tls_io: bool) -> DeviceError {
    match err {
        IdeviceError::Socket(io) if preserve_tls_io && !crate::is_tunnel_closed_io(&io) => DeviceError::Io(io),
        other => other.into(),
    }
}

/// Starts `service_name` on `kept`'s warm [`LockdownClient`] (or opens a fresh authenticated lockdown session on
/// `provider` and keeps it warm), then connects to the returned service port and upgrades it to TLS when required.
///
/// Only the lockdown `StartService` RPC runs under [`KEPT_SERVICE_TRY`] and retry classification; once lockdown
/// returns `(port, ssl)`, the healthy [`KeptLockdown`] is put back in `kept` immediately before connecting to `port`
/// and running the service TLS handshake, so a slow or peer-closed service TLS handshake never evicts the warm
/// lockdown session or triggers a duplicate `StartService` RPC.
async fn start_service_stream_inner(
    provider: &dyn IdeviceProvider,
    kept: &Mutex<Kept>,
    service_name: &str,
    preserve_tls_io: bool,
) -> Result<Idevice> {
    let pairing = provider.get_pairing_file().await?;
    let (port, ssl, legacy) = start_service_kept(
        || kept.lock().unwrap_or_else(|p| p.into_inner()).lockdown.take(),
        |h| kept.lock().unwrap_or_else(|p| p.into_inner()).lockdown = Some(h),
        Instant::now,
        async |k| k.client.start_service(service_name).await.map(|(port, ssl)| (port, ssl, k.legacy)),
        || open_paired_lockdown_on(provider, &pairing),
    )
    .await?;

    let mut idevice = match provider.connect(port).await {
        Ok(stream) => stream,
        Err(e) => {
            if matches!(classify_kept_service_error(&e), KeptServiceErrorAction::DropAndFail) {
                kept.lock().unwrap_or_else(|p| p.into_inner()).clear_lockdown();
            }
            return Err(e.into());
        }
    };
    if ssl && let Err(e) = idevice.start_session(&pairing, legacy).await {
        if matches!(classify_kept_service_error(&e), KeptServiceErrorAction::DropAndFail) {
            kept.lock().unwrap_or_else(|p| p.into_inner()).clear_lockdown();
        }
        return Err(map_service_tls_error(e, preserve_tls_io));
    }
    Ok(idevice)
}

async fn start_service_stream_on(
    provider: &dyn IdeviceProvider,
    kept: &Mutex<Kept>,
    service_name: &str,
) -> Result<Idevice> {
    start_service_stream_inner(provider, kept, service_name, false).await
}

impl Device {
    /// The kept connections, locked only to take one out or put one back (never across a query)
    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.provider.kept.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) async fn open_paired_lockdown(&self) -> Result<KeptLockdown> {
        let pairing = self.provider.get_pairing_file().await?;
        open_paired_lockdown_on(&*self.provider, &pairing).await
    }

    pub(crate) fn clear_kept(&self) {
        self.kept().clear();
    }

    pub(crate) fn clear_kept_lockdown(&self) {
        self.kept().clear_lockdown();
    }

    /// Runs a read-only lockdown query against the kept authenticated lockdown session when fresh, falling back
    /// to `fresh` on cold/expired/failed/timed-out attempts.
    pub(crate) async fn query_kept_lockdown<T, FF>(
        &self,
        try_kept: impl AsyncFnOnce(&mut LockdownClient) -> Option<T>,
        fresh: impl FnOnce() -> FF,
    ) -> Result<T>
    where
        FF: std::future::Future<Output = Result<(KeptLockdown, T)>>,
    {
        query_kept(
            || self.kept().lockdown.take(),
            |h| self.kept().lockdown = Some(h),
            Instant::now,
            async |k| try_kept(&mut k.client).await,
            fresh,
        )
        .await
    }

    /// Starts lockdown service `service_name` using the kept authenticated lockdown session when fresh,
    /// falling back to a fresh lockdown session on expiry/transport failure/timeout, and keeping the
    /// resulting authenticated lockdown session warm for subsequent queries and services.
    pub(crate) async fn start_service_stream(&self, service_name: &str) -> Result<Idevice> {
        if let Some(r) = self.provider.remote() {
            return Box::pin(r.shim(&self.udid, service_name)).await;
        }
        start_service_stream_on(&*self.provider, &self.provider.kept, service_name).await
    }

    /// Like [`Self::start_service_stream`], but preserves a post-connect service TLS [`IdeviceError::Socket`] as
    /// [`DeviceError::Io`] so callers such as [`Self::web_inspector`] can report when the service itself closed the
    /// connection during TLS handshake.
    pub(crate) async fn start_service_stream_with_tls_io(&self, service_name: &str) -> Result<Idevice> {
        if let Some(r) = self.provider.remote() {
            return Box::pin(r.shim(&self.udid, service_name)).await;
        }
        start_service_stream_inner(&*self.provider, &self.provider.kept, service_name, true).await
    }

    /// Connects lockdown service `S` via [`Self::start_service_stream`] and wraps the stream with `S::from_stream`.
    pub(crate) async fn connect_service<S: IdeviceService + idevice::RsdService>(&self) -> Result<S> {
        if let Some(r) = self.provider.remote() {
            return Box::pin(r.service::<S>(&self.udid)).await;
        }
        self.lockdown_service::<S>().await
    }
    pub(crate) async fn lockdown_service<S: IdeviceService>(&self) -> Result<S> {
        let stream = self.start_service_stream(S::service_name().as_ref()).await?;
        Ok(S::from_stream(stream).await?)
    }

    /// Whether the phone is locked: lockdown's `PasswordProtected`, true while it needs its passcode (iOS 27's
    /// developer disk image doesn't implement CoreDevice's lock state). A phone without a passcode never reads as
    /// locked. The session is kept for the next time
    pub async fn passcode_locked(&self) -> Result<bool> {
        if let Some(r) = self.provider.remote() {
            return limit("PasswordProtected", crate::QUERY, async {
                let mut client = Box::pin(r.service::<LockdownClient>(&self.udid)).await?;
                client
                    .get_value(Some("PasswordProtected"), None)
                    .await?
                    .as_boolean()
                    .ok_or_else(|| DeviceError::Idevice("PasswordProtected: expected a boolean".into()))
            })
            .await;
        }
        self.query_kept_lockdown(
            async |client| client.get_value(Some("PasswordProtected"), None).await.ok()?.as_boolean(),
            || {
                limit(ictl_l10n::text!("查锁屏状态", "check the lock state"), Duration::from_secs(5), async {
                    // asked without a session, lockdown answers "this request was prohibited"
                    let mut kept = self.open_paired_lockdown().await?;
                    let v = kept.client.get_value(Some("PasswordProtected"), None).await?;
                    let locked =
                        v.as_boolean().ok_or_else(|| DeviceError::Idevice(format!("PasswordProtected: {v:?}")))?;
                    Ok((kept, locked))
                })
            },
        )
        .await
    }

    /// SpringBoard reports the four interface orientations separately, even when WDA lacks /rotation. The connection is
    /// kept for the next time; on a cold/stale miss it starts `com.apple.springboardservices` through the kept
    /// lockdown session.
    pub async fn interface_rotation(&self) -> Result<Option<Rotation>> {
        let o: InterfaceOrientation = query_kept(
            || self.kept().springboard.take(),
            |h| self.kept().springboard = Some(h),
            Instant::now,
            async |client| client.get_interface_orientation().await.ok(),
            || {
                limit(ictl_l10n::text!("读界面方向", "read interface orientation"), Duration::from_secs(2), async {
                    let mut springboard = self.connect_service::<SpringBoardServicesClient>().await?;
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

    /// Seeds `Kept::lockdown` with an authenticated `LockdownClient` backed by an in-memory duplex stream so
    /// downstream workspace tests can exercise lockdown queries (`passcode_locked`) through `Daemon` without TLS.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn seed_kept_lockdown_for_test(&self) -> tokio::io::DuplexStream {
        let (client_side, server_side) = tokio::io::duplex(8192);
        let client = LockdownClient::new(Idevice::new(Box::new(client_side), "test-lockdown"));
        self.kept().lockdown = Some(Held { client: KeptLockdown { client, legacy: false }, used: Instant::now() });
        server_side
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

    #[test]
    fn classify_kept_service_error_routes_security_device_state_and_transport_errors() {
        for err in [
            IdeviceError::DeviceIdentityVerification,
            IdeviceError::UnencryptedNetworkService,
            IdeviceError::InvalidHostID,
            IdeviceError::DeviceNotFound,
            IdeviceError::PairingDialogResponsePending,
            IdeviceError::UserDeniedPairing,
        ] {
            assert_eq!(
                classify_kept_service_error(&err),
                KeptServiceErrorAction::DropAndFail,
                "expected DropAndFail for {err:?}"
            );
        }

        for err in [
            IdeviceError::PasswordProtected,
            IdeviceError::DeviceLocked,
            IdeviceError::DeveloperModeNotEnabled,
            IdeviceError::ServiceNotFound,
            IdeviceError::UnknownErrorType("InvalidService".into()),
            IdeviceError::UnknownErrorType("InvalidService (not mounted)".into()),
        ] {
            assert_eq!(
                classify_kept_service_error(&err),
                KeptServiceErrorAction::KeepAndFail,
                "expected KeepAndFail for {err:?}"
            );
        }

        for err in [
            IdeviceError::Socket(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof")),
            IdeviceError::SessionInactive,
            IdeviceError::GetProhibited,
            IdeviceError::NoEstablishedConnection,
            IdeviceError::Timeout,
            IdeviceError::UnexpectedResponse("short".into()),
            IdeviceError::UnknownErrorType("StartServiceError".into()),
            IdeviceError::UnknownErrorType("InvalidServiceExtra".into()),
        ] {
            assert_eq!(
                classify_kept_service_error(&err),
                KeptServiceErrorAction::DropAndRetry,
                "expected DropAndRetry for {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn start_service_kept_cold_miss_warm_hit_refresh_and_expiry() {
        let slot: Mutex<Option<Held<TrackedClient>>> = Mutex::new(None);
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let clock = Mutex::new(t0);
        let now = || *clock.lock().unwrap();

        // 1) Cold miss opens client #1 and stores it.
        let mut fresh_calls = 0usize;
        let s1 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| Ok(c.id * 10),
            || {
                fresh_calls += 1;
                let drops = drops.clone();
                async move { Ok(TrackedClient { id: 1, drops }) }
            },
        )
        .await
        .unwrap();
        assert_eq!((s1, fresh_calls), (10, 1));
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(1));

        // 2) Warm hit 60 s later (< KEEP_FOR) reuses #1 without calling open_fresh and refreshes `used`.
        *clock.lock().unwrap() = t0 + Duration::from_secs(60);
        let s2 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| Ok(c.id * 20),
            || async { panic!("warm hit must not open a fresh lockdown session") },
        )
        .await
        .unwrap();
        assert_eq!(s2, 20);
        assert!(drops.lock().unwrap().is_empty());

        // 3) At t0 + 60 s + KEEP_FOR - 1 s (> original t0 + KEEP_FOR): still warm due to refresh.
        *clock.lock().unwrap() = t0 + Duration::from_secs(60) + KEEP_FOR - Duration::from_secs(1);
        let s3 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| Ok(c.id * 30),
            || async { panic!("refreshed lockdown session must still be warm") },
        )
        .await
        .unwrap();
        assert_eq!(s3, 30);

        // 4) Advance by KEEP_FOR: expired client #1 is dropped before opening #2 and never probed.
        let expired_now = *clock.lock().unwrap() + KEEP_FOR;
        *clock.lock().unwrap() = expired_now;
        let mut dropped_before_fresh = Vec::new();
        let s4 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| {
                assert_eq!(c.id, 2, "expired client #1 must never be probed");
                Ok(c.id * 40)
            },
            || {
                dropped_before_fresh = drops.lock().unwrap().clone();
                let drops = drops.clone();
                async move { Ok(TrackedClient { id: 2, drops }) }
            },
        )
        .await
        .unwrap();
        assert_eq!(s4, 80);
        assert_eq!(dropped_before_fresh, vec![1]);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(2));
    }

    #[tokio::test]
    async fn start_service_kept_keep_and_fail_preserves_session_without_retry_on_warm_and_cold() {
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let clock = Mutex::new(t0);
        let now = || *clock.lock().unwrap();
        let slot: Mutex<Option<Held<TrackedClient>>> = Mutex::new(None);

        // 1) Cold miss returns PasswordProtected (KeepAndFail): keeps the freshly opened client #1 warm.
        let err = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_c| Err::<usize, _>(IdeviceError::PasswordProtected),
            || {
                let drops = drops.clone();
                async move { Ok(TrackedClient { id: 1, drops }) }
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DeviceError::PasswordProtected), "{err:?}");
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(1));
        assert!(drops.lock().unwrap().is_empty());

        // 2) Warm hit 60 s later returns InvalidService (KeepAndFail): does NOT retry and refreshes `used`.
        *clock.lock().unwrap() = t0 + Duration::from_secs(60);
        let err = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_c| Err::<usize, _>(IdeviceError::UnknownErrorType("InvalidService".into())),
            || async { panic!("KeepAndFail must not open a fresh lockdown session") },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("InvalidService"), "{err}");
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(1));
        assert!(drops.lock().unwrap().is_empty());

        // 3) Advance past original t0 + KEEP_FOR (still < t0 + 60s + KEEP_FOR): refreshed session is reused!
        *clock.lock().unwrap() = t0 + KEEP_FOR + Duration::from_secs(10);
        let ok = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| Ok(c.id),
            || async { panic!("refreshed KeepAndFail session must stay warm") },
        )
        .await
        .unwrap();
        assert_eq!(ok, 1);
    }

    #[tokio::test]
    async fn start_service_kept_drop_and_fail_evicts_session_without_retry() {
        let t0 = Instant::now();
        let now = || t0;
        for (id, err, check_err) in [
            (
                1usize,
                IdeviceError::DeviceIdentityVerification,
                (|e: &DeviceError| matches!(e, DeviceError::IdentityVerification)) as fn(&DeviceError) -> bool,
            ),
            (
                2,
                IdeviceError::UnencryptedNetworkService,
                (|e: &DeviceError| e.to_string().contains("did not negotiate TLS")) as fn(&DeviceError) -> bool,
            ),
            (
                3,
                IdeviceError::InvalidHostID,
                (|e: &DeviceError| matches!(e, DeviceError::NotPaired)) as fn(&DeviceError) -> bool,
            ),
            (
                4,
                IdeviceError::DeviceNotFound,
                (|e: &DeviceError| matches!(e, DeviceError::NotConnected)) as fn(&DeviceError) -> bool,
            ),
        ] {
            let drops = Arc::new(Mutex::new(Vec::new()));
            let slot = Mutex::new(Some(Held { client: TrackedClient { id, drops: drops.clone() }, used: t0 }));
            let mut err_opt = Some(err);
            let res = start_service_kept(
                || slot.lock().unwrap().take(),
                |h| *slot.lock().unwrap() = Some(h),
                now,
                async |_| Err::<usize, _>(err_opt.take().unwrap()),
                || async { panic!("DropAndFail must not open a fresh lockdown session") },
            )
            .await
            .unwrap_err();
            assert!(check_err(&res), "id={id}: unexpected error {res:?}");
            assert!(slot.lock().unwrap().is_none(), "id={id}: slot must be empty after DropAndFail");
            assert_eq!(*drops.lock().unwrap(), vec![id], "id={id}: kept client must be dropped");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn start_service_kept_retries_on_transport_error_and_timeout_while_allowing_healthy_wifi_tls_time() {
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let now = || t0;
        let slot = Mutex::new(Some(Held { client: TrackedClient { id: 1, drops: drops.clone() }, used: t0 }));

        // 1) A warm service start taking 600 ms (> KEPT_TRY 400 ms, < KEPT_SERVICE_TRY 1 s — typical Wi-Fi
        //    service TLS handshake) must succeed without timing out or opening a fresh lockdown session.
        let v0 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| {
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(c.id * 100)
            },
            || async { panic!("600 ms warm start_service_stream must not false-timeout") },
        )
        .await
        .unwrap();
        assert_eq!(v0, 100);
        assert!(drops.lock().unwrap().is_empty());

        // 2) Transport error (EOF) on #1 drops #1 BEFORE opening #2, then succeeds on #2.
        let mut dropped_before_fresh = Vec::new();
        let v1 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| {
                if c.id == 1 {
                    Err(IdeviceError::Socket(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "closed")))
                } else {
                    Ok(c.id * 100)
                }
            },
            || {
                dropped_before_fresh = drops.lock().unwrap().clone();
                let drops = drops.clone();
                async move { Ok(TrackedClient { id: 2, drops }) }
            },
        )
        .await
        .unwrap();
        assert_eq!(v1, 200);
        assert_eq!(dropped_before_fresh, vec![1]);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(2));

        // 3) SessionInactive on #2 drops #2 BEFORE opening #3, then succeeds on #3.
        let mut dropped_before_fresh_2 = Vec::new();
        let v2 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| if c.id == 2 { Err(IdeviceError::SessionInactive) } else { Ok(c.id * 100) },
            || {
                dropped_before_fresh_2 = drops.lock().unwrap().clone();
                let drops = drops.clone();
                async move { Ok(TrackedClient { id: 3, drops }) }
            },
        )
        .await
        .unwrap();
        assert_eq!(v2, 300);
        assert_eq!(dropped_before_fresh_2, vec![1, 2]);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(3));

        // 4) Stalled warm socket past KEPT_SERVICE_TRY (1 s virtual clock) drops #3 BEFORE opening #4.
        let start = tokio::time::Instant::now();
        let mut dropped_before_fresh_3 = Vec::new();
        let v3 = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |c| {
                if c.id == 3 { std::future::pending().await } else { Ok(c.id * 100) }
            },
            || {
                dropped_before_fresh_3 = drops.lock().unwrap().clone();
                let drops = drops.clone();
                async move { Ok(TrackedClient { id: 4, drops }) }
            },
        )
        .await
        .unwrap();
        assert_eq!(v3, 400);
        assert!(
            start.elapsed() >= KEPT_SERVICE_TRY && start.elapsed() < KEPT_SERVICE_TRY * 2,
            "stalled warm attempt must time out at KEPT_SERVICE_TRY: {:?}",
            start.elapsed()
        );
        assert_eq!(dropped_before_fresh_3, vec![1, 2, 3]);
        assert_eq!(slot.lock().unwrap().as_ref().map(|h| h.client.id), Some(4));

        // 5) Both warm and fresh fail: propagates fresh error and leaves slot empty.
        let err = start_service_kept(
            || slot.lock().unwrap().take(),
            |h| *slot.lock().unwrap() = Some(h),
            now,
            async |_| Err::<usize, _>(IdeviceError::Socket(std::io::Error::other("still down"))),
            || async { Err::<TrackedClient, _>(DeviceError::Idevice("fresh connect failed".into())) },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("fresh connect failed"), "{err}");
        assert!(slot.lock().unwrap().is_none());
        assert_eq!(*drops.lock().unwrap(), vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn start_service_kept_is_cancel_safe_and_allows_concurrent_callers() {
        // 1) Cancellation mid-await drops the taken client and never returns a half-read session to the slot.
        let drops = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let slot = Arc::new(Mutex::new(Some(Held { client: TrackedClient { id: 1, drops: drops.clone() }, used: t0 })));
        let entered = Arc::new(tokio::sync::Notify::new());
        {
            let slot_c = slot.clone();
            let entered_c = entered.clone();
            let fut = start_service_kept(
                || slot_c.lock().unwrap().take(),
                |h| *slot_c.lock().unwrap() = Some(h),
                || t0,
                async move |_c| {
                    entered_c.notify_one();
                    std::future::pending::<std::result::Result<usize, IdeviceError>>().await
                },
                || async { panic!("cancelled before fallback") },
            );
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("should stay pending"),
                _ = entered.notified() => {}
            }
        }
        assert!(slot.lock().unwrap().is_none(), "cancelled call must leave slot empty");
        assert_eq!(*drops.lock().unwrap(), vec![1], "cancelled call must drop taken client");

        // 2) Concurrent callers do not hold the slot mutex across `.await`; last returned stays kept.
        let drops2 = Arc::new(Mutex::new(Vec::new()));
        let slot2 =
            Arc::new(Mutex::new(Some(Held { client: TrackedClient { id: 10, drops: drops2.clone() }, used: t0 })));
        let entered_a = Arc::new(tokio::sync::Notify::new());
        let release_a = Arc::new(tokio::sync::Notify::new());
        let task_a = {
            let slot_a = slot2.clone();
            let entered_a = entered_a.clone();
            let release_a = release_a.clone();
            tokio::spawn(async move {
                start_service_kept(
                    || slot_a.lock().unwrap().take(),
                    |h| *slot_a.lock().unwrap() = Some(h),
                    || t0,
                    async move |c| {
                        entered_a.notify_one();
                        release_a.notified().await;
                        Ok(c.id)
                    },
                    || async { panic!("task A took warm #10") },
                )
                .await
                .unwrap()
            })
        };
        entered_a.notified().await;

        let drops_b = drops2.clone();
        let v_b = start_service_kept(
            || slot2.lock().unwrap().take(),
            |h| *slot2.lock().unwrap() = Some(h),
            || t0,
            async |c| Ok(c.id),
            || async move { Ok(TrackedClient { id: 20, drops: drops_b }) },
        )
        .await
        .unwrap();
        assert_eq!(v_b, 20);
        assert_eq!(slot2.lock().unwrap().as_ref().map(|h| h.client.id), Some(20));

        release_a.notify_one();
        assert_eq!(task_a.await.unwrap(), 10);
        assert_eq!(slot2.lock().unwrap().as_ref().map(|h| h.client.id), Some(10));
        assert_eq!(*drops2.lock().unwrap(), vec![20]);
    }

    // ---- Real wire-protocol + paired-TLS tests (mock usbmuxd USB & Wi-Fi NetworkSession) ----

    mod wire_tests {
        use super::*;
        use std::collections::VecDeque;
        use std::future::Future;
        use std::net::SocketAddr;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use idevice::network_session::NetworkSession;
        use idevice::usbmuxd::UsbmuxdAddr;
        use rcgen::{CertificateParams, KeyPair};
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        use rustls::sign::{CertifiedKey, SingleCertAndKey};
        use rustls::{ServerConfig, crypto::ring, version::TLS13};
        use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
        use tokio::net::{TcpListener, UnixListener, UnixStream};
        use tokio_rustls::TlsAcceptor;

        use crate::{Endpoint, Link};

        const PORT_LOCKDOWN: u16 = LockdownClient::LOCKDOWND_PORT;
        const PORT_AMFI: u16 = 50001;
        const PORT_SPRINGBOARD: u16 = 50002;
        const PORT_MISAGENT: u16 = 50003;
        const PORT_INSTALL_PROXY: u16 = 50004;
        const PORT_WEBINSPECTOR: u16 = 50005;
        const PORT_CRASH_MOVER: u16 = 50006;
        const PORT_OS_TRACE: u16 = 50007;
        const PORT_CRASH_COPY: u16 = 50008;
        const PORT_DROP_BEFORE_TLS: u16 = 50009;
        const PORT_GENERIC_SSL: u16 = 50010;

        fn make_cert(key: &KeyPair, serial: u64) -> CertificateDer<'static> {
            let mut params = CertificateParams::default();
            params.serial_number = Some(serial.into());
            params.self_signed(key).unwrap().der().clone()
        }

        fn make_pairing(device_cert: CertificateDer<'static>) -> PairingFile {
            let host_key = KeyPair::generate().unwrap();
            let host_cert = make_cert(&host_key, 1);
            PairingFile {
                device_certificate: device_cert,
                host_private_key: host_key.serialize_pem().into_bytes(),
                host_certificate: host_cert.clone(),
                root_private_key: vec![],
                root_certificate: host_cert,
                system_buid: "TEST-BUID".into(),
                host_id: "TEST-HOST".into(),
                escrow_bag: None,
                wifi_mac_address: String::new(),
                udid: None,
            }
        }

        fn make_acceptor(presented: CertificateDer<'static>, signing_key: &KeyPair) -> TlsAcceptor {
            let provider = Arc::new(ring::default_provider());
            let key = provider
                .key_provider
                .load_private_key(PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into())
                .unwrap();
            let resolver = SingleCertAndKey::from(CertifiedKey::new(vec![presented], key));
            let config = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(resolver));
            TlsAcceptor::from(Arc::new(config))
        }

        async fn read_framed_plist(s: &mut (impl AsyncRead + Unpin)) -> Option<plist::Dictionary> {
            let len = match s.read_u32().await {
                Ok(n) => n as usize,
                Err(_) => return None,
            };
            let mut buf = vec![0u8; len];
            s.read_exact(&mut buf).await.ok()?;
            plist::from_bytes(&buf).ok()
        }

        async fn write_framed_plist(s: &mut (impl AsyncWrite + Unpin), fields: &[(&str, plist::Value)]) -> bool {
            let dict: plist::Dictionary = fields.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect();
            let mut xml = Vec::new();
            plist::to_writer_xml(&mut xml, &dict).unwrap();
            let mut frame = Vec::with_capacity(4 + xml.len());
            frame.extend_from_slice(&(xml.len() as u32).to_be_bytes());
            frame.extend_from_slice(&xml);
            s.write_all(&frame).await.is_ok() && s.flush().await.is_ok()
        }

        async fn read_mux_packet(s: &mut UnixStream) -> Option<(u32, plist::Dictionary)> {
            let mut hdr = [0u8; 16];
            s.read_exact(&mut hdr).await.ok()?;
            let size = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
            let tag = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
            let mut body = vec![0u8; size.saturating_sub(16)];
            s.read_exact(&mut body).await.ok()?;
            let dict: plist::Dictionary = plist::from_bytes(&body).ok()?;
            Some((tag, dict))
        }

        async fn write_mux_packet(s: &mut UnixStream, tag: u32, dict: &plist::Dictionary) {
            let mut xml = Vec::new();
            plist::to_writer_xml(&mut xml, dict).unwrap();
            let size = (16 + xml.len()) as u32;
            let mut pkt = Vec::with_capacity(size as usize);
            pkt.extend_from_slice(&size.to_le_bytes());
            pkt.extend_from_slice(&1u32.to_le_bytes());
            pkt.extend_from_slice(&8u32.to_le_bytes());
            pkt.extend_from_slice(&tag.to_le_bytes());
            pkt.extend_from_slice(&xml);
            let _ = s.write_all(&pkt).await;
            let _ = s.flush().await;
        }

        enum LockScript {
            Drop,
            Error(&'static str),
            Unencrypted,
            SslOn(u16),
            PartialRoot,
        }

        struct FakeLockdownState {
            start_sessions: AtomicUsize,
            start_services: Mutex<Vec<String>>,
            next_action: Mutex<VecDeque<LockScript>>,
            webinspector_reported: AtomicBool,
            crash_flushed: AtomicBool,
            service_port_override: Mutex<Option<u16>>,
            service_ssl: bool,
        }

        impl FakeLockdownState {
            fn new(service_ssl: bool) -> Self {
                Self {
                    start_sessions: AtomicUsize::new(0),
                    start_services: Mutex::new(Vec::new()),
                    next_action: Mutex::new(VecDeque::new()),
                    webinspector_reported: AtomicBool::new(false),
                    crash_flushed: AtomicBool::new(false),
                    service_port_override: Mutex::new(None),
                    service_ssl,
                }
            }
        }

        async fn handle_lockdown_requests<S: AsyncRead + AsyncWrite + Unpin>(
            stream: &mut S,
            state: &FakeLockdownState,
        ) {
            while let Some(req) = read_framed_plist(stream).await {
                let script = state.next_action.lock().unwrap().pop_front();
                if let Some(script) = script {
                    match script {
                        LockScript::Drop => return,
                        LockScript::Error(code) => {
                            let _ = write_framed_plist(stream, &[("Error", code.into())]).await;
                            continue;
                        }
                        LockScript::Unencrypted => {
                            let port = state.service_port_override.lock().unwrap().unwrap_or(PORT_GENERIC_SSL);
                            let _ = write_framed_plist(
                                stream,
                                &[("Port", u64::from(port).into()), ("EnableServiceSSL", false.into())],
                            )
                            .await;
                            continue;
                        }
                        LockScript::SslOn(port) => {
                            let _ = write_framed_plist(
                                stream,
                                &[("Port", u64::from(port).into()), ("EnableServiceSSL", true.into())],
                            )
                            .await;
                            continue;
                        }
                        LockScript::PartialRoot => {
                            let mut root = plist::Dictionary::new();
                            root.insert("DeviceName".into(), "Lab iPhone".into());
                            root.insert("ProductType".into(), "iPhone16,2".into());
                            let _ = write_framed_plist(stream, &[("Value", plist::Value::Dictionary(root))]).await;
                            continue;
                        }
                    }
                }
                match req.get("Request").and_then(plist::Value::as_string) {
                    Some("GetValue") => {
                        let key = req.get("Key").and_then(plist::Value::as_string);
                        let domain = req.get("Domain").and_then(plist::Value::as_string);
                        let val = match (domain, key) {
                            (None, Some("ProductVersion")) => plist::Value::String("27.2.1".into()),
                            (None, Some("PasswordProtected")) => plist::Value::Boolean(false),
                            (Some("com.apple.mobile.wireless_lockdown"), Some("EnableWifiConnections")) => {
                                plist::Value::Boolean(true)
                            }
                            (None, None) => {
                                let mut root = plist::Dictionary::new();
                                root.insert("DeviceName".into(), "Lab iPhone".into());
                                root.insert("ProductType".into(), "iPhone16,2".into());
                                root.insert("ProductVersion".into(), "27.2.1".into());
                                plist::Value::Dictionary(root)
                            }
                            _ => plist::Value::String(String::new()),
                        };
                        if !write_framed_plist(stream, &[("Value", val)]).await {
                            return;
                        }
                    }
                    Some("StartService") => {
                        let svc = req.get("Service").and_then(plist::Value::as_string).unwrap_or("").to_owned();
                        state.start_services.lock().unwrap().push(svc.clone());
                        let override_port = *state.service_port_override.lock().unwrap();
                        if let Some(port) = override_port {
                            if !write_framed_plist(
                                stream,
                                &[("Port", u64::from(port).into()), ("EnableServiceSSL", state.service_ssl.into())],
                            )
                            .await
                            {
                                return;
                            }
                            continue;
                        }
                        let port = match svc.as_str() {
                            "com.apple.amfi.lockdown" => PORT_AMFI,
                            "com.apple.springboardservices" => PORT_SPRINGBOARD,
                            "com.apple.misagent" => PORT_MISAGENT,
                            "com.apple.mobile.installation_proxy" => PORT_INSTALL_PROXY,
                            "com.apple.webinspector" => PORT_WEBINSPECTOR,
                            "com.apple.crashreportmover" => PORT_CRASH_MOVER,
                            "com.apple.os_trace_relay" => PORT_OS_TRACE,
                            "com.apple.crashreportcopymobile" => PORT_CRASH_COPY,
                            "com.apple.internal.devicecompute.CoreDeviceProxy" => {
                                let _ = write_framed_plist(stream, &[("Error", "PasswordProtected".into())]).await;
                                continue;
                            }
                            _ => {
                                let _ = write_framed_plist(stream, &[("Error", "InvalidService".into())]).await;
                                continue;
                            }
                        };
                        if !write_framed_plist(
                            stream,
                            &[("Port", u64::from(port).into()), ("EnableServiceSSL", state.service_ssl.into())],
                        )
                        .await
                        {
                            return;
                        }
                    }
                    _ => return,
                }
            }
        }

        async fn serve_lockdown_conn<S: AsyncRead + AsyncWrite + Unpin>(
            mut stream: S,
            acceptor: TlsAcceptor,
            state: Arc<FakeLockdownState>,
        ) {
            // Plaintext phase before StartSession (USB info() & ProductVersion lookup run here).
            while let Some(req) = read_framed_plist(&mut stream).await {
                match req.get("Request").and_then(plist::Value::as_string) {
                    Some("GetValue") => {
                        let key = req.get("Key").and_then(plist::Value::as_string);
                        let val = match key {
                            Some("ProductVersion") => plist::Value::String("27.2.1".into()),
                            None => {
                                let mut root = plist::Dictionary::new();
                                root.insert("DeviceName".into(), "Lab iPhone".into());
                                root.insert("ProductType".into(), "iPhone16,2".into());
                                root.insert("ProductVersion".into(), "27.2.1".into());
                                plist::Value::Dictionary(root)
                            }
                            _ => plist::Value::String(String::new()),
                        };
                        if !write_framed_plist(&mut stream, &[("Value", val)]).await {
                            return;
                        }
                    }
                    Some("StartSession") => {
                        state.start_sessions.fetch_add(1, Ordering::SeqCst);
                        if !write_framed_plist(
                            &mut stream,
                            &[("EnableSessionSSL", true.into()), ("SessionID", "SID-1".into())],
                        )
                        .await
                        {
                            return;
                        }
                        if let Ok(mut tls) = acceptor.accept(stream).await {
                            handle_lockdown_requests(&mut tls, &state).await;
                        }
                        return;
                    }
                    _ => return,
                }
            }
        }

        async fn serve_usb_service<S: AsyncRead + AsyncWrite + Unpin>(
            port: u16,
            mut stream: S,
            state: Arc<FakeLockdownState>,
        ) {
            match port {
                PORT_AMFI => {
                    if read_framed_plist(&mut stream).await.is_some() {
                        let _ =
                            write_framed_plist(&mut stream, &[("success", true.into()), ("status", true.into())]).await;
                    }
                }
                PORT_SPRINGBOARD => {
                    while read_framed_plist(&mut stream).await.is_some() {
                        if !write_framed_plist(&mut stream, &[("interfaceOrientation", 3u64.into())]).await {
                            break;
                        }
                    }
                }
                PORT_MISAGENT => {
                    if read_framed_plist(&mut stream).await.is_some() {
                        let profiles = plist::Value::Array(vec![plist::Value::Data(b"mock-profile".to_vec())]);
                        let _ = write_framed_plist(&mut stream, &[("Payload", profiles)]).await;
                    }
                }
                PORT_INSTALL_PROXY => {
                    if let Some(req) = read_framed_plist(&mut stream).await {
                        if req.get("Command").and_then(plist::Value::as_string) == Some("Uninstall") {
                            let _ = write_framed_plist(&mut stream, &[("Status", "Complete".into())]).await;
                            return;
                        }
                        let app_type = req
                            .get("ClientOptions")
                            .and_then(plist::Value::as_dictionary)
                            .and_then(|d| d.get("ApplicationType"))
                            .and_then(plist::Value::as_string)
                            .unwrap_or("User");
                        let mut app = plist::Dictionary::new();
                        app.insert("CFBundleIdentifier".into(), format!("com.example.{app_type}").into());
                        app.insert("CFBundleDisplayName".into(), app_type.into());
                        let _ = write_framed_plist(
                            &mut stream,
                            &[
                                ("CurrentList", plist::Value::Array(vec![plist::Value::Dictionary(app)])),
                                ("Status", "Complete".into()),
                            ],
                        )
                        .await;
                    }
                }
                PORT_WEBINSPECTOR => {
                    if let Some(msg) = read_framed_plist(&mut stream).await
                        && msg.get("__selector").and_then(plist::Value::as_string) == Some("_rpc_reportIdentifier:")
                    {
                        state.webinspector_reported.store(true, Ordering::SeqCst);
                    }
                }
                PORT_CRASH_MOVER => {
                    state.crash_flushed.store(true, Ordering::SeqCst);
                    let _ = stream.write_all(b"ping").await;
                    let _ = stream.flush().await;
                }
                PORT_OS_TRACE => {
                    if read_framed_plist(&mut stream).await.is_some() {
                        let _ = stream.write_all(&[1u8]).await;
                        let _ = write_framed_plist(&mut stream, &[("Status", "RequestSuccessful".into())]).await;
                    }
                }
                PORT_CRASH_COPY => {
                    // Close immediately after TLS handshake; connect_service already completed on kept lockdown.
                }
                _ => {}
            }
        }

        #[tokio::test]
        async fn usb_device_reuses_kept_lockdown_across_queries_and_services_while_info_stays_unpaired() {
            let key = KeyPair::generate().unwrap();
            let pairing = make_pairing(make_cert(&key, 1));
            let pairing_bytes = pairing.serialize().unwrap();
            let acceptor = make_acceptor(make_cert(&key, 2), &key);
            let state = Arc::new(FakeLockdownState::new(true));

            let dir = ictl_fs::short_temp_dir("kl");
            let sock = dir.join("mux.sock");
            let listener = UnixListener::bind(&sock).unwrap();

            let server = {
                let state = state.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    while let Ok((mut conn, _)) = listener.accept().await {
                        let state = state.clone();
                        let acceptor = acceptor.clone();
                        let pairing_bytes = pairing_bytes.clone();
                        tokio::spawn(async move {
                            let Some((tag, req)) = read_mux_packet(&mut conn).await else { return };
                            match req.get("MessageType").and_then(plist::Value::as_string) {
                                Some("ReadPairRecord") => {
                                    let mut resp = plist::Dictionary::new();
                                    resp.insert("PairRecordData".into(), plist::Value::Data(pairing_bytes));
                                    write_mux_packet(&mut conn, tag, &resp).await;
                                }
                                Some("Connect") => {
                                    let wire_port =
                                        req.get("PortNumber").and_then(plist::Value::as_unsigned_integer).unwrap_or(0)
                                            as u16;
                                    let port = u16::from_be(wire_port);
                                    let mut ok = plist::Dictionary::new();
                                    ok.insert("MessageType".into(), "Result".into());
                                    ok.insert("Number".into(), 0u64.into());
                                    write_mux_packet(&mut conn, tag, &ok).await;
                                    if port == PORT_LOCKDOWN {
                                        serve_lockdown_conn(conn, acceptor, state).await;
                                    } else if port == PORT_DROP_BEFORE_TLS {
                                        drop(conn);
                                    } else if let Ok(tls) = acceptor.accept(conn).await {
                                        serve_usb_service(port, tls, state).await;
                                    }
                                }
                                _ => {}
                            }
                        });
                    }
                })
            };

            let ep = Endpoint { udid: "TEST-USB-UDID".into(), device_id: 7, link: Link::Usb, network_address: None };
            let device = Device::from_endpoint_at(&ep, UsbmuxdAddr::UnixSocket(sock.to_string_lossy().into_owned()));

            // 1) USB info() works unpaired (0 StartSession) and must NOT store an unauthenticated client in Kept.
            let info = device.info().await.unwrap();
            assert_eq!((info.name.as_str(), info.product_type.as_str()), ("Lab iPhone", "iPhone16,2"));
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 0, "USB info() must not StartSession");
            assert!(device.kept().lockdown.is_none(), "USB info() must not populate Kept::lockdown");

            // 2) First paired service opens the 1st lockdown StartSession and stores it in Kept::lockdown.
            assert!(device.developer_mode_enabled().await.unwrap());
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);

            // 3) Read-only lockdown queries AND all subsequent lockdown services reuse that SAME 1st session!
            assert!(!device.passcode_locked().await.unwrap());
            assert!(device.wifi_connections().await.unwrap());
            assert_eq!(device.interface_rotation().await.unwrap(), Some(Rotation::TopToLeft));
            // 2nd interface_rotation hits Kept::springboard directly without even a StartService RPC.
            let services_after_first_rot = state.start_services.lock().unwrap().len();
            assert_eq!(device.interface_rotation().await.unwrap(), Some(Rotation::TopToLeft));
            assert_eq!(state.start_services.lock().unwrap().len(), services_after_first_rot);

            let profiles = device.installed_profiles().await.unwrap();
            assert_eq!(profiles, vec![b"mock-profile".to_vec()]);
            device.reveal_developer_mode().await.unwrap();
            let user_apps = device.list_apps(false).await.unwrap();
            let sys_apps = device.list_apps(true).await.unwrap();
            assert_eq!(user_apps[0].bundle_id, "com.example.User");
            assert_eq!(sys_apps[0].bundle_id, "com.example.System");
            device.uninstall("com.example.User").await.unwrap();
            let _logs = device.log_stream().await.unwrap();
            let _wi = device.web_inspector().await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !state.webinspector_reported.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("web_inspector must send _rpc_reportIdentifier:");
            // crash_reports runs crashreportmover + crashreportcopymobile, and crash_report runs crashreportcopymobile;
            // PORT_CRASH_COPY closes immediately so AFC fails, but every StartService call must reuse session #1.
            assert!(device.crash_reports().await.is_err());
            assert!(state.crash_flushed.load(Ordering::SeqCst));
            assert!(device.crash_report("sample.ips").await.is_err());

            assert_eq!(
                state.start_sessions.load(Ordering::SeqCst),
                1,
                "all paired queries and services must share ONE lockdown StartSession"
            );
            let started = state.start_services.lock().unwrap().clone();
            for expected in [
                "com.apple.amfi.lockdown",
                "com.apple.springboardservices",
                "com.apple.misagent",
                "com.apple.mobile.installation_proxy",
                "com.apple.os_trace_relay",
                "com.apple.webinspector",
                "com.apple.crashreportmover",
                "com.apple.crashreportcopymobile",
            ] {
                assert!(started.iter().any(|s| s == expected), "missing StartService for {expected}: {started:?}");
            }

            // Device::web_inspector call site: when webinspectord accepts TCP then immediately drops during TLS
            // handshake (iPadOS 26 with Web Inspector off), web_inspector() must surface DeviceError::Io (for
            // web.rs's closed_by_phone hint) without evicting or reopening the warm lockdown session.
            state.next_action.lock().unwrap().push_back(LockScript::SslOn(PORT_DROP_BEFORE_TLS));
            let Err(wi_tls_err) = device.web_inspector().await else {
                panic!("web_inspector should fail when service drops during TLS handshake");
            };
            assert!(
                matches!(wi_tls_err, DeviceError::Io(_)),
                "Device::web_inspector TLS EOF must surface as DeviceError::Io, got {wi_tls_err:?}"
            );
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1, "service TLS EOF must not reopen lockdown");

            // 4) Device-state rejection (PasswordProtected on open_tunnel) must NOT retry and keeps session #1 warm.
            let Err(tunnel_err) = device.open_tunnel().await else {
                panic!("open_tunnel should fail with PasswordProtected");
            };
            assert!(matches!(tunnel_err, DeviceError::PasswordProtected), "{tunnel_err:?}");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1, "PasswordProtected must not trigger retry");
            assert!(!device.passcode_locked().await.unwrap());
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1, "session stayed warm after KeepAndFail");

            // 5) Server closes idle kept lockdown connection -> next service start transparently opens session #2.
            state.next_action.lock().unwrap().push_back(LockScript::Drop);
            assert!(device.developer_mode_enabled().await.unwrap());
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 2, "stale EOF must reconnect once");

            // 6) clear_kept_lockdown drops the warm session cleanly.
            device.clear_kept_lockdown();
            assert!(device.kept().lockdown.is_none());

            server.abort();
        }

        #[derive(Debug)]
        struct WifiMockProvider {
            lockdown_addr: SocketAddr,
            service_addr: SocketAddr,
            pairing: PairingFile,
            session: NetworkSession,
        }

        impl IdeviceProvider for WifiMockProvider {
            fn connect(
                &self,
                port: u16,
            ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>> {
                let target = if port == PORT_LOCKDOWN { self.lockdown_addr } else { self.service_addr };
                let p = idevice::provider::UsbmuxdProvider {
                    addr: UsbmuxdAddr::TcpSocket("127.0.0.1:0".parse().unwrap()),
                    tag: 1,
                    udid: "TEST-WIFI-UDID".into(),
                    device_id: 1,
                    connection_type: idevice::usbmuxd::Connection::Network(target),
                    network_session: self.session.clone(),
                    label: "wifi-test".into(),
                };
                p.connect(target.port())
            }

            fn label(&self) -> &str {
                "wifi-test"
            }

            fn get_pairing_file(
                &self,
            ) -> Pin<Box<dyn Future<Output = std::result::Result<PairingFile, IdeviceError>> + Send>> {
                let p = self.pairing.clone();
                Box::pin(async move { Ok(p) })
            }

            fn requires_network_tls(&self) -> bool {
                true
            }
        }

        #[tokio::test]
        async fn wifi_start_service_stream_reuses_lockdown_enforces_tls_and_handles_invalidation() {
            let device_key = KeyPair::generate().unwrap();
            let wrong_key = KeyPair::generate().unwrap();
            let pairing = make_pairing(make_cert(&device_key, 1));
            let good_acceptor = make_acceptor(make_cert(&device_key, 2), &device_key);
            let bad_acceptor = make_acceptor(make_cert(&wrong_key, 3), &wrong_key);

            let lockdown_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let lockdown_addr = lockdown_listener.local_addr().unwrap();
            let service_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let service_addr = service_listener.local_addr().unwrap();

            let state = Arc::new(FakeLockdownState::new(true));
            *state.service_port_override.lock().unwrap() = Some(service_addr.port());

            let use_bad_service_cert = Arc::new(AtomicBool::new(false));
            let lock_task = {
                let state = state.clone();
                let acceptor = good_acceptor.clone();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = lockdown_listener.accept().await {
                        let state = state.clone();
                        let acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            serve_lockdown_conn(stream, acceptor, state).await;
                        });
                    }
                })
            };
            let svc_task = {
                let good = good_acceptor.clone();
                let bad = bad_acceptor.clone();
                let use_bad = use_bad_service_cert.clone();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = service_listener.accept().await {
                        let acc = if use_bad.load(Ordering::SeqCst) { bad.clone() } else { good.clone() };
                        tokio::spawn(async move {
                            if let Ok(mut tls) = acc.accept(stream).await {
                                let _ = tls.write_all(b"OK").await;
                                let _ = tls.flush().await;
                            }
                        });
                    }
                })
            };

            let session = NetworkSession::default();
            let provider =
                WifiMockProvider { lockdown_addr, service_addr, pairing: pairing.clone(), session: session.clone() };
            let kept = Mutex::new(Kept::default());

            // 1) Wi-Fi info_wifi_on opens 1 StartSession, warms Kept::lockdown, and a 2nd info_wifi_on + three
            //    consecutive Wi-Fi services ALL share that SAME ONE StartSession TLS handshake.
            let info1 = crate::info_wifi_on("TEST-WIFI-UDID", &provider, &kept).await.unwrap();
            assert_eq!((info1.name.as_str(), info1.product_type.as_str()), ("Lab iPhone", "iPhone16,2"));
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);
            let info2 = crate::info_wifi_on("TEST-WIFI-UDID", &provider, &kept).await.unwrap();
            assert_eq!(info2.product_version, "27.2.1");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1, "2nd Wi-Fi info must hit warm lockdown");

            for svc in
                ["com.apple.amfi.lockdown", "com.apple.mobile.installation_proxy", "com.apple.springboardservices"]
            {
                let mut stream = start_service_stream_on(&provider, &kept, svc).await.unwrap();
                assert_eq!(stream.read_raw(2).await.unwrap(), b"OK");
            }
            assert_eq!(
                state.start_sessions.load(Ordering::SeqCst),
                1,
                "Wi-Fi info + services must reuse 1 StartSession"
            );
            assert!(kept.lock().unwrap().lockdown.is_some());

            // 2) Device-state rejection (InvalidService) keeps session warm without opening a 2nd StartSession.
            state.next_action.lock().unwrap().push_back(LockScript::Error("InvalidService"));
            let err = start_service_stream_on(&provider, &kept, "com.apple.missing").await.unwrap_err();
            assert!(err.to_string().contains("InvalidService"), "{err}");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);
            assert!(kept.lock().unwrap().lockdown.is_some());

            // 3) SessionInactive on kept Wi-Fi lockdown transparently opens session #2 and succeeds.
            state.next_action.lock().unwrap().push_back(LockScript::Error("SessionInactive"));
            let mut stream = start_service_stream_on(&provider, &kept, "com.apple.amfi.lockdown").await.unwrap();
            assert_eq!(stream.read_raw(2).await.unwrap(), b"OK");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 2, "SessionInactive must trigger 1 reconnect");

            // 3b) Stale EOF on kept Wi-Fi lockdown during info_wifi_on transparently opens session #3 and succeeds.
            state.next_action.lock().unwrap().push_back(LockScript::Drop);
            let info3 = crate::info_wifi_on("TEST-WIFI-UDID", &provider, &kept).await.unwrap();
            assert_eq!(info3.name, "Lab iPhone");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 3, "stale EOF on info_wifi_on must reconnect once");

            // 4) EnableServiceSSL: false on Wi-Fi returns UnencryptedNetworkService, drops kept session, no retry!
            state.next_action.lock().unwrap().push_back(LockScript::Unencrypted);
            let err = start_service_stream_on(&provider, &kept, "com.apple.amfi.lockdown").await.unwrap_err();
            assert!(err.to_string().contains("did not negotiate TLS"), "{err}");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 3, "UnencryptedNetworkService must not retry");
            assert!(kept.lock().unwrap().lockdown.is_none(), "UnencryptedNetworkService must evict kept lockdown");

            // 5) Re-warm session #4, then present wrong device cert on service TLS -> DeviceIdentityVerification,
            //    evicts kept session, marks NetworkSession identity_failed, and does NOT retry!
            let _ = start_service_stream_on(&provider, &kept, "com.apple.amfi.lockdown").await.unwrap();
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 4);
            use_bad_service_cert.store(true, Ordering::SeqCst);
            let err = start_service_stream_on(&provider, &kept, "com.apple.amfi.lockdown").await.unwrap_err();
            assert!(matches!(err, DeviceError::IdentityVerification), "{err:?}");
            assert!(session.identity_failed());
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 4, "identity failure must not retry");
            assert!(kept.lock().unwrap().lockdown.is_none());

            // 6) Separate clean Wi-Fi session: disconnect_wifi / Kept::clear immediately drops kept and rejects calls.
            use_bad_service_cert.store(false, Ordering::SeqCst);
            let session2 = NetworkSession::default();
            let provider2 = WifiMockProvider { lockdown_addr, service_addr, pairing, session: session2.clone() };
            let kept2 = Mutex::new(Kept::default());
            let _ = start_service_stream_on(&provider2, &kept2, "com.apple.amfi.lockdown").await.unwrap();
            assert!(kept2.lock().unwrap().lockdown.is_some());
            session2.disconnect();
            kept2.lock().unwrap().clear();
            assert!(kept2.lock().unwrap().lockdown.is_none());
            let after_disc = start_service_stream_on(&provider2, &kept2, "com.apple.amfi.lockdown").await.unwrap_err();
            assert!(matches!(after_disc, DeviceError::NotConnected), "{after_disc:?}");

            lock_task.abort();
            svc_task.abort();
        }

        #[tokio::test]
        async fn disconnect_wifi_clears_kept_connections_across_clones_and_usb_ignores_it() {
            let wifi_ep = Endpoint {
                udid: "TEST-WIFI-UDID".into(),
                device_id: 2,
                link: Link::Wifi,
                network_address: Some("127.0.0.1:62078".parse().unwrap()),
            };
            let wifi = Device::from_endpoint(&wifi_ep);
            let wifi_clone = wifi.clone();
            let (l1, _p1) = tokio::io::duplex(64);
            let (s1, _p2) = tokio::io::duplex(64);
            wifi.kept().put_lockdown(
                KeptLockdown { client: LockdownClient::new(Idevice::new(Box::new(l1), "t")), legacy: false },
                Instant::now(),
            );
            wifi.kept().springboard = Some(Held::new(SpringBoardServicesClient::new(Idevice::new(Box::new(s1), "t"))));
            assert!(wifi_clone.kept().lockdown.is_some());
            assert!(wifi_clone.kept().springboard.is_some());

            wifi.disconnect_wifi();
            assert!(wifi_clone.kept().lockdown.is_none(), "disconnect_wifi must drop kept lockdown");
            assert!(wifi_clone.kept().springboard.is_none(), "disconnect_wifi must drop kept springboard");

            // USB Device::disconnect_wifi is a no-op and leaves kept connections intact;
            // mount_legacy_ddi clears kept lockdown before opening ImageMounter.
            let dir = ictl_fs::short_temp_dir("ld");
            std::fs::write(dir.join("Image.dmg"), b"").unwrap();
            std::fs::write(dir.join("Image.dmg.trustcache"), b"").unwrap();
            std::fs::write(dir.join("BuildManifest.plist"), b"").unwrap();
            let absent_mux = dir.join("absent.sock");
            let usb_ep =
                Endpoint { udid: "TEST-USB-UDID".into(), device_id: 3, link: Link::Usb, network_address: None };
            let usb =
                Device::from_endpoint_at(&usb_ep, UsbmuxdAddr::UnixSocket(absent_mux.to_string_lossy().into_owned()));
            let (l2, _p3) = tokio::io::duplex(64);
            usb.kept().put_lockdown(
                KeptLockdown { client: LockdownClient::new(Idevice::new(Box::new(l2), "t")), legacy: false },
                Instant::now(),
            );
            usb.disconnect_wifi();
            assert!(usb.kept().lockdown.is_some(), "disconnect_wifi must be a no-op on USB devices");

            assert!(usb.mount_legacy_ddi(dir.path()).await.is_err());
            assert!(usb.kept().lockdown.is_none(), "mount_legacy_ddi must clear kept lockdown before connecting");
        }

        #[tokio::test]
        async fn read_info_kept_and_fresh_validate_completeness_and_health() {
            // 1) Complete root dictionary -> read_info_kept returns Some(info), read_device_info returns healthy=true.
            let (ours, mut theirs) = tokio::io::duplex(16 * 1024);
            let mut client = LockdownClient::new(Idevice::new(Box::new(ours), "t"));
            let peer = tokio::spawn(async move {
                let mut root = plist::Dictionary::new();
                root.insert("DeviceName".into(), "My Phone".into());
                root.insert("ProductType".into(), "iPhone16,2".into());
                root.insert("ProductVersion".into(), "27.2.1".into());
                assert!(read_framed_plist(&mut theirs).await.is_some());
                assert!(write_framed_plist(&mut theirs, &[("Value", plist::Value::Dictionary(root.clone()))]).await);
                // Second request: incomplete root dict -> read_info_kept returns None.
                let mut partial = plist::Dictionary::new();
                partial.insert("DeviceName".into(), "My Phone".into());
                assert!(read_framed_plist(&mut theirs).await.is_some());
                assert!(write_framed_plist(&mut theirs, &[("Value", plist::Value::Dictionary(partial))]).await);
                // Third request (fresh fallback): incomplete root dict, then ProductType succeeds, ProductVersion drops!
                let mut partial2 = plist::Dictionary::new();
                partial2.insert("DeviceName".into(), "My Phone".into());
                assert!(read_framed_plist(&mut theirs).await.is_some());
                assert!(write_framed_plist(&mut theirs, &[("Value", plist::Value::Dictionary(partial2))]).await);
                assert!(read_framed_plist(&mut theirs).await.is_some());
                assert!(write_framed_plist(&mut theirs, &[("Value", "iPhone16,2".into())]).await);
                // Close before answering ProductVersion -> keyed query errors -> healthy must be false!
                let _ = read_framed_plist(&mut theirs).await;
            });

            let complete = crate::read_info_kept("UDID", &mut client).await.expect("complete root dict");
            assert_eq!(
                (complete.name.as_str(), complete.product_type.as_str(), complete.product_version.as_str()),
                ("My Phone", "iPhone16,2", "27.2.1")
            );
            assert!(
                crate::read_info_kept("UDID", &mut client).await.is_none(),
                "incomplete root dict on kept probe must trigger fresh fallback"
            );
            let (fallback_info, healthy) = crate::read_device_info("UDID", &mut client).await.unwrap();
            assert_eq!(fallback_info.product_type, "iPhone16,2");
            assert!(fallback_info.product_version.is_empty());
            assert!(!healthy, "failed keyed fallback query must mark lockdown unhealthy so it is not kept");
            peer.await.unwrap();
        }

        fn dummy_lockdown() -> (KeptLockdown, tokio::io::DuplexStream) {
            let (ours, peer) = tokio::io::duplex(4096);
            (KeptLockdown { client: LockdownClient::new(Idevice::new(Box::new(ours), "t")), legacy: false }, peer)
        }

        fn dummy_springboard() -> (SpringBoardServicesClient, tokio::io::DuplexStream) {
            let (ours, peer) = tokio::io::duplex(64);
            (SpringBoardServicesClient::new(Idevice::new(Box::new(ours), "t")), peer)
        }

        struct WifiHarness {
            lockdown_addr: SocketAddr,
            service_addr: SocketAddr,
            pairing: PairingFile,
            provider: WifiMockProvider,
            state: Arc<FakeLockdownState>,
            session: NetworkSession,
            use_bad_lockdown_cert: Arc<AtomicBool>,
            use_bad_service_cert: Arc<AtomicBool>,
            lockdown_tcp_accepts: Arc<AtomicUsize>,
            lock_task: tokio::task::JoinHandle<()>,
            svc_task: tokio::task::JoinHandle<()>,
        }

        impl WifiHarness {
            async fn start() -> Self {
                let device_key = KeyPair::generate().unwrap();
                let wrong_key = KeyPair::generate().unwrap();
                let pairing = make_pairing(make_cert(&device_key, 1));
                let good_acceptor = make_acceptor(make_cert(&device_key, 2), &device_key);
                let bad_acceptor = make_acceptor(make_cert(&wrong_key, 3), &wrong_key);

                let lockdown_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let lockdown_addr = lockdown_listener.local_addr().unwrap();
                let service_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let service_addr = service_listener.local_addr().unwrap();

                let state = Arc::new(FakeLockdownState::new(true));
                *state.service_port_override.lock().unwrap() = Some(service_addr.port());

                let use_bad_lockdown_cert = Arc::new(AtomicBool::new(false));
                let use_bad_service_cert = Arc::new(AtomicBool::new(false));
                let lockdown_tcp_accepts = Arc::new(AtomicUsize::new(0));

                let lock_task = {
                    let state = state.clone();
                    let good = good_acceptor.clone();
                    let bad = bad_acceptor.clone();
                    let use_bad = use_bad_lockdown_cert.clone();
                    let accepts = lockdown_tcp_accepts.clone();
                    tokio::spawn(async move {
                        while let Ok((stream, _)) = lockdown_listener.accept().await {
                            accepts.fetch_add(1, Ordering::SeqCst);
                            let state = state.clone();
                            let acc = if use_bad.load(Ordering::SeqCst) { bad.clone() } else { good.clone() };
                            tokio::spawn(async move {
                                serve_lockdown_conn(stream, acc, state).await;
                            });
                        }
                    })
                };
                let svc_task = {
                    let good = good_acceptor;
                    let bad = bad_acceptor;
                    let use_bad = use_bad_service_cert.clone();
                    tokio::spawn(async move {
                        while let Ok((stream, _)) = service_listener.accept().await {
                            let acc = if use_bad.load(Ordering::SeqCst) { bad.clone() } else { good.clone() };
                            tokio::spawn(async move {
                                if let Ok(mut tls) = acc.accept(stream).await {
                                    let _ = tls.write_all(b"OK").await;
                                    let _ = tls.flush().await;
                                }
                            });
                        }
                    })
                };

                let session = NetworkSession::default();
                let provider = WifiMockProvider {
                    lockdown_addr,
                    service_addr,
                    pairing: pairing.clone(),
                    session: session.clone(),
                };
                Self {
                    lockdown_addr,
                    service_addr,
                    pairing,
                    provider,
                    state,
                    session,
                    use_bad_lockdown_cert,
                    use_bad_service_cert,
                    lockdown_tcp_accepts,
                    lock_task,
                    svc_task,
                }
            }

            fn fresh_session_provider(&self) -> (NetworkSession, WifiMockProvider) {
                let session = NetworkSession::default();
                let provider = WifiMockProvider {
                    lockdown_addr: self.lockdown_addr,
                    service_addr: self.service_addr,
                    pairing: self.pairing.clone(),
                    session: session.clone(),
                };
                (session, provider)
            }
        }

        impl Drop for WifiHarness {
            fn drop(&mut self) {
                self.lock_task.abort();
                self.svc_task.abort();
            }
        }

        #[tokio::test]
        async fn drop_idle_and_close_idle_queries_evict_expired_lockdown_and_springboard_keeping_fresh() {
            // 1) Deterministic boundary check via Kept::drop_idle_at (independent of host monotonic uptime).
            let t0 = Instant::now();
            let mut kept = Kept::default();
            let (l1, _pl1) = dummy_lockdown();
            let (s1, _ps1) = dummy_springboard();
            kept.put_lockdown(l1, t0);
            kept.springboard = Some(Held { client: s1, used: t0 + Duration::from_secs(60) });

            kept.drop_idle_at(t0 + KEEP_FOR - Duration::from_millis(1));
            assert!(kept.lockdown.is_some(), "fresh lockdown must be kept before KEEP_FOR");
            assert!(kept.springboard.is_some(), "fresh springboard must be kept before KEEP_FOR");

            kept.drop_idle_at(t0 + KEEP_FOR);
            assert!(kept.lockdown.is_none(), "expired lockdown must be evicted at KEEP_FOR");
            assert!(kept.springboard.is_some(), "fresher springboard must stay kept");

            let (l2, _pl2) = dummy_lockdown();
            kept.put_lockdown(l2, t0 + KEEP_FOR);
            kept.drop_idle_at(t0 + Duration::from_secs(60) + KEEP_FOR);
            assert!(kept.lockdown.is_some(), "re-warmed lockdown must stay kept");
            assert!(kept.springboard.is_none(), "expired springboard must be evicted at KEEP_FOR");

            // 2) Public Device::close_idle_queries() -> Kept::drop_idle() path (when monotonic uptime >= KEEP_FOR).
            if let Some(expired) = Instant::now().checked_sub(KEEP_FOR) {
                let ep = Endpoint {
                    udid: "TEST-WIFI-UDID".into(),
                    device_id: 9,
                    link: Link::Wifi,
                    network_address: Some("127.0.0.1:62078".parse().unwrap()),
                };
                let dev = Device::from_endpoint(&ep);
                let (l3, _pl3) = dummy_lockdown();
                let (s2, _ps2) = dummy_springboard();
                dev.kept().put_lockdown(l3, Instant::now());
                dev.kept().springboard = Some(Held::new(s2));

                dev.close_idle_queries();
                assert!(dev.kept().lockdown.is_some(), "fresh lockdown kept by close_idle_queries");
                assert!(dev.kept().springboard.is_some(), "fresh springboard kept by close_idle_queries");

                dev.kept().lockdown.as_mut().unwrap().used = expired;
                dev.close_idle_queries();
                assert!(dev.kept().lockdown.is_none(), "expired lockdown evicted by close_idle_queries");
                assert!(dev.kept().springboard.is_some(), "fresh springboard kept when lockdown expires");

                let (l4, _pl4) = dummy_lockdown();
                dev.kept().put_lockdown(l4, Instant::now());
                dev.kept().springboard.as_mut().unwrap().used = expired;
                dev.close_idle_queries();
                assert!(dev.kept().lockdown.is_some(), "fresh lockdown kept when springboard expires");
                assert!(dev.kept().springboard.is_none(), "expired springboard evicted by close_idle_queries");
            }
        }

        #[tokio::test]
        async fn take_lockdown_and_info_wifi_on_discard_expired_session_without_querying_it() {
            // 1) Deterministic boundary check on Kept::take_lockdown(now).
            let t0 = Instant::now();
            let mut slot = Kept::default();
            let (l1, _pl1) = dummy_lockdown();
            slot.put_lockdown(l1, t0);
            assert!(
                slot.take_lockdown(t0 + KEEP_FOR - Duration::from_millis(1)).is_some(),
                "lockdown must be returned just before KEEP_FOR"
            );
            let (l2, _pl2) = dummy_lockdown();
            slot.put_lockdown(l2, t0);
            assert!(slot.take_lockdown(t0 + KEEP_FOR).is_none(), "expired lockdown at KEEP_FOR must return None");
            assert!(slot.lockdown.is_none(), "expired lockdown slot must be emptied");

            // 2) End-to-end info_wifi_on: an expired KeptLockdown is dropped without querying it and a fresh
            //    lockdown StartSession is opened instead.
            if let Some(expired) = Instant::now().checked_sub(KEEP_FOR) {
                let h = WifiHarness::start().await;
                let kept = Mutex::new(Kept::default());
                let (stale_client, mut stale_peer) = dummy_lockdown();
                let stale_queried = Arc::new(AtomicBool::new(false));
                let stale_queried_bg = stale_queried.clone();
                let peer_task = tokio::spawn(async move {
                    if read_framed_plist(&mut stale_peer).await.is_some() {
                        stale_queried_bg.store(true, Ordering::SeqCst);
                        let mut root = plist::Dictionary::new();
                        root.insert("DeviceName".into(), "Stale Phone".into());
                        root.insert("ProductType".into(), "iPhone0,0".into());
                        root.insert("ProductVersion".into(), "0.0".into());
                        let _ = write_framed_plist(&mut stale_peer, &[("Value", plist::Value::Dictionary(root))]).await;
                    }
                });
                kept.lock().unwrap().put_lockdown(stale_client, expired);

                let info = crate::info_wifi_on("TEST-WIFI-UDID", &h.provider, &kept).await.unwrap();
                tokio::time::timeout(Duration::from_secs(2), peer_task).await.unwrap().unwrap();
                assert!(!stale_queried.load(Ordering::SeqCst), "info_wifi_on must never query an expired lockdown");
                assert_eq!((info.name.as_str(), info.product_version.as_str()), ("Lab iPhone", "27.2.1"));
                assert_eq!(
                    h.state.start_sessions.load(Ordering::SeqCst),
                    1,
                    "expired kept lockdown must trigger 1 fresh StartSession"
                );
                assert!(kept.lock().unwrap().lockdown.is_some(), "fresh lockdown must replace expired slot");
            }
        }

        #[tokio::test]
        async fn info_wifi_on_does_not_keep_lockdown_when_keyed_fallback_fails() {
            let h = WifiHarness::start().await;
            let kept = Mutex::new(Kept::default());

            // Root GetValue omits ProductVersion, then the fallback keyed GetValue("ProductVersion") drops the socket.
            {
                let mut actions = h.state.next_action.lock().unwrap();
                actions.push_back(LockScript::PartialRoot);
                actions.push_back(LockScript::Drop);
            }

            let info = crate::info_wifi_on("TEST-WIFI-UDID", &h.provider, &kept).await.unwrap();
            assert_eq!((info.name.as_str(), info.product_type.as_str()), ("Lab iPhone", "iPhone16,2"));
            assert!(info.product_version.is_empty(), "dropped fallback key must remain empty");
            assert_eq!(h.state.start_sessions.load(Ordering::SeqCst), 1);
            assert!(
                kept.lock().unwrap().lockdown.is_none(),
                "unhealthy lockdown whose keyed fallback errored must NOT be placed into Kept::lockdown"
            );

            // Subsequent clean call opens session #2 and stores the healthy session in Kept::lockdown.
            let info2 = crate::info_wifi_on("TEST-WIFI-UDID", &h.provider, &kept).await.unwrap();
            assert_eq!(info2.product_version, "27.2.1");
            assert_eq!(h.state.start_sessions.load(Ordering::SeqCst), 2);
            assert!(kept.lock().unwrap().lockdown.is_some());
        }

        #[tokio::test]
        async fn info_wifi_on_rejects_immediately_without_redialing_after_identity_failure() {
            let h = WifiHarness::start().await;
            let kept = Mutex::new(Kept::default());

            // 1) Warm `kept.lockdown` with authenticated session #1.
            let info1 = crate::info_wifi_on("TEST-WIFI-UDID", &h.provider, &kept).await.unwrap();
            assert_eq!(info1.name, "Lab iPhone");
            assert_eq!(h.lockdown_tcp_accepts.load(Ordering::SeqCst), 1);
            assert_eq!(h.state.start_sessions.load(Ordering::SeqCst), 1);
            assert!(kept.lock().unwrap().lockdown.is_some());

            // 2) A sibling operation sharing the same NetworkSession fails TLS device-identity verification
            //    (wrong cert on service TLS), leaving warm session #1 inside `kept` while NetworkSession marks
            //    IdentityFailed and shuts down tracked sockets.
            h.use_bad_service_cert.store(true, Ordering::SeqCst);
            let sibling_kept = Mutex::new(Kept::default());
            let sibling_err =
                start_service_stream_on(&h.provider, &sibling_kept, "com.apple.amfi.lockdown").await.unwrap_err();
            assert!(matches!(sibling_err, DeviceError::IdentityVerification), "{sibling_err:?}");
            assert!(h.session.identity_failed());
            assert!(kept.lock().unwrap().lockdown.is_some(), "warm session #1 is still in `kept` before info_wifi_on");

            let accepts_before = h.lockdown_tcp_accepts.load(Ordering::SeqCst);
            let sessions_before = h.state.start_sessions.load(Ordering::SeqCst);

            // 3) info_wifi_on sees the shut-down warm socket, drops it, and immediately fails with
            //    DeviceError::IdentityVerification without dialing any new lockdown TCP connection.
            let err =
                tokio::time::timeout(Duration::from_secs(2), crate::info_wifi_on("TEST-WIFI-UDID", &h.provider, &kept))
                    .await
                    .unwrap()
                    .unwrap_err();
            assert!(matches!(err, DeviceError::IdentityVerification), "{err:?}");
            assert!(kept.lock().unwrap().lockdown.is_none(), "warm slot must be empty after identity failure");
            assert_eq!(
                h.lockdown_tcp_accepts.load(Ordering::SeqCst),
                accepts_before,
                "info_wifi_on must not dial a new lockdown TCP connection after identity failure"
            );
            assert_eq!(
                h.state.start_sessions.load(Ordering::SeqCst),
                sessions_before,
                "info_wifi_on must not open a new StartSession after identity failure"
            );

            // 4) Cold bad-cert lockdown TLS handshake fails with IdentityVerification, leaves slot empty,
            //    and a follow-up info_wifi_on rejects immediately with 0 new TCP accepts.
            h.use_bad_lockdown_cert.store(true, Ordering::SeqCst);
            let (cold_session, cold_provider) = h.fresh_session_provider();
            let cold_kept = Mutex::new(Kept::default());
            let accepts_cold_0 = h.lockdown_tcp_accepts.load(Ordering::SeqCst);
            let err1 = crate::info_wifi_on("TEST-WIFI-UDID", &cold_provider, &cold_kept).await.unwrap_err();
            assert!(matches!(err1, DeviceError::IdentityVerification), "{err1:?}");
            assert!(cold_session.identity_failed());
            assert!(cold_kept.lock().unwrap().lockdown.is_none());
            assert_eq!(h.lockdown_tcp_accepts.load(Ordering::SeqCst), accepts_cold_0 + 1);

            let err2 = crate::info_wifi_on("TEST-WIFI-UDID", &cold_provider, &cold_kept).await.unwrap_err();
            assert!(matches!(err2, DeviceError::IdentityVerification), "{err2:?}");
            assert_eq!(
                h.lockdown_tcp_accepts.load(Ordering::SeqCst),
                accepts_cold_0 + 1,
                "repeated info_wifi_on after identity failure must not redial lockdown"
            );
        }

        #[tokio::test]
        async fn slow_service_tls_handshake_keeps_lockdown_and_avoids_duplicate_start_service() {
            let device_key = KeyPair::generate().unwrap();
            let pairing = make_pairing(make_cert(&device_key, 1));
            let good_acceptor = make_acceptor(make_cert(&device_key, 2), &device_key);

            let lockdown_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let lockdown_addr = lockdown_listener.local_addr().unwrap();
            let service_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let service_addr = service_listener.local_addr().unwrap();

            let state = Arc::new(FakeLockdownState::new(true));
            *state.service_port_override.lock().unwrap() = Some(service_addr.port());

            let lock_task = {
                let state = state.clone();
                let acceptor = good_acceptor.clone();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = lockdown_listener.accept().await {
                        let state = state.clone();
                        let acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            serve_lockdown_conn(stream, acceptor, state).await;
                        });
                    }
                })
            };

            let tls_delay = KEPT_SERVICE_TRY + Duration::from_millis(200);
            let svc_entered = Arc::new(tokio::sync::Notify::new());
            let svc_task = {
                let acceptor = good_acceptor;
                let svc_entered = svc_entered.clone();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = service_listener.accept().await {
                        let acceptor = acceptor.clone();
                        let svc_entered = svc_entered.clone();
                        tokio::spawn(async move {
                            svc_entered.notify_one();
                            tokio::time::sleep(tls_delay).await;
                            if let Ok(mut tls) = acceptor.accept(stream).await {
                                let _ = tls.write_all(b"OK").await;
                                let _ = tls.flush().await;
                            }
                        });
                    }
                })
            };

            let session = NetworkSession::default();
            let provider =
                WifiMockProvider { lockdown_addr, service_addr, pairing: pairing.clone(), session: session.clone() };
            let kept = Mutex::new(Kept::default());

            // Warm Kept::lockdown first (1 StartSession).
            let _ = crate::info_wifi_on("TEST-WIFI-UDID", &provider, &kept).await.unwrap();
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);

            // Start a service whose TLS handshake takes > KEPT_SERVICE_TRY (1.2 s).
            let svc_fut = start_service_stream_inner(&provider, &kept, "com.apple.webinspector", true);
            tokio::pin!(svc_fut);

            // Once TCP hits the service port (before TLS finishes), Kept::lockdown must ALREADY be back in the slot.
            let slot_returned_mid_tls = tokio::select! {
                _ = svc_entered.notified() => kept.lock().unwrap().lockdown.is_some(),
                res = &mut svc_fut => panic!("service finished before TCP accept: {:?}", res.err()),
            };
            assert!(
                slot_returned_mid_tls,
                "healthy lockdown session must be returned to Kept before awaiting slow service TLS handshake"
            );

            let mut stream = svc_fut.await.unwrap();
            assert_eq!(stream.read_raw(2).await.unwrap(), b"OK");
            assert_eq!(
                state.start_sessions.load(Ordering::SeqCst),
                1,
                "slow service TLS (> KEPT_SERVICE_TRY) must not evict/reopen lockdown"
            );
            assert_eq!(
                state.start_services.lock().unwrap().as_slice(),
                &["com.apple.webinspector"],
                "slow service TLS must not trigger a duplicate StartService RPC"
            );
            assert!(kept.lock().unwrap().lockdown.is_some());

            lock_task.abort();
            svc_task.abort();
        }

        #[tokio::test]
        async fn service_tls_eof_preserves_io_only_when_requested_and_keeps_warm_lockdown() {
            // 1) Pure mapping unit checks covering every branch of `map_service_tls_error`.
            let eof = || std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "peer closed");
            assert!(matches!(map_service_tls_error(IdeviceError::Socket(eof()), true), DeviceError::Io(_)));
            assert!(matches!(map_service_tls_error(IdeviceError::Socket(eof()), false), DeviceError::Idevice(_)));
            let unreachable = || std::io::Error::new(std::io::ErrorKind::NetworkUnreachable, "no route");
            assert!(matches!(
                map_service_tls_error(IdeviceError::Socket(unreachable()), true),
                DeviceError::TunnelClosed(_)
            ));
            assert!(matches!(
                map_service_tls_error(IdeviceError::DeviceIdentityVerification, true),
                DeviceError::IdentityVerification
            ));

            // 2) Live TLS loopback: service accepts TCP then immediately closes before completing TLS handshake
            //    (matching iPadOS 26.7.3 webinspectord when Web Inspector is off).
            let device_key = KeyPair::generate().unwrap();
            let pairing = make_pairing(make_cert(&device_key, 1));
            let good_acceptor = make_acceptor(make_cert(&device_key, 2), &device_key);

            let lockdown_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let lockdown_addr = lockdown_listener.local_addr().unwrap();
            let service_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let service_addr = service_listener.local_addr().unwrap();

            let state = Arc::new(FakeLockdownState::new(true));
            *state.service_port_override.lock().unwrap() = Some(service_addr.port());
            let drop_service_tls = Arc::new(AtomicBool::new(true));

            let lock_task = {
                let state = state.clone();
                let acceptor = good_acceptor.clone();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = lockdown_listener.accept().await {
                        let state = state.clone();
                        let acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            serve_lockdown_conn(stream, acceptor, state).await;
                        });
                    }
                })
            };
            let svc_task = {
                let acceptor = good_acceptor;
                let drop_tls = drop_service_tls.clone();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = service_listener.accept().await {
                        if drop_tls.load(Ordering::SeqCst) {
                            drop(stream);
                            continue;
                        }
                        let acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            if let Ok(mut tls) = acceptor.accept(stream).await {
                                let _ = tls.write_all(b"OK").await;
                                let _ = tls.flush().await;
                            }
                        });
                    }
                })
            };

            let session = NetworkSession::default();
            let provider =
                WifiMockProvider { lockdown_addr, service_addr, pairing: pairing.clone(), session: session.clone() };
            let kept = Mutex::new(Kept::default());

            // Warm session #1 via Wi-Fi info.
            let _ = crate::info_wifi_on("TEST-WIFI-UDID", &provider, &kept).await.unwrap();
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);

            // preserve_tls_io = true -> surfaces DeviceError::Io, does NOT retry StartService, keeps lockdown warm.
            let err_io =
                start_service_stream_inner(&provider, &kept, "com.apple.webinspector", true).await.unwrap_err();
            assert!(matches!(err_io, DeviceError::Io(_)), "expected DeviceError::Io, got {err_io:?}");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);
            assert_eq!(state.start_services.lock().unwrap().as_slice(), &["com.apple.webinspector"]);
            assert!(kept.lock().unwrap().lockdown.is_some());

            // Wait out NetworkSession's pre-TLS defer_retry cooldown? No: session is already marked authenticated
            // from lockdown TLS, so the follow-up call dials right away without defer_retry blocking it.
            // preserve_tls_io = false -> keeps standard DeviceError::Idevice mapping and still keeps lockdown warm.
            let err_plain = start_service_stream_on(&provider, &kept, "com.apple.amfi.lockdown").await.unwrap_err();
            assert!(matches!(err_plain, DeviceError::Idevice(_)), "expected DeviceError::Idevice, got {err_plain:?}");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);
            assert!(kept.lock().unwrap().lockdown.is_some());

            // Once the service completes TLS normally, the SAME warm session #1 still serves it with 0 reconnects.
            drop_service_tls.store(false, Ordering::SeqCst);
            let mut ok_stream = start_service_stream_on(&provider, &kept, "com.apple.amfi.lockdown").await.unwrap();
            assert_eq!(ok_stream.read_raw(2).await.unwrap(), b"OK");
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);

            // 3) Stage-2 provider.connect(port): a non-DropAndFail error (e.g. ConnectionRefused on the service port)
            //    must keep the warm lockdown session, while DropAndFail (DeviceNotFound) must evict it and return
            //    DeviceError::NotConnected (never DeviceError::Io even with preserve_tls_io=true).
            #[derive(Debug)]
            struct FailServiceConnectProvider {
                inner: WifiMockProvider,
                drop_and_fail: AtomicBool,
            }
            impl IdeviceProvider for FailServiceConnectProvider {
                fn connect(
                    &self,
                    port: u16,
                ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>> {
                    if port == PORT_LOCKDOWN {
                        self.inner.connect(port)
                    } else if self.drop_and_fail.load(Ordering::SeqCst) {
                        Box::pin(async { Err(IdeviceError::DeviceNotFound) })
                    } else {
                        Box::pin(async {
                            Err(IdeviceError::Socket(std::io::Error::new(
                                std::io::ErrorKind::ConnectionRefused,
                                "service port refused",
                            )))
                        })
                    }
                }
                fn label(&self) -> &str {
                    self.inner.label()
                }
                fn get_pairing_file(
                    &self,
                ) -> Pin<Box<dyn Future<Output = std::result::Result<PairingFile, IdeviceError>> + Send>>
                {
                    self.inner.get_pairing_file()
                }
                fn requires_network_tls(&self) -> bool {
                    self.inner.requires_network_tls()
                }
            }
            let fail_provider = FailServiceConnectProvider { inner: provider, drop_and_fail: AtomicBool::new(false) };
            let err_refused =
                start_service_stream_inner(&fail_provider, &kept, "com.apple.webinspector", true).await.unwrap_err();
            assert!(matches!(err_refused, DeviceError::Idevice(_)), "{err_refused:?}");
            assert!(
                kept.lock().unwrap().lockdown.is_some(),
                "non-DropAndFail error on stage-2 provider.connect must keep warm lockdown"
            );
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);

            fail_provider.drop_and_fail.store(true, Ordering::SeqCst);
            let err_gone =
                start_service_stream_inner(&fail_provider, &kept, "com.apple.webinspector", true).await.unwrap_err();
            assert!(matches!(err_gone, DeviceError::NotConnected), "{err_gone:?}");
            assert!(
                kept.lock().unwrap().lockdown.is_none(),
                "DropAndFail on stage-2 provider.connect must evict kept lockdown"
            );
            assert_eq!(state.start_sessions.load(Ordering::SeqCst), 1);

            lock_task.abort();
            svc_task.abort();
        }
    }
}
