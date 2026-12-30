//! On-demand, diff-deduplicated device state publisher for `GET /api/events` (SSE).
//!
//! Inspired by `vphoned`'s `GuestEventPublisher`: when no control page is connected, no background sampling runs at
//! all. While one or more pages are subscribed, a single shared sampler polls the daemon and broadcasts an SSE event
//! only when the canonical JSON payload for that channel actually changed. When daemon sampling fails, stale snapshots
//! are cleared and an explicit `offline` event (with the last successful sample timestamp) is broadcast to existing and
//! newly connected subscribers; once the daemon recovers, a fresh full snapshot is emitted.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use super::{Ctx, api, protocol};

/// How often the shared sampler probes core daemon health (`info`, `daemon`) while subscribers exist.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(2);
/// Short independent deadline for each core daemon snapshot probe so a daemon that accepts socket connections but
/// stops replying transitions subscribers to `offline` within seconds instead of hanging on the 180 s snapshot timeout.
const SAMPLE_TIMEOUT: Duration = Duration::from_millis(2500);
/// Maximum age of a cached online snapshot before a newly arriving (or lagged) subscriber treats it as stale/offline
/// rather than replaying a cached `Ready` state. Strictly larger than `SNAPSHOT_EVERY + SAMPLE_TIMEOUT` (4.5 s) so a
/// healthy slow-ish daemon probe within `SAMPLE_TIMEOUT` never falsely expires.
const STALE_AFTER: Duration = Duration::from_secs(5);
/// Independent bound for background `task_list` probes (never blocks the core daemon health cadence).
const TASKS_SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Independent bound for background `/api/status` probes (never blocks the core daemon health cadence).
const STATUS_SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Independent bound for background signing-account checks (never blocks the core daemon health cadence).
const SIGNED_IN_SAMPLE_TIMEOUT: Duration = Duration::from_secs(1);
/// Sample `/api/status` (which touches the phone via the background lane) every N snapshot rounds unless state changed.
const STATUS_EVERY_ROUNDS: u32 = 5;
const CHANNEL_CAP: usize = 32;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Evaluates `f` once under Chinese and once under English language scopes to build bilingual SSE payloads from a
/// single daemon/device sample.
pub(super) fn both_langs<T>(f: impl Fn() -> T) -> (T, T) {
    (ictl_l10n::with_lang(ictl_l10n::Lang::Zh, &f), ictl_l10n::with_lang(ictl_l10n::Lang::En, &f))
}

/// One SSE message emitted by [`StateHub`].
/// Language-independent channels (`info`, `tasks`) store `data_en: None`; localized channels (`daemon`, `status`,
/// `offline`) render both Chinese (`data`) and English (`data_en`) from a single daemon sample so concurrent Chinese
/// and English pages share one sampler without duplicating daemon/device queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StateEvent {
    pub(super) event: &'static str,
    pub(super) data: String,
    pub(super) data_en: Option<String>,
}

impl StateEvent {
    fn plain(event: &'static str, data: String) -> Self {
        Self { event, data, data_en: None }
    }

    fn localized(event: &'static str, zh: String, en: String) -> Self {
        let data_en = (en != zh).then_some(en);
        Self { event, data: zh, data_en }
    }

    pub(super) fn data_for(&self, lang: ictl_l10n::Lang) -> &str {
        match lang {
            ictl_l10n::Lang::En => self.data_en.as_deref().unwrap_or(&self.data),
            ictl_l10n::Lang::Zh => &self.data,
        }
    }

    /// Formats as one SSE frame (`event: …\ndata: …\n\n`) in `lang`.
    pub(super) fn sse_frame_for(&self, lang: ictl_l10n::Lang) -> String {
        format!("event: {}\ndata: {}\n\n", self.event, self.data_for(lang))
    }
}

/// Last emitted canonical JSON per channel, so unchanged polls broadcast nothing.
#[derive(Default)]
pub(super) struct StateCache {
    info: Option<String>,
    /// Localized `(zh, en)` canonical JSON for `"daemon"`.
    daemon: Option<(String, String)>,
    /// Localized `(zh, en)` canonical JSON for `"status"` (differs when SpringBoard is in front).
    status: Option<(String, String)>,
    tasks: Option<String>,
    /// Set whenever daemon sampling fails or expires; cleared on the next successful sample. While set, stale online
    /// channels are cleared so newly connected subscribers immediately see the offline status instead of stale `Ready`.
    offline: Option<(String, String)>,
    /// Unix timestamp in milliseconds of the last successful daemon sample (included in `offline` events).
    last_ok_ms: Option<u64>,
    /// Monotonic instant of the last successful daemon sample, used to detect stale cached snapshots on subscriber join.
    last_ok_at: Option<Instant>,
    /// UDID that the current `status` slot and any in-flight status probe belong to.
    status_udid: Option<String>,
    /// Incremented on every device identity change, offline transition, or cache reset so late status replies from a
    /// previous device are never cached or broadcast.
    status_epoch: u64,
    /// Bounded snapshot of unexpired active screen annotations (`2E`) replayed to newly joined `/api/events` pages.
    annotations: VecDeque<(Instant, protocol::AnnotationEvent)>,
}

impl StateCache {
    fn update_info_at(&mut self, value: &Value, sample_ms: u64, sample_at: Instant) -> Option<StateEvent> {
        let data = value.to_string();
        self.offline = None;
        self.last_ok_ms = Some(sample_ms);
        self.last_ok_at = Some(sample_at);
        if self.info.as_deref() == Some(data.as_str()) {
            return None;
        }
        self.info = Some(data.clone());
        Some(StateEvent::plain("info", data))
    }

    fn update_daemon_at(
        &mut self,
        zh_value: &Value,
        en_value: &Value,
        sample_ms: u64,
        sample_at: Instant,
    ) -> Option<StateEvent> {
        let zh = zh_value.to_string();
        let en = en_value.to_string();
        self.offline = None;
        self.last_ok_ms = Some(sample_ms);
        self.last_ok_at = Some(sample_at);
        if self.daemon.as_ref().is_some_and(|(oz, oe)| oz == &zh && oe == &en) {
            return None;
        }
        self.daemon = Some((zh.clone(), en.clone()));
        Some(StateEvent::localized("daemon", zh, en))
    }

    /// Clears any cached status from the previous device/state and advances the status epoch so late replies from an
    /// aborted or previously in-flight probe cannot overwrite the new device's status.
    fn reset_status(&mut self, udid: &str) -> u64 {
        let device_changed = self.status_udid.as_deref().is_some_and(|prev| !prev.eq_ignore_ascii_case(udid));
        if device_changed {
            self.annotations.clear();
        }
        self.status = None;
        self.status_udid = Some(udid.to_owned());
        self.status_epoch = self.status_epoch.wrapping_add(1);
        self.status_epoch
    }

    /// Updates `"status"` (both Zh and En variants) only while the daemon is online and the active
    /// `(status_epoch, status_udid)` still matches the device for which this status query was launched.
    pub(super) fn update_status(
        &mut self,
        expected_epoch: u64,
        expected_udid: &str,
        zh_value: &Value,
        en_value: &Value,
    ) -> Option<StateEvent> {
        if self.offline.is_some()
            || self.status_epoch != expected_epoch
            || self.status_udid.as_deref() != Some(expected_udid)
        {
            return None;
        }
        let zh = zh_value.to_string();
        let en = en_value.to_string();
        if self.status.as_ref().is_some_and(|(oz, oe)| oz == &zh && oe == &en) {
            return None;
        }
        self.status = Some((zh.clone(), en.clone()));
        Some(StateEvent::localized("status", zh, en))
    }

    /// Updates an optional auxiliary channel (`tasks`) only while the daemon is currently online, without
    /// clearing `offline` or extending `last_ok_at` (daemon liveness is owned solely by the core snapshot cadence).
    pub(super) fn update_aux(&mut self, event: &'static str, value: &Value) -> Option<StateEvent> {
        if self.offline.is_some() {
            return None;
        }
        let slot = match event {
            "tasks" => &mut self.tasks,
            _ => return None,
        };
        let data = value.to_string();
        if slot.as_deref() == Some(data.as_str()) {
            return None;
        }
        *slot = Some(data.clone());
        Some(StateEvent::plain(event, data))
    }

    /// Updates `signed_in` inside the cached `daemon` event (both Zh and En variants) without touching `last_ok_at`
    /// or clearing `offline`.
    pub(super) fn update_signed_in(&mut self, signed_in: bool) -> Option<StateEvent> {
        if self.offline.is_some() {
            return None;
        }
        let (raw_zh, raw_en) = self.daemon.as_ref()?;
        let mut vz: Value = serde_json::from_str(raw_zh).ok()?;
        let mut ve: Value = serde_json::from_str(raw_en).ok()?;
        if vz.get("signed_in").and_then(Value::as_bool) == Some(signed_in)
            && ve.get("signed_in").and_then(Value::as_bool) == Some(signed_in)
        {
            return None;
        }
        vz["signed_in"] = json!(signed_in);
        ve["signed_in"] = json!(signed_in);
        let zh = vz.to_string();
        let en = ve.to_string();
        self.daemon = Some((zh.clone(), en.clone()));
        Some(StateEvent::localized("daemon", zh, en))
    }

    /// Marks the daemon unreachable, clears stale online snapshots so recovery emits a fresh full snapshot and new
    /// subscribers never receive stale `Ready` data, and returns an `offline` event if the offline payload changed.
    pub(super) fn mark_offline_localized(&mut self, error_zh: &str, error_en: &str) -> Option<StateEvent> {
        self.info = None;
        self.daemon = None;
        self.status = None;
        self.tasks = None;
        self.annotations.clear();
        self.last_ok_at = None;
        self.status_udid = None;
        self.status_epoch = self.status_epoch.wrapping_add(1);
        let zh = json!({
            "offline": true,
            "error": error_zh,
            "last_ok_ms": self.last_ok_ms,
        })
        .to_string();
        let en = json!({
            "offline": true,
            "error": error_en,
            "last_ok_ms": self.last_ok_ms,
        })
        .to_string();
        if self.offline.as_ref().is_some_and(|(oz, oe)| oz == &zh && oe == &en) {
            return None;
        }
        self.offline = Some((zh.clone(), en.clone()));
        Some(StateEvent::localized("offline", zh, en))
    }

    /// Updates active annotation snapshot and returns the immediate `"annotate"` SSE event.
    fn update_annotation(&mut self, ev: protocol::AnnotationEvent, now: Instant) -> Option<StateEvent> {
        if self.offline.is_some() {
            return None;
        }
        self.annotations.retain(|(exp, _)| *exp > now);
        if ev.kind == protocol::AnnotationKind::Clear {
            if ev.udid.is_empty() {
                self.annotations.clear();
            } else {
                self.annotations.retain(|(_, e)| !e.udid.eq_ignore_ascii_case(&ev.udid));
            }
        } else {
            if self.annotations.len() >= 8 {
                self.annotations.pop_front();
            }
            let expires_at = now + Duration::from_millis(ev.ttl_ms);
            self.annotations.push_back((expires_at, ev.clone()));
        }
        let data = serde_json::to_string(&ev).ok()?;
        Some(StateEvent::plain("annotate", data))
    }

    /// If cached online snapshots have aged past `stale_after` without a fresh successful sample, clears them and
    /// transitions the cache to an explicit `offline` state so neither existing nor newly joining subscribers see stale
    /// `Ready` data while a hung sample is still in flight.
    fn expire_if_stale(&mut self, now: Instant, stale_after: Duration) -> Option<StateEvent> {
        if self.offline.is_some() {
            return None;
        }
        let has_online = self.info.is_some() || self.daemon.is_some() || self.status.is_some() || self.tasks.is_some();
        if !has_online {
            return None;
        }
        if self.last_ok_at.is_some_and(|t| now.saturating_duration_since(t) >= stale_after) {
            let (zh, en) = both_langs(|| ictl_l10n::tr!("守护进程未响应", "Daemon not responding"));
            return self.mark_offline_localized(zh, en);
        }
        None
    }

    /// Current cached events in display order, sent immediately to newly connected subscribers.
    pub(super) fn snapshot(&self) -> Vec<StateEvent> {
        if let Some((zh, en)) = &self.offline {
            return vec![StateEvent::localized("offline", zh.clone(), en.clone())];
        }
        let mut out = Vec::with_capacity(4 + self.annotations.len());
        if let Some(data) = &self.info {
            out.push(StateEvent::plain("info", data.clone()));
        }
        if let Some((zh, en)) = &self.daemon {
            out.push(StateEvent::localized("daemon", zh.clone(), en.clone()));
        }
        if let Some((zh, en)) = &self.status {
            out.push(StateEvent::localized("status", zh.clone(), en.clone()));
        }
        if let Some(data) = &self.tasks {
            out.push(StateEvent::plain("tasks", data.clone()));
        }
        let now = Instant::now();
        for (exp, ev) in &self.annotations {
            if let Some(rem) = exp.checked_duration_since(now)
                && rem >= Duration::from_millis(50)
            {
                let mut replayed = ev.clone();
                replayed.ttl_ms = rem.as_millis() as u64;
                if let Ok(data) = serde_json::to_string(&replayed) {
                    out.push(StateEvent::plain("annotate", data));
                }
            }
        }
        out
    }

    fn clear(&mut self) {
        self.info = None;
        self.daemon = None;
        self.status = None;
        self.tasks = None;
        self.annotations.clear();
        self.offline = None;
        self.last_ok_at = None;
        self.status_udid = None;
        self.status_epoch = self.status_epoch.wrapping_add(1);
    }
}

#[cfg(test)]
struct TimingConfig {
    interval: Duration,
    sample_timeout: Duration,
    stale_after: Duration,
}

/// Shared on-demand state broadcaster owned by [`Ctx`].
pub(super) struct StateHub {
    tx: broadcast::Sender<StateEvent>,
    cache: Mutex<StateCache>,
    running: AtomicBool,
    #[cfg(test)]
    timing: Mutex<TimingConfig>,
}

impl Default for StateHub {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_CAP);
        Self {
            tx,
            cache: Mutex::default(),
            running: AtomicBool::new(false),
            #[cfg(test)]
            timing: Mutex::new(TimingConfig {
                interval: SNAPSHOT_EVERY,
                sample_timeout: SAMPLE_TIMEOUT,
                stale_after: STALE_AFTER,
            }),
        }
    }
}

impl StateHub {
    /// Subscribes one SSE client, returning any fresh cached snapshot events (or `offline` if the cache is stale or the
    /// daemon is down) plus the live stream, and starts the single shared sampler if it is not already running.
    pub(super) fn subscribe(&self, ctx: &Arc<Ctx>) -> (Vec<StateEvent>, broadcast::Receiver<StateEvent>) {
        // Expire stale online snapshots before registering `rx` so existing subscribers hear the `offline` transition
        // and the new subscriber receives it once in `initial`.
        self.expire_stale();
        let rx = self.tx.subscribe();
        let initial = self.cache.lock().unwrap_or_else(|p| p.into_inner()).snapshot();
        self.ensure_running(ctx);
        (initial, rx)
    }

    pub(super) fn snapshot(&self) -> Vec<StateEvent> {
        self.expire_stale();
        self.cache.lock().unwrap_or_else(|p| p.into_inner()).snapshot()
    }

    fn expire_stale(&self) {
        let stale_after = self.stale_after();
        if let Some(ev) =
            self.cache.lock().unwrap_or_else(|p| p.into_inner()).expire_if_stale(Instant::now(), stale_after)
        {
            let _ = self.tx.send(ev);
        }
    }

    #[cfg(test)]
    pub(super) fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn set_interval(&self, d: Duration) {
        self.timing.lock().unwrap_or_else(|p| p.into_inner()).interval = d;
    }

    #[cfg(test)]
    pub(super) fn set_timing(&self, interval: Duration, sample_timeout: Duration, stale_after: Duration) {
        *self.timing.lock().unwrap_or_else(|p| p.into_inner()) = TimingConfig { interval, sample_timeout, stale_after };
    }

    fn sample_interval(&self) -> Duration {
        #[cfg(test)]
        {
            self.timing.lock().unwrap_or_else(|p| p.into_inner()).interval
        }
        #[cfg(not(test))]
        {
            SNAPSHOT_EVERY
        }
    }

    fn sample_timeout(&self) -> Duration {
        #[cfg(test)]
        {
            self.timing.lock().unwrap_or_else(|p| p.into_inner()).sample_timeout
        }
        #[cfg(not(test))]
        {
            SAMPLE_TIMEOUT
        }
    }

    fn stale_after(&self) -> Duration {
        #[cfg(test)]
        {
            self.timing.lock().unwrap_or_else(|p| p.into_inner()).stale_after
        }
        #[cfg(not(test))]
        {
            STALE_AFTER
        }
    }

    /// Atomically binds `(status_udid, status_epoch)` and publishes the core `info` and `daemon` snapshot events under
    /// one cache lock so an intervening `expire_stale()` cannot desync the sampler's status epoch or device binding.
    ///
    /// Returns `(status_epoch, reset_status)` where `reset_status` is `true` if device identity changed or the cache
    /// recovered from an offline/expired/cleared state.
    fn publish_core_snapshot(
        &self,
        udid: &str,
        force_reset_status: bool,
        info: &Value,
        daemon_zh: &Value,
        daemon_en: &Value,
    ) -> (u64, bool) {
        let (status_epoch, reset_status, events) = {
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            let needs_reset =
                force_reset_status || cache.offline.is_some() || cache.status_udid.as_deref() != Some(udid);
            let status_epoch = if needs_reset { cache.reset_status(udid) } else { cache.status_epoch };
            let sample_ms = now_ms();
            let sample_at = Instant::now();
            let mut events = Vec::with_capacity(2);
            if let Some(ev) = cache.update_info_at(info, sample_ms, sample_at) {
                events.push(ev);
            }
            if let Some(ev) = cache.update_daemon_at(daemon_zh, daemon_en, sample_ms, sample_at) {
                events.push(ev);
            }
            (status_epoch, needs_reset, events)
        };
        for ev in events {
            let _ = self.tx.send(ev);
        }
        (status_epoch, reset_status)
    }

    fn publish_aux(&self, event: &'static str, value: &Value) {
        if let Some(changed) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).update_aux(event, value) {
            let _ = self.tx.send(changed);
        }
    }

    fn publish_status(&self, expected_epoch: u64, expected_udid: &str, zh_value: &Value, en_value: &Value) {
        if let Some(changed) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).update_status(
            expected_epoch,
            expected_udid,
            zh_value,
            en_value,
        ) {
            let _ = self.tx.send(changed);
        }
    }

    fn publish_signed_in(&self, signed_in: bool) {
        if let Some(changed) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).update_signed_in(signed_in) {
            let _ = self.tx.send(changed);
        }
    }

    /// Publishes a realtime daemon screen annotation immediately (`< 5 ms`, independent of the 2 s poll cadence).
    pub(super) fn publish_annotation(&self, ev: protocol::AnnotationEvent) {
        if let Some(state_ev) =
            self.cache.lock().unwrap_or_else(|p| p.into_inner()).update_annotation(ev, Instant::now())
        {
            let _ = self.tx.send(state_ev);
        }
    }

    fn publish_offline_err(&self, err: &std::io::Error, timeout: Duration) {
        let (zh, en) = if err.kind() == std::io::ErrorKind::TimedOut {
            both_langs(|| protocol::no_answer_text(timeout))
        } else {
            let s = err.to_string();
            (s.clone(), s)
        };
        if let Some(ev) = self.cache.lock().unwrap_or_else(|p| p.into_inner()).mark_offline_localized(&zh, &en) {
            let _ = self.tx.send(ev);
        }
    }

    fn ensure_running(&self, ctx: &Arc<Ctx>) {
        if self.running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let weak = Arc::downgrade(ctx);
        tokio::spawn(run_sampler(weak));
    }
}

/// Tracks optional non-blocking auxiliary probe tasks (`signed_in`, `tasks`, `status`, `annotations`) so they never
/// block the core daemon health cadence and are always aborted on offline transitions or sampler shutdown (0 pages =>
/// 0 background tasks).
#[derive(Default)]
struct AuxProbes {
    signed_in: Option<JoinHandle<()>>,
    tasks: Option<JoinHandle<()>>,
    status: Option<JoinHandle<()>>,
    annotations: Option<JoinHandle<()>>,
}

impl AuxProbes {
    fn abort_all(&mut self) {
        for slot in [&mut self.signed_in, &mut self.tasks, &mut self.status, &mut self.annotations] {
            if let Some(h) = slot.take() {
                h.abort();
            }
        }
    }
}

impl Drop for AuxProbes {
    fn drop(&mut self) {
        self.abort_all();
    }
}

async fn run_sampler(weak: Weak<Ctx>) {
    let mut round: u32 = 0;
    let mut prev_device_state: Option<(String, String, Option<String>)> = None;
    let online_epoch = Arc::new(AtomicU64::new(0));
    let cached_signed_in = Arc::new(AtomicBool::new(false));
    let mut aux = AuxProbes::default();
    loop {
        let Some(ctx) = weak.upgrade() else {
            return;
        };
        if ctx.events.tx.receiver_count() == 0 {
            aux.abort_all();
            ctx.events.cache.lock().unwrap_or_else(|p| p.into_inner()).clear();
            ctx.events.running.store(false, Ordering::SeqCst);
            // A subscriber may have arrived right before `running` was cleared: re-claim if so.
            if ctx.events.tx.receiver_count() > 0
                && ctx.events.running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            {
                round = 0;
                prev_device_state = None;
                continue;
            }
            return;
        }

        let tick_start = Instant::now();
        let interval = ctx.events.sample_interval();
        let sample_timeout = ctx.events.sample_timeout();
        let tasks_timeout = sample_timeout.min(TASKS_SAMPLE_TIMEOUT);
        let status_timeout = sample_timeout.min(STATUS_SAMPLE_TIMEOUT);
        let signed_in_timeout = sample_timeout.min(SIGNED_IN_SAMPLE_TIMEOUT);

        let sleep_for = match ictl_protocol::daemon_snapshot_timeout(&ctx.socket, sample_timeout).await {
            Ok(snap) => {
                let cur_epoch = online_epoch.load(Ordering::SeqCst);
                let signed_in = cached_signed_in.load(Ordering::SeqCst);
                let info = api::info_from_snapshot(&ctx, &snap);
                let (daemon_zh, daemon_en) = both_langs(|| api::daemon_from_snapshot_sync(&snap, signed_in));
                let udid = info["udid"].as_str().unwrap_or_default().to_owned();
                let hid = snap.device.as_ref().is_some_and(|d| d.major_version() >= 27);
                let key = (
                    udid.clone(),
                    info["state"].as_str().unwrap_or_default().to_owned(),
                    info["endpoint_id"].as_str().map(str::to_owned),
                );
                let changed_identity = if prev_device_state.as_ref() != Some(&key) {
                    prev_device_state = Some(key);
                    true
                } else {
                    false
                };
                if changed_identity && let Some(h) = aux.status.take() {
                    h.abort();
                }
                let (status_epoch, reset_status) =
                    ctx.events.publish_core_snapshot(&udid, changed_identity, &info, &daemon_zh, &daemon_en);
                if reset_status && let Some(h) = aux.status.take() {
                    h.abort();
                }

                // Refresh signing-account status asynchronously with its own timeout; never stalls daemon health.
                if aux.signed_in.as_ref().is_none_or(JoinHandle::is_finished) {
                    let ctx_bg = ctx.clone();
                    let epoch_bg = online_epoch.clone();
                    let flag_bg = cached_signed_in.clone();
                    aux.signed_in = Some(tokio::spawn(async move {
                        if let Some(val) = api::check_signed_in(&ctx_bg, signed_in_timeout).await {
                            flag_bg.store(val, Ordering::SeqCst);
                            if epoch_bg.load(Ordering::SeqCst) == cur_epoch {
                                ctx_bg.events.publish_signed_in(val);
                            }
                        }
                    }));
                }

                // Refresh task list asynchronously with its own timeout; never delays the next health tick.
                if aux.tasks.as_ref().is_none_or(JoinHandle::is_finished) {
                    let ctx_bg = ctx.clone();
                    let epoch_bg = online_epoch.clone();
                    aux.tasks = Some(tokio::spawn(async move {
                        if let Ok(Ok(tasks)) =
                            tokio::time::timeout(tasks_timeout, protocol::task_list(&ctx_bg.socket)).await
                            && epoch_bg.load(Ordering::SeqCst) == cur_epoch
                        {
                            ctx_bg.events.publish_aux("tasks", &json!(tasks));
                        }
                    }));
                }

                // Subscribe to realtime screen annotations (`2E`, `< 5 ms` fanout, independent of the 2 s poll interval).
                // Automatically aborted by `aux.abort_all()` when offline or when 0 SSE subscribers remain.
                if aux.annotations.as_ref().is_none_or(JoinHandle::is_finished) {
                    let ctx_bg = ctx.clone();
                    let epoch_bg = online_epoch.clone();
                    aux.annotations = Some(tokio::spawn(async move {
                        match protocol::annotation_events(&ctx_bg.socket).await {
                            Ok(mut stream) => {
                                while let Some(ev) = stream.next().await {
                                    if epoch_bg.load(Ordering::SeqCst) != cur_epoch {
                                        break;
                                    }
                                    ctx_bg.events.publish_annotation(ev);
                                }
                            }
                            Err(_) => {
                                // Older daemon without `annotation_events`, or transient error: back off briefly.
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                        }
                    }));
                }

                // Refresh device status asynchronously with its own timeout; slow phone queries never trigger offline.
                if (round.is_multiple_of(STATUS_EVERY_ROUNDS) || reset_status)
                    && aux.status.as_ref().is_none_or(JoinHandle::is_finished)
                {
                    let ctx_bg = ctx.clone();
                    let epoch_bg = online_epoch.clone();
                    let status_udid = udid.clone();
                    aux.status = Some(tokio::spawn(async move {
                        if let Ok(Ok(Some((status_zh, status_en)))) = tokio::time::timeout(
                            status_timeout,
                            api::sample_status_localized(&ctx_bg, &status_udid, hid, status_timeout),
                        )
                        .await
                            && epoch_bg.load(Ordering::SeqCst) == cur_epoch
                        {
                            ctx_bg.events.publish_status(status_epoch, &status_udid, &status_zh, &status_en);
                        }
                    }));
                }

                // Pace core health checks from the start of the tick so a slow reply still refreshes within STALE_AFTER.
                interval.saturating_sub(tick_start.elapsed()).max(Duration::from_millis(20).min(interval))
            }
            Err(err) => {
                online_epoch.fetch_add(1, Ordering::SeqCst);
                aux.abort_all();
                prev_device_state = None;
                ctx.events.publish_offline_err(&err, sample_timeout);
                interval
            }
        };
        round = round.wrapping_add(1);
        drop(ctx);
        tokio::time::sleep(sleep_for).await;
    }
}

/// Renders `ev` as an SSE frame in `lang` and injects per-connection login identity into `"info"` events without
/// polluting the shared cache.
pub(super) fn personalize_event(ev: &StateEvent, lang: ictl_l10n::Lang, login: Option<(&str, &str)>) -> String {
    if ev.event != "info" {
        return ev.sse_frame_for(lang);
    }
    let Some((name, role)) = login else {
        return ev.sse_frame_for(lang);
    };
    let Ok(mut v) = serde_json::from_str::<Value>(ev.data_for(lang)) else {
        return ev.sse_frame_for(lang);
    };
    v["login"] = json!({"name": name, "role": role});
    format!("event: {}\ndata: {}\n\n", ev.event, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_cache_deduplicates_identical_updates_and_preserves_order() {
        let mut c = StateCache::default();
        let t0 = Instant::now();
        assert!(c.snapshot().is_empty());
        let first = c.update_info_at(&json!({"b": 2, "a": 1}), 1_700_000_000_000, t0);
        assert!(first.is_some());
        // Same keys in a different order serialize identically in serde_json's BTreeMap and emit nothing.
        assert!(c.update_info_at(&json!({"a": 1, "b": 2}), 1_700_000_000_000, t0).is_none());
        assert!(
            c.update_daemon_at(&json!({"state": "Ready"}), &json!({"state": "Ready"}), 1_700_000_000_000, t0).is_some()
        );
        let epoch = c.reset_status("u1");
        assert!(c.update_status(epoch, "u1", &json!({"locked": false}), &json!({"locked": false})).is_some());
        // Stale epoch or mismatched UDID is ignored by production `update_status`.
        assert!(c.update_status(epoch + 1, "u1", &json!({"locked": true}), &json!({"locked": true})).is_none());
        assert!(c.update_status(epoch, "u2", &json!({"locked": true}), &json!({"locked": true})).is_none());
        assert!(c.update_aux("tasks", &json!([])).is_some());
        let snap = c.snapshot();
        let names: Vec<&str> = snap.iter().map(|e| e.event).collect();
        assert_eq!(names, ["info", "daemon", "status", "tasks"]);
        // A changed value emits again with bilingual status payloads.
        let changed = c
            .update_status(
                epoch,
                "u1",
                &json!({"locked": true, "foreground": "主屏幕"}),
                &json!({"locked": true, "foreground": "Home Screen"}),
            )
            .unwrap();
        assert_eq!(changed.event, "status");
        let zh_frame = changed.sse_frame_for(ictl_l10n::Lang::Zh);
        let en_frame = changed.sse_frame_for(ictl_l10n::Lang::En);
        assert!(zh_frame.starts_with("event: status\ndata: ") && zh_frame.ends_with("\n\n"));
        assert!(zh_frame.contains("主屏幕") && en_frame.contains("Home Screen"));
    }

    #[test]
    fn state_cache_offline_clears_stale_ready_and_replays_full_snapshot_on_recovery() {
        let mut c = StateCache::default();
        let t0 = Instant::now();
        let info = json!({"udid": "u1", "state": "Ready"});
        let daemon = json!({"state": "Ready"});
        assert!(c.update_info_at(&info, 1_700_000_000_000, t0).is_some());
        assert!(c.update_daemon_at(&daemon, &daemon, 1_700_000_000_000, t0).is_some());
        let epoch = c.reset_status("u1");

        // Still fresh before `STALE_AFTER`: does not expire.
        assert!(c.expire_if_stale(t0 + Duration::from_secs(3), STALE_AFTER).is_none());

        // Daemon goes away: emits explicit offline event with last_ok_ms and clears stale Ready snapshot.
        let off = c.mark_offline_localized("connection refused", "connection refused").expect("first offline emits");
        assert_eq!(off.event, "offline");
        let parsed: Value = serde_json::from_str(off.data_for(ictl_l10n::Lang::En)).unwrap();
        assert_eq!(parsed["offline"], true);
        assert_eq!(parsed["error"], "connection refused");
        assert_eq!(parsed["last_ok_ms"], 1_700_000_000_000u64);
        // Repeated identical error is deduplicated, and auxiliary status updates are refused while offline.
        assert!(c.mark_offline_localized("connection refused", "connection refused").is_none());
        assert!(c.update_status(epoch, "u1", &json!({"locked": false}), &json!({"locked": false})).is_none());
        // New subscribers see only the offline event, never stale Ready.
        let snap = c.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].event, "offline");

        // Daemon recovers with the exact same JSON payload as before: must re-emit full snapshot!
        let t1 = t0 + Duration::from_secs(10);
        assert!(c.update_info_at(&info, 1_700_000_010_000, t1).is_some());
        assert!(c.update_daemon_at(&daemon, &daemon, 1_700_000_010_000, t1).is_some());
        let recovered = c.snapshot();
        let names: Vec<&str> = recovered.iter().map(|e| e.event).collect();
        assert_eq!(names, ["info", "daemon"]);

        // Aging past `STALE_AFTER` without a fresh sample expires cached Ready to offline with `last_ok_ms`,
        // localized for both Zh and En subscribers.
        let stale = c.expire_if_stale(t1 + STALE_AFTER, STALE_AFTER).expect("stale cache expires");
        assert_eq!(stale.event, "offline");
        let stale_zh: Value = serde_json::from_str(stale.data_for(ictl_l10n::Lang::Zh)).unwrap();
        let stale_en: Value = serde_json::from_str(stale.data_for(ictl_l10n::Lang::En)).unwrap();
        assert_eq!(stale_zh["offline"], true);
        assert_eq!(stale_zh["error"], "守护进程未响应");
        assert_eq!(stale_en["error"], "Daemon not responding");
        assert_eq!(stale_zh["last_ok_ms"], 1_700_000_010_000u64);
        let after_stale = c.snapshot();
        assert_eq!(after_stale.len(), 1);
        assert_eq!(after_stale[0].event, "offline");
    }

    #[test]
    fn publish_offline_err_localizes_timeout_via_protocol_no_answer_text() {
        let hub = StateHub::default();
        let timeout = Duration::from_secs(3);
        let err = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        hub.publish_offline_err(&err, timeout);
        let snap = hub.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].event, "offline");
        let zh: Value = serde_json::from_str(snap[0].data_for(ictl_l10n::Lang::Zh)).unwrap();
        let en: Value = serde_json::from_str(snap[0].data_for(ictl_l10n::Lang::En)).unwrap();
        let (expected_zh, expected_en) = both_langs(|| protocol::no_answer_text(timeout));
        assert_eq!(zh["error"], expected_zh);
        assert_eq!(en["error"], expected_en);
        assert_ne!(expected_zh, expected_en);
    }

    #[test]
    fn personalize_event_adds_login_only_to_info() {
        let info = StateEvent::plain("info", json!({"udid": "u1"}).to_string());
        let frame = personalize_event(&info, ictl_l10n::Lang::En, Some(("alice", "view")));
        let data = frame.strip_prefix("event: info\ndata: ").unwrap().strip_suffix("\n\n").unwrap();
        let parsed: Value = serde_json::from_str(data).unwrap();
        assert_eq!(parsed["udid"], "u1");
        assert_eq!(parsed["login"], json!({"name": "alice", "role": "view"}));

        let status = StateEvent::plain("status", json!({"locked": false}).to_string());
        assert_eq!(
            personalize_event(&status, ictl_l10n::Lang::En, Some(("alice", "view"))),
            status.sse_frame_for(ictl_l10n::Lang::En)
        );
    }

    #[test]
    fn state_cache_replays_annotations_and_clears_on_device_change_clear_or_offline() {
        let mut c = StateCache::default();
        let t0 = Instant::now();
        c.update_info_at(&json!({"udid": "U1", "state": "Ready"}), 1000, t0);
        c.reset_status("U1");

        let ev = protocol::AnnotationEvent {
            id: 1,
            udid: "U1".into(),
            style: protocol::AnnotationStyle::Guide,
            kind: protocol::AnnotationKind::Box,
            x: Some(10.0),
            y: Some(20.0),
            width: Some(80.0),
            height: Some(40.0),
            x2: None,
            y2: None,
            label: Some("Tap here".into()),
            ttl_ms: 4000,
            ts_ms: 1000,
        };
        let sse = c.update_annotation(ev.clone(), t0).expect("must emit annotate event");
        assert_eq!(sse.event, "annotate");
        assert!(c.snapshot().iter().any(|e| e.event == "annotate"));

        // Switching device clears cached annotations.
        c.reset_status("U2");
        assert!(!c.snapshot().iter().any(|e| e.event == "annotate"));

        // Clear event clears annotations too.
        c.update_annotation(protocol::AnnotationEvent { id: 2, udid: "U2".into(), ..ev.clone() }, t0);
        assert!(c.snapshot().iter().any(|e| e.event == "annotate"));
        c.update_annotation(
            protocol::AnnotationEvent {
                id: 3,
                udid: "U2".into(),
                kind: protocol::AnnotationKind::Clear,
                ttl_ms: 0,
                ..ev
            },
            t0,
        );
        assert!(!c.snapshot().iter().any(|e| e.event == "annotate"));
    }
}
