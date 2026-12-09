//! The page's JSON (`GET /api/…`) from the daemon's answers: its snapshot and the facts it reports as data
//! ([`protocol::Data`]), never its text, which is worded for people and agents

use super::*;

/// One daemon request whose answer the page needs as data ([`protocol::Data`], not the text: that is worded for
/// people and agents and may change), scoped to `expect_udid` when provided.
async fn data_of_for(socket: &Path, req: Request, expect_udid: Option<&str>) -> Result<Option<protocol::Data>, String> {
    answer_data_for(
        protocol::call_expecting(socket, &req, Some(Duration::from_secs(60)), expect_udid).await,
        expect_udid.unwrap_or_default(),
    )
}

/// [`data_of_for`] on the background lane ([`protocol::BACKGROUND`]): returns [`protocol::Data::Busy`] instead of
/// blocking an incoming user or agent action.
async fn polled_for(
    socket: &Path,
    req: Request,
    timeout: Duration,
    expect_udid: Option<&str>,
) -> Result<Option<protocol::Data>, String> {
    answer_data_for(
        protocol::call_background_expecting(socket, &req, Some(timeout), expect_udid).await,
        expect_udid.unwrap_or_default(),
    )
}

fn answer_data_for(r: std::io::Result<Response>, expected_udid: &str) -> Result<Option<protocol::Data>, String> {
    match r {
        Ok(Response::Text { data, device, .. }) => {
            if !expected_udid.is_empty()
                && let Some(d) = device.as_deref()
                && !d.udid.eq_ignore_ascii_case(expected_udid)
            {
                return Err(device_changed_error(expected_udid, &d.udid));
            }
            Ok(data)
        }
        Ok(Response::Error { message, .. }) => Err(message),
        Ok(Response::Image { caption, .. }) => Err(caption),
        Err(e) => Err(e.to_string()),
    }
}

fn device_changed_error(expected: &str, actual: &str) -> String {
    ictl_l10n::trf!(
        "正在控制的设备已切换（期望 {expected}，当前 {}）",
        "The controlled device changed (expected {expected}, now {})",
        if actual.is_empty() { ictl_l10n::tr!("没有设备", "no device") } else { actual }
    )
}

/// Maximum time direct HTTP `/api/daemon` waits for the signing-account check before falling back to `false`.
const SIGNED_IN_TIMEOUT: Duration = Duration::from_secs(2);

/// Screen size in points (portrait) for turning a click on the picture into a tap, and the device the viewer follows.
/// It follows the device the daemon controls: switched on this page, on another page, with `iphone-control select`,
/// or automatically after an unplug. The page notices `udid` changing and moves its picture and panels over; until
/// then its actions carry the old UDID and are refused, never sent to a phone the user isn't looking at
pub(super) async fn info(ctx: &Ctx) -> Result<Value, String> {
    let s = crate::daemon_snapshot(&ctx.socket).await.map_err(|e| e.to_string())?;
    Ok(info_from_snapshot(ctx, &s))
}

pub(super) fn info_from_snapshot(ctx: &Ctx, s: &ictl_protocol::DaemonSnapshot) -> Value {
    let udid = s.device.as_ref().map(|d| d.udid.as_str()).unwrap_or_default();
    *ctx.udid.lock().unwrap_or_else(|p| p.into_inner()) = udid.to_owned();
    let screen = screen_of(&s.persisted, udid);
    let live_touch = s.device.as_ref().is_some_and(|d| d.major_version() >= 27);
    json!({
        "display": s.display,
        "width": screen.map(|s| s.width),
        "height": screen.map(|s| s.height),
        "udid": udid,
        "link": s.link,
        "endpoint_id": s.endpoint_id,
        "handoff": s.handoff,
        "connection_issue": s.connection_issue,
        "links": s.links.get(udid),
        // the picture's pointer drives a finger over CoreDevice HID (iOS 27 and later); older phones get whole gestures
        "live_touch": live_touch,
        "device": s.device.as_ref().map(|d| &d.name),
        "model": s.device.as_ref().map(|d| &d.product_type),
        "model_name": s.device.as_ref().and_then(|d| d.model_name()),
        "family": s.device.as_ref().map_or("unknown", |d| d.family()),
        "state": state_of(&s.state).0,
        "state_reason": s.state_reason,
        // the picture as H.264 (`/video`) and with which encoder; null: MJPEG only
        "video": ctx.video().as_ref().and_then(|e| e.label()),
        // the phone's own screen video can be tried (`/video?src=device`): iOS 27 and later, not turned off
        "device_video": ctx.device_video_allowed && live_touch,
    })
}

pub(super) fn state_of(s: &DeviceState) -> (&'static str, Option<String>) {
    match s {
        DeviceState::Absent => ("Absent", None),
        DeviceState::NeedsTrust => ("NeedsTrust", None),
        DeviceState::DeveloperModeOff => ("DeveloperModeOff", None),
        DeviceState::NeedsUnlock => ("NeedsUnlock", None),
        DeviceState::NeedsSigning => ("NeedsSigning", None),
        DeviceState::WdaStarting { last_error } => ("WdaStarting", last_error.clone()),
        DeviceState::NeedsAutomationPin => ("NeedsAutomationPin", None),
        DeviceState::Preparing { last_error } => ("Preparing", last_error.clone()),
        DeviceState::Ready => ("Ready", None),
        DeviceState::ClaimedElsewhere { .. } => ("ClaimedElsewhere", None),
        DeviceState::NeedsSelection => ("NeedsSelection", None),
        DeviceState::Unknown => ("Unknown", None),
    }
}

pub(super) fn device_json(d: &ictl_protocol::DeviceInfo) -> Value {
    json!({
        "udid": d.udid, "name": d.name, "model": d.product_type, "ios": d.product_version,
        "model_name": d.model_name(), "family": d.family(),
    })
}

fn elsewhere_json(e: &ictl_protocol::Elsewhere) -> Value {
    let (kind, instance) = match e {
        ictl_protocol::Elsewhere::Controlled(n) => ("controlled", n.as_str()),
        ictl_protocol::Elsewhere::Registered(n) => ("registered", n.as_str()),
    };
    json!({ "kind": kind, "instance": instance, "label": e.describe() })
}

/// `{ state, last_error?, claimed_by?, device: { name, model, model_name, family, ios, udid }, auto_unlock, devices, fixed, auto, no_auto, no_switch }`:
/// with [`devices`]'s list too (the same snapshot), so the device panel asks one request less each round
pub(super) async fn daemon(ctx: &Ctx) -> Result<Value, String> {
    let s = crate::daemon_snapshot(&ctx.socket).await.map_err(|e| e.to_string())?;
    let signed_in = check_signed_in(ctx, SIGNED_IN_TIMEOUT).await.unwrap_or(false);
    Ok(daemon_from_snapshot_sync(&s, signed_in))
}

/// Checks whether a signing account is configured within `timeout`, returning `None` if the check times out.
pub(super) async fn check_signed_in(ctx: &Ctx, timeout: Duration) -> Option<bool> {
    tokio::time::timeout(timeout, (ctx.signed_in)(&ctx.data_dir)).await.ok()
}

pub(super) fn daemon_from_snapshot_sync(s: &ictl_protocol::DaemonSnapshot, signed_in: bool) -> Value {
    let (state, last_error) = state_of(&s.state);
    let claimed_by = match &s.state {
        DeviceState::ClaimedElsewhere { by } => Some(by.as_str()),
        _ => None,
    };
    let mut v = json!({
        "state": state,
        "state_reason": s.state_reason,
        "state_text": s.state_describe(),
        "link": s.link,
        "handoff": s.handoff,
        "connection_issue": s.connection_issue,
        "last_error": last_error,
        "claimed_by": claimed_by,
        "device": s.device.as_ref().map(device_json),
        "auto_unlock": s.auto_unlock && !s.unlock_disabled,
        // the page offers to sign and install WDA (NeedsSigning) only with an Apple ID to sign with
        "signed_in": signed_in,
        // whose viewer this is (`instance add` checks it reaches its own daemon)
        "instance": s.instance.as_ref().map(|i| json!({ "name": i.name, "id": i.id })),
    });
    let list = devices_of(s);
    for k in ["devices", "fixed", "auto", "no_auto", "no_switch"] {
        v[k] = list[k].clone();
    }
    v
}

/// `{ devices: [{ udid, name, model, model_name, family, ios, controlled, elsewhere? }], fixed, auto, no_auto, no_switch }`
pub(super) async fn devices(ctx: &Ctx) -> Result<Value, String> {
    let s = crate::daemon_snapshot(&ctx.socket).await.map_err(|e| e.to_string())?;
    Ok(devices_of(&s))
}

fn devices_of(s: &ictl_protocol::DaemonSnapshot) -> Value {
    let cur = s.device.as_ref().map(|d| d.udid.to_ascii_lowercase());
    let list: Vec<Value> = s
        .devices
        .iter()
        .map(|d| {
            let mut v = device_json(d);
            v["links"] = json!(s.links.get(&d.udid).map(Vec::as_slice).unwrap_or_default());
            v["controlled"] = (cur.as_deref() == Some(d.udid.to_ascii_lowercase().as_str())).into();
            if let Some((_, e)) = s.elsewhere.iter().find(|(u, _)| u.eq_ignore_ascii_case(&d.udid)) {
                v["elsewhere"] = elsewhere_json(e);
            }
            v
        })
        .collect();
    json!({
        "devices": list,
        "fixed": s.pinned_by_env,
        "auto": s.pinned.is_none(),
        "no_auto": s.no_auto,
        "no_switch": s.no_switch,
    })
}

/// Determines the single device UDID for a multi-RPC HTTP read: uses `X-Ictl-Device` when provided by the page,
/// otherwise resolves the currently controlled device from the daemon snapshot first.
async fn resolve_target_udid(ctx: &Ctx, expected_udid: Option<&str>) -> Result<Option<String>, String> {
    if let Some(want) = expected_udid.filter(|u| !u.is_empty()) {
        return Ok(Some(want.to_owned()));
    }
    let snap = crate::daemon_snapshot(&ctx.socket).await.map_err(|e| e.to_string())?;
    Ok(snap.device.map(|d| d.udid))
}

/// `{ wda_ready, locked, foreground, foreground_id, width, height, route }`
pub(super) async fn status(ctx: &Arc<Ctx>, expected_udid: Option<&str>) -> Result<Value, String> {
    // Determine target device first so `Request::Status` is bound to the exact same UDID used for `route` and `app_name`.
    let snap = crate::daemon_snapshot(&ctx.socket).await.map_err(|e| e.to_string())?;
    let dev = snap.device.as_ref();
    let udid = dev.map(|d| d.udid.as_str()).unwrap_or_default();
    if let Some(want) = expected_udid.filter(|u| !u.is_empty())
        && !udid.eq_ignore_ascii_case(want)
    {
        return Err(device_changed_error(want, udid));
    }
    let Some(dev) = dev else {
        return Ok(status_json(&protocol::StatusData::default(), false));
    };
    let hid = dev.major_version() >= 27;
    sample_status(ctx, &dev.udid, hid, Duration::from_secs(60)).await
}

/// Bounded background `/api/status` probe scoped to `(udid, hid)`, verifying both request (`expect_udid`) and response
/// device identity so a mid-flight device switch never mixes one device's status with another device's route/apps.
pub(super) async fn sample_status(ctx: &Arc<Ctx>, udid: &str, hid: bool, timeout: Duration) -> Result<Value, String> {
    if udid.is_empty() {
        return Ok(status_json(&protocol::StatusData::default(), false));
    }
    let status = match polled_for(&ctx.socket, Request::Status, timeout, Some(udid)).await? {
        Some(protocol::Data::Status(s)) => s,
        // the phone was busy with an action: the page keeps what it showed and asks again
        Some(protocol::Data::Busy) => return Ok(json!({"busy": true})),
        _ => protocol::StatusData::default(),
    };
    let mut v = status_json(&status, hid);
    if let Some(id) = v["foreground_id"].as_str().map(str::to_owned) {
        v["foreground"] = app_name(ctx, udid, &id).into();
    }
    Ok(v)
}

/// Fetches `Request::Status` once on the background lane and renders both Chinese and English payloads (which differ
/// only when `foreground_id` is SpringBoard, i.e. "主屏幕" vs "Home Screen"). Returns `Ok(None)` when the phone was
/// busy with another action.
pub(super) async fn sample_status_localized(
    ctx: &Arc<Ctx>,
    udid: &str,
    hid: bool,
    timeout: Duration,
) -> Result<Option<(Value, Value)>, String> {
    if udid.is_empty() {
        let v = status_json(&protocol::StatusData::default(), false);
        return Ok(Some((v.clone(), v)));
    }
    let status = match polled_for(&ctx.socket, Request::Status, timeout, Some(udid)).await? {
        Some(protocol::Data::Status(s)) => s,
        Some(protocol::Data::Busy) => return Ok(None),
        _ => protocol::StatusData::default(),
    };
    let mut zh = status_json(&status, hid);
    let mut en = zh.clone();
    if let Some(id) = zh["foreground_id"].as_str().map(str::to_owned) {
        if id == SPRINGBOARD {
            zh["foreground"] = ictl_l10n::with_lang(ictl_l10n::Lang::Zh, || app_name(ctx, udid, &id)).into();
            en["foreground"] = ictl_l10n::with_lang(ictl_l10n::Lang::En, || app_name(ctx, udid, &id)).into();
        } else {
            let name = app_name(ctx, udid, &id);
            zh["foreground"] = name.clone().into();
            en["foreground"] = name.into();
        }
    }
    Ok(Some((zh, en)))
}

pub(super) fn status_json(s: &protocol::StatusData, hid: bool) -> Value {
    json!({
        "wda_ready": s.wda_ready,
        "locked": s.locked,
        "possibly_locked": s.possibly_locked,
        "foreground_id": s.foreground,
        "foreground": s.foreground,
        "width": s.width,
        "height": s.height,
        // without WDA, screenshots, taps and keys go over CoreDevice HID (iOS 27 and later); otherwise nothing works
        // driven natively (iOS 27 and later): no WDA at all, by design
        "route": if s.native { "native" } else if s.wda_ready { "wda" } else if hid { "hid" } else { "none" },
    })
}

/// App names by bundle ID, scoped to the current device UDID, and the IDs the app lists didn't have when last read
#[derive(Default)]
pub(super) struct AppNames {
    udid: String,
    pub(super) known: HashMap<String, String>,
    pub(super) missed: HashMap<String, std::time::Instant>,
    pub(super) refreshing: bool,
}

/// An ID not in the app lists is looked for again only this much later: a process that isn't an installed app (some
/// of the system's) is in front for a while, and each status poll would read both lists again meanwhile
const MISSED_FOR: std::time::Duration = std::time::Duration::from_secs(60);
/// Upper bound on cached bundle-id -> display-name entries per device.
const MAX_KNOWN_APPS: usize = 2000;

impl AppNames {
    /// Whether the lists should be read for `bundle`
    fn wants_lists(&self, bundle: &str, now: std::time::Instant) -> bool {
        !self.known.contains_key(bundle)
            && self.missed.get(bundle).is_none_or(|at| now.saturating_duration_since(*at) >= MISSED_FOR)
    }

    fn reset_if_device_changed(&mut self, udid: &str) {
        if !udid.is_empty() && !self.udid.eq_ignore_ascii_case(udid) {
            self.udid = udid.to_owned();
            self.known.clear();
            self.missed.clear();
        }
    }
}

struct AppNamesRefreshGuard(Arc<Ctx>);
impl Drop for AppNamesRefreshGuard {
    fn drop(&mut self) {
        self.0.names.lock().unwrap_or_else(|p| p.into_inner()).refreshing = false;
    }
}

/// Returns the cached display name immediately (or `bundle` on cache miss) without blocking SSE/status polling,
/// triggering at most one background `ListApps` refresh when needed.
pub(super) fn app_name(ctx: &Arc<Ctx>, udid: &str, bundle: &str) -> String {
    if bundle == SPRINGBOARD {
        return ictl_l10n::tr!("主屏幕", "Home Screen").into();
    }
    let now = std::time::Instant::now();
    let should_spawn = {
        let mut names = ctx.names.lock().unwrap_or_else(|p| p.into_inner());
        names.reset_if_device_changed(udid);
        if let Some(name) = names.known.get(bundle) {
            return name.clone();
        }
        if names.wants_lists(bundle, now) && !names.refreshing {
            names.refreshing = true;
            true
        } else {
            false
        }
    };
    if should_spawn {
        let ctx = ctx.clone();
        let target_udid = udid.to_owned();
        let target_bundle = bundle.to_owned();
        let lang = ictl_l10n::lang();
        tokio::spawn(ictl_l10n::scope(lang, async move {
            let _guard = AppNamesRefreshGuard(ctx.clone());
            let mut fetched = Vec::new();
            let mut both = true;
            for system in [false, true] {
                let expect = (!target_udid.is_empty()).then_some(target_udid.as_str());
                match list_apps_background(&ctx, system, expect).await {
                    Ok(Some(list)) => fetched.extend(list),
                    // Busy (yielded to a foreground user/agent action) or error: leave uncached to retry next round.
                    Ok(None) => {
                        both = false;
                        break;
                    }
                    Err(_) => both = false,
                }
            }
            let mut names = ctx.names.lock().unwrap_or_else(|p| p.into_inner());
            if !target_udid.is_empty() && !names.udid.eq_ignore_ascii_case(&target_udid) {
                return;
            }
            if names.known.len() + fetched.len() > MAX_KNOWN_APPS {
                names.known.clear();
            }
            for (name, bid) in fetched {
                if names.known.len() >= MAX_KNOWN_APPS {
                    break;
                }
                names.known.insert(bid, name);
            }
            if both && !names.known.contains_key(&target_bundle) {
                if names.missed.len() > 200 {
                    names.missed.clear();
                }
                names.missed.insert(target_bundle, std::time::Instant::now());
            }
        }));
    }
    bundle.to_owned()
}

async fn list_apps_for(ctx: &Ctx, system: bool, expect_udid: Option<&str>) -> Result<Vec<(String, String)>, String> {
    let req = Request::ListApps { include_system: system };
    let data = data_of_for(&ctx.socket, req, expect_udid).await?;
    Ok(match data {
        Some(protocol::Data::Apps { apps }) => apps.into_iter().map(|a| (a.name, a.bundle_id)).collect(),
        _ => Vec::new(),
    })
}

/// Background-lane `ListApps` used for foreground app display-name hydration: returns `Ok(None)` when the daemon
/// yielded to an incoming user/agent action (`Data::Busy`) so the caller retries later without blocking actions.
async fn list_apps_background(
    ctx: &Ctx,
    system: bool,
    expect_udid: Option<&str>,
) -> Result<Option<Vec<(String, String)>>, String> {
    let req = Request::ListApps { include_system: system };
    let data = polled_for(&ctx.socket, req, Duration::from_secs(60), expect_udid).await?;
    Ok(match data {
        Some(protocol::Data::Busy) => None,
        Some(protocol::Data::Apps { apps }) => Some(apps.into_iter().map(|a| (a.name, a.bundle_id)).collect()),
        _ => Some(Vec::new()),
    })
}

/// `{ apps: [{ name, bundle_id }] }`: the user's apps, and with `system` the system's too, bound to one device across
/// both sub-queries so a switch never concatenates two devices' app lists.
pub(super) async fn apps(ctx: &Ctx, system: bool, expected_udid: Option<&str>) -> Result<Value, String> {
    let Some(udid) = resolve_target_udid(ctx, expected_udid).await? else {
        return Err(ictl_l10n::tr!("手机未连接", "Phone not connected").into());
    };
    let mut all = list_apps_for(ctx, false, Some(&udid)).await?;
    if system {
        all.extend(list_apps_for(ctx, true, Some(&udid)).await?);
    }
    let mut seen = std::collections::HashSet::new();
    all.retain(|(_, b)| seen.insert(b.clone()));
    Ok(json!({"apps": all.iter().map(|(n, b)| json!({"name": n, "bundle_id": b})).collect::<Vec<_>>()}))
}

/// `{ elements: [{ type, label, x, y, width, height }] }`, `x`/`y` the top-left corner in points
/// `keep_locked`: a read-only visitor, for whom a locked phone isn't unlocked
pub(super) async fn elements(
    ctx: &Ctx,
    filter: &str,
    keep_locked: bool,
    expected_udid: Option<&str>,
) -> Result<Value, String> {
    let req = Request::ListElements { filter: filter.to_owned(), limit: ELEMENT_LIMIT, max_age_ms: 0, keep_locked };
    let expect = expected_udid.filter(|u| !u.is_empty());
    Ok(serde_json::to_value(element_list(data_of_for(&ctx.socket, req, expect).await?)).expect("element list is JSON"))
}

fn is_device_changed_error(message: &str) -> bool {
    message.contains("正在控制的设备变了")
        || message.contains("The controlled device changed")
        || message.contains("正在切换设备")
        || message.contains("Switching devices")
}

/// A system alert on the phone (a permission prompt and the like): `{ alert: null }` or
/// `{ alert: { text, frame?: { x, y, width, height }, buttons: [{ label, x, y, width }] } }` in points: the alert's
/// box (top left), each button's center and width. The page draws it where the real one is. The phone's own video
/// (iOS 27, D16) can leave such an alert out: a location prompt showed there only as the dimmed screen behind it,
/// while WDA's screenshot had it. The page asks while it shows that video and puts the alert next to the picture.
/// `AlertCheck` is two quick WDA calls (the foreground app; the alert's text only when SpringBoard is in front); the
/// element tree is only read when there is an alert, always via the read-only (`keep_locked: true`) background lane so
/// it never unlocks the phone or blocks foreground actions. Both sub-queries target the same device UDID so a mid-flight
/// switch discards the stale alert instead of combining one device's text with another device's buttons, while a
/// same-device tree-read failure or foreground preemption (`Data::Busy`) preserves the already-fetched alert text with
/// cleared buttons so the page still surfaces the prompt and retries buttons on the next tick.
pub(super) async fn alert(ctx: &Ctx, expected_udid: Option<&str>) -> Result<Value, String> {
    let Some(udid) = resolve_target_udid(ctx, expected_udid).await? else {
        return Ok(json!({"alert": null}));
    };
    let text = match polled_for(&ctx.socket, Request::AlertCheck, Duration::from_secs(60), Some(&udid)).await? {
        Some(protocol::Data::Alert { text: Some(text) }) => text,
        Some(protocol::Data::Busy) => return Ok(json!({"busy": true})),
        _ => return Ok(json!({"alert": null})),
    };
    let req = Request::ListElements { filter: String::new(), limit: ELEMENT_LIMIT, max_age_ms: 0, keep_locked: true };
    let text_only = |t: String| json!({"alert": {"text": t, "frame": Value::Null, "buttons": []}});
    match protocol::call_background_expecting(&ctx.socket, &req, Some(Duration::from_secs(60)), Some(&udid)).await {
        Ok(Response::Text { data, device, .. }) => {
            if let Some(d) = device.as_deref()
                && !d.udid.eq_ignore_ascii_case(&udid)
            {
                return Err(device_changed_error(&udid, &d.udid));
            }
            match data {
                Some(protocol::Data::Busy) => Ok(text_only(text)),
                other => {
                    let els = element_list(other);
                    let (frame, buttons) = alert_parts(&els.elements);
                    Ok(json!({"alert": {"text": text, "frame": frame, "buttons": buttons}}))
                }
            }
        }
        Ok(Response::Error { message, failure, .. }) => {
            if failure.is_some_and(|f| f.stage == protocol::FailureStage::Preflight)
                || is_device_changed_error(&message)
            {
                return Err(message);
            }
            match protocol::snapshot(&ctx.socket, Some(Duration::from_secs(5))).await {
                Ok(Ok(snap)) => {
                    let actual = snap.device.as_ref().map(|d| d.udid.as_str()).unwrap_or_default();
                    if !actual.eq_ignore_ascii_case(&udid) {
                        return Err(device_changed_error(&udid, actual));
                    }
                    Ok(text_only(text))
                }
                Ok(Err(_)) => Ok(text_only(text)),
                Err(e) => Err(e.to_string()),
            }
        }
        Ok(Response::Image { caption, .. }) => Err(caption),
        Err(e) => Err(e.to_string()),
    }
}

/// The elements in a [`protocol::Data::Elements`] as the page's JSON: `{ type, label, x, y, width, height }`
#[derive(Default, serde::Serialize)]
pub(super) struct ElementList {
    pub(super) elements: Vec<Value>,
    matched_count: Option<usize>,
    truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    incomplete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    incomplete_reason: Option<String>,
}

pub(super) fn element_list(data: Option<protocol::Data>) -> ElementList {
    match data {
        Some(protocol::Data::Elements { elements, matched_count, truncated, incomplete, incomplete_reason }) => {
            ElementList {
                elements: elements.into_iter().map(|e| json!(e)).collect(),
                matched_count,
                truncated,
                incomplete,
                incomplete_reason,
            }
        }
        _ => ElementList::default(),
    }
}

/// The tree's alert box, and the buttons on it (whose center lies inside it) as `{ label, x, y, width }`
pub(super) fn alert_parts(els: &[Value]) -> (Value, Vec<Value>) {
    let f = |e: &Value, k: &str| e[k].as_f64().unwrap_or(0.0);
    let Some(a) = els.iter().find(|e| e["type"] == "Alert") else { return (Value::Null, Vec::new()) };
    let frame = json!({"x": f(a, "x"), "y": f(a, "y"), "width": f(a, "width"), "height": f(a, "height")});
    let inside = |x: f64, y: f64| {
        x >= f(a, "x") && x <= f(a, "x") + f(a, "width") && y >= f(a, "y") && y <= f(a, "y") + f(a, "height")
    };
    let buttons = els
        .iter()
        .filter(|e| e["type"] == "Button")
        .map(|e| (e, f(e, "x") + f(e, "width") / 2.0, f(e, "y") + f(e, "height") / 2.0))
        .filter(|&(_, x, y)| inside(x, y))
        .map(|(e, x, y)| json!({"label": e["label"], "x": x, "y": y, "width": f(e, "width")}))
        .collect();
    (frame, buttons)
}

/// The recorded screen size, only if it belongs to `udid` (a size recorded by an older version, without
/// a device, is used as is, like the daemon does)
pub(super) fn screen_of(p: &ictl_protocol::PersistedView, udid: &str) -> Option<ictl_protocol::ScreenSize> {
    p.screen_for(Some(udid)).map(|s| s.portrait())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ID the app lists didn't have is looked for again only after a minute; a known one never
    #[test]
    fn an_unknown_app_is_looked_for_again_only_after_a_while() {
        let t0 = std::time::Instant::now();
        let mut names = AppNames::default();
        assert!(names.wants_lists("com.example.gone", t0));
        names.missed.insert("com.example.gone".into(), t0);
        assert!(!names.wants_lists("com.example.gone", t0 + std::time::Duration::from_secs(30)));
        assert!(names.wants_lists("com.example.gone", t0 + MISSED_FOR));
        names.known.insert("com.apple.Preferences".into(), "设置".into());
        assert!(!names.wants_lists("com.apple.Preferences", t0));
        // Switching to a different device clears cached names and missed entries.
        names.reset_if_device_changed("UDID-1");
        names.known.insert("com.example.a".into(), "App A".into());
        names.reset_if_device_changed("udid-1");
        assert!(names.known.contains_key("com.example.a"), "case-insensitive same UDID preserves cache");
        names.reset_if_device_changed("UDID-2");
        assert!(names.known.is_empty() && names.missed.is_empty());
    }

    #[test]
    fn devices_of_exposes_multi_instance_ownership_and_restrictions() {
        let mut snap = ictl_protocol::DaemonSnapshot::default();
        snap.devices.push(ictl_protocol::DeviceInfo {
            udid: "AAA".into(),
            name: "iPhone A".into(),
            product_type: "iPhone16,2".into(),
            product_version: "27.0".into(),
        });
        snap.devices.push(ictl_protocol::DeviceInfo {
            udid: "BBB".into(),
            name: "iPad B".into(),
            product_type: "iPad11,1".into(),
            product_version: "26.4".into(),
        });
        snap.device = Some(snap.devices[0].clone());
        snap.elsewhere.insert("bbb".into(), ictl_protocol::Elsewhere::Controlled("work".into()));
        snap.no_auto = true;
        snap.no_switch = false;

        let out = devices_of(&snap);
        assert_eq!(out["no_auto"], true);
        assert_eq!(out["no_switch"], false);
        assert!(out["devices"][0].get("elsewhere").is_none());
        assert_eq!(out["devices"][1]["elsewhere"]["kind"], "controlled");
        assert_eq!(out["devices"][1]["elsewhere"]["instance"], "work");
        assert!(out["devices"][1]["elsewhere"]["label"].as_str().unwrap().contains("work"));
    }
}
