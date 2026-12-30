//! Realtime viewer screen-annotation hub (`2E`).
//!
//! Broadcasts validated, diagnostics-redacted [`ictl_protocol::AnnotationEvent`] payloads to connected
//! `Request::AnnotationEvents` subscribers in `< 5 ms` (completely decoupled from the viewer's 2 s status poll),
//! while maintaining a bounded snapshot (up to [`MAX_ACTIVE_ANNOTATIONS`] unexpired entries) for newly connected
//! viewers.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ictl_protocol::{AnnotationEvent, AnnotationKind, AnnotationSpec, AnnotationStyle};
use tokio::sync::broadcast;

/// Maximum number of concurrent unexpired annotations retained in the hub snapshot for late-joining viewers.
pub const MAX_ACTIVE_ANNOTATIONS: usize = 8;
/// Broadcast channel capacity for live annotation subscribers.
const BROADCAST_CAP: usize = 32;

struct ActiveEntry {
    expires_at: Instant,
    event: AnnotationEvent,
}

#[derive(Default)]
struct HubState {
    next_id: u64,
    active: VecDeque<ActiveEntry>,
}

/// Thread-safe daemon hub fanning out visual overlay annotations to connected web viewers.
pub struct AnnotationHub {
    tx: broadcast::Sender<AnnotationEvent>,
    state: Mutex<HubState>,
}

impl Default for AnnotationHub {
    fn default() -> Self {
        Self::new()
    }
}

impl AnnotationHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Self { tx, state: Mutex::new(HubState::default()) }
    }

    /// Redacts `spec.label` via [`ictl_ui::redact::redact_diagnostics`], records the annotation in the bounded active
    /// snapshot (or clears on [`AnnotationKind::Clear`]), and broadcasts it immediately to all live subscribers.
    pub fn publish(&self, udid: &str, style: AnnotationStyle, spec: &AnnotationSpec) -> AnnotationEvent {
        let mut sanitized = spec.clone();
        if let Some(label) = sanitized.label.take() {
            sanitized.label = Some(ictl_ui::redact::redact_diagnostics(&label).0);
        }
        let now = Instant::now();
        let ts_ms = now_unix_ms();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        prune_expired(&mut st.active, now);
        st.next_id = st.next_id.saturating_add(1).max(1);
        let event = AnnotationEvent::from_spec(st.next_id, udid.to_owned(), style, &sanitized, ts_ms);

        if event.kind == AnnotationKind::Clear {
            st.active.retain(|e| !e.event.udid.eq_ignore_ascii_case(udid));
        } else {
            if st.active.len() >= MAX_ACTIVE_ANNOTATIONS {
                st.active.pop_front();
            }
            let expires_at = now + Duration::from_millis(event.ttl_ms);
            st.active.push_back(ActiveEntry { expires_at, event: event.clone() });
        }
        let _ = self.tx.send(event.clone());
        event
    }

    /// Clears active annotations (for `udid`, or all devices when `None`) and emits a `Clear` broadcast event when
    /// anything was cleared or a specific device detached/switched.
    pub fn clear_device(&self, udid: Option<&str>) {
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        prune_expired(&mut st.active, now);
        let had_any = match udid {
            Some(u) => {
                let before = st.active.len();
                st.active.retain(|e| !e.event.udid.eq_ignore_ascii_case(u));
                st.active.len() != before
            }
            None => {
                let had = !st.active.is_empty();
                st.active.clear();
                had
            }
        };
        if had_any || udid.is_some() {
            st.next_id = st.next_id.saturating_add(1).max(1);
            let clear = AnnotationEvent {
                id: st.next_id,
                udid: udid.unwrap_or_default().to_owned(),
                style: AnnotationStyle::Guide,
                kind: AnnotationKind::Clear,
                x: None,
                y: None,
                width: None,
                height: None,
                x2: None,
                y2: None,
                label: None,
                ttl_ms: 0,
                ts_ms: now_unix_ms(),
            };
            let _ = self.tx.send(clear);
        }
    }

    /// Atomically snapshots unexpired active annotations (with remaining TTL adjusted) and subscribes to live events.
    pub fn subscribe(&self) -> (Vec<AnnotationEvent>, broadcast::Receiver<AnnotationEvent>) {
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        prune_expired(&mut st.active, now);
        let rx = self.tx.subscribe();
        let snapshot = st
            .active
            .iter()
            .filter_map(|entry| {
                let rem_ms = entry.expires_at.checked_duration_since(now)?.as_millis() as u64;
                if rem_ms < 50 {
                    return None;
                }
                let mut ev = entry.event.clone();
                ev.ttl_ms = rem_ms;
                Some(ev)
            })
            .collect();
        (snapshot, rx)
    }
}

fn prune_expired(active: &mut VecDeque<ActiveEntry>, now: Instant) {
    active.retain(|entry| entry.expires_at > now);
}

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_box(label: Option<&str>, ttl_ms: Option<u64>) -> AnnotationSpec {
        AnnotationSpec {
            kind: AnnotationKind::Box,
            x: Some(10.0),
            y: Some(20.0),
            width: Some(100.0),
            height: Some(40.0),
            x2: None,
            y2: None,
            label: label.map(str::to_owned),
            ttl_ms,
        }
    }

    #[test]
    fn redacts_otp_and_caps_snapshot_at_eight_and_clears() {
        let hub = AnnotationHub::new();
        let (_, mut rx) = hub.subscribe();
        let t0 = Instant::now();
        let ev = hub.publish("PHONE-1", AnnotationStyle::Guide, &sample_box(Some("输入验证码 482910"), Some(4000)));
        assert!(t0.elapsed() < Duration::from_millis(50));
        assert!(!ev.label.as_deref().unwrap_or_default().contains("482910"), "OTP must be redacted: {:?}", ev.label);
        let recv = rx.try_recv().expect("live subscriber receives immediately");
        assert_eq!(recv.id, ev.id);

        for i in 0..12 {
            hub.publish("PHONE-1", AnnotationStyle::DryRun, &sample_box(Some(&format!("item-{i}")), Some(5000)));
        }
        let (snap, _) = hub.subscribe();
        assert_eq!(snap.len(), MAX_ACTIVE_ANNOTATIONS);
        assert_eq!(snap.first().and_then(|e| e.label.as_deref()), Some("item-4"));
        assert_eq!(snap.last().and_then(|e| e.label.as_deref()), Some("item-11"));

        let clear = AnnotationSpec {
            kind: AnnotationKind::Clear,
            x: None,
            y: None,
            width: None,
            height: None,
            x2: None,
            y2: None,
            label: None,
            ttl_ms: None,
        };
        hub.publish("PHONE-1", AnnotationStyle::Guide, &clear);
        let (snap_after, _) = hub.subscribe();
        assert!(snap_after.is_empty());
    }

    #[tokio::test]
    async fn expired_entries_are_pruned_from_snapshot() {
        let hub = AnnotationHub::new();
        hub.publish("PHONE-1", AnnotationStyle::Guide, &sample_box(Some("short"), Some(500)));
        let (snap1, _) = hub.subscribe();
        assert_eq!(snap1.len(), 1);
        tokio::time::sleep(Duration::from_millis(550)).await;
        let (snap2, _) = hub.subscribe();
        assert!(snap2.is_empty(), "expired annotation must be pruned");
    }
}
