//! `select`: changing the device this instance controls (docs/dev/multi-instance-plan.md 4.1).
//!
//! With the selection latch held throughout (no task is opened meanwhile, no other selection):
//! 1. the new device's lease is taken; someone else holding it is an error naming them, and nothing changes;
//! 2. with the device lock, the gate closes ([`crate::admission`]): nothing new is let in;
//! 3. long work under way (re-signing, an install) isn't waited for: the switch goes back at once, saying which;
//! 4. without the device lock, the streams end, the background start of WDA or of native control is stopped and
//!    waited for, and the rest drains, within [`DRAIN`];
//! 5. what is still held then: the switch goes back (the new lease let go, the gate open again, the old device and
//!    selection kept);
//! 6. with the device lock again, the old device's session closes (the tunnel, the HID session: its leftover
//!    "viewed" goes with it);
//! 7. the registry is read again (the default instance may not take a device being given to a named one), and the
//!    selection is written, failing which the switch goes back; the selection generation moves on;
//! 8. the old lease goes, the new one is the instance's, the gate opens and the new device is brought up.

use std::time::{Duration, Instant};

use crate::core::locks::{Gone, SelectInnerGuard, cancelled};
use crate::core::{Daemon, Inner, device_label};
use crate::devices::resolve_device;
use crate::lease::{Claim, Lease};

/// How long a switch waits for the work let in on the old device to end
pub(crate) const DRAIN: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(15) };
/// How long a daemon that is stopping waits for it (within systemd's `TimeoutStopSec=30`)
pub(crate) const EXIT_DRAIN: Duration = Duration::from_secs(20);
/// How long it waits for a probe (another instance reading the device's details) to let go of the new one
const PROBE_WAIT: Duration = Duration::from_secs(2);
/// Initial backoff after a Wi-Fi->USB handoff drain times out while short operations remain active
const HANDOFF_BACKOFF_INITIAL: Duration = Duration::from_secs(10);
/// Upper bound on backoff between repeated handoff drain attempts
const HANDOFF_BACKOFF_MAX: Duration = Duration::from_secs(60);

fn handoff_backoff_delay(timeouts: u32) -> Duration {
    let shift = timeouts.saturating_sub(1).min(3);
    HANDOFF_BACKOFF_INITIAL.saturating_mul(1u32 << shift).min(HANDOFF_BACKOFF_MAX)
}

type Result<T> = crate::error::Result<T>;

/// The caller went away (`select` aborted at Ctrl-C): nothing more is done, and nothing written
fn left(gone: &mut Gone) -> bool {
    gone.as_mut().is_some_and(|g| g.try_recv().is_ok())
}

impl Daemon {
    /// `select <device>` or `select auto`: what to tell the caller
    /// `gone`: the caller going away, checked while waiting and before anything is written
    #[cfg(test)]
    pub(crate) async fn select(&self, query: &str, gone: &mut Gone) -> Result<String> {
        self.select_from(query, None, None, gone).await
    }

    /// `select <device>` or `select auto` via request dispatch: performs `admit` (such as `expect_udid`) while holding
    /// `select_latch -> inner` so a concurrent device switch cannot slip in between the preflight check and the switch.
    pub(crate) async fn select_admitted(
        &self,
        query: &str,
        source: Option<&str>,
        req: &crate::protocol::Request,
        queued_at: Instant,
        ctx: &mut crate::core::CallCtx,
    ) -> crate::protocol::Response {
        use crate::protocol::{Delivery, FailureStage, Outcome, Response};
        #[cfg(test)]
        if let Some(n) = self.test_select_entering_latch.lock().unwrap().clone() {
            n.notify_one();
        }
        let g = match self
            .lock_select_inner_or_gone(&mut ctx.gone, || self.tasks.switch_refused().map_or(Ok(()), |w| Err(w.into())))
            .await
        {
            Ok(g) => g,
            Err(e) => return Response::error(e),
        };
        let controlled = g.conn.device().map(|d| d.udid.as_str());
        if let Err(r) = crate::core::dispatch_admit(req, queued_at, ctx, controlled) {
            return r.with_failure(Delivery::NotSent, FailureStage::Preflight);
        }
        self.select_from_locked(g, query, source, ctx.peer, &mut ctx.gone)
            .await
            .map(|t| Response::text_with(t, Outcome::default()))
            .unwrap_or_else(Response::error)
    }

    /// `select <device>` or `select auto`, with optional caller `source` (`cli` / `mcp` / `viewer`) and peer PID for
    /// event logging. Supports selecting a known/paired offline device by UDID so the daemon takes over once online.
    #[cfg(test)]
    pub(crate) async fn select_from(
        &self,
        query: &str,
        source: Option<&str>,
        peer: Option<u32>,
        gone: &mut Gone,
    ) -> Result<String> {
        // checked again under the latch: the task check before it was made without
        let g = self
            .lock_select_inner_or_gone(gone, || self.tasks.switch_refused().map_or(Ok(()), |w| Err(w.into())))
            .await?;
        self.select_from_locked(g, query, source, peer, gone).await
    }

    async fn select_from_locked<'a>(
        &'a self,
        mut g: SelectInnerGuard<'a>,
        query: &str,
        source: Option<&str>,
        peer: Option<u32>,
        gone: &mut Gone,
    ) -> Result<String> {
        // unit tests set the devices themselves: a host's usbmuxd (macOS has one) would list none
        #[cfg(not(test))]
        if let Ok(d) = self.list_endpoints().await {
            self.note_connected(&mut g, d).await;
        }
        let origin = select_origin(source, peer);
        let q = query.trim();
        if q.eq_ignore_ascii_case("auto") || q == ictl_l10n::tr!("自动", "automatic") {
            // gone while the devices were listed: the selection stays as it is
            if left(gone) {
                return Err(cancelled());
            }
            return self.select_auto(&mut g, &origin).await;
        }
        let infos = self.connected_infos(&g);
        let (target, was_online) = match resolve_device(&infos, q) {
            Ok(i) => (infos[i].clone(), true),
            Err(online_err) => {
                if let Some(info) = self.resolve_known_offline_local(&g, q) {
                    (info, false)
                } else {
                    let paired = if looks_like_udid(q) {
                        let latch = g.release_inner();
                        let ok = self.has_pairing_record(q).await;
                        g = latch.lock_inner_or_gone(gone).await?;
                        if left(gone) {
                            return Err(cancelled());
                        }
                        ok
                    } else {
                        false
                    };
                    if paired {
                        let infos = self.connected_infos(&g);
                        if let Ok(i) = resolve_device(&infos, q) {
                            (infos[i].clone(), true)
                        } else {
                            (ictl_device::DeviceInfo { udid: q.to_owned(), ..Default::default() }, false)
                        }
                    } else {
                        return Err(online_err.into());
                    }
                }
            }
        };
        if let Some(u) = &self.cfg.udid
            && !u.eq_ignore_ascii_case(&target.udid)
        {
            // a named instance's device is its registration's (a managed key): another device is another instance
            return Err(match &self.cfg.instance {
                Some(n) => ictl_l10n::trf!(
                    "实例 {n} 登记的设备是 {u}，不换设备；别的设备用默认实例或另一个命名实例控制（iphone-control instance add）",
                    "The instance {n} is registered for {u} and doesn't switch devices; control another one from the default instance or another named instance (iphone-control instance add)"
                ),
                None => ictl_l10n::trf!(
                    "IPHONE_UDID 固定为 {u};要换设备,先改 ~/.config/iphone-control/env 里的 IPHONE_UDID,再重启守护进程",
                    "IPHONE_UDID pins {u}; to switch devices, change IPHONE_UDID in ~/.config/iphone-control/env and restart the daemon"
                ),
            }
            .into());
        }
        self.may_take(&target.udid)?;
        let label = device_label(&target);
        let same_online = was_online
            && (g.conn.lease().is_some_and(|l| l.is_for(&target.udid))
                || g.conn.device().is_some_and(|d| d.udid.eq_ignore_ascii_case(&target.udid)));
        if same_online {
            if left(gone) {
                return Err(cancelled());
            }
            let was_pinned = g.persisted.selected_udid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(&target.udid));
            self.persist_selection(&mut g, &target.udid).await?;
            self.publish(&g);
            if !was_pinned {
                let target_log = ictl_l10n::in_own_lang(|| device_label(&target));
                self.log.log(&ictl_l10n::log_trf!(
                    "固定控制设备：{target_log}（来源：{origin}）",
                    "Pinned device: {target_log} (via {origin})"
                ));
            }
            return Ok(ictl_l10n::trf!(
                "已经在控制 {label},之后固定控制这台",
                "Already controlling {label}; it stays selected from now on"
            ));
        }
        // Require holding the target's lease before short-circuiting: after a restart with a persisted
        // `selected_udid`, another instance may have taken the lease while the device was offline. A sleeping or
        // detached phone still attached to this instance (its lease kept) is that same one: no second lease taken.
        let same_offline = !was_online
            && g.conn.lease().is_some_and(|l| l.is_for(&target.udid))
            && g.conn.device().is_none_or(|d| d.udid.eq_ignore_ascii_case(&target.udid));
        if same_offline {
            if left(gone) {
                return Err(cancelled());
            }
            self.persist_selection(&mut g, &target.udid).await?;
            self.sync_discovery(&g);
            self.publish(&g);
            return Ok(ictl_l10n::trf!(
                "已经选定 {label}（当前离线），之后固定控制这台；设备上线后会自动接管",
                "Already selected {label} (currently offline); it stays selected from now on and will take over once online"
            ));
        }
        if let Some(by) = self.controlled_elsewhere(&g, &target.udid) {
            return Err(held_by(&label, &by).into());
        }
        // 1. the new lease, without the device lock (a probe may hold it for a moment)
        let holder = self.holder(&g).with_device(Some(&target));
        let latch = g.release_inner();
        let lease = self.claim_for_switch(&target.udid, holder, &label).await?;
        let g = latch.lock_inner_or_gone(gone).await?;
        if was_online && !g.conn.connected.iter().any(|d| d.udid.eq_ignore_ascii_case(&target.udid)) {
            return Err(ictl_l10n::tr!("设备刚刚断开了", "the device just disconnected").into());
        }
        let from_log = ictl_l10n::in_own_lang(|| current_device_label(&g));
        let (mut g, switch_guard) = {
            let (g, sg) = self.drain_old(g).await?;
            (g, Some(sg))
        };
        // 7. the caller still there, the registry again, then the selection on disk: otherwise back to the old device
        //    (prepared again by the next round, its lease still held)
        let commit_res: Result<Option<ictl_device::Endpoint>> = async {
            if left(gone) {
                return Err(cancelled());
            }
            self.may_take(&target.udid)?;
            // A USB replug or wireless revocation can replace the endpoint while we are draining.
            let seen = g.conn.connected.iter().find(|d| d.udid.eq_ignore_ascii_case(&target.udid)).cloned();
            if was_online && seen.is_none() {
                return Err(ictl_l10n::tr!("设备刚刚断开了", "the device just disconnected").into());
            }
            let udid = seen.as_ref().map_or(target.udid.as_str(), |s| s.udid.as_str());
            self.persist_selection(&mut g, udid).await?;
            Ok(seen)
        }
        .await;
        let seen = match commit_res {
            Ok(seen) => seen,
            Err(e) => {
                self.publish(&g);
                drop(switch_guard);
                self.wake.notify_one();
                return Err(e);
            }
        };
        // 8. the old lease goes with the new one taken; the snapshot says the new device before anything is let in
        //    again (a task opened, or a stream, right after this answer goes by it)
        self.took(&mut g, lease);
        let target_log = ictl_l10n::in_own_lang(|| device_label(&target));
        if let Some(seen) = seen {
            self.log.log(&ictl_l10n::log_trf!(
                "切换设备：{from_log} → {target_log}（来源：{origin}）",
                "Switched device: {from_log} -> {target_log} (via {origin})"
            ));
            self.online(&mut g, &seen, None, false).await;
            self.maybe_block_identity(&mut g).await;
            self.describe_lease(&mut g);
            self.publish(&g);
            drop(switch_guard);
            Ok(self.switched(&g, &target, &label))
        } else {
            self.log.log(&ictl_l10n::log_trf!(
                "切换设备（离线预选）：{from_log} → {target_log}（来源：{origin}）",
                "Switched device (offline): {from_log} -> {target_log} (via {origin})"
            ));
            debug_assert!(g.conn.device().is_none(), "drain_old already cleared any previous device");
            g.conn.info = None;
            g.conn.handoff = None;
            g.conn.missing = None;
            g.conn.offline_wifi = g.persisted.wifi_enabled(&target.udid) && !g.persisted.wifi_is_blocked(&target.udid);
            g.conn.offline_since = Some(Instant::now());
            g.conn.offline_target = (!target.name.is_empty() || !target.product_type.is_empty())
                .then(|| ictl_l10n::in_own_lang(|| crate::notify::Target::of(Some(&target))));
            self.set_state(&mut g, crate::machine::DeviceState::Absent);
            self.sync_discovery(&g);
            self.describe_lease(&mut g);
            self.publish(&g);
            drop(switch_guard);
            self.wake.notify_one();
            Ok(ictl_l10n::trf!(
                "已预选 {label}（当前离线），之后固定控制这台；设备上线后会自动接管，先用 iphone-control status 或 iphone_status 确认就绪",
                "Selected {label} (currently offline); it stays selected from now on. It will take over automatically once online; check readiness with iphone-control status or iphone_status"
            ))
        }
    }

    /// The token a selection compare-and-set is made against ([`crate::protocol::Request::PinCurrent`]): this start's
    /// id and the selection generation. A restart makes every earlier one stale, whatever the generation
    pub(crate) fn selection_token(&self) -> String {
        format!("{}:{}", self.boot_id, self.selection_generation.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// `instance add`'s compare-and-set (docs/dev/multi-instance-plan.md 4.4): the default instance selects for good
    /// the device it controls or has selected now, if that is `udid` and nothing changed since `token`. Under the
    /// selection latch, so no switch is under way and none starts before it is written
    pub(crate) async fn pin_current(&self, udid: &str, token: &str) -> Result<String> {
        if self.cfg.instance.is_some() {
            return Err(ictl_l10n::tr!("只有默认实例要固定设备", "Only the default instance pins its device").into());
        }
        let mut g = self.lock_select_inner_if(|| self.gate.check_open().map_err(crate::error::Error::from)).await?;
        if self.selection_token() != token {
            return Err(ictl_l10n::tr!(
                "默认实例的设备选择在确认之后变了（或者它重启过），没有固定；重新运行 instance add",
                "The default instance's device selection changed since it was confirmed (or it restarted); nothing was pinned. Run instance add again"
            )
            .into());
        }
        let current = g.conn.device().map(|d| d.udid.clone()).or_else(|| self.pinned(&g));
        if !current.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(udid)) {
            return Err(ictl_l10n::trf!(
                "默认实例现在控制的不是 {udid}，没有固定",
                "The default instance doesn't control {udid} now; nothing was pinned"
            )
            .into());
        }
        let udid = current.unwrap_or_default();
        if !g.persisted.selected_udid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(&udid))
            && self.cfg.udid.is_none()
        {
            let mut next = g.persisted.clone();
            next.selected_udid = Some(udid.clone());
            next.try_save_async(self.cfg.state_file()).await.map_err(|e| not_saved(&e))?;
            g.persisted = next;
        }
        // moved on even when it was selected already: the token confirmed is spent
        self.selection_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.publish(&g);
        Ok(self.selection_token())
    }

    /// Resolves an offline query by exact (case-insensitive) UDID match against devices already known to this daemon
    /// (`g.infos`, `state.json`, or a saved per-device passcode file). Never matches device names or unknown strings.
    fn resolve_known_offline_local(&self, g: &Inner, q: &str) -> Option<ictl_device::DeviceInfo> {
        let q = q.trim();
        if q.is_empty() {
            return None;
        }
        if let Some((udid, entry)) = g.conn.infos.iter().find(|(k, _)| k.eq_ignore_ascii_case(q)) {
            return Some(
                entry
                    .value
                    .clone()
                    .unwrap_or_else(|| ictl_device::DeviceInfo { udid: udid.clone(), ..Default::default() }),
            );
        }
        if let Some(udid) = g.persisted.known_udid(q) {
            return Some(ictl_device::DeviceInfo { udid, ..Default::default() });
        }
        if ictl_device::discovery::valid_udid(q) && self.cfg.passcode_file_for(q).is_file() {
            return Some(ictl_device::DeviceInfo { udid: q.to_owned(), ..Default::default() });
        }
        None
    }

    /// `select auto`, which a default instance sharing the host with named ones doesn't have
    async fn select_auto(&self, g: &mut Inner, origin: &str) -> Result<String> {
        if let Some(u) = &self.cfg.udid {
            return Err(ictl_l10n::trf!(
                "IPHONE_UDID 固定为 {u};要改回自动选,先从 ~/.config/iphone-control/env 里删掉它,再重启守护进程",
                "IPHONE_UDID pins {u}; to go back to automatic, remove it from ~/.config/iphone-control/env and restart the daemon"
            ).into());
        }
        if self.restricted() {
            return Err(ictl_l10n::tr!(
                "有命名实例时默认实例不能自动选设备（会选到别的实例的）：用 iphone-control select <UDID> 选定一台",
                "With named instances the default instance can't choose a device by itself (it could take another instance's): select one with iphone-control select <UDID>"
            )
            .into());
        }
        let mut next = g.persisted.clone();
        next.selected_udid = None;
        next.try_save_async(self.cfg.state_file()).await.map_err(|e| not_saved(&e))?;
        g.persisted = next;
        self.log.log(&ictl_l10n::log_trf!(
            "切回自动选设备（来源：{origin}）",
            "Switched to automatic device selection (via {origin})"
        ));
        if g.conn.missing.is_some() {
            self.offline(g).await;
            g.conn.missing = None;
            self.offline_lease(g);
            self.wake.notify_one();
        }
        // no missing session to retire: the snapshot still names the device selected before
        self.selection_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.publish(g);
        Ok(match g.conn.info.as_ref().filter(|_| g.conn.device().is_some()) {
            Some(i) => ictl_l10n::trf!("已改回自动选;正在控制 {},它断开时换成别的接着的设备", "Back to automatic; controlling {}, switches to another connected device when it disconnects", device_label(i)),
            None if g.conn.connected.is_empty() => ictl_l10n::tr!("已改回自动选;现在没接设备,接上后自动控制它", "Back to automatic; no device connected now, it takes over the next one plugged in").into(),
            None => ictl_l10n::tr!("已改回自动选;10 秒内接管接着的设备,先用 iphone-control status 或 iphone_status 确认就绪", "Back to automatic; it takes over a connected device within 10 seconds, check readiness with iphone-control status or iphone_status first").into(),
        })
    }

    /// The default instance may not take a device a named instance has or is getting. Read now, every time (an
    /// instance may be under way); a registry that can't be read refuses
    pub(crate) fn may_take(&self, udid: &str) -> Result<()> {
        if self.cfg.instance.is_some() {
            return Ok(());
        }
        let registry = self.cfg.registry_dir();
        let scan: crate::registry::FreshScan = self.registry.fresh_scan(&registry).map_err(|e| {
            ictl_l10n::trf!(
                "读不了实例登记（{}）：{e}；没有切换",
                "The instance registry can't be read ({}): {e}; not switched",
                registry.display()
            )
        })?;
        match scan.reserved_by(udid) {
            Some(n) => Err(ictl_l10n::trf!(
                "这台设备登记给了实例 {n}，默认实例不能控制它",
                "This device is registered to the instance {n}; the default instance can't control it"
            )
            .into()),
            None => Ok(()),
        }
    }

    /// The selection written, on disk, or an error and nothing changed. The selection generation moves on
    async fn persist_selection(&self, g: &mut Inner, udid: &str) -> Result<()> {
        if self.cfg.udid.is_some() {
            return Ok(());
        }
        if g.persisted.selected_udid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(udid)) {
            return Ok(());
        }
        let mut next = g.persisted.clone();
        next.selected_udid = Some(udid.to_owned());
        next.try_save_async(self.cfg.state_file()).await.map_err(|e| not_saved(&e))?;
        g.persisted = next;
        self.selection_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// Step 1: the new device's lease. A probe holding it is waited for a moment; an instance holding it is an error
    async fn claim_for_switch(&self, udid: &str, holder: crate::lease::Holder, label: &str) -> Result<Lease> {
        let deadline = Instant::now() + PROBE_WAIT;
        loop {
            match crate::lease::try_claim_async(&self.cfg.devices_dir(), udid, holder.clone()).await {
                Ok(Claim::Got(l)) => return Ok(l),
                // this process's own, held by work still going on there since it was let go of
                Ok(Claim::Held(Some(h))) if h.is_own(self.cfg.instance_name()) => {
                    return Err(ictl_l10n::trf!(
                        "{label} 上还有之前的操作在进行（比如重签），稍后再试",
                        "Work from before is still under way on {label} (a re-signing, say); try again shortly"
                    )
                    .into());
                }
                Ok(Claim::Held(Some(h))) if h.instance_name().is_some() => {
                    return Err(held_by(label, h.instance_name().unwrap_or_default()).into());
                }
                Ok(Claim::Held(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Ok(Claim::Held(_)) => {
                    return Err(ictl_l10n::trf!(
                        "{label} 正被另一个进程使用，稍后再试",
                        "{label} is in use by another process; try again shortly"
                    )
                    .into());
                }
                Err(e) => {
                    return Err(ictl_l10n::trf!("拿不到 {label} 的租约：{e}", "Can't take {label}'s lease: {e}").into());
                }
            }
        }
    }

    /// A preferred endpoint appeared for the same wireless phone. Release both `inner` and `select_latch` while
    /// draining (`B1-7(2)`): admitted operations need `inner` to publish their results, and `SelectDevice` /
    /// `TaskOpen` must not be stalled on `select_latch` for up to 15 s (the [`crate::admission::Handoff`] closer in
    /// `Gate` rejects `TaskOpen` immediately with `switching()`, while `SelectDevice` stacks its own `SwitchGuard`
    /// closer and supersedes us by advancing the attachment generation).
    ///
    /// Re-entrancy invariant: dropping `select_latch` cannot re-enter `drain_for_handoff` because production only
    /// spawns `Daemon::tick()` from `serve()`'s single `ticking: Option<(JoinHandle<bool>, bool)>` slot in `lib.rs`
    /// (guarded by `if ticking.is_none()`), and `tick_connected_locked()` is private to `supervise.rs` and called
    /// only by `tick()` (plus `#[cfg(test)] tick_connected()`). As defense in depth, `Gate::try_pause_for_handoff`
    /// also refuses a second handoff whenever `!closers.is_empty()`.
    pub(crate) async fn drain_for_handoff<'a>(
        &'a self,
        guard: SelectInnerGuard<'a>,
        target: &ictl_device::Endpoint,
    ) -> Option<(SelectInnerGuard<'a>, crate::admission::Handoff<'a>)> {
        self.drain_for_handoff_with_timeout(guard, target, DRAIN).await
    }

    pub(crate) async fn drain_for_handoff_with_timeout<'a>(
        &'a self,
        guard: SelectInnerGuard<'a>,
        target: &ictl_device::Endpoint,
        drain_timeout: Duration,
    ) -> Option<(SelectInnerGuard<'a>, crate::admission::Handoff<'a>)> {
        self.drain_for_handoff_with(guard, target, drain_timeout, || async {
            #[cfg(not(test))]
            {
                Some(self.list_endpoints().await)
            }
            #[cfg(test)]
            {
                None
            }
        })
        .await
    }

    async fn drain_for_handoff_with<'a, F, Fut>(
        &'a self,
        guard: SelectInnerGuard<'a>,
        target: &ictl_device::Endpoint,
        drain_timeout: Duration,
        refresh: F,
    ) -> Option<(SelectInnerGuard<'a>, crate::admission::Handoff<'a>)>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Option<ictl_device::Result<Vec<ictl_device::Endpoint>>>>,
    {
        // USB is visible but Wi-Fi is still serving. Deferred rounds publish here, including their watchdog beat.
        self.publish(&guard);
        if let Some((until, _)) = guard.conn.handoff_backoff
            && Instant::now() < until
        {
            return None;
        }
        // Long work (Install/Resign) or an active closer returns `None` immediately without closing the gate or
        // revoking streams, and wakes us when it finishes, so it does not trigger timeout backoff.
        let paused = self.gate.try_pause_for_handoff(&self.wake)?;
        // Snapshot `generation` after `try_pause_for_handoff` succeeds and before dropping `guard`:
        // `try_pause_for_handoff` calls `revoke_streams()` (which only bumps `revoked`, never `generation`), and
        // `guard` still holds `select_latch -> inner` so no attachment or lease transition can race here.
        let generation = self.gate.generation();
        // Release `inner` first, then `select_latch` (guaranteed by `SelectInnerGuard` field drop order) so
        // `SelectDevice` / `TaskOpen` are never blocked on `select_latch` for up to 15 s.
        drop(guard);
        let outcome = self.gate.drain_while_generation(drain_timeout, generation).await;
        if matches!(outcome, crate::admission::DrainOutcome::Superseded) || self.bg.token().is_cancelled() {
            // Shutdown, `SelectDevice`, `block_wifi`, or `wifi off` already retired or replaced the old attachment
            // while draining. Return immediately (dropping `paused`) without blocking on `select_latch`/`inner`.
            self.wake.notify_one();
            return None;
        }
        // Re-acquire strictly in `select_latch -> inner` order before inspecting or mutating daemon state.
        let mut g = self.lock_select_inner().await;
        if self.bg.token().is_cancelled() || self.gate.generation() != generation {
            // Shutdown, `SelectDevice`, `block_wifi`, or `wifi off` retired or replaced the old attachment between
            // `drain_while_generation` returning and `lock_select_inner` completing. Check this BEFORE
            // `maybe_block_identity` so a stale handoff never inspects a new device.
            self.wake.notify_one();
            return None;
        }
        if self.maybe_block_identity(&mut g).await {
            self.wake.notify_one();
            return None;
        }
        if let crate::admission::DrainOutcome::TimedOut(left) = outcome {
            let timeouts = g.conn.handoff_backoff.map_or(0, |(_, n)| n).saturating_add(1);
            let delay = handoff_backoff_delay(timeouts);
            g.conn.handoff_backoff = Some((Instant::now() + delay, timeouts));
            tracing::info!(
                "deferring handoff for {}s while {left} operations finish on the old endpoint (timeout #{timeouts})",
                delay.as_secs()
            );
            return None;
        }
        // Physical detach/replug can occur while the round waits without `select_latch`/`inner`.
        // On a transient `list_endpoints()` error, back off exponentially (10s..60s) and stay on Wi-Fi instead of
        // silently returning `None` and revoking streams back-to-back on every round. Leave `list_errors` untouched
        // so it remains dedicated to full supervision ticks' `LIST_ERRORS_OFFLINE` accounting.
        match refresh().await {
            Some(Ok(eps)) => {
                g.conn.list_errors = 0;
                self.note_connected(&mut g, eps).await;
            }
            Some(Err(e)) => {
                let attempts = g.conn.handoff_backoff.map_or(0, |(_, n)| n).saturating_add(1);
                let delay = handoff_backoff_delay(attempts);
                g.conn.handoff_backoff = Some((Instant::now() + delay, attempts));
                tracing::warn!(
                    "deferring handoff for {}s after listing endpoints failed ({e}) (attempt #{attempts})",
                    delay.as_secs()
                );
                return None;
            }
            None => {}
        }
        if !g.conn.connected.contains(target) {
            g.conn.handoff_backoff = None;
            self.wake.notify_one();
            return None;
        }
        g.conn.handoff_backoff = None;
        Some((g, paused))
    }

    /// Steps 2 to 6 for the device controlled now: the gate closed, the work on it ended or waited for, its session
    /// closed. `Err`: back as it was (the gate reopened automatically via [`crate::admission::SwitchGuard`], the
    /// device kept), saying what is under way. On success returns the RAII guard keeping the gate closed until the
    /// caller publishes the new state and drops it.
    async fn drain_old<'a>(
        &'a self,
        mut g: SelectInnerGuard<'a>,
    ) -> Result<(SelectInnerGuard<'a>, crate::admission::SwitchGuard<'a>)> {
        // 2 & 3. closed under the device lock; long work isn't waited for (v1 doesn't queue a switch behind it)
        let switch_guard = self.gate.close_guard().map_err(|err| match err {
            crate::admission::CloseError::LongWork(long) => {
                let what: Vec<&str> = long.iter().map(|l| l.describe()).collect();
                ictl_l10n::trf!(
                    "当前设备上{}，没有切换；做完后再切换",
                    "{} on the current device; not switched. Switch once it is done",
                    what.join(ictl_l10n::tr!("、", ", "))
                )
            }
            crate::admission::CloseError::ShuttingDown => crate::admission::switching(),
        })?;
        let starting = g.session.starting.take();
        let preparing = g.session.preparing.take();
        let latch = g.release_inner();
        // 4. without the device lock: work let in may need it to finish
        self.gate.revoke_streams();
        // aborted, they end at their next await: waited for, and any completed tunnel is closed cleanly
        if let Some(h) = starting {
            crate::core::close_starting(h, true).await;
        }
        if let Some(h) = preparing {
            crate::core::close_preparing(h, true).await;
        }
        if let Err(left) = self.gate.drain(DRAIN).await {
            // 5. back: `switch_guard` drops and reopens the gate; the old device, its lease and selection stay as they were
            return Err(ictl_l10n::trf!(
                "当前设备上还有 {left} 个操作在进行（{} 秒内没结束），没有切换；稍后再试",
                "{left} operations are still under way on the current device (not done within {} s); not switched. Try again shortly",
                DRAIN.as_secs()
            )
            .into());
        }
        // 6. the old device's session closes
        let mut g = latch.lock_inner().await;
        if let Some(old_udid) = g.conn.device().map(|d| d.udid.clone()) {
            let boundary = self.connection_changed(&mut g, &old_udid);
            self.forget_device(&mut g).await;
            g.conn.clear_device(boundary);
            g.conn.handoff = None;
            g.conn.missing = None;
            g.conn.offline_wifi = false;
            g.conn.offline_target = None;
            g.conn.info = None;
            self.set_state(&mut g, crate::machine::DeviceState::Absent);
        }
        Ok((g, switch_guard))
    }

    /// Whether this host has a lockdown pairing record for `udid` (overridden in unit tests via `test_paired_udids`)
    async fn has_pairing_record(&self, udid: &str) -> bool {
        #[cfg(not(test))]
        {
            ictl_device::discovery::has_pairing_record(udid).await
        }
        #[cfg(test)]
        {
            self.test_paired_udids
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .any(|u| u.eq_ignore_ascii_case(udid))
        }
    }

    fn switched(&self, g: &Inner, target: &ictl_device::DeviceInfo, label: &str) -> String {
        let pin = if self.cfg.passcode_file_for(&target.udid).is_file() {
            ""
        } else {
            ictl_l10n::tr!(
                ";这台没设自动解锁密码,锁屏时要人工解锁(在这台连着时运行 iphone-control passcode set)",
                "; this device has no auto-unlock passcode, so unlock it by hand when locked (run iphone-control passcode set while it is connected)"
            )
        };
        let wait = if self.cfg.ios_backend.drives_natively(Some(target)) {
            ictl_l10n::tr!("原生控制几秒就绪", "native control is ready in seconds")
        } else {
            ictl_l10n::tr!("WDA 起来要 10~60 秒", "WDA takes 10-60 seconds to start")
        };
        ictl_l10n::trf!(
            "已切换到 {label},之后固定控制这台。状态:{};{wait},先用 iphone-control status 或 iphone_status 确认就绪{pin}",
            "Switched to {label}; it stays selected from now on. State: {}; {wait}, check readiness with iphone-control status or iphone_status first{pin}",
            self.state_describe(g)
        )
    }
}

fn held_by(label: &str, by: &str) -> String {
    ictl_l10n::trf!(
        "{label} 由实例 {by} 控制，不能切换过去",
        "{label} is controlled by the instance {by}; can't switch to it"
    )
}

fn not_saved(e: &std::io::Error) -> String {
    ictl_l10n::trf!(
        "选定的设备没能写进 state.json（{e}），没有切换",
        "The selected device couldn't be written to state.json ({e}); not switched"
    )
}

fn looks_like_udid(q: &str) -> bool {
    ictl_device::discovery::valid_udid(q) && q.len() >= 16 && q.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn select_origin(source: Option<&str>, peer: Option<u32>) -> String {
    match (source.map(str::trim).filter(|s| !s.is_empty()), peer) {
        (Some(src), Some(pid)) => format!("{src} pid {pid}"),
        (Some(src), None) => src.to_owned(),
        (None, Some(pid)) => format!("pid {pid}"),
        (None, None) => ictl_l10n::log_tr!("未知来源", "unknown caller").into(),
    }
}

fn current_device_label(g: &Inner) -> String {
    if let Some(info) = g.conn.info.as_ref().filter(|_| g.conn.device().is_some()) {
        device_label(info)
    } else if let Some(dev) = g.conn.device() {
        dev.udid.clone()
    } else if let Some(sel) = &g.persisted.selected_udid {
        sel.clone()
    } else {
        ictl_l10n::tr!("无", "none").into()
    }
}

#[cfg(test)]
mod tests {
    use ictl_device::{Device, Endpoint, Link};

    use crate::core::{Daemon, Elsewhere};
    use crate::lease::{Claim, Holder, try_claim};

    const A: &str = "00008130-00000000000000AA";
    const B: &str = "00008020-00000000000000BB";

    fn usb(udid: &str, id: u32) -> Endpoint {
        Endpoint { udid: udid.into(), device_id: id, link: Link::Usb, network_address: None }
    }

    /// A daemon controlling A, with B connected too
    async fn controlling_a(tag: &str) -> crate::core::tests::TestDaemon {
        let d = crate::core::tests::test_daemon(tag);
        let mut g = d.inner.lock().await;
        g.conn.connected = vec![usb(A, 1), usb(B, 2)];
        let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, d.holder(&g)).unwrap() else { panic!("free") };
        d.took(&mut g, l);
        g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
        drop(g);
        d
    }

    fn free(d: &Daemon, udid: &str) -> bool {
        matches!(try_claim(&d.cfg.devices_dir(), udid, Holder::probe("test")).unwrap(), Claim::Got(_))
    }

    async fn local<F: std::future::Future>(f: F) -> F::Output {
        tokio::task::LocalSet::new().run_until(f).await
    }

    #[tokio::test]
    async fn a_usb_handoff_drains_off_lock_and_a_forced_revocation_supersedes_it() {
        for revoke in [false, true] {
            let d = controlling_a(if revoke { "handoff-revoke" } else { "handoff-drain" }).await;
            let target = usb(A, 3);
            let mut g = d.lock_select_inner().await;
            g.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint { link: Link::Wifi, ..usb(A, 2) })));
            g.persisted.set_wifi(A, true);
            g.conn.connected = vec![target.clone()];
            let request = d.gate.admit(None).unwrap();
            let stream = d.gate.admit(None).unwrap();
            let (drained, ()) = tokio::join!(d.drain_for_handoff(g, &target), async {
                stream.revoked().await;
                assert!(d.gate.admit(None).is_err());
                drop(stream);
                let mut g = d.inner.lock().await;
                assert_eq!(g.conn.device().unwrap().link(), Link::Wifi);
                assert!(request.current());
                if revoke {
                    d.block_wifi(&mut g, A).await;
                    assert!(g.conn.device().is_none());
                    assert!(!request.current());
                }
                drop(request);
            });
            assert_eq!(drained.is_none(), revoke);
            assert_eq!(d.gate.admit(None).is_ok(), revoke, "no stream may open between draining and retirement");
            drop(drained);
            assert!(d.gate.check_open().is_ok());
        }
    }

    #[tokio::test]
    async fn deferred_usb_handoff_keeps_serving_wifi_and_wakes_after_the_last_long_operation() {
        use crate::admission::Long;
        use std::time::Duration;
        use tokio::time::timeout;

        let d = controlling_a("handoff-long-work").await;
        let target = usb(A, 3);
        let mut g = d.lock_select_inner().await;
        g.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint { link: Link::Wifi, ..usb(A, 2) })));
        g.conn.connected = vec![target.clone()];
        let install = d.gate.admit(Some(Long::Install)).unwrap();
        let resign = d.gate.admit(Some(Long::Resign)).unwrap();
        let stream = d.gate.admit(None).unwrap();
        let endpoint = d.endpoint_id();

        for _ in 0..3 {
            assert!(
                timeout(Duration::ZERO, d.drain_for_handoff(g, &target)).await.expect("defer immediately").is_none()
            );
            assert_eq!(d.controlled_udid().as_deref(), Some(A), "the deferred round still publishes Wi-Fi");
            assert!(d.gate.admit(None).is_ok());
            assert!(timeout(Duration::ZERO, stream.revoked()).await.is_err());
            assert_eq!(d.endpoint_id(), endpoint);
            g = d.lock_select_inner().await;
            assert_eq!(g.conn.device().unwrap().link(), Link::Wifi);
        }
        drop(install);
        assert!(timeout(Duration::ZERO, d.wake.notified()).await.is_err(), "re-signing is still active");
        drop(resign);
        timeout(Duration::ZERO, d.wake.notified()).await.expect("the last long pass wakes the supervisor");

        let (drained, ()) = tokio::join!(d.drain_for_handoff(g, &target), async {
            stream.revoked().await;
            assert!(d.gate.admit(None).is_err());
            drop(stream);
        });
        let (mut g, paused) = drained.expect("short work drained");
        assert!(d.gate.check_open().is_err());
        d.online(&mut g, &target, Some(paused), false).await;
        assert_eq!(g.conn.device().unwrap().link(), Link::Usb);
        assert_ne!(d.endpoint_id(), endpoint);
        assert!(d.gate.check_open().is_ok());
    }

    #[tokio::test]
    async fn a_long_install_defers_usb_handoff_and_select_auto_retires_a_missing_session() {
        let d = controlling_a("handoff-deferred").await;
        let target = usb(A, 3);
        let mut g = d.lock_select_inner().await;
        g.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint { link: Link::Wifi, ..usb(A, 2) })));
        g.conn.connected = vec![target.clone()];
        let install = d.gate.admit(Some(crate::admission::Long::Install)).unwrap();
        assert!(d.drain_for_handoff(g, &target).await.is_none());
        assert!(install.current());
        g = d.lock_select_inner().await;
        assert_eq!(g.conn.device().unwrap().link(), Link::Wifi);
        drop(install);
        g.conn.missing = Some(crate::devices::Missing {
            udid: A.into(),
            link: Link::Wifi,
            since: std::time::Instant::now(),
            was_ready: true,
        });
        d.select_auto(&mut g, "test").await.unwrap();
        assert!(g.conn.missing.is_none() && g.conn.device().is_none() && d.controlled_udid().is_none());
    }

    #[tokio::test]
    async fn forced_wifi_revocation_proceeds_while_a_long_install_defers_usb() {
        for block_identity in [true, false] {
            let d = controlling_a("handoff-long-revoke").await;
            let target = usb(A, 3);
            let mut g = d.lock_select_inner().await;
            g.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint { link: Link::Wifi, ..usb(A, 2) })));
            g.persisted.set_wifi(A, true);
            g.conn.connected = vec![target.clone()];
            let install = d.gate.admit(Some(crate::admission::Long::Install)).unwrap();
            let stream = d.gate.admit(None).unwrap();
            assert!(d.drain_for_handoff(g, &target).await.is_none());
            let mut g = d.inner.lock().await;
            if block_identity {
                d.block_wifi(&mut g, A).await;
            } else {
                g.conn.connected.clear(); // Revoke locally after the cable was removed again.
                d.configure_wifi(&mut g, Some(A), false).await.unwrap();
            }
            assert!(g.conn.device().is_none() && !install.current());
            tokio::time::timeout(std::time::Duration::ZERO, stream.revoked()).await.expect("revoked immediately");
        }
    }

    #[tokio::test]
    async fn selection_uses_the_endpoint_left_after_the_old_device_drains() {
        local(async {
            let d = controlling_a("switch-wifi-revoked").await;
            let phone_usb = usb(B, 3);
            let wireless = Endpoint { link: Link::Wifi, ..usb(B, 2) };
            {
                let mut g = d.inner.lock().await;
                g.conn.connected = vec![usb(A, 1), wireless];
                g.persisted.set_wifi(B, true);
            }
            let pass = d.gate.admit(None).unwrap();
            let select = tokio::task::spawn_local({
                let d = d.clone();
                async move { d.select(B, &mut None).await }
            });
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while d.gate.check_open().is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            {
                let mut g = d.inner.lock().await;
                g.persisted.set_wifi(B, false);
                g.conn.connected = vec![usb(A, 1), phone_usb.clone()];
            }
            drop(pass);
            select.await.unwrap().unwrap();
            assert!(d.inner.lock().await.conn.device().unwrap().is_endpoint(&phone_usb));
        })
        .await;
    }

    /// Switched: the new lease held, the old one let go, the selection written and its generation moved on, the gate
    /// open again
    #[tokio::test]
    async fn a_switch_moves_the_lease_and_the_selection() {
        local(async {
            let d = controlling_a("switch-ok").await;
            // `select auto` cancelled: the selection kept
            d.inner.lock().await.persisted.selected_udid = Some(A.into());
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(()).unwrap();
            assert!(d.select("auto", &mut Some(rx)).await.is_err());
            assert_eq!(d.inner.lock().await.persisted.selected_udid.as_deref(), Some(A));
            d.inner.lock().await.persisted.selected_udid = None;
            // a caller gone while it waited: nothing switched, nothing written
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(()).unwrap();
            assert!(d.select(B, &mut Some(rx)).await.is_err());
            assert_eq!(d.inner.lock().await.persisted.selected_udid, None);
            assert!(free(&d, B));
            let said = d.select(B, &mut None).await.unwrap();
            assert!(said.contains(B), "{said}");
            // the snapshot says B as the answer comes back: a task or a stream opened right after goes by it
            assert_eq!(d.controlled_udid().as_deref(), Some(B));
            let g = d.inner.lock().await;
            assert!(g.conn.lease().is_some_and(|l| l.is_for(B)));
            assert_eq!(g.persisted.selected_udid.as_deref(), Some(B));
            drop(g);
            assert!(free(&d, A), "the old lease went");
            // instance add's compare-and-set: against the token of now only, for the device controlled
            let token = d.selection_token();
            assert!(d.pin_current(A, &token).await.is_err(), "not the device controlled");
            let next = d.pin_current(B, &token).await.unwrap();
            assert_ne!(next, token);
            assert!(d.pin_current(B, &token).await.is_err(), "a token is spent once");
            assert!(d.pin_current(B, &format!("other-boot:{}", d.identity().selection_generation)).await.is_err());
            assert!(!free(&d, B));
            assert_eq!(d.identity().selection_generation, 2);
            d.gate.check_open().unwrap();
        })
        .await;
    }

    /// A device waited for in the background (a probe held it) and got after another one was chosen is let go of,
    /// not held idle
    #[tokio::test]
    async fn a_claim_overtaken_by_another_device_lets_go() {
        local(async {
            let d = crate::core::tests::test_daemon("claim-overtaken");
            let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, Holder::instance("default")).unwrap() else {
                panic!()
            };
            d.claimer.seed_for_test(A, l);
            let mut g = d.inner.lock().await;
            g.conn.connected = vec![usb(B, 2)];
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Device(u) if u.udid == B));
            drop(g);
            assert!(free(&d, A), "let go of");
            assert!(d.claimer.target().is_none());
        })
        .await;
    }

    /// Work let in on a device keeps its lease held after the instance let go of it (the device gone in automatic
    /// mode, say), and no other device is taken until that work ends (docs/dev/multi-instance-plan.md 10.5)
    #[tokio::test]
    async fn work_on_a_device_let_go_of_keeps_its_lease_until_it_ends() {
        local(async {
            let d = controlling_a("hold-after-let-go").await;
            let resign = d.gate.admit(Some(crate::admission::Long::Resign)).unwrap();
            let mut g = d.inner.lock().await;
            d.let_go(&mut g).await;
            assert!(!free(&d, A), "still held by the re-signing");
            g.conn.connected = vec![usb(B, 2)];
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Offline));
            assert!(g.conn.lease().is_none(), "B isn't taken while A's work goes on");
            drop(resign);
            assert!(free(&d, A));
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Device(u) if u.udid == B));
            drop(g);
        })
        .await;
    }

    /// Long work under way isn't waited for: refused at once, and nothing changed; short work that doesn't end in
    /// time: the same, after the deadline
    #[tokio::test]
    async fn a_switch_goes_back_when_work_on_the_old_device_goes_on() {
        local(async {
            let d = controlling_a("switch-busy").await;
            let resign = d.gate.admit(Some(crate::admission::Long::Resign)).unwrap();
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(e.contains(crate::admission::Long::Resign.describe()), "{e}");
            drop(resign);
            let short = d.gate.admit(None).unwrap();
            let t = std::time::Instant::now();
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(t.elapsed() >= super::DRAIN, "waited for it first");
            assert!(e.contains('1'), "{e}");
            assert!(short.current(), "the old lease is still the one held");
            let g = d.inner.lock().await;
            assert!(g.conn.lease().is_some_and(|l| l.is_for(A)) && g.conn.device().is_some());
            assert_eq!(g.persisted.selected_udid, None);
            drop(g);
            assert!(free(&d, B), "the new lease was let go");
            d.gate.check_open().unwrap();
        })
        .await;
    }

    /// Another instance's device is refused, naming it; the selection on disk failing to be written goes back to the
    /// old device's lease
    #[tokio::test]
    async fn a_switch_to_another_instances_device_or_unsaved_goes_back() {
        local(async {
            let d = controlling_a("switch-refused").await;
            let Claim::Got(theirs) = try_claim(&d.cfg.devices_dir(), B, Holder::instance("ipad")).unwrap() else {
                panic!()
            };
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(e.contains("ipad"), "{e}");
            drop(theirs);
            // state.json can't be replaced: a directory in its place makes rename fail (even as root)
            std::fs::create_dir_all(d.cfg.state_file()).unwrap();
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(e.contains("state.json"), "{e}");
            let g = d.inner.lock().await;
            assert!(g.conn.lease().is_some_and(|l| l.is_for(A)));
            assert_eq!(g.persisted.selected_udid, None);
            drop(g);
            assert!(free(&d, B));
            assert_eq!(d.identity().selection_generation, 0);
        })
        .await;
    }

    /// The default instance while a named one is registered or being added: no `select auto`, not that one's device,
    /// and a round without a device selected takes none
    #[tokio::test]
    async fn the_default_instance_beside_named_ones_takes_only_its_own() {
        local(async {
            let tmp = tempfile::tempdir().unwrap();
            let mut cfg = crate::Config::for_test(tmp.path());
            cfg.registry = tmp.path().join("instances");
            let d = crate::core::tests::TestDaemon::from_parts(Daemon::new(cfg), tmp);
            d.inner.lock().await.conn.connected = vec![usb(A, 1), usb(B, 2)];
            // not registered yet: automatic, the first one
            let mut g = d.inner.lock().await;
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Device(u) if u.udid == A));
            // controlling A when a named instance appears (`instance add` about to pin it): A is kept
            g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
            drop(g);
            std::fs::create_dir_all(&d.cfg.registry).unwrap();
            let p = crate::instance::Pending { name: "ipad".into(), udid: B.into(), port: 8203, started: 1 };
            std::fs::write(d.cfg.registry.join("ipad.pending"), serde_json::to_vec(&p).unwrap()).unwrap();
            let mut g = d.inner.lock().await;
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Device(u) if u.udid == A));
            // kept, but not selected: the hints don't call it automatic
            let line = ictl_l10n::with_lang(ictl_l10n::Lang::En, || d.devices_line(&g)).unwrap();
            assert!(line.contains("not selected") && !line.contains("automatic"), "{line}");
            let listed = ictl_l10n::with_lang(ictl_l10n::Lang::En, || d.list_devices_text(&g, false));
            assert!(listed.contains("none selected") && !listed.contains("automatic"), "{listed}");
            // gone: none other is chosen
            g.conn.set_device_for_test(None);
            drop(g);
            assert!(d.select("auto", &mut None).await.is_err());
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(e.contains("ipad"), "{e}");
            let mut g = d.inner.lock().await;
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Held));
            assert_eq!(g.conn.state, crate::machine::DeviceState::NeedsSelection);
            assert!(g.conn.lease().is_none(), "let go of");
            drop(g);
            assert!(free(&d, A));
        })
        .await;
    }

    /// A selected device another instance holds: the round says so and keeps none of it; once let go, the next round
    /// takes it. A case of its UDID doesn't make it another device
    #[tokio::test]
    async fn a_selected_device_held_elsewhere_is_waited_for() {
        local(async {
            let d = crate::core::tests::test_daemon("claimed-elsewhere");
            let mut g = d.inner.lock().await;
            g.conn.connected = vec![usb(A, 1)];
            g.persisted.selected_udid = Some(A.to_ascii_lowercase());
            let Claim::Got(theirs) = try_claim(&d.cfg.devices_dir(), A, Holder::instance("phone")).unwrap() else {
                panic!()
            };
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Held));
            assert_eq!(g.conn.state, crate::machine::DeviceState::ClaimedElsewhere { by: "phone".into() });
            drop(theirs);
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Device(_)));
            assert!(g.conn.lease().is_some_and(|l| l.is_for(A)));
            drop(g);
        })
        .await;
    }

    /// The other device another instance holds: the device lines and the snapshot name that instance, and there is
    /// nothing to offer switching to; once let go, it is offered again
    #[tokio::test]
    async fn a_device_held_elsewhere_is_named_and_not_offered() {
        use ictl_l10n::{Lang, with_lang};
        local(async {
            let d = controlling_a("held-elsewhere-named").await;
            let Claim::Got(theirs) = try_claim(&d.cfg.devices_dir(), B, Holder::instance("ipad")).unwrap() else {
                panic!("free")
            };
            let g = d.inner.lock().await;
            d.publish(&g);
            let line = with_lang(Lang::En, || d.devices_line(&g)).unwrap();
            assert!(line.contains("controlled by the instance ipad") && !line.contains("select"), "{line}");
            let listed = with_lang(Lang::En, || d.list_devices_text(&g, false));
            assert!(listed.contains("controlled by the instance ipad") && !listed.contains("Switch"), "{listed}");
            drop(g);
            let snap = |r: crate::protocol::Response| match r {
                crate::protocol::Response::Text { text, .. } => {
                    serde_json::from_str::<crate::core::Snapshot>(&text).unwrap()
                }
                r => panic!("{r:?}"),
            };
            let s =
                snap(d.handle(crate::protocol::Request::Daemon, std::time::Instant::now(), Default::default()).await);
            assert_eq!(s.elsewhere.get(B), Some(&Elsewhere::Controlled("ipad".into())));
            assert!(!s.elsewhere.contains_key(A), "the device controlled here isn't elsewhere");
            assert!(!s.no_auto, "no named instance registered");
            drop(theirs);
            let s =
                snap(d.handle(crate::protocol::Request::Daemon, std::time::Instant::now(), Default::default()).await);
            assert!(s.elsewhere.is_empty(), "read when asked: let go is seen at once");
            let g = d.inner.lock().await;
            let line = with_lang(Lang::En, || d.devices_line(&g)).unwrap();
            assert!(line.contains("select") && !line.contains("controlled by"), "{line}");
            drop(g);
        })
        .await;
    }

    /// A device registered to a named instance whose daemon isn't running (no lease): the default instance can't take
    /// it all the same, so the hints say whose it is and don't offer it, nor `select auto` beside named instances
    #[tokio::test]
    async fn a_device_registered_elsewhere_is_named_and_not_offered() {
        use ictl_l10n::{Lang, with_lang};
        const C: &str = "00008101-00000000000000CC";
        local(async {
            let tmp = tempfile::tempdir().unwrap();
            let mut cfg = crate::Config::for_test(tmp.path());
            cfg.registry = tmp.path().join("instances");
            let d = crate::core::tests::TestDaemon::from_parts(Daemon::new(cfg), tmp);
            let mut g = d.inner.lock().await;
            g.conn.connected = vec![usb(A, 1), usb(B, 2), usb(C, 3)];
            let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, d.holder(&g)).unwrap() else { panic!("free") };
            d.took(&mut g, l);
            g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
            g.persisted.selected_udid = Some(A.into());
            // no named instance yet: select auto is offered
            let listed = with_lang(Lang::En, || d.list_devices_text(&g, false));
            assert!(listed.contains("auto to go back"), "{listed}");
            drop(g);
            std::fs::create_dir_all(&d.cfg.registry).unwrap();
            let p = crate::instance::Pending { name: "ipad".into(), udid: B.into(), port: 8203, started: 1 };
            std::fs::write(d.cfg.registry.join("ipad.pending"), serde_json::to_vec(&p).unwrap()).unwrap();
            let g = d.inner.lock().await;
            d.publish(&g);
            let line = with_lang(Lang::En, || d.devices_line(&g)).unwrap();
            assert!(line.contains("registered to the instance ipad"), "{line}");
            let listed = with_lang(Lang::En, || d.list_devices_text(&g, false));
            assert!(listed.contains("registered to the instance ipad"), "{listed}");
            assert!(
                listed.contains("Switch") && !listed.contains("auto to go back"),
                "C still offered, select auto not: {listed}"
            );
            drop(g);
            let snap = || async {
                match d.handle(crate::protocol::Request::Daemon, std::time::Instant::now(), Default::default()).await {
                    crate::protocol::Response::Text { text, .. } => {
                        serde_json::from_str::<crate::core::Snapshot>(&text).unwrap()
                    }
                    r => panic!("{r:?}"),
                }
            };
            let s = snap().await;
            assert_eq!(s.elsewhere.get(B), Some(&Elsewhere::Registered("ipad".into())));
            assert!(!s.elsewhere.contains_key(C) && s.no_auto, "{:?}", s.elsewhere);
            // what the hints say is what select does
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(e.contains("ipad"), "{e}");
            assert!(d.select("auto", &mut None).await.is_err());
            // its daemon up: controlling it, not only registered
            let Claim::Got(theirs) = try_claim(&d.cfg.devices_dir(), B, Holder::instance("ipad")).unwrap() else {
                panic!("free")
            };
            assert_eq!(snap().await.elsewhere.get(B), Some(&Elsewhere::Controlled("ipad".into())));
            drop(theirs);
        })
        .await;
    }

    /// `drain_old` clears the state to `Absent`, and a commit rollback after draining wakes supervision immediately
    /// so the old device is re-prepared instead of sitting in `Absent` until the next 10 s tick.
    #[tokio::test]
    async fn drain_old_resets_state_and_commit_rollback_wakes_supervision() {
        local(async {
            let d = controlling_a("drain-rollback-wake").await;
            {
                let mut g = d.inner.lock().await;
                g.conn.state = crate::machine::DeviceState::Ready;
            }
            // Make `persist_selection` fail inside `commit()` AFTER `drain_old` has completed by replacing the
            // target state file with a directory (rename onto a directory fails with EISDIR).
            std::fs::create_dir_all(d.cfg.state_file()).unwrap();
            let notified = d.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            assert!(d.select(B, &mut None).await.is_err());
            let g = d.inner.lock().await;
            assert_eq!(g.conn.state, crate::machine::DeviceState::Absent, "drain_old must reset Ready -> Absent");
            assert!(g.conn.device().is_none());
            drop(g);
            tokio::time::timeout(std::time::Duration::from_millis(200), notified)
                .await
                .expect("commit rollback must notify daemon.wake");
            assert!(d.gate.check_open().is_ok(), "SwitchGuard must reopen gate on rollback");
        })
        .await;
    }

    /// A registry that can't be read (here a plain file: ENOTDIR): no device said to be registered to anyone, but the
    /// default instance switches to none, so no hint offers it, and select refuses
    #[tokio::test]
    async fn an_unreadable_registry_offers_no_switch() {
        use ictl_l10n::{Lang, with_lang};
        local(async {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = crate::Config::for_test(dir.path());
            cfg.registry = dir.path().join("instances");
            std::fs::write(&cfg.registry, "not a directory").unwrap();
            let d = crate::core::tests::TestDaemon::from_parts(Daemon::new(cfg), dir);
            let mut g = d.inner.lock().await;
            g.conn.connected = vec![usb(A, 1), usb(B, 2)];
            let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, d.holder(&g)).unwrap() else { panic!("free") };
            d.took(&mut g, l);
            g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
            g.persisted.selected_udid = Some(A.into());
            d.publish(&g);
            let line = with_lang(Lang::En, || d.devices_line(&g)).unwrap();
            assert!(!line.contains("iphone_select_device") && !line.contains("registered"), "{line}");
            let listed = with_lang(Lang::En, || d.list_devices_text(&g, false));
            assert!(!listed.contains("Switch") && !listed.contains("registered"), "{listed}");
            assert!(listed.contains("registry can't be read"), "{listed}");
            drop(g);
            let s =
                match d.handle(crate::protocol::Request::Daemon, std::time::Instant::now(), Default::default()).await {
                    crate::protocol::Response::Text { text, .. } => {
                        serde_json::from_str::<crate::core::Snapshot>(&text).unwrap()
                    }
                    r => panic!("{r:?}"),
                };
            assert!(s.elsewhere.is_empty(), "whose it is isn't known: {:?}", s.elsewhere);
            assert!(s.no_switch && s.no_auto);
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(e.contains(&d.cfg.registry.display().to_string()), "refused, saying why: {e}");
        })
        .await;
    }

    #[tokio::test]
    async fn offline_select_pins_known_device_and_logs_caller_source() {
        local(async {
            let d = controlling_a("offline-select-known").await;
            std::fs::create_dir_all(d.cfg.logs()).unwrap();
            {
                let mut g = d.inner.lock().await;
                // Only A is currently connected; B is offline but known via Wi-Fi enrollment
                g.conn.connected = vec![usb(A, 1)];
                g.persisted.set_wifi(B, true);
            }
            // Unknown offline string or typo is still refused
            assert!(d.select_from("00008130-UNKNOWN", Some("cli"), Some(4242), &mut None).await.is_err());
            assert!(d.select_from("no-such-phone", Some("cli"), Some(4242), &mut None).await.is_err());
            assert_eq!(d.inner.lock().await.conn.device().unwrap().udid, A);

            // Known offline UDID (case-insensitive) switches cleanly, drops A, takes B's lease, and persists B
            let said = d.select_from(&B.to_ascii_lowercase(), Some("cli"), Some(4242), &mut None).await.unwrap();
            assert!(said.contains(B), "{said}");
            {
                let g = d.inner.lock().await;
                assert!(g.conn.device().is_none(), "old online device must be released");
                assert_eq!(g.conn.state, crate::machine::DeviceState::Absent);
                assert!(g.conn.offline_wifi, "Wi-Fi enrolled offline device reports Wi-Fi sleep state");
                assert_eq!(g.persisted.selected_udid.as_deref(), Some(B));
                assert!(g.conn.lease().is_some_and(|l| l.is_for(B)), "lease held for offline target");
            }
            assert!(free(&d, A), "old device lease released");
            assert!(!free(&d, B), "new offline target lease held");

            // Selecting the same offline UDID again succeeds idempotently
            let again = d.select_from(B, Some("mcp"), Some(5151), &mut None).await.unwrap();
            assert!(again.contains(B), "{again}");

            // Event log records the switch with caller source and peer PID
            let events = d.log.tail(20).join("\n");
            assert!(events.contains("cli pid 4242") && events.contains(B), "{events}");

            // select auto also logs caller source and peer PID
            let auto_msg = d.select_from("auto", Some("viewer"), Some(6161), &mut None).await.unwrap();
            assert!(!auto_msg.is_empty());
            let events = d.log.tail(20).join("\n");
            assert!(events.contains("viewer pid 6161"), "{events}");
        })
        .await;
    }

    #[tokio::test]
    async fn offline_select_still_respects_named_instance_reservation_and_remote_lease() {
        local(async {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = crate::Config::for_test(dir.path());
            cfg.registry = dir.path().join("instances");
            let d = crate::core::tests::TestDaemon::from_parts(Daemon::new(cfg), dir);
            {
                let mut g = d.inner.lock().await;
                // Only A is currently connected; B is offline but known via Wi-Fi enrollment
                g.conn.connected = vec![usb(A, 1)];
                let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, d.holder(&g)).unwrap() else { panic!("free") };
                d.took(&mut g, l);
                g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
                g.persisted.set_wifi(B, true);
            }
            // Held by another instance -> refused even while offline
            let _held = try_claim(&d.cfg.devices_dir(), B, Holder::instance("other")).unwrap();
            let err = d.select_from(B, Some("mcp"), None, &mut None).await.unwrap_err().to_string();
            assert!(err.contains("other"), "{err}");
            assert_eq!(d.inner.lock().await.conn.device().unwrap().udid, A, "old device kept on refusal");
            drop(_held);

            // Reserved in registry by a named instance -> default instance refuses even while offline
            std::fs::create_dir_all(&d.cfg.registry).unwrap();
            let reg = crate::instance::Registered {
                name: "ipad".into(),
                managed: crate::instance::Managed {
                    socket: d.path().join("ipad.sock"),
                    data_dir: d.path().join("instances/ipad"),
                    udid: B.into(),
                    port: 8203,
                    id: "1111".into(),
                },
                settings: Vec::new(),
            };
            std::fs::write(d.cfg.registry.join("ipad.env"), crate::instance::render(&reg).unwrap()).unwrap();
            let err = d.select_from(B, Some("cli"), Some(99), &mut None).await.unwrap_err().to_string();
            assert!(err.contains("ipad"), "{err}");
            assert_eq!(d.inner.lock().await.conn.device().unwrap().udid, A);
        })
        .await;
    }

    /// Cancelling a switch while `drain_old` waits for in-flight work drops `SwitchGuard` and reopens the gate.
    #[tokio::test]
    async fn a_cancelled_switch_reopens_the_admission_gate() {
        local(async {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = crate::Config::for_test(dir.path());
            cfg.registry = dir.path().join("instances");
            let d = crate::core::tests::TestDaemon::from_parts(Daemon::new(cfg), dir);
            {
                let mut g = d.inner.lock().await;
                g.conn.connected = vec![usb(A, 1), usb(B, 2)];
                let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, d.holder(&g)).unwrap() else { panic!("free") };
                d.took(&mut g, l);
                g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
            }
            // Hold a short pass so `drain_old` closes the gate and parks in `gate.drain(DRAIN)`.
            let in_flight = d.gate.admit(None).unwrap();
            let d2 = d.clone();
            let task = tokio::task::spawn_local(async move { d2.select(B, &mut None).await });
            for _ in 0..50 {
                if d.gate.check_open().is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(d.gate.check_open().is_err(), "drain_old must close the gate while waiting");
            // Cancel the switch future mid-drain: SwitchGuard must reopen the gate on drop.
            task.abort();
            let _ = task.await;
            d.gate.check_open().expect("aborted switch must reopen the admission gate");
            drop(in_flight);
            // Subsequent switch still succeeds cleanly.
            d.select(B, &mut None).await.expect("subsequent switch succeeds after cancelled switch");
            assert_eq!(d.inner.lock().await.conn.device().unwrap().udid, B);
        })
        .await;
    }

    #[tokio::test]
    async fn same_offline_does_not_bypass_remote_lease_when_unclaimed() {
        local(async {
            let d = crate::core::tests::test_daemon("offline-same-unclaimed");
            {
                let mut g = d.inner.lock().await;
                // Simulate daemon restart: persisted selected_udid is B, B is offline, we don't hold B's lease yet
                g.persisted.selected_udid = Some(B.into());
                g.persisted.set_wifi(B, true);
            }
            let _held = try_claim(&d.cfg.devices_dir(), B, Holder::instance("other")).unwrap();
            let err = d.select_from(B, Some("cli"), Some(123), &mut None).await.unwrap_err().to_string();
            assert!(err.contains("other"), "unclaimed same_offline must not bypass controlled_elsewhere: {err}");
            drop(_held);

            // Once free, selecting B claims its lease and succeeds
            let ok = d.select_from(B, Some("cli"), Some(124), &mut None).await.unwrap();
            assert!(ok.contains(B), "{ok}");
            assert!(d.inner.lock().await.conn.lease().is_some_and(|l| l.is_for(B)));
        })
        .await;
    }

    #[tokio::test]
    async fn offline_select_accepts_paired_unknown_udid_and_rejects_unpaired() {
        local(async {
            let d = controlling_a("offline-select-paired").await;
            let paired_only = "00008130-11112222333344CC";
            let unpaired = "00008130-11112222333344DD";
            d.inner.lock().await.conn.connected = vec![usb(A, 1)];
            d.test_paired_udids.lock().unwrap().push(paired_only.into());
            // Non-UDID strings are rejected even before pairing lookup; unpaired valid-looking UDID is also rejected
            assert!(d.select_from("short-id", Some("cli"), None, &mut None).await.is_err());
            assert!(d.select_from(unpaired, Some("cli"), None, &mut None).await.is_err());
            assert_eq!(d.inner.lock().await.conn.device().unwrap().udid, A);

            // A host-paired UDID not yet in g.infos / state.json / passcodes is accepted and pinned offline
            let said = d.select_from(paired_only, Some("cli"), Some(777), &mut None).await.unwrap();
            assert!(said.contains(paired_only), "{said}");
            {
                let g = d.inner.lock().await;
                assert!(g.conn.device().is_none());
                assert_eq!(g.conn.state, crate::machine::DeviceState::Absent);
                assert_eq!(g.persisted.selected_udid.as_deref(), Some(paired_only));
                assert!(g.conn.lease().is_some_and(|l| l.is_for(paired_only)));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn drain_for_handoff_backs_off_after_short_drain_timeout() {
        use std::time::{Duration, Instant};
        use tokio::time::timeout;

        assert_eq!(super::handoff_backoff_delay(1), Duration::from_secs(10));
        assert_eq!(super::handoff_backoff_delay(2), Duration::from_secs(20));
        assert_eq!(super::handoff_backoff_delay(3), Duration::from_secs(40));
        assert_eq!(super::handoff_backoff_delay(4), Duration::from_secs(60));
        assert_eq!(super::handoff_backoff_delay(10), Duration::from_secs(60));

        let d = controlling_a("handoff-timeout-backoff").await;
        let target = usb(A, 3);
        let mut g = d.lock_select_inner().await;
        g.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint { link: Link::Wifi, ..usb(A, 2) })));
        g.conn.connected = vec![target.clone()];
        let stuck = d.gate.admit(None).unwrap();

        // First timeout records a 10 s backoff (timeout #1).
        assert!(d.drain_for_handoff_with_timeout(g, &target, Duration::from_millis(10)).await.is_none());
        g = d.lock_select_inner().await;
        assert_eq!(g.conn.handoff_backoff.map(|(_, n)| n), Some(1));

        // While inside the backoff window, another stream admitted on Wi-Fi is NOT revoked and drain returns at once.
        let bystander = d.gate.admit(None).unwrap();
        assert!(
            timeout(Duration::from_millis(50), d.drain_for_handoff_with_timeout(g, &target, Duration::from_millis(10)))
                .await
                .expect("backed-off handoff returns immediately")
                .is_none()
        );
        assert!(
            timeout(Duration::ZERO, bystander.revoked()).await.is_err(),
            "backed-off handoff must not revoke active streams or close the gate"
        );
        g = d.lock_select_inner().await;
        assert_eq!(g.conn.handoff_backoff.map(|(_, n)| n), Some(1));

        // Simulate backoff expiry: a second timeout advances the counter to #2.
        g.conn.handoff_backoff = Some((Instant::now() - Duration::from_secs(1), 1));
        assert!(d.drain_for_handoff_with_timeout(g, &target, Duration::from_millis(10)).await.is_none());
        g = d.lock_select_inner().await;
        assert_eq!(g.conn.handoff_backoff.map(|(_, n)| n), Some(2));

        // Once the stuck operation finishes and backoff expires, handoff succeeds and clears handoff_backoff.
        drop(stuck);
        drop(bystander);
        g.conn.handoff_backoff = Some((Instant::now() - Duration::from_secs(1), 2));
        let (g, _paused) = d
            .drain_for_handoff_with_timeout(g, &target, Duration::from_millis(50))
            .await
            .expect("handoff drains once short work finishes");
        assert!(g.conn.handoff_backoff.is_none());
        drop(g);
    }

    /// B1-4: `Lane::Select` checks `expect_udid` inside `select_latch -> inner` rather than peeking `inner` before
    /// the latch, so a concurrent switch from A to B causes an `expect_udid = A` select-to-C request to fail at
    /// preflight instead of switching away from B.
    #[tokio::test]
    async fn lane_select_rechecks_expect_udid_inside_select_latch_and_inner() {
        local(async {
            const C: &str = "00008020-00CC00CC00CC00CC";
            let d = controlling_a("select-latch-admit").await;
            {
                let mut g = d.inner.lock().await;
                g.conn.connected.push(usb(C, 3));
            }
            // Hold `select_latch` to simulate an in-flight switch moving the controlled device from A to B.
            let latch = d.lock_select_latch().await;
            let entering = std::sync::Arc::new(tokio::sync::Notify::new());
            *d.test_select_entering_latch.lock().unwrap() = Some(entering.clone());
            let d_req = d.clone();
            let select_task = tokio::task::spawn_local(async move {
                let req = crate::protocol::Request::SelectDevice { device: C.into(), source: None };
                let ctx = crate::core::CallCtx { expect_udid: Some(A.into()), ..Default::default() };
                d_req.handle(req, std::time::Instant::now(), ctx).await
            });
            // Deterministically wait until `select_task` has entered `select_admitted` and is about to block on
            // `select_latch` (while controlled device is still A).
            tokio::time::timeout(std::time::Duration::from_secs(2), entering.notified())
                .await
                .expect("select_task must reach select_admitted");
            tokio::task::yield_now().await;
            assert!(d.is_select_latch_held(), "select_latch must still be held by the simulated switch");
            assert!(!select_task.is_finished(), "select_task must be parked waiting on select_latch");
            // Complete the simulated switch to B under the held latch, then release the latch.
            {
                let mut g = latch.lock_inner_ref().await;
                let ep_b = g.conn.connected.iter().find(|e| e.udid == B).cloned().unwrap();
                g.conn.set_device_for_test(Some(Device::from_endpoint(&ep_b)));
            }
            drop(latch);

            let resp = select_task.await.unwrap();
            match resp {
                crate::protocol::Response::Error { failure, .. } => {
                    assert_eq!(failure.as_ref().map(|f| f.stage), Some(crate::protocol::FailureStage::Preflight));
                }
                other => panic!("expected Preflight rejection after device changed A -> B, got {other:?}"),
            }
            let controlled = d.inner.lock().await.conn.device().map(|dev| dev.udid.clone());
            assert_eq!(controlled.as_deref(), Some(B), "device must remain B");
        })
        .await;
    }

    /// Reproduces the `lib.rs` shutdown drain window: once `close_for_shutdown` runs, aborting an in-flight `select`
    /// parked inside `drain_old` drops its `SwitchGuard` without reopening the gate, and any subsequent `SelectDevice`
    /// that reaches `drain_old` is rejected by `CloseError::ShuttingDown` without mutating persisted selection.
    ///
    /// Note: `Request::SelectDevice` (`Lane::Select` -> `select_admitted` -> `select_from_locked`) does not call
    /// `gate.check_open()` or `gate.admit()` prior to `drain_old`, so `close_guard()` returning
    /// `CloseError::ShuttingDown` is the primary gate blocking in-flight switches during shutdown drain (not just a
    /// redundant fallback).
    #[tokio::test]
    async fn shutdown_while_select_is_draining_keeps_gate_permanently_closed() {
        local(async {
            let d = crate::core::tests::test_daemon("shutdown-select-drain");
            {
                let mut g = d.inner.lock().await;
                g.conn.connected = vec![usb(A, 1), usb(B, 2)];
                let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, d.holder(&g)).unwrap() else { panic!("free") };
                d.took(&mut g, l);
                g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
            }
            // Hold a short pass so `drain_old` acquires `SwitchGuard` and parks in `gate.drain(DRAIN)`.
            let in_flight = d.gate.admit(None).unwrap();
            let d2 = d.clone();
            let task = tokio::task::spawn_local(async move { d2.select(B, &mut None).await });
            for _ in 0..50 {
                if d.gate.check_open().is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(d.gate.check_open().is_err(), "drain_old must close the gate while waiting");

            // Simulate `lib.rs`: close for shutdown, then abort in-flight connection tasks during SHUTDOWN_CONN_DRAIN.
            d.gate.close_for_shutdown();
            task.abort();
            let _ = task.await;
            assert!(
                d.gate.check_open().is_err() && d.gate.admit(None).is_err(),
                "aborting an in-flight select during shutdown must never reopen the gate"
            );
            drop(in_flight);

            // A `SelectDevice` request dispatched during the shutdown drain window reaches `drain_old` (no earlier
            // `check_open`/`admit` on `Lane::Select`) and must be rejected with `switching()` without changing state.
            let resp = d
                .handle(
                    crate::protocol::Request::SelectDevice { device: B.into(), source: Some("cli".into()) },
                    std::time::Instant::now(),
                    crate::core::CallCtx::default(),
                )
                .await;
            match resp {
                crate::protocol::Response::Error { message, .. } => {
                    assert_eq!(message, crate::admission::switching());
                }
                other => panic!("expected switching() error during shutdown, got {other:?}"),
            }
            assert!(d.gate.check_open().is_err(), "gate stays closed after rejected post-shutdown select");
            {
                let g = d.inner.lock().await;
                assert_eq!(g.persisted.selected_udid, None, "rejected shutdown select must not persist selection");
                assert_eq!(g.conn.device().map(|dev| dev.udid.as_str()), Some(A));
            }
        })
        .await;
    }

    /// B1-7(2) (kills E1, E2, E6): during a 15 s `drain_for_handoff`, `select_latch` is released so a concurrent
    /// `SelectDevice(B)` enters immediately without waiting 15 s, stacks its `SwitchGuard` closer, and switches to B.
    /// Once the in-flight op ends, `drain_for_handoff` re-acquires `select_latch -> inner`, observes the advanced
    /// attachment generation BEFORE running `maybe_block_identity` (never inspecting B), returns `None`, and drops its
    /// `Handoff` closer so B's gate is open.
    #[tokio::test]
    async fn select_device_supersedes_draining_handoff_without_waiting_15s() {
        use std::time::Duration;
        use tokio::time::timeout;

        local(async {
            let d = controlling_a("handoff-select-supersedes").await;
            let usb_a = usb(A, 3);
            let wifi_a = Endpoint { link: Link::Wifi, ..usb(A, 2) };
            let mut lock = d.lock_select_inner().await;
            lock.conn.set_device_for_test(Some(Device::from_endpoint(&wifi_a)));
            lock.persisted.set_wifi(A, true);
            lock.conn.connected = vec![usb_a.clone(), usb(B, 4)];
            d.publish(&lock);
            let in_flight = d.gate.admit(None).unwrap();
            let stream = d.gate.admit(None).unwrap();
            drop(lock);
            d.test_identity_checks.lock().unwrap().clear();

            let d_handoff = d.clone();
            let usb_a_task = usb_a.clone();
            let handoff_task = tokio::task::spawn_local(async move {
                let lock = d_handoff.lock_select_inner().await;
                d_handoff.drain_for_handoff_with_timeout(lock, &usb_a_task, Duration::from_secs(15)).await.is_some()
            });

            // Wait until handoff has closed the gate, revoked streams, and released `select_latch`.
            timeout(Duration::from_secs(2), stream.revoked()).await.expect("handoff began draining");
            drop(stream);
            assert!(!d.is_select_latch_held(), "drain_for_handoff must release select_latch while draining");
            assert!(d.gate.check_open().is_err(), "Handoff closer keeps gate closed while draining");

            // Concurrent SelectDevice(B) must acquire `select_latch` within 300 ms (NOT wait 15 s).
            let d_select = d.clone();
            let select_task = tokio::task::spawn_local(async move {
                d_select
                    .handle(
                        crate::protocol::Request::SelectDevice { device: B.into(), source: Some("cli".into()) },
                        std::time::Instant::now(),
                        crate::core::CallCtx::default(),
                    )
                    .await
            });
            timeout(Duration::from_millis(300), async {
                while !d.is_select_latch_held() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("SelectDevice must acquire select_latch immediately without waiting 15 s");

            // Hold `inner` briefly while releasing `in_flight` so `drain_while_generation` deterministically finishes
            // with `DrainOutcome::Drained` (before `select_task` can advance `generation` under `inner`) and parks on
            // `lock_select_inner()`. This guarantees the post-relock `self.gate.generation() != generation` guard
            // (and its ordering ahead of `maybe_block_identity`) is exercised on every run (kills E2 and E6).
            let hold_inner = timeout(Duration::from_secs(1), d.inner.lock())
                .await
                .expect("SelectDevice releases inner while claiming/draining");
            drop(in_flight);
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            drop(hold_inner);

            let (select_resp, handoff_succeeded) = timeout(Duration::from_secs(2), async {
                let s = select_task.await.unwrap();
                let h = handoff_task.await.unwrap();
                (s, h)
            })
            .await
            .expect("SelectDevice and superseded handoff must both complete promptly");

            assert!(
                matches!(select_resp, crate::protocol::Response::Text { .. }),
                "SelectDevice(B) must succeed, got {select_resp:?}"
            );
            assert!(!handoff_succeeded, "superseded drain_for_handoff must return None after generation changed");
            assert!(d.gate.check_open().is_ok(), "both SwitchGuard and Handoff closers must be released");
            {
                let g = d.inner.lock().await;
                assert_eq!(g.conn.device().map(|dev| dev.udid.as_str()), Some(B));
                assert!(g.conn.lease().is_some_and(|l| l.is_for(B)));
            }
            // Kills E6: SelectDevice(B) calls `maybe_block_identity` once for B; superseded handoff must NOT call it.
            assert_eq!(
                *d.test_identity_checks.lock().unwrap(),
                vec![B.to_owned()],
                "superseded drain_for_handoff must check generation before maybe_block_identity"
            );
        })
        .await;
    }

    /// B1-7(2) (kills E4 and E7): while a 15 s `drain_for_handoff` is parked on a still-running short op,
    /// both a forced Wi-Fi revocation (`advance_attachment`) and daemon shutdown (`close_for_shutdown`) wake
    /// `drain_while_generation` immediately (within 300 ms, NOT 15 s) so the stale `Handoff` closer drops right away.
    #[tokio::test]
    async fn forced_wifi_revocation_and_shutdown_wake_draining_handoff_early_before_15s_timeout() {
        use std::time::Duration;
        use tokio::time::timeout;

        for trigger_shutdown in [false, true] {
            local(async move {
                let tag = if trigger_shutdown { "handoff-early-shutdown" } else { "handoff-early-revoke" };
                let d = controlling_a(tag).await;
                let usb_a = usb(A, 3);
                let wifi_a = Endpoint { link: Link::Wifi, ..usb(A, 2) };
                let mut lock = d.lock_select_inner().await;
                lock.conn.set_device_for_test(Some(Device::from_endpoint(&wifi_a)));
                lock.persisted.set_wifi(A, true);
                lock.conn.connected = vec![usb_a.clone()];
                let in_flight = d.gate.admit(None).unwrap();
                let stream = d.gate.admit(None).unwrap();
                drop(lock);

                let d_handoff = d.clone();
                let usb_a_task = usb_a.clone();
                let handoff_task = tokio::task::spawn_local(async move {
                    let lock = d_handoff.lock_select_inner().await;
                    d_handoff.drain_for_handoff_with_timeout(lock, &usb_a_task, Duration::from_secs(15)).await.is_some()
                });

                timeout(Duration::from_secs(2), stream.revoked()).await.expect("handoff began draining");
                drop(stream);
                assert!(!d.is_select_latch_held());
                // Let `drain_while_generation` consume the `released` wakeup triggered by `drop(stream)` and re-park
                // on `in_flight`, so the wakeup below must come from `advance_attachment` / `close_for_shutdown`.
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert!(!handoff_task.is_finished(), "handoff must remain parked while in_flight is held");

                // Keep `in_flight` HELD: drain must still wake immediately via `drain_while_generation`.
                if trigger_shutdown {
                    let _ = d.gate.close_for_shutdown();
                } else {
                    let mut g = d.inner.lock().await;
                    d.block_wifi(&mut g, A).await;
                }

                let handoff_succeeded = timeout(Duration::from_millis(300), handoff_task)
                    .await
                    .expect("drain_for_handoff must wake early instead of waiting 15 s on in_flight")
                    .unwrap();
                assert!(!handoff_succeeded);
                if trigger_shutdown {
                    assert!(d.gate.check_open().is_err(), "shutdown gate stays irreversibly closed");
                } else {
                    assert!(
                        d.gate.check_open().is_ok(),
                        "dropping superseded Handoff closer must reopen gate immediately even while old pass runs"
                    );
                }

                drop(in_flight);
            })
            .await;
        }
    }

    /// B1-7(2) (kills E3): when `list_endpoints()` fails after handoff drain, `drain_for_handoff` enters
    /// exponential `handoff_backoff` (10 s -> 20 s -> ... -> 60 s) instead of silently returning `None` and revoking
    /// active streams back-to-back on the next round; once endpoints list cleanly, handoff succeeds and clears backoff.
    #[tokio::test]
    async fn drain_for_handoff_backs_off_when_list_endpoints_fails() {
        use std::time::{Duration, Instant};
        use tokio::time::timeout;

        local(async {
            let d = controlling_a("handoff-list-err-backoff").await;
            let target = usb(A, 3);
            let mut lock = d.lock_select_inner().await;
            lock.conn.set_device_for_test(Some(Device::from_endpoint(&Endpoint { link: Link::Wifi, ..usb(A, 2) })));
            lock.conn.connected = vec![target.clone()];

            // 1st failure: records backoff attempt #1 (10 s) and reopens gate without advancing `list_errors`.
            let res1 = d
                .drain_for_handoff_with(lock, &target, Duration::from_millis(50), || async {
                    Some(Err(ictl_device::DeviceError::Idevice("usbmuxd hiccup".into())))
                })
                .await;
            assert!(res1.is_none());
            assert!(d.gate.check_open().is_ok(), "Handoff closer must drop after list_endpoints error");
            lock = d.lock_select_inner().await;
            assert_eq!(lock.conn.handoff_backoff.map(|(_, n)| n), Some(1));
            assert_eq!(lock.conn.list_errors, 0, "handoff refresh failure must not inflate supervision list_errors");

            // Inside backoff window: returns None immediately WITHOUT revoking a bystander stream on Wi-Fi.
            let bystander = d.gate.admit(None).unwrap();
            let res2 = timeout(
                Duration::from_millis(50),
                d.drain_for_handoff_with(lock, &target, Duration::from_millis(50), || async {
                    panic!("refresh must not be called while inside handoff backoff window");
                }),
            )
            .await
            .expect("backed-off handoff returns immediately");
            assert!(res2.is_none());
            assert!(
                timeout(Duration::ZERO, bystander.revoked()).await.is_err(),
                "backed-off handoff must not revoke active Wi-Fi streams"
            );
            lock = d.lock_select_inner().await;
            assert_eq!(lock.conn.handoff_backoff.map(|(_, n)| n), Some(1));
            drop(bystander);

            // Expire backoff and fail again: counter advances to #2 (20 s).
            lock.conn.handoff_backoff = Some((Instant::now() - Duration::from_secs(1), 1));
            let res3 = d
                .drain_for_handoff_with(lock, &target, Duration::from_millis(50), || async {
                    Some(Err(ictl_device::DeviceError::Idevice("usbmuxd still down".into())))
                })
                .await;
            assert!(res3.is_none());
            lock = d.lock_select_inner().await;
            assert_eq!(lock.conn.handoff_backoff.map(|(_, n)| n), Some(2));

            // Expire backoff and succeed: handoff proceeds and clears `handoff_backoff`.
            lock.conn.handoff_backoff = Some((Instant::now() - Duration::from_secs(1), 2));
            let target_ok = target.clone();
            let (lock, _paused) = d
                .drain_for_handoff_with(lock, &target, Duration::from_millis(50), move || async move {
                    Some(Ok(vec![target_ok]))
                })
                .await
                .expect("handoff succeeds once list_endpoints recovers");
            assert!(lock.conn.handoff_backoff.is_none());
            assert_eq!(lock.conn.list_errors, 0);
            drop(lock);
        })
        .await;
    }

    /// 01.2: the old device's detached session still holds its lease and its long work: the switch to another device
    /// drains and goes back, and nothing of it is kept
    #[tokio::test]
    async fn a_switch_goes_back_while_work_on_the_detached_old_device_goes_on() {
        local(async {
            let d = controlling_a("switch-busy-detached").await;
            let resign = d.gate.admit(Some(crate::admission::Long::Resign)).unwrap();
            {
                let mut g = d.inner.lock().await;
                d.let_go(&mut g).await;
                g.conn.connected = vec![usb(B, 2)];
                assert!(g.conn.device().is_none(), "A was detached");
                assert!(!free(&d, A), "its work still holds the lease");
            }
            let e = d.select(B, &mut None).await.unwrap_err().to_string();
            assert!(e.contains(crate::admission::Long::Resign.describe()), "{e}");
            assert!(free(&d, B), "the new lease was let go");
            let selected = d.inner.lock().await.persisted.selected_udid.clone();
            assert_eq!(selected, None, "nothing selected");
            drop(resign);
            d.select(B, &mut None).await.unwrap();
            let now = d.inner.lock().await.conn.device().map(|dev| dev.udid.clone());
            assert_eq!(now.as_deref(), Some(B));
        })
        .await;
    }

    /// g1.3: a selection change is in the published snapshot as the answer comes back, with no supervision tick
    /// in between: `select auto`, `select <device>`, and `pin_current`
    #[tokio::test]
    async fn a_selection_change_is_in_the_snapshot_at_once() {
        local(async {
            let d = controlling_a("snapshot-selection").await;
            let snap = || async {
                match d.handle(crate::protocol::Request::Daemon, std::time::Instant::now(), Default::default()).await {
                    crate::protocol::Response::Text { text, .. } => {
                        serde_json::from_str::<crate::core::Snapshot>(&text).unwrap()
                    }
                    r => panic!("{r:?}"),
                }
            };
            {
                let mut g = d.inner.lock().await;
                g.persisted.selected_udid = Some(A.into());
                d.publish(&g);
            }
            assert_eq!(snap().await.pinned.as_deref(), Some(A));
            // a connected phone, nothing missing: back to automatic
            d.select("auto", &mut None).await.unwrap();
            assert_eq!(snap().await.pinned, None, "select auto must be in the snapshot at once");
            // the device controlled already
            d.select(A, &mut None).await.unwrap();
            assert_eq!(snap().await.pinned.as_deref(), Some(A), "select <device> must be in the snapshot at once");
            // `instance add`'s compare-and-set, the selection already written
            d.select("auto", &mut None).await.unwrap();
            let token = d.selection_token();
            d.pin_current(A, &token).await.unwrap();
            assert_eq!(snap().await.pinned.as_deref(), Some(A), "pin_current must be in the snapshot at once");
        })
        .await;
    }

    /// g1.12: pinning the phone automatic selection holds (asleep in its grace window, or detached after it) writes
    /// the pin without asking for the lease it already has
    #[tokio::test]
    async fn pinning_the_automatically_held_sleeping_phone_takes_no_second_lease() {
        local(async {
            let d = crate::core::tests::test_daemon("pin-sleeping-auto");
            {
                let mut g = d.inner.lock().await;
                g.conn.connected = vec![usb(A, 1)];
                let Claim::Got(l) = try_claim(&d.cfg.devices_dir(), A, d.holder(&g)).unwrap() else { panic!("free") };
                d.took(&mut g, l);
                g.conn.set_device_for_test(Some(Device::from_endpoint(&usb(A, 1))));
                g.persisted.set_wifi(A, true);
                g.conn.missing = Some(crate::devices::Missing {
                    udid: A.into(),
                    link: Link::Wifi,
                    since: std::time::Instant::now(),
                    was_ready: true,
                });
                g.conn.connected.clear();
            }
            // in the grace window: the sleeping phone is still this instance's, its lease kept
            let said = d.select(A, &mut None).await.unwrap();
            assert!(said.contains(A), "{said}");
            {
                let g = d.inner.lock().await;
                assert_eq!(g.persisted.selected_udid.as_deref(), Some(A));
                assert!(g.conn.lease().is_some_and(|l| l.is_for(A)));
            }
            // after it: the daemon detached it, keeping `missing` and its lease; auto still selected
            {
                let mut g = d.inner.lock().await;
                g.persisted.selected_udid = None;
                g.conn.set_device_for_test(None);
            }
            let said = d.select(A, &mut None).await.unwrap();
            assert!(said.contains(A), "{said}");
            let g = d.inner.lock().await;
            assert_eq!(g.persisted.selected_udid.as_deref(), Some(A));
            assert!(g.conn.lease().is_some_and(|l| l.is_for(A)), "the same lease, not a second one");
            drop(g);
            assert!(!free(&d, A));
        })
        .await;
    }

    /// g1.11: the only connected phone is held for a moment by a probe: the round waits for the retry it scheduled
    /// instead of cancelling it and reporting the phone offline until the next tick
    #[tokio::test]
    async fn a_probe_held_only_phone_keeps_its_retry_and_wakes_before_the_next_tick() {
        local(async {
            let d = crate::core::tests::test_daemon("probe-held-only-phone");
            let mut g = d.inner.lock().await;
            g.conn.connected = vec![usb(A, 1)];
            let notified = d.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let Claim::Got(probe) = try_claim(&d.cfg.devices_dir(), A, Holder::probe("probe")).unwrap() else {
                panic!("free")
            };
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Held));
            drop(g);
            drop(probe);
            tokio::time::timeout(std::time::Duration::from_secs(2), notified)
                .await
                .expect("the retry must wake supervision well before the next tick");
            assert!(!free(&d, A), "the retry took the lease");
            let mut g = d.inner.lock().await;
            assert!(matches!(d.round_target(&mut g).await, crate::claim::Round::Device(u) if u.udid == A));
        })
        .await;
    }
}
