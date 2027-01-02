//! Strongly-typed flat IPC request envelope shared by client encoders (`client`) and daemon parsing (`ictl-daemon`).
//!
//! Wire format invariants for legacy operations remain byte-for-byte compatible.
//! Scoped selectors use a new `scoped` operation with an inner request and optional endpoint.
//! This lets older daemons reject the whole action before interpreting the target.
//! - All 9 call-level metadata keys sit flat at the top-level JSON object alongside `"op"` (and either the `Request`
//!   fields or the `on_endpoint` wrapper's `"endpoint"` + `"request"`).
//! - Default metadata values (`false` booleans and `None` options) are omitted from the wire.
//! - Keys at every JSON object level are emitted in `serde_json::Map` (`BTreeMap`) lexicographical order via
//!   [`serde_json::to_value`], matching the historical `to_value` + `insert` encoder byte-for-byte.
//! - Older clients that omit `"lang"` (or send an unrecognized language tag such as `"klingon"`) decode `lang` as
//!   `None` and resolve to [`ictl_l10n::Lang::Zh`] via [`RequestMeta::resolved_lang`].

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{ControlMode, MODE_GUARDED, ON_ENDPOINT, Request, SCREEN_GUARDED, TAP_METHOD_GUARDED};

// An older daemon understands TapElement but would silently discard new selector fields.
// An unknown operation is refused even if the daemon is replaced between batch steps.
const SCOPED: &str = "scoped";

/// Mutually exclusive scheduling hint carried on single-shot control calls (`"background"` or `"watched"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestFlag {
    /// A repeatable poll that gives way to user/agent actions (`"background": true`).
    Background,
    /// Someone is watching the live screen, so pre-action visual checks can be skipped (`"watched": true`).
    Watched,
}

mod wire_lang {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(lang: &Option<ictl_l10n::Lang>, serializer: S) -> Result<S::Ok, S::Error> {
        match lang {
            Some(l) => serializer.serialize_str(l.code()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<ictl_l10n::Lang>, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        // Unknown language strings (e.g. from future clients or `"klingon"`) fall back to `None` -> `Lang::Zh`.
        Ok(raw.as_deref().and_then(ictl_l10n::parse))
    }
}

/// Flat call-level metadata carried alongside a [`Request`] on the daemon control socket.
///
/// Field names are the exact wire keys (`cancel_on_close`, `expect_udid`, `expect_view`, `expect_app`, `lang`,
/// `task`, `task_step`, `background`, `watched`, `low_bandwidth`) and serve as the single source of truth for both
/// client encoding and daemon decoding.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestMeta {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel_on_close: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_udid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_view: Option<String>,
    /// Expected foreground app bundle ID verified under the daemon's device lock right before dispatching
    /// (`iphone_batch` with `stop_on_app_change=true`). Omitted from wire when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_app: Option<String>,
    /// Expected daemon `screen_gen` verified under the device lock right before dispatching.
    /// Encoded inside the `screen_guarded` wire envelope so older daemons reject it rather than silently ignoring it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_screen_gen: Option<u64>,
    /// Caller-requested progressive safety [`ControlMode`] (`dry_run` / `guide` / `read_only`).
    /// Encoded inside the highest-priority `mode_guarded` wire envelope so older daemons fail closed at parse time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_mode: Option<ControlMode>,
    /// Wire language (`"zh"` / `"en"`). Kept as `Option<Lang>` so clients always write `Some(ictl_l10n::lang())`
    /// while older clients omitting `"lang"` (or sending an unrecognized language string) decode to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "wire_lang")]
    pub lang: Option<ictl_l10n::Lang>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_step: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watched: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub low_bandwidth: bool,
}

impl RequestMeta {
    /// Effective response language for this request: older clients omitting `"lang"` (or sending an unrecognized tag)
    /// expect Chinese.
    pub fn resolved_lang(&self) -> ictl_l10n::Lang {
        self.lang.unwrap_or(ictl_l10n::Lang::Zh)
    }

    /// Applies an optional scheduling hint (`background` / `watched`).
    pub fn with_flag(mut self, flag: Option<RequestFlag>) -> Self {
        match flag {
            Some(RequestFlag::Background) => self.background = true,
            Some(RequestFlag::Watched) => self.watched = true,
            None => {}
        }
        self
    }
}

/// Strongly-typed flat IPC request envelope: either a direct [`Request`] or an `on_endpoint`-guarded [`Request`],
/// flattened together with [`RequestMeta`].
#[derive(Debug, Clone, PartialEq)]
pub struct RequestEnvelope {
    pub request: Request,
    pub endpoint: Option<String>,
    pub meta: RequestMeta,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WireGuardedRef<'a> {
    OnEndpoint {
        endpoint: &'a str,
        request: &'a Request,
    },
    Scoped {
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<&'a str>,
        request: &'a Request,
    },
    ScreenGuarded {
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<&'a str>,
        screen_gen: u64,
        request: &'a Request,
    },
    TapMethod {
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        screen_gen: Option<u64>,
        request: &'a Request,
    },
    ModeGuarded {
        mode: ControlMode,
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        screen_gen: Option<u64>,
        request: &'a Request,
    },
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WireGuardedOwned {
    OnEndpoint {
        endpoint: String,
        request: Request,
    },
    Scoped {
        endpoint: Option<String>,
        request: Request,
    },
    ScreenGuarded {
        endpoint: Option<String>,
        screen_gen: u64,
        request: Request,
    },
    TapMethod {
        endpoint: Option<String>,
        #[serde(default)]
        screen_gen: Option<u64>,
        request: Request,
    },
    ModeGuarded {
        mode: ControlMode,
        endpoint: Option<String>,
        #[serde(default)]
        screen_gen: Option<u64>,
        request: Request,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireBodyRef<'a> {
    Guarded(WireGuardedRef<'a>),
    Direct(&'a Request),
}

#[derive(Serialize)]
struct RawWireRef<'a> {
    #[serde(flatten)]
    body: WireBodyRef<'a>,
    #[serde(flatten)]
    meta: &'a RequestMeta,
}

/// Deserialization split: `meta` MUST be declared before `body`.
///
/// In serde's `FlatMapDeserializer`, `deserialize_struct` (`RequestMeta`) removes matched keys via `iter_mut()`,
/// whereas `deserialize_map` (`serde_json::Map`) reads remaining entries via immutable `iter()`. Declaring `meta`
/// first guarantees all 9 metadata keys are stripped before `body` is built (matching the historical `o.remove(...)`
/// separation); swapping the two fields leaks all 9 metadata keys into `body`.
#[derive(Deserialize)]
struct RawEnvelope {
    #[serde(flatten)]
    meta: RequestMeta,
    #[serde(flatten)]
    body: serde_json::Map<String, serde_json::Value>,
}

impl RequestEnvelope {
    /// Creates an envelope for a direct (non-`on_endpoint`) [`Request`].
    pub fn new(request: Request, meta: RequestMeta) -> Self {
        Self { request, endpoint: None, meta }
    }

    /// Creates an envelope for a [`Request`] optionally guarded by an attachment `endpoint`.
    pub fn on_endpoint(request: Request, endpoint: Option<String>, meta: RequestMeta) -> Self {
        Self { request, endpoint, meta }
    }

    /// Encodes a borrowed request, optional endpoint guard, and metadata into a canonical `BTreeMap`-ordered
    /// [`serde_json::Value`], preserving exact wire key order compatibility with legacy encoders.
    pub fn encode_value(
        request: &Request,
        endpoint: Option<&str>,
        meta: &RequestMeta,
    ) -> serde_json::Result<serde_json::Value> {
        // Highest encoding priority (`2E`): non-Drive `control_mode` (or non-Drive `TaskOpen.mode`) ALWAYS wraps in
        // `op = "mode_guarded"` above `TapMethod` / `ScreenGuarded` / `Scoped` / `OnEndpoint` so older daemons fail
        // closed at parse time instead of executing in `Drive` mode.
        let guarded_mode = meta.control_mode.filter(|m| !m.is_drive()).or_else(|| match request {
            Request::TaskOpen { mode, .. } if !mode.is_drive() => Some(*mode),
            _ => None,
        });
        if let Some(mode) = guarded_mode {
            let screen_gen = meta.expect_screen_gen;
            let mut stripped = meta.clone();
            stripped.control_mode = None;
            stripped.expect_screen_gen = None;
            let body = WireBodyRef::Guarded(WireGuardedRef::ModeGuarded { mode, endpoint, screen_gen, request });
            return serde_json::to_value(RawWireRef { body, meta: &stripped });
        }
        if request.uses_explicit_tap_method() {
            let screen_gen = meta.expect_screen_gen;
            let mut stripped = meta.clone();
            stripped.expect_screen_gen = None;
            let body = WireBodyRef::Guarded(WireGuardedRef::TapMethod { endpoint, screen_gen, request });
            return serde_json::to_value(RawWireRef { body, meta: &stripped });
        }
        if let Some(screen_gen) = meta.expect_screen_gen {
            let mut stripped = meta.clone();
            stripped.expect_screen_gen = None;
            let body = WireBodyRef::Guarded(WireGuardedRef::ScreenGuarded { endpoint, screen_gen, request });
            return serde_json::to_value(RawWireRef { body, meta: &stripped });
        }
        let body = if request.element_selector().is_some_and(|s| s.has_scope()) {
            WireBodyRef::Guarded(WireGuardedRef::Scoped { endpoint, request })
        } else if let Some(endpoint) = endpoint {
            WireBodyRef::Guarded(WireGuardedRef::OnEndpoint { endpoint, request })
        } else {
            WireBodyRef::Direct(request)
        };
        serde_json::to_value(RawWireRef { body, meta })
    }

    /// Encodes a borrowed request, optional endpoint guard, and metadata into a newline-terminated JSON wire line.
    pub fn encode_line(request: &Request, endpoint: Option<&str>, meta: &RequestMeta) -> serde_json::Result<String> {
        let mut line = Self::encode_value(request, endpoint, meta)?.to_string();
        line.push('\n');
        Ok(line)
    }

    /// Canonical `BTreeMap`-ordered [`serde_json::Value`] representation of this envelope.
    pub fn to_json_value(&self) -> serde_json::Result<serde_json::Value> {
        Self::encode_value(&self.request, self.endpoint.as_deref(), &self.meta)
    }

    /// Canonical JSON string representation (without trailing newline).
    pub fn to_json_string(&self) -> serde_json::Result<String> {
        Ok(self.to_json_value()?.to_string())
    }

    /// Canonical newline-terminated JSON wire line.
    pub fn to_json_line(&self) -> serde_json::Result<String> {
        Self::encode_line(&self.request, self.endpoint.as_deref(), &self.meta)
    }

    /// Decodes a flat IPC request line (bytes) into a strongly-typed [`RequestEnvelope`].
    pub fn from_slice(line: &[u8]) -> serde_json::Result<Self> {
        serde_json::from_slice(line)
    }
}

impl std::str::FromStr for RequestEnvelope {
    type Err = serde_json::Error;

    fn from_str(line: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(line)
    }
}

impl Serialize for RequestEnvelope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Canonicalize through `serde_json::Value` (`BTreeMap`) so key order stays byte-for-byte identical to the
        // historical `to_value` + `insert` wire format regardless of struct field declaration order.
        let value = self.to_json_value().map_err(serde::ser::Error::custom)?;
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RequestEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut raw = RawEnvelope::deserialize(deserializer)?;
        if raw.meta.expect_screen_gen == Some(0) {
            return Err(serde::de::Error::custom("expect_screen_gen must be >= 1"));
        }
        let is_guarded = matches!(
            raw.body.get("op").and_then(serde_json::Value::as_str),
            Some(ON_ENDPOINT | SCOPED | SCREEN_GUARDED | TAP_METHOD_GUARDED | MODE_GUARDED)
        );
        let value = serde_json::Value::Object(raw.body);
        if is_guarded {
            let (request, endpoint) = match serde_json::from_value(value).map_err(serde::de::Error::custom)? {
                WireGuardedOwned::OnEndpoint { endpoint, request } => (request, Some(endpoint)),
                WireGuardedOwned::Scoped { endpoint, request } => {
                    if !request.element_selector().is_some_and(|s| s.has_scope()) {
                        return Err(serde::de::Error::custom("scoped request requires a scope"));
                    }
                    (request, endpoint)
                }
                WireGuardedOwned::ScreenGuarded { endpoint, screen_gen, request } => {
                    if screen_gen == 0 {
                        return Err(serde::de::Error::custom("screen_guarded request requires screen_gen >= 1"));
                    }
                    if raw.meta.expect_screen_gen.is_some_and(|top| top != screen_gen) {
                        return Err(serde::de::Error::custom("conflicting expect_screen_gen and screen_gen"));
                    }
                    raw.meta.expect_screen_gen = Some(screen_gen);
                    (request, endpoint)
                }
                WireGuardedOwned::TapMethod { endpoint, screen_gen, request } => {
                    if !request.uses_explicit_tap_method() {
                        return Err(serde::de::Error::custom(
                            "tap_method request requires explicit non-auto method on tap_element",
                        ));
                    }
                    if screen_gen == Some(0) {
                        return Err(serde::de::Error::custom("tap_method request requires screen_gen >= 1"));
                    }
                    if let Some(sg) = screen_gen {
                        if raw.meta.expect_screen_gen.is_some_and(|top| top != sg) {
                            return Err(serde::de::Error::custom("conflicting expect_screen_gen and screen_gen"));
                        }
                        raw.meta.expect_screen_gen = Some(sg);
                    }
                    (request, endpoint)
                }
                WireGuardedOwned::ModeGuarded { mode, endpoint, screen_gen, mut request } => {
                    if mode.is_drive() {
                        return Err(serde::de::Error::custom("mode_guarded request requires a non-drive control mode"));
                    }
                    if screen_gen == Some(0) {
                        return Err(serde::de::Error::custom("mode_guarded request requires screen_gen >= 1"));
                    }
                    if let Some(sg) = screen_gen {
                        if raw.meta.expect_screen_gen.is_some_and(|top| top != sg) {
                            return Err(serde::de::Error::custom("conflicting expect_screen_gen and screen_gen"));
                        }
                        raw.meta.expect_screen_gen = Some(sg);
                    }
                    if raw.meta.control_mode.is_some_and(|top| top != mode) {
                        return Err(serde::de::Error::custom("conflicting control_mode and mode"));
                    }
                    if let Request::TaskOpen { mode: task_mode, .. } = &mut request {
                        if !task_mode.is_drive() && *task_mode != mode {
                            return Err(serde::de::Error::custom("conflicting task_open mode and mode_guarded mode"));
                        }
                        *task_mode = task_mode.stricter(mode);
                    }
                    raw.meta.control_mode = Some(mode);
                    (request, endpoint)
                }
            };
            Ok(Self { request, endpoint, meta: raw.meta })
        } else {
            let mut request: Request = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            if let Some(meta_mode) = raw.meta.control_mode
                && let Request::TaskOpen { mode: task_mode, .. } = &mut request
            {
                if !task_mode.is_drive() && !meta_mode.is_drive() && *task_mode != meta_mode {
                    return Err(serde::de::Error::custom("conflicting task_open mode and control_mode"));
                }
                *task_mode = task_mode.stricter(meta_mode);
            }
            Ok(Self { request, endpoint: None, meta: raw.meta })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BACKGROUND, CANCEL_ON_CLOSE, CONTROL_MODE, EXPECT_APP, EXPECT_SCREEN_GEN, EXPECT_UDID, EXPECT_VIEW,
        ElementSelector, LANG, LOW_BANDWIDTH, TASK, TASK_STEP, TapMethod, WATCHED,
    };

    /// Kills A7: `RawEnvelope` must declare `meta` before `body` so serde's `FlatMapDeserializer` strips all
    /// metadata keys before collecting the remaining request body keys (preventing metadata from leaking into `body`).
    #[test]
    fn raw_envelope_strips_all_meta_keys_before_body() {
        let wire = r#"{"op":"tap","x":1.0,"y":2.0,"cancel_on_close":true,"control_mode":"dry_run","expect_udid":"U1","expect_view":"V1","expect_app":"com.apple.Preferences","expect_screen_gen":9,"lang":"en","task":"T1","task_step":7,"background":true,"watched":true,"low_bandwidth":true,"future_key":1}"#;
        let raw: RawEnvelope = serde_json::from_str(wire).unwrap();
        assert!(raw.meta.cancel_on_close);
        assert_eq!(raw.meta.control_mode, Some(ControlMode::DryRun));
        assert_eq!(raw.meta.expect_udid.as_deref(), Some("U1"));
        assert_eq!(raw.meta.expect_view.as_deref(), Some("V1"));
        assert_eq!(raw.meta.expect_app.as_deref(), Some("com.apple.Preferences"));
        assert_eq!(raw.meta.expect_screen_gen, Some(9));
        assert_eq!(raw.meta.lang, Some(ictl_l10n::Lang::En));
        assert_eq!(raw.meta.task.as_deref(), Some("T1"));
        assert_eq!(raw.meta.task_step, Some(7));
        assert!(raw.meta.background && raw.meta.watched && raw.meta.low_bandwidth);

        for meta_key in [
            CANCEL_ON_CLOSE,
            CONTROL_MODE,
            EXPECT_UDID,
            EXPECT_VIEW,
            EXPECT_APP,
            EXPECT_SCREEN_GEN,
            LANG,
            TASK,
            TASK_STEP,
            BACKGROUND,
            WATCHED,
            LOW_BANDWIDTH,
        ] {
            assert!(
                !raw.body.contains_key(meta_key),
                "metadata key `{meta_key}` leaked into RawEnvelope::body (flatten order swapped?)"
            );
        }
        assert_eq!(raw.body.get("op").and_then(serde_json::Value::as_str), Some("tap"));
        assert_eq!(raw.body.get("future_key").and_then(serde_json::Value::as_u64), Some(1));
    }

    #[test]
    fn mode_guarded_takes_highest_priority_and_fails_closed_on_invalid_payloads() {
        // Combine ALL guarded features at once: non-Drive mode + TapMethod::Ax + Scoped + ScreenGuarded + Endpoint.
        // Wire op MUST be `mode_guarded` so any pre-2E daemon rejects it at parse time instead of running in Drive.
        let req = Request::TapElement {
            text: "Pay".into(),
            index: 0,
            max_age_ms: 0,
            scroll: None,
            selector: ElementSelector { within: Some("Checkout".into()), ..Default::default() },
            method: TapMethod::Ax,
        };
        let meta = RequestMeta {
            control_mode: Some(ControlMode::DryRun),
            expect_screen_gen: Some(42),
            expect_udid: Some("U1".into()),
            ..Default::default()
        };
        let env = RequestEnvelope::on_endpoint(req.clone(), Some("ep-1".into()), meta);
        let wire = env.to_json_value().unwrap();
        assert_eq!(wire["op"], MODE_GUARDED);
        assert_eq!(wire["mode"], "dry_run");
        assert_eq!(wire["endpoint"], "ep-1");
        assert_eq!(wire["screen_gen"], 42);
        assert!(wire.get("control_mode").is_none());
        assert!(wire.get("expect_screen_gen").is_none());
        let decoded: RequestEnvelope = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.request, req);
        assert_eq!(decoded.endpoint.as_deref(), Some("ep-1"));
        assert_eq!(decoded.meta.control_mode, Some(ControlMode::DryRun));
        assert_eq!(decoded.meta.expect_screen_gen, Some(42));

        // Simulate a pre-2E daemon that only knows on_endpoint / scoped / screen_guarded / tap_method:
        assert!(serde_json::from_value::<Request>(wire).is_err());

        // Drive mode never wraps in mode_guarded (preserves legacy wire format).
        let drive_env = RequestEnvelope::new(
            Request::Tap { x: 1.0, y: 2.0, count: 1 },
            RequestMeta { control_mode: Some(ControlMode::Drive), ..Default::default() },
        );
        let drive_wire = drive_env.to_json_value().unwrap();
        assert_eq!(drive_wire["op"], "tap");

        // Non-Drive TaskOpen also wraps in mode_guarded automatically so older daemons cannot silently open Drive.
        let open_env = RequestEnvelope::new(
            Request::TaskOpen {
                title: "audit".into(),
                owner: "cli".into(),
                apps: Vec::new(),
                mode: ControlMode::ReadOnly,
                udid: None,
            },
            RequestMeta::default(),
        );
        let open_wire = open_env.to_json_value().unwrap();
        assert_eq!(open_wire["op"], MODE_GUARDED);
        assert_eq!(open_wire["mode"], "read_only");
        let open_decoded: RequestEnvelope = serde_json::from_value(open_wire).unwrap();
        assert_eq!(open_decoded.meta.control_mode, Some(ControlMode::ReadOnly));
        assert!(matches!(open_decoded.request, Request::TaskOpen { mode: ControlMode::ReadOnly, .. }));

        // Must-Fix 3: `mode_guarded` wrapping `TaskOpen` whose inner `mode` was omitted (defaults to `Drive`) MUST
        // propagate the outer guarded mode into `TaskOpen.mode` so daemon task opening can never fall back to `Drive`.
        let wrapped_default_open: RequestEnvelope = serde_json::from_str(
            r#"{"op":"mode_guarded","mode":"guide","request":{"op":"task_open","title":"t","owner":"o"}}"#,
        )
        .unwrap();
        assert_eq!(wrapped_default_open.meta.control_mode, Some(ControlMode::Guide));
        assert!(
            matches!(wrapped_default_open.request, Request::TaskOpen { mode: ControlMode::Guide, .. }),
            "TaskOpen.mode must inherit mode_guarded mode: {:?}",
            wrapped_default_open.request
        );
        let meta_wrapped_open = RequestEnvelope::new(
            Request::TaskOpen {
                title: "t".into(),
                owner: "o".into(),
                apps: vec![],
                mode: ControlMode::Drive,
                udid: None,
            },
            RequestMeta { control_mode: Some(ControlMode::DryRun), ..Default::default() },
        );
        let meta_open_decoded: RequestEnvelope =
            serde_json::from_value(meta_wrapped_open.to_json_value().unwrap()).unwrap();
        assert!(matches!(meta_open_decoded.request, Request::TaskOpen { mode: ControlMode::DryRun, .. }));

        // M06: `Outcome { dry_run: true, delivery: None }` reports `Delivery::NotSent` for mutating actions, whereas
        // `dry_run: false` reports `Delivery::Sent`.
        let tap = Request::Tap { x: 10.0, y: 20.0, count: 1 };
        let dry_resp =
            crate::Response::text_with("[DRY-RUN] tap", crate::Outcome { dry_run: true, ..Default::default() });
        assert_eq!(dry_resp.delivery(&tap), crate::Delivery::NotSent);
        let live_resp = crate::Response::text_with("tapped", crate::Outcome { dry_run: false, ..Default::default() });
        assert_eq!(live_resp.delivery(&tap), crate::Delivery::Sent);

        // Fail-closed rejections: drive inside mode_guarded, screen_gen=0, conflicting control_mode/screen_gen.
        for bad in [
            r#"{"op":"mode_guarded","mode":"drive","request":{"op":"tap","x":1,"y":2}}"#,
            r#"{"op":"mode_guarded","mode":"dry_run","screen_gen":0,"request":{"op":"tap","x":1,"y":2}}"#,
            r#"{"op":"mode_guarded","mode":"dry_run","control_mode":"guide","request":{"op":"tap","x":1,"y":2}}"#,
            r#"{"op":"mode_guarded","mode":"dry_run","screen_gen":2,"expect_screen_gen":3,"request":{"op":"tap","x":1,"y":2}}"#,
            r#"{"op":"mode_guarded","mode":"dry_run","request":{"op":"task_open","title":"t","mode":"read_only"}}"#,
        ] {
            assert!(serde_json::from_str::<RequestEnvelope>(bad).is_err(), "expected failure for {bad}");
        }
    }
}
