//! Which of the phone's displays screenshots and HID touches go to.
//!
//! A foldable iPhone (iPhone19,4, iOS 27.2.1) has two integrated displays: the cover (`displayId` 1, unique ID
//! `987-654-321`, primary) and the inner one (`displayId` 2, unique ID `123-456-789`), each with an `active` flag
//! (as `devicectl device info displays` shows them). Screen capture without a `displayUniqueID` takes the primary
//! display, and the HID gate's media stream for `VideoStreamForDisplayID` 1 lets touches through to it only: with the
//! phone unfolded, screenshots came out black and taps did nothing. The phone's `getdisplayinfo` CoreDevice feature lists
//! the displays; [`pick`] chooses the active one.
//!
//! `IPHONE_CONTROL_DISPLAY` overrides the choice: `auto` (default), a `displayId` (`2`) or a unique ID (`123-456-789`).
//! Phones with one display keep the old behaviour (no display ID on screenshots, display 1 for HID).

/// The CoreDevice feature and action that list the phone's displays
pub(crate) const DISPLAY_INFO_FEATURE: &str = "com.apple.coredevice.feature.getdisplayinfo";
pub(crate) const DISPLAY_INFO_ACTION: &str = "com.apple.coredevice.action.displayinfo";

/// The display HID used before displays were asked for: the primary one
pub const DEFAULT_HID_DISPLAY: i64 = 1;

use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceDisplay {
    /// `displayId`: what the media stream's `VideoStreamForDisplayID` takes
    pub id: i64,
    /// `uniqueId`: what screen capture's `displayUniqueID` takes
    pub unique_id: String,
    pub active: bool,
    pub primary: bool,
    pub name: Option<String>,
    /// `type` is `integrated` (the phone's own screens) or something else (a wireless display that appears while a
    /// screen stream runs); `None` when the answer doesn't say
    pub integrated: Option<bool>,
    /// Size in points, portrait: `bounds` (pixels, `[[x, y], [width, height]]`) over `pointScale`; `None` when the
    /// answer doesn't say
    pub points: Option<crate::ScreenSize>,
}

impl std::fmt::Display for DeviceDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "display {} ({}", self.id, self.unique_id)?;
        if let Some(n) = &self.name {
            write!(f, ", {n}")?;
        }
        write!(f, "{}{})", if self.primary { ", primary" } else { "" }, if self.active { ", active" } else { "" })
    }
}

/// A key without case, `_` or `-`: `displayID`, `display_id` and `displayId` are the same
fn norm(k: &str) -> String {
    k.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// A value as itself, or the one value inside a wrapper dictionary (`{"_0": 2}`, Swift `Codable` enums)
fn unwrap(v: &plist::Value) -> &plist::Value {
    match v {
        plist::Value::Dictionary(d) if d.len() == 1 => d.values().next().map_or(v, unwrap),
        _ => v,
    }
}

fn field<'a>(d: &'a plist::Dictionary, names: &[&str]) -> Option<&'a plist::Value> {
    d.iter().find(|(k, _)| names.contains(&norm(k).as_str())).map(|(_, v)| unwrap(v))
}

fn int(v: &plist::Value) -> Option<i64> {
    match v {
        plist::Value::Integer(i) => i.as_signed().or_else(|| i.as_unsigned().and_then(|u| i64::try_from(u).ok())),
        plist::Value::Real(r) if r.fract() == 0.0 => Some(*r as i64),
        plist::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn boolean(v: &plist::Value) -> Option<bool> {
    match v {
        plist::Value::Boolean(b) => Some(*b),
        plist::Value::Integer(_) => int(v).map(|i| i != 0),
        _ => None,
    }
}

fn string(v: &plist::Value) -> Option<String> {
    match v {
        plist::Value::String(s) => Some(s.clone()),
        plist::Value::Integer(_) => int(v).map(|i| i.to_string()),
        _ => None,
    }
}

/// Every dictionary in the answer that names a display: one with a `displayId` and a `uniqueId`, wherever it is
pub fn parse_displays(v: &plist::Value) -> Vec<DeviceDisplay> {
    let mut out = Vec::new();
    collect(v, &mut out, 0);
    out.sort_by_key(|d| d.id);
    out.dedup_by_key(|d| d.id);
    out
}

/// How many integrated (non-external) entries the answer's top-level `displays` list has, named or not (0 without one).
///
/// A single-display iPhone (iPhone16,2, iOS 27.3) lists its `integrated` primary LCD (without `uniqueId`) alongside an
/// `external` TVOut placeholder (`external: true`, `type: {"external": {}}`): excluding external/non-integrated entries
/// avoids a spurious warning on single-display phones while still warning if a foldable's keys change.
pub(crate) fn listed_entries(v: &plist::Value) -> usize {
    match v {
        plist::Value::Dictionary(d) => match field(d, &["displays"]) {
            Some(plist::Value::Array(a)) => a
                .iter()
                .filter(|entry| match entry {
                    plist::Value::Dictionary(m) => {
                        let external = field(m, &["external", "isexternal"]).and_then(boolean) == Some(true);
                        let non_integrated =
                            m.iter().find(|(k, _)| norm(k) == "type").is_some_and(|(_, tv)| !is_integrated(tv));
                        !external && !non_integrated
                    }
                    _ => true,
                })
                .count(),
            _ => 0,
        },
        _ => 0,
    }
}

fn collect(v: &plist::Value, out: &mut Vec<DeviceDisplay>, depth: usize) {
    if depth > 12 {
        return;
    }
    match v {
        plist::Value::Dictionary(d) => {
            let id = field(d, &["displayid", "displayidentifier"]).and_then(int);
            let unique = field(d, &["uniqueid", "displayuniqueid", "uniqueidentifier"]).and_then(string);
            if let (Some(id), Some(unique_id)) = (id, unique) {
                out.push(DeviceDisplay {
                    id,
                    unique_id,
                    active: field(d, &["active", "isactive"]).and_then(boolean).unwrap_or(false),
                    primary: field(d, &["primary", "isprimary", "ismain", "main"]).and_then(boolean).unwrap_or(false),
                    name: field(d, &["name"]).and_then(string),
                    integrated: d
                        .iter()
                        .find(|(k, _)| norm(k) == "type")
                        .map(|(_, v)| is_integrated(v))
                        .or_else(|| field(d, &["external", "isexternal"]).and_then(boolean).map(|ext| !ext)),
                    points: points(d),
                });
                return;
            }
            for x in d.values() {
                collect(x, out, depth + 1);
            }
        }
        plist::Value::Array(a) => {
            for x in a {
                collect(x, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn real(v: &plist::Value) -> Option<f64> {
    match v {
        plist::Value::Real(r) if r.is_finite() => Some(*r),
        plist::Value::Integer(_) => int(v).map(|i| i as f64),
        _ => None,
    }
}

/// `bounds` `[[x, y], [width, height]]` in pixels over `pointScale`, portrait; nothing for a size under 100 points
fn points(d: &plist::Dictionary) -> Option<crate::ScreenSize> {
    let scale = field(d, &["pointscale", "scale"]).and_then(real).filter(|s| *s >= 1.0)?;
    let plist::Value::Array(b) = field(d, &["bounds"])? else {
        return None;
    };
    let plist::Value::Array(size) = b.get(1)? else {
        return None;
    };
    let (w, h) = (real(size.first()?)? / scale, real(size.get(1)?)? / scale);
    (w >= 100.0 && h >= 100.0).then(|| crate::ScreenSize { width: w, height: h }.portrait())
}

/// `type`: `{"integrated": {}}` as `devicectl` shows it, or the string `integrated`
fn is_integrated(v: &plist::Value) -> bool {
    match v {
        plist::Value::Dictionary(d) => d.keys().any(|k| norm(k) == "integrated"),
        plist::Value::String(s) => norm(s) == "integrated",
        _ => false,
    }
}

/// What `IPHONE_CONTROL_DISPLAY` asks for
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DisplayWish {
    #[default]
    Auto,
    Id(i64),
    Unique(String),
}

impl std::fmt::Display for DisplayWish {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Id(id) => write!(f, "{id}"),
            Self::Unique(u) => f.write_str(u),
        }
    }
}

impl DisplayWish {
    pub fn parse(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            None | Some("") => Self::Auto,
            Some(s) if s.eq_ignore_ascii_case("auto") => Self::Auto,
            Some(s) => s.parse().map_or_else(|_| Self::Unique(s.to_string()), Self::Id),
        }
    }
}

/// The display to use. `None` on a phone with one display (or none listed): the old behaviour then.
/// `auto`: the only active display; with none active (screen off) or several, the one used last if it is still
/// there, else the primary one
pub fn pick(displays: &[DeviceDisplay], wish: &DisplayWish, last: Option<&DeviceDisplay>) -> Option<DeviceDisplay> {
    match wish {
        DisplayWish::Id(id) => return displays.iter().find(|d| d.id == *id).cloned(),
        DisplayWish::Unique(u) => return displays.iter().find(|d| d.unique_id.eq_ignore_ascii_case(u)).cloned(),
        DisplayWish::Auto => {}
    }
    // the phone's own screens only: not a wireless display that a screen stream adds
    let own: Vec<&DeviceDisplay> = displays.iter().filter(|d| d.integrated != Some(false)).collect();
    if own.len() < 2 {
        return None;
    }
    let active: Vec<&DeviceDisplay> = own.iter().copied().filter(|d| d.active).collect();
    if let [only] = active.as_slice() {
        return Some((*only).clone());
    }
    let pool: Vec<&DeviceDisplay> = if active.is_empty() { own } else { active };
    last.and_then(|l| pool.iter().find(|d| d.id == l.id))
        .or_else(|| pool.iter().find(|d| d.primary))
        .or_else(|| pool.first())
        .map(|d| (*d).clone())
}

/// How long a display answer is used before the phone is asked again: folding or unfolding a foldable switches it
pub(crate) const DISPLAY_TTL: Duration = Duration::from_millis(1500);
/// The longest wait between two asks after failed listings
pub(crate) const DISPLAY_RETRY_MAX: Duration = Duration::from_secs(60);
/// Failed listings before any answer after which a tunnel stops asking (its phone is taken as one with one display)
const FAILS_BEFORE_SINGLE: u32 = 3;

/// What [`crate::Tunnel::target_display`] does next ([`DisplayState::next`])
#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    /// Answer without asking the phone
    Known(Option<DeviceDisplay>),
    /// List the displays, then [`DisplayState::listed`] or [`DisplayState::failed`]
    Ask,
}

/// What a tunnel knows about the phone's displays: when to ask again and what was chosen.
///
/// A phone with one display (or no display listing) is asked once per tunnel and then never again, so it pays
/// nothing new on each touch, screenshot or read. A failing listing is retried less and less often (up to
/// [`DISPLAY_RETRY_MAX`]); before any answer, [`FAILS_BEFORE_SINGLE`] failures make it a one-display phone. `asked`
/// is stamped when an answer (or a failure) came back: a listing cancelled halfway is asked again at the next call
#[derive(Default)]
pub(crate) struct DisplayState {
    asked: Option<Instant>,
    /// Not asked again on this tunnel (unless `IPHONE_CONTROL_DISPLAY` names a display)
    single: bool,
    /// A listing was answered on this tunnel
    answered: bool,
    /// Failed listings in a row
    failures: u32,
    chosen: Option<DeviceDisplay>,
    /// The size of each of the phone's own displays (portrait points) at the last listing
    sizes: Vec<crate::ScreenSize>,
    /// The display list logged last, so each change is logged once
    logged: Option<String>,
    /// A failure was logged already
    warned: bool,
}

impl DisplayState {
    pub(crate) fn next(&self, now: Instant, wish: &DisplayWish) -> Next {
        if self.single && *wish == DisplayWish::Auto {
            return Next::Known(None);
        }
        match self.asked {
            Some(t) if now.saturating_duration_since(t) < self.wait() => Next::Known(self.chosen.clone()),
            _ => Next::Ask,
        }
    }

    /// How long an answer (or a failure) is kept: [`DISPLAY_TTL`], doubled at each failure in a row
    fn wait(&self) -> Duration {
        DISPLAY_TTL.saturating_mul(1 << self.failures.min(6)).min(DISPLAY_RETRY_MAX)
    }

    /// The phone has no display listing: the primary display, not asked again. True the first time (to log it)
    pub(crate) fn no_service(&mut self, now: Instant) -> bool {
        self.asked = Some(now);
        self.single = true;
        self.chosen = None;
        !std::mem::replace(&mut self.warned, true)
    }

    /// A listing came back. The summary to log when it changed, and whether a display `IPHONE_CONTROL_DISPLAY` names is missing
    pub(crate) fn listed(
        &mut self,
        now: Instant,
        list: &[DeviceDisplay],
        wish: &DisplayWish,
    ) -> Option<(String, bool)> {
        self.asked = Some(now);
        self.answered = true;
        self.failures = 0;
        self.warned = false;
        let own: Vec<&DeviceDisplay> = list.iter().filter(|d| d.integrated != Some(false)).collect();
        if own.len() < 2 && *wish == DisplayWish::Auto {
            self.single = true;
        }
        self.sizes = own.iter().filter_map(|d| d.points).collect();
        self.chosen = pick(list, wish, self.chosen.as_ref());
        let unmatched = *wish != DisplayWish::Auto && self.chosen.is_none();
        let all = list.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
        let tail = match (&self.chosen, unmatched) {
            (Some(d), _) => format!("using display {} ({})", d.id, d.unique_id),
            (None, true) => format!("IPHONE_CONTROL_DISPLAY={wish} names none of them: using the primary display"),
            (None, false) => "using the primary display".to_owned(),
        };
        let summary = if all.is_empty() { tail } else { format!("{all} → {tail}") };
        if self.logged.as_deref() == Some(summary.as_str()) {
            return None;
        }
        self.logged = Some(summary.clone());
        Some((summary, unmatched))
    }

    /// A listing failed: the last choice is kept, and the phone is asked less often. True the first time (to log it)
    pub(crate) fn failed(&mut self, now: Instant, wish: &DisplayWish) -> bool {
        self.asked = Some(now);
        self.failures = self.failures.saturating_add(1);
        if !self.answered && self.failures >= FAILS_BEFORE_SINGLE && *wish == DisplayWish::Auto {
            self.single = true;
        }
        !std::mem::replace(&mut self.warned, true)
    }

    pub(crate) fn chosen(&self) -> Option<&DeviceDisplay> {
        self.chosen.as_ref()
    }

    /// The size of each of the phone's own displays, portrait points (empty until a listing gave them)
    pub(crate) fn sizes(&self) -> &[crate::ScreenSize] {
        &self.sizes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(id: i64, unique: &str, active: bool, primary: bool) -> DeviceDisplay {
        DeviceDisplay { id, unique_id: unique.into(), active, primary, name: None, integrated: None, points: None }
    }

    /// The shape `devicectl device info displays` prints for the foldable (folded: cover active)
    fn foldable(cover_active: bool) -> plist::Value {
        let disp = |id: i64, unique: &str, active: bool, primary: bool, name: &str| {
            let mut m = plist::Dictionary::new();
            m.insert("displayId".into(), id.into());
            m.insert("uniqueId".into(), unique.into());
            m.insert("active".into(), active.into());
            m.insert("primary".into(), primary.into());
            m.insert("name".into(), name.into());
            m.insert("pointScale".into(), 3.into());
            let (w, h): (i64, i64) = if id == 1 { (1398, 2034) } else { (2007, 2853) };
            let pair = |a: i64, b: i64| plist::Value::Array(vec![a.into(), b.into()]);
            m.insert("bounds".into(), plist::Value::Array(vec![pair(0, 0), pair(w, h)]));
            let mut kind = plist::Dictionary::new();
            kind.insert("integrated".into(), plist::Value::Dictionary(plist::Dictionary::new()));
            m.insert("type".into(), plist::Value::Dictionary(kind));
            plist::Value::Dictionary(m)
        };
        let mut root = plist::Dictionary::new();
        root.insert(
            "displays".into(),
            plist::Value::Array(vec![
                disp(1, "987-654-321", cover_active, true, "LCD"),
                disp(2, "123-456-789", !cover_active, false, "LCD-1"),
            ]),
        );
        root.insert("backlightState".into(), "activeOn".into());
        plist::Value::Dictionary(root)
    }

    #[test]
    fn parses_the_foldable_display_list() {
        let list = parse_displays(&foldable(true));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, 1);
        assert_eq!(list[0].unique_id, "987-654-321");
        assert!(list[0].active && list[0].primary);
        assert_eq!(list[1].id, 2);
        assert_eq!(list[1].unique_id, "123-456-789");
        assert!(!list[1].active && !list[1].primary);
        assert_eq!(list[1].name.as_deref(), Some("LCD-1"));
        assert_eq!(list[1].integrated, Some(true));
        assert_eq!(list[0].points, Some(crate::ScreenSize { width: 466.0, height: 678.0 }));
        assert_eq!(list[1].points, Some(crate::ScreenSize { width: 669.0, height: 951.0 }));
    }

    #[test]
    fn a_wireless_display_is_not_picked_and_does_not_make_a_second_screen() {
        let wireless = DeviceDisplay { integrated: Some(false), ..d(4, "EE6F70B6", true, false) };
        let unfolded = [
            DeviceDisplay { integrated: Some(true), ..d(1, "987-654-321", false, true) },
            DeviceDisplay { integrated: Some(true), ..d(2, "123-456-789", true, false) },
            wireless.clone(),
        ];
        assert_eq!(pick(&unfolded, &DisplayWish::Auto, None).map(|d| d.id), Some(2));
        let one_screen = [DeviceDisplay { integrated: Some(true), ..d(1, "a", true, true) }, wireless];
        assert_eq!(pick(&one_screen, &DisplayWish::Auto, None), None);
    }

    #[test]
    fn parses_wrapped_and_differently_spelled_keys() {
        let mut inner = plist::Dictionary::new();
        inner.insert("_0".into(), 2.into());
        let mut m = plist::Dictionary::new();
        m.insert("displayID".into(), plist::Value::Dictionary(inner));
        m.insert("unique_id".into(), "123-456-789".into());
        m.insert("isActive".into(), true.into());
        let mut root = plist::Dictionary::new();
        root.insert("result".into(), plist::Value::Array(vec![plist::Value::Dictionary(m)]));
        let list = parse_displays(&plist::Value::Dictionary(root));
        assert_eq!(
            list,
            vec![DeviceDisplay {
                id: 2,
                unique_id: "123-456-789".into(),
                active: true,
                primary: false,
                name: None,
                integrated: None,
                points: None
            }]
        );
    }

    #[test]
    fn auto_picks_the_active_display_of_a_foldable() {
        let unfolded = parse_displays(&foldable(false));
        assert_eq!(pick(&unfolded, &DisplayWish::Auto, None).map(|d| d.id), Some(2));
        let folded = parse_displays(&foldable(true));
        assert_eq!(pick(&folded, &DisplayWish::Auto, None).map(|d| d.id), Some(1));
    }

    #[test]
    fn one_display_keeps_the_old_behaviour() {
        assert_eq!(pick(&[d(1, "a", true, true)], &DisplayWish::Auto, None), None);
        assert_eq!(pick(&[], &DisplayWish::Auto, None), None);
    }

    #[test]
    fn screen_off_keeps_the_last_display_or_takes_the_primary() {
        let off = [d(1, "c", false, true), d(2, "i", false, false)];
        assert_eq!(pick(&off, &DisplayWish::Auto, Some(&d(2, "i", true, false))).map(|d| d.id), Some(2));
        assert_eq!(pick(&off, &DisplayWish::Auto, None).map(|d| d.id), Some(1));
    }

    #[test]
    fn override_by_id_or_unique_id() {
        let list = [d(1, "987-654-321", true, true), d(2, "123-456-789", false, false)];
        assert_eq!(pick(&list, &DisplayWish::parse(Some("2")), None).map(|d| d.id), Some(2));
        assert_eq!(pick(&list, &DisplayWish::parse(Some("123-456-789")), None).map(|d| d.id), Some(2));
        assert_eq!(pick(&list, &DisplayWish::parse(Some("9")), None), None);
        assert_eq!(DisplayWish::parse(Some(" AUTO ")), DisplayWish::Auto);
        assert_eq!(DisplayWish::parse(None), DisplayWish::Auto);
    }

    fn sized(mut x: DeviceDisplay, w: f64, h: f64) -> DeviceDisplay {
        x.integrated = Some(true);
        x.points = Some(crate::ScreenSize { width: w, height: h });
        x
    }

    fn duo(inner_active: bool) -> Vec<DeviceDisplay> {
        vec![
            sized(d(1, "987-654-321", !inner_active, true), 466.0, 678.0),
            sized(d(2, "123-456-789", inner_active, false), 669.0, 951.0),
        ]
    }

    /// A phone with one display is asked once per tunnel, then answered without asking: nothing new on the hot path
    #[test]
    fn one_display_is_asked_once_per_tunnel() {
        let (mut st, t0) = (DisplayState::default(), Instant::now());
        assert_eq!(st.next(t0, &DisplayWish::Auto), Next::Ask);
        st.listed(t0, &[sized(d(1, "x", true, true), 430.0, 932.0)], &DisplayWish::Auto);
        for later in [Duration::ZERO, DISPLAY_TTL, Duration::from_secs(3600)] {
            assert_eq!(st.next(t0 + later, &DisplayWish::Auto), Next::Known(None), "{later:?}");
        }
        // an empty answer, and no display service at all, are one display too
        let mut st = DisplayState::default();
        st.listed(t0, &[], &DisplayWish::Auto);
        assert_eq!(st.next(t0 + DISPLAY_TTL, &DisplayWish::Auto), Next::Known(None));
        let mut st = DisplayState::default();
        assert!(st.no_service(t0));
        assert_eq!(st.next(t0 + DISPLAY_TTL, &DisplayWish::Auto), Next::Known(None));
    }

    /// A foldable is asked again after [`DISPLAY_TTL`] (a fold switches the display), and answered from the last
    /// listing before
    #[test]
    fn a_foldable_is_asked_again_after_the_ttl() {
        let (mut st, t0) = (DisplayState::default(), Instant::now());
        let (summary, unmatched) = st.listed(t0, &duo(true), &DisplayWish::Auto).expect("first listing is logged");
        assert!(summary.ends_with("→ using display 2 (123-456-789)") && !unmatched, "{summary}");
        assert_eq!(st.sizes().len(), 2);
        assert!(
            matches!(st.next(t0 + Duration::from_millis(1499), &DisplayWish::Auto), Next::Known(Some(c)) if c.id == 2)
        );
        assert_eq!(st.next(t0 + DISPLAY_TTL, &DisplayWish::Auto), Next::Ask);
        // the same answer isn't logged again; folded, the cover is chosen
        assert_eq!(st.listed(t0 + DISPLAY_TTL, &duo(true), &DisplayWish::Auto), None);
        st.listed(t0 + DISPLAY_TTL, &duo(false), &DisplayWish::Auto);
        assert_eq!(st.chosen().map(|c| c.id), Some(1));
    }

    /// A listing that fails is not asked again every 1.5 s: before any answer, a few failures make the phone a
    /// one-display one; after answers (a foldable), the wait doubles up to [`DISPLAY_RETRY_MAX`] and the last choice
    /// is kept; an answer resets it
    #[test]
    fn failing_listings_are_asked_less_and_less() {
        let (mut st, t0) = (DisplayState::default(), Instant::now());
        assert!(st.failed(t0, &DisplayWish::Auto), "the first failure is logged");
        assert!(!st.failed(t0, &DisplayWish::Auto), "only the first");
        assert_eq!(st.next(t0 + DISPLAY_TTL * 4, &DisplayWish::Auto), Next::Ask);
        st.failed(t0, &DisplayWish::Auto);
        assert_eq!(st.next(t0 + Duration::from_secs(3600), &DisplayWish::Auto), Next::Known(None), "given up");

        let (mut st, t0) = (DisplayState::default(), Instant::now());
        st.listed(t0, &duo(true), &DisplayWish::Auto);
        let mut waited = Vec::new();
        for _ in 0..10 {
            st.failed(t0, &DisplayWish::Auto);
            waited.push(st.wait());
            assert!(matches!(st.next(t0, &DisplayWish::Auto), Next::Known(Some(c)) if c.id == 2), "last choice kept");
        }
        assert_eq!(waited[0], DISPLAY_TTL * 2);
        assert!(waited.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(*waited.last().unwrap(), DISPLAY_RETRY_MAX);
        st.listed(t0, &duo(false), &DisplayWish::Auto);
        assert_eq!(st.wait(), DISPLAY_TTL);
    }

    /// `IPHONE_CONTROL_DISPLAY` naming a display keeps asking (any phone); naming none is said, and the primary one is used
    #[test]
    fn an_override_that_names_no_display_is_reported() {
        let (mut st, t0) = (DisplayState::default(), Instant::now());
        let (summary, unmatched) = st.listed(t0, &duo(true), &DisplayWish::Id(9)).unwrap();
        assert!(unmatched && summary.contains("IPHONE_CONTROL_DISPLAY=9 names none"), "{summary}");
        assert_eq!(st.chosen(), None);
        let mut st = DisplayState::default();
        let one = [sized(d(1, "x", true, true), 430.0, 932.0)];
        let (_, unmatched) = st.listed(t0, &one, &DisplayWish::Id(1)).unwrap();
        assert!(!unmatched);
        assert_eq!(st.next(t0 + DISPLAY_TTL, &DisplayWish::Id(1)), Next::Ask, "not single with an override");
    }

    /// An iPad (iPadOS 27.2.1) lists its one display without `displayId` or `uniqueId`: no display is named, and that
    /// is one display, not an unknown answer
    #[test]
    fn an_ipad_lists_one_display_without_ids() {
        let mut one = plist::Dictionary::new();
        one.insert("primary".into(), true.into());
        one.insert("external".into(), false.into());
        one.insert("deviceName".into(), "primary".into());
        let mut root = plist::Dictionary::new();
        root.insert("current".into(), true.into());
        root.insert("displays".into(), plist::Value::Array(vec![plist::Value::Dictionary(one)]));
        let raw = plist::Value::Dictionary(root);
        assert!(parse_displays(&raw).is_empty());
        assert_eq!(listed_entries(&raw), 1);
        assert_eq!(listed_entries(&foldable(true)), 2);
        assert_eq!(listed_entries(&plist::Value::Boolean(true)), 0);

        // A single-display iPhone (iPhone16,2, iOS 27.3) lists its primary LCD without uniqueId plus an external TVOut
        // placeholder: only 1 integrated entry, so no "several displays" warning is logged.
        let mut lcd = plist::Dictionary::new();
        lcd.insert("displayId".into(), 1i64.into());
        lcd.insert("primary".into(), true.into());
        lcd.insert("external".into(), false.into());
        lcd.insert("name".into(), "LCD".into());
        let mut int_ty = plist::Dictionary::new();
        int_ty.insert("integrated".into(), plist::Value::Dictionary(Default::default()));
        lcd.insert("type".into(), plist::Value::Dictionary(int_ty));

        let mut tvout = plist::Dictionary::new();
        tvout.insert("primary".into(), false.into());
        tvout.insert("external".into(), true.into());
        tvout.insert("name".into(), "TVOut".into());
        let mut ext_ty = plist::Dictionary::new();
        ext_ty.insert("external".into(), plist::Value::Dictionary(Default::default()));
        tvout.insert("type".into(), plist::Value::Dictionary(ext_ty));

        let mut iphone = plist::Dictionary::new();
        iphone.insert(
            "displays".into(),
            plist::Value::Array(vec![plist::Value::Dictionary(lcd), plist::Value::Dictionary(tvout)]),
        );
        let raw_iphone = plist::Value::Dictionary(iphone);
        assert!(parse_displays(&raw_iphone).is_empty());
        assert_eq!(listed_entries(&raw_iphone), 1);
    }

    #[test]
    fn non_finite_bounds_or_scale_give_no_size_and_listed_resets_warned() {
        for (scale, w, h) in [
            (f64::INFINITY, 1398.0, 2034.0),
            (f64::NAN, 1398.0, 2034.0),
            (3.0, f64::INFINITY, 2034.0),
            (3.0, 1398.0, f64::NAN),
        ] {
            let mut m = plist::Dictionary::new();
            m.insert("displayId".into(), 2i64.into());
            m.insert("uniqueId".into(), "123-456-789".into());
            m.insert("pointScale".into(), plist::Value::Real(scale));
            m.insert(
                "bounds".into(),
                plist::Value::Array(vec![
                    plist::Value::Array(vec![0i64.into(), 0i64.into()]),
                    plist::Value::Array(vec![plist::Value::Real(w), plist::Value::Real(h)]),
                ]),
            );
            let parsed = parse_displays(&plist::Value::Dictionary(m));
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].points, None, "scale={scale}, w={w}, h={h}");
        }

        let (mut st, t0) = (DisplayState::default(), Instant::now());
        let (summary, unmatched) = st.listed(t0, &[], &DisplayWish::Auto).unwrap();
        assert_eq!(summary, "using the primary display");
        assert!(!unmatched);
        let mut st = DisplayState::default();
        st.listed(t0, &duo(true), &DisplayWish::Auto);
        assert!(st.failed(t0, &DisplayWish::Auto), "first outage logged");
        assert!(!st.failed(t0, &DisplayWish::Auto), "suppressed while still failing");
        st.listed(t0 + DISPLAY_TTL * 2, &duo(true), &DisplayWish::Auto);
        assert!(st.failed(t0 + DISPLAY_TTL * 3, &DisplayWish::Auto), "logged again after recovery");
    }
}
