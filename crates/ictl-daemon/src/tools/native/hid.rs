//! Native HID gestures, Home, text typing/replacing, and paste prompt handling.

use super::super::*;

/// After Cmd-V: how long for the text to show in the field, answering the paste prompt meanwhile
pub(super) const PASTE_WAIT: Duration = Duration::from_secs(5);

/// How long a field emptied by [`Daemon::native_replace`] may take to read as empty
const CLEAR_WAIT: Duration = Duration::from_millis(1500);

/// `IPHONE_CONTROL_TYPE_KEYS`: how often a field is asked whether it is being edited, and typed keys whether they
/// show; one request each, answered in about 10 ms
const FIELD_POLL: Duration = Duration::from_millis(30);
/// From the tap on a text field, how long it may take to be edited before keys go out: Safari about 0.4 s for a
/// page's field, a native field at once (iPhone19,4, iOS 27.3). Keys sent before that are lost, or go to the field
/// edited before
const EDITING_WAIT: Duration = Duration::from_millis(1500);
/// How long the field of the last tap or typing is taken as the one to type into without reading the screen; it is
/// asked whether it still is being edited each time
const TYPING_INTO_FRESH: Duration = Duration::from_secs(30);
/// Without that field, at most this many of the last read's text fields are asked which one is being edited
/// ([`Daemon::editing_field`]); with more of them the screen is read
const ASK_FIELDS: usize = 8;
/// How long typed keys may take to show in the field ([`Daemon::native_type_keys`])
const KEYS_SHOWN: Duration = Duration::from_millis(1200);
/// The pause between typed keys
const KEY_GAP: Duration = Duration::from_millis(12);
/// After one Backspace of a take-back ([`take_back`]), how long the field may take to show it
const BACKSPACE_SHOWN: Duration = Duration::from_millis(500);
/// How long marked/uncommitted composition must persist on a matching field read-back before giving up early
const MARKED_CONFIRM: Duration = Duration::from_millis(150);
/// Keys that read back as something else this often on one device: no more keys for it until reconnect/restart
pub(super) const KEY_MISSES_MAX: u32 = 3;

/// The text and active selection of a readable field (from [`Daemon::ax_typing_element`] or [`focused_text_field`])
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FieldState {
    pub(super) text: String,
    /// UTF-16 `(location, length)` from `attr::SELECTED_TEXT_RANGE`, when known
    pub(super) selected_range: Option<(usize, usize)>,
}

impl FieldState {
    fn from_element(f: &ictl_ax::Element) -> Self {
        let text = shown_text(f).to_owned();
        let selected_range = if text.is_empty() { f.selected_range.map(|(loc, _)| (loc, 0)) } else { f.selected_range };
        Self { text, selected_range }
    }

    fn has_selection(&self) -> bool {
        self.selected_range.is_some_and(|(_, len)| len > 0)
    }
}

/// Whether `s` contains only ASCII / Latin-script characters (including Latin-1 / Latin Extended letters like German
/// umlauts and ß). Spacebar `user_input_labels` on English (`"space"`) and German (`"Leerzeichen"`) keyboards are
/// Latin, whereas CJK / Japanese / Korean composing keyboards (`"空格键"`, `"空白鍵"`, `"空白"`, `"スペース"`,
/// `"스페이스"`) are not.
fn is_latin_or_ascii(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii() || ('\u{00C0}'..='\u{024F}').contains(&c))
}

fn is_spacebar_word(label: &str) -> bool {
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "space"
            | "leerzeichen"
            | "leertaste"
            | "espace"
            | "espacio"
            | "spazio"
            | "空格"
            | "空格键"
            | "空白"
            | "空白鍵"
            | "スペース"
            | "스페이스"
            | "간격"
    )
}

/// Spacebar labels iOS switches to while an IME holds uncommitted marked text (selecting the candidate instead of
/// inserting a space).
fn is_marked_space_label(label: &str) -> bool {
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "选定"
            | "选择"
            | "選取"
            | "選擇"
            | "select"
            | "next candidate"
            | "下一个候选"
            | "下一個候選字"
            | "変換"
            | "次候補"
            | "다음 후보"
    )
}

/// Return/search key labels iOS switches to while an IME holds uncommitted marked text (confirming raw marked letters
/// instead of submitting).
fn is_marked_submit_label(label: &str) -> bool {
    matches!(label.trim().to_ascii_lowercase().as_str(), "确认" | "確認" | "confirm" | "確定" | "확정")
}

/// Pre-typing check on the active on-screen keyboard: returns `Some(reason)` when the active keyboard is a
/// non-Latin / composing IME (such as Simplified Pinyin whose `space` `user_input_labels` is `"空格键"`, even while
/// Latin `us` keyboard on a Chinese-locale phone reports `["space"]`) or is already showing marked-text controls.
pub(super) fn keyboard_composes(kb: &ictl_ax::KeyboardKeys) -> Option<&str> {
    let space = kb.space.as_ref()?;
    if is_marked_space_label(&space.label) {
        return Some(space.label.as_str());
    }
    space.user_input_labels.iter().find(|l| !l.trim().is_empty() && !is_latin_or_ascii(l)).map(String::as_str)
}

/// Post-typing check: whether the keyboard indicates uncommitted marked composition (e.g. Pinyin underlined `"wifi"`
/// whose AX field value already reads `"wifi"` without spaces, while the spacebar reads `"选定"` and Search reads
/// `"确认"`).
pub(super) fn keyboard_has_marked_text(after: &ictl_ax::KeyboardKeys, before: Option<&ictl_ax::KeyboardKeys>) -> bool {
    if after.space.as_ref().is_some_and(|k| is_marked_space_label(&k.label)) {
        return true;
    }
    if after.submit.as_ref().is_some_and(|k| is_marked_submit_label(&k.label)) {
        return true;
    }
    // Language-independent fallback: if the spacebar had a normal spacebar label before typing and switched to a
    // non-spacebar label after typing, the IME switched the spacebar into candidate-selection mode.
    if let (Some(b), Some(a)) = (before.and_then(|k| k.space.as_ref()), after.space.as_ref())
        && is_spacebar_word(&b.label)
        && !a.label.trim().is_empty()
        && a.label != b.label
        && !is_spacebar_word(&a.label)
    {
        return true;
    }
    false
}

/// When `before` has a non-empty UTF-16 selection, computes the exact field value expected after typing `wanted` over
/// that selection (for example, Spotlight or Safari's address bar keeping the previous text selected).
pub(super) fn expected_for_selection(before: &FieldState, wanted: &str) -> Option<String> {
    let (loc, len) = before.selected_range?;
    if len == 0 {
        return None;
    }
    let u16s: Vec<u16> = before.text.encode_utf16().collect();
    let end = loc.checked_add(len)?;
    if end > u16s.len() {
        return None;
    }
    let prefix = String::from_utf16(&u16s[..loc]).ok()?;
    let suffix = String::from_utf16(&u16s[end..]).ok()?;
    Some(format!("{prefix}{wanted}{suffix}"))
}

/// Whether `now` shows that `wanted` was typed into `before` (handling both normal caret insertion and replacing an
/// existing selection, including replacing selected text with identical text once the selection collapses).
pub(super) fn keys_match(before: &FieldState, now: &FieldState, wanted: &str) -> bool {
    if let Some(expected) = expected_for_selection(before, wanted) {
        now.text == expected && now.selected_range.is_none_or(|(_, len)| len == 0)
    } else {
        paste_seen(Some(&now.text), &before.text, wanted) == Pasted::Typed
    }
}

/// Result of [`verify_typed_keys`]: verified committed text, safely restored to fall back to paste, or unrestored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyVerifyOutcome {
    Verified,
    FallbackPaste,
    Unrestored,
}

/// What [`verify_typed_keys`] and [`verify_replaced_keys`] need from the phone
pub(super) trait KeyVerifyOps: TakeBackOps {
    fn keyboard_keys(&mut self) -> impl std::future::Future<Output = ictl_ax::KeyboardKeys>;
    fn now(&self) -> Instant;
}

/// Verifies typed keys against `before` and checks that the keyboard is not holding uncommitted marked text; if not
/// verified, takes the keys back safely (when no selection was overwritten) so the caller can fall back to paste.
pub(super) async fn verify_typed_keys<Ops: KeyVerifyOps>(
    before: &FieldState,
    text: &str,
    keys: usize,
    kb_before: &ictl_ax::KeyboardKeys,
    ops: &mut Ops,
) -> KeyVerifyOutcome {
    let deadline = ops.now() + KEYS_SHOWN;
    let mut marked_since: Option<Instant> = None;
    let mut saw_marked = false;
    let last_now = loop {
        let now = ops.field_state().await;
        let matched = now.as_ref().is_some_and(|cur| keys_match(before, cur, text));
        if matched {
            let kb_after = ops.keyboard_keys().await;
            if !keyboard_has_marked_text(&kb_after, Some(kb_before)) {
                return KeyVerifyOutcome::Verified;
            }
            saw_marked = true;
            let first = *marked_since.get_or_insert_with(|| ops.now());
            if ops.now().saturating_duration_since(first) >= MARKED_CONFIRM {
                break now;
            }
        } else {
            marked_since = None;
        }
        if ops.now() >= deadline {
            break now;
        }
        ops.sleep(FIELD_POLL).await;
    };
    // the lengths only: the text may be a password or a code (`secret: true`), the log keeps none of it
    tracing::info!(
        "typed {keys} keys, but {} ({:?} characters, {} before): falling back to paste",
        if saw_marked { "the keyboard still shows uncommitted marked text" } else { "the field doesn't read as typed" },
        last_now.as_ref().map(|s| s.text.chars().count()),
        before.text.chars().count()
    );
    if before.has_selection() {
        // If a selection was active and nothing changed at all, pasting is still safe; otherwise the original selected
        // text was already overwritten and Backspace cannot restore it.
        if last_now.as_ref().is_some_and(|cur| cur == before) {
            return KeyVerifyOutcome::FallbackPaste;
        }
        return KeyVerifyOutcome::Unrestored;
    }
    if take_back(&before.text, keys, ops).await {
        KeyVerifyOutcome::FallbackPaste
    } else {
        KeyVerifyOutcome::Unrestored
    }
}

/// Verifies `native_replace_keys` read-back: the field holds exactly `text` with no active selection and no
/// uncommitted marked text on the keyboard.
pub(super) async fn verify_replaced_keys<Ops: KeyVerifyOps>(
    text: &str,
    kb_before: &ictl_ax::KeyboardKeys,
    ops: &mut Ops,
) -> bool {
    let deadline = ops.now() + KEYS_SHOWN;
    let mut marked_since: Option<Instant> = None;
    let mut saw_marked = false;
    loop {
        if let Some(cur) = ops.field_state().await
            && cur.text == text
            && cur.selected_range.is_none_or(|(_, len)| len == 0)
        {
            let kb_after = ops.keyboard_keys().await;
            if !keyboard_has_marked_text(&kb_after, Some(kb_before)) {
                return true;
            }
            saw_marked = true;
            let first = *marked_since.get_or_insert_with(|| ops.now());
            if ops.now().saturating_duration_since(first) >= MARKED_CONFIRM {
                break;
            }
        } else {
            marked_since = None;
        }
        if ops.now() >= deadline {
            break;
        }
        ops.sleep(FIELD_POLL).await;
    }
    tracing::info!(
        "replaced the field's text with keys, but {}: pasting instead",
        if saw_marked { "the keyboard still shows uncommitted marked text" } else { "it doesn't read as typed" }
    );
    false
}

/// Records a key-typing read-back miss on the current device and logs once when keys are disabled for it.
pub(super) fn record_key_miss(g: &mut Inner) {
    g.dev.key_misses = g.dev.key_misses.saturating_add(1);
    if g.dev.key_misses == KEY_MISSES_MAX {
        tracing::warn!(
            "{}",
            ictl_l10n::log_trf!(
                "这台设备按键输入累计 {} 次读回不符，之后的输入改回全部粘贴，直到重连或重启守护进程",
                "Typed keys didn't read back as expected {} times on this device; falling back to pasting for all text until reconnect or daemon restart",
                KEY_MISSES_MAX
            )
        );
    }
}

/// Ensures an error returned after keys were already sent to the field never reports `Delivery::NotSent`.
pub(super) fn error_after_keys_sent(err: Error) -> Error {
    match err {
        Error::Action { delivery: Delivery::NotSent, message, .. } => {
            Error::action(Delivery::Sent, FailureStage::Send, message)
        }
        other => other,
    }
}

pub(super) enum KeyTypeOutcome {
    Done(crate::error::Result<String>),
    /// Fall back to paste, optionally reusing an already-fetched preflight screen when no keys were sent
    Paste(Option<(ictl_device::ax::AxScreen, Tree)>),
}

enum ReplaceKeys {
    /// Active keyboard is composing/non-Latin; no keys were sent
    Skip,
    /// Replaced and verified as committed text
    Replaced,
    /// Keys were sent, but read-back missed or stayed marked; fall back to paste over whatever is in the field
    FallbackPaste,
    /// HID send error (never swallowed)
    Err(Error),
}

/// What [`take_back`] needs of the phone: the field's text and live selection, asked of it alone, and one Backspace
pub(super) trait TakeBackOps {
    /// The field's text now; None when it can't be read
    fn field_text(&mut self) -> impl std::future::Future<Output = Option<String>>;
    /// The field's text and active selection now; None when it can't be read. A phone that can't tell the selection
    /// leaves it unknown, which [`take_back`] takes as a caret at the end of the text
    fn field_state(&mut self) -> impl std::future::Future<Output = Option<FieldState>> {
        async move { self.field_text().await.map(|text| FieldState { text, selected_range: None }) }
    }
    fn backspace(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn sleep(&mut self, d: Duration) -> impl std::future::Future<Output = ()>;
}

/// Takes back typed keys that didn't read back as typed, one Backspace at a time, so that nothing the field held
/// before (`old`) is deleted: a Backspace goes out only while the field shows `old` followed by more and the deletion
/// the live selection or caret calls for lies wholly in that new text (an app that selects the whole field on a
/// validation failure is not deleted), and the next one only once the field shows the last one. An input method that
/// composes (pinyin) may show the keys as marked letters with spaces, or commit several as fewer characters: the field
/// is followed, not the count of keys. At most `keys` Backspaces (one per key sent). True when the field reads `old`
/// again; false when it can't be read, shows something that doesn't start with `old` (auto-correction changed it), its
/// selection is not safely after `old`, or it doesn't show a Backspace: then nothing more is sent
pub(super) async fn take_back<Ops: TakeBackOps>(old: &str, keys: usize, ops: &mut Ops) -> bool {
    let old_u16 = old.encode_utf16().count();
    let mut now = ops.field_state().await;
    for _ in 0..keys {
        let Some(state) = now.as_ref() else { return false };
        let text = state.text.as_str();
        if text == old {
            return true;
        }
        if !(text.len() > old.len() && text.starts_with(old)) || !backspace_stays_in_suffix(old_u16, state) {
            return false;
        }
        if ops.backspace().await.is_err() {
            return false;
        }
        let was = now.take().map(|s| s.text);
        let mut waited = Duration::ZERO;
        loop {
            now = ops.field_state().await;
            if now.as_ref().map(|s| &s.text) != was.as_ref() || waited >= BACKSPACE_SHOWN {
                break;
            }
            ops.sleep(FIELD_POLL).await;
            waited += FIELD_POLL;
        }
        if now.as_ref().map(|s| &s.text) == was.as_ref() {
            return false;
        }
    }
    now.as_ref().is_some_and(|s| s.text == old)
}

/// Whether the Backspace the field's live selection calls for deletes only text after `old` (in UTF-16 units of the
/// field's value), leaving what the field held before typing untouched: a selection or caret that reaches into `old`,
/// or past the text, is refused. A selection the tree doesn't report is taken as a caret at the end of the text
fn backspace_stays_in_suffix(old_u16: usize, state: &FieldState) -> bool {
    let len = state.text.encode_utf16().count();
    match state.selected_range {
        Some((loc, n)) if n > 0 => loc >= old_u16 && loc.checked_add(n).is_some_and(|end| end <= len),
        Some((loc, _)) => loc > old_u16 && loc <= len,
        None => old_u16 < len,
    }
}

/// After the paste prompt was answered, a field that already showed the text and doesn't change for this long took
/// the paste as it was: the pasted text replaced the same text, selected (Spotlight keeps the last search selected).
/// A paste shows in the field within about half a second of the answer
pub(super) const PASTE_SAME_SETTLE: Duration = Duration::from_millis(1000);
/// After Cmd-V, how long only SpringBoard is looked at for the paste prompt before the app is read too: an app pasting
/// into a web page waits for the prompt's answer, and reading it meanwhile times out and can leave remoteAXService
/// stuck for a while (Safari, iOS 27.2.1: the prompt came 1.2 s after Cmd-V; read at 1 s, the read timed out and
/// the next session's handshake took 16 s). iOS asks for every paste of ours, so this is rarely waited out
const PROMPT_GRACE: Duration = Duration::from_millis(2500);
/// After the paste prompt was answered, at least this long for the text to show in the field (the 5 s of
/// [`PASTE_WAIT`] may be mostly gone by then)
pub(super) const PASTE_AFTER_ANSWER: Duration = Duration::from_millis(2500);
/// The paste prompt takes taps only about a second after it can be read (Safari, iOS 27.2.1: read 0.27 s after Cmd-V,
/// taps at 0.27 and 0.76 s did nothing, the one at 1.23 s answered it): tapped once it was seen this long ago. One that
/// is still there after a tap is tapped again
pub(super) const PROMPT_SHOWN: Duration = Duration::from_millis(800);

/// Backoff between failed AX reads while waiting for a paste prompt or field update (avoids 100% CPU spin)
const PASTE_POLL: Duration = Duration::from_millis(150);

/// Bounded AX poll budget for detecting iOS's "Allow Paste" prompt under `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK`
/// ([`run_native_paste_blind`]). Kept short so stalled custom-rendered apps fast-return with `pending_paste` intact
/// and `Outcome::paste_prompt_unconfirmed = true` for external confirmation.
pub(super) const BLIND_PROMPT_WAIT: Duration = Duration::from_millis(1600);

/// Total per-poll AX budget for bounded blind paste prompt checks (covers connect, frontmost lookup, and SpringBoard
/// / overlay walk without triggering timeout-based CoreDevice tunnel teardown).
const BLIND_AX_WAIT: Duration = Duration::from_millis(800);

/// Human-facing note appended to `type_text` / `replace_text` responses under `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK`
/// when HID `Cmd+V` was sent without confirming iOS's "Allow Paste" prompt; clients act on the structured
/// [`crate::protocol::Outcome::paste_prompt_unconfirmed`] field rather than matching this wording.
pub(super) fn unconfirmed_paste_note(submit: bool) -> String {
    let secs = PASTE_RESTORE_AFTER.as_secs();
    let enter = if submit { ictl_l10n::tr!("，未按回车", ", Return not pressed") } else { "" };
    ictl_l10n::trf!(
        "(未确认「允许粘贴」弹窗，已保留剪贴板 {secs} 秒供外部确认{enter})",
        " (“Allow Paste” prompt not confirmed; clipboard preserved for {secs} s for external confirmation{enter})"
    )
}

/// Home is answered no sooner than this after it was pressed, and no AX request is sent during this window:
/// what Home closes on the home screen animates meanwhile, and reopening `remoteAXService` while an outgoing app is
/// still frontmost lets `axauditd` start a fresh `treeDump` right as the app suspends (deadlocking `axauditd`).
pub(super) const HOME_ANIMATION: Duration = Duration::from_millis(600);

pub(in crate::tools) enum PasteTarget<'a> {
    Append(Option<(ictl_ax::ObjectRef, &'a str)>),
    Replace(ictl_ax::ObjectRef),
}

/// What a paste did, as far as the fields show
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tools) enum Pasted {
    /// A field changed and now holds the text
    Typed,
    /// The field shows the insertion with surrounding whitespace removed.
    Trimmed,
    /// A field held the text before and still does, unchanged: the paste replaced the same text, or didn't go in
    Unchanged,
    /// A password field or custom-drawn field: its value can't be read, though system overlays were read in full or
    /// the paste prompt was already answered
    Unreadable,
    /// No paste prompt was answered, the field could not be read, AND system overlays could not be read in full: an
    /// "Allow Paste" prompt may be waiting unseen, so we cannot claim the paste succeeded or press Return
    OverlaysUnreadable,
    /// No field holds the text
    Missing,
}

/// Result of one [`Daemon::paste_prompt`] check: whether "Allow Paste" is visible, whether an overlay/SpringBoard
/// check ran at all, and whether overlays were complete enough to confirm no paste prompt is hiding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::tools) struct PastePromptCheck {
    pub(in crate::tools) allow: Option<(f64, f64)>,
    pub(in crate::tools) checked: bool,
    pub(in crate::tools) overlays_complete: bool,
}

/// Whether `s` read SpringBoard completely enough to confirm no "Allow Paste" prompt is hiding:
/// when SpringBoard itself is frontmost the prompt lives in `s.app`, otherwise it lives in `s.overlays`.
pub(super) fn overlays_readable_for_prompt(s: &ictl_device::ax::AxScreen) -> bool {
    s.overlays_complete && (!s.springboard_front || s.app_complete)
}

/// What a look at the field after pasting means: done with this outcome, or look again (None). `answered`: how long
/// ago the paste prompt was answered; `overlays_complete`: whether system overlays (or frontmost SpringBoard) were
/// read in full on this iteration; `late`: the time for pasting is up
pub(super) fn paste_outcome(
    seen: Pasted,
    answered: Option<Duration>,
    overlays_complete: bool,
    late: bool,
) -> Option<Pasted> {
    let settled = answered.is_some_and(|t| t >= PASTE_SAME_SETTLE);
    match seen {
        Pasted::Typed | Pasted::Trimmed => Some(seen),
        // only once the prompt was answered: before that, the paste hasn't gone in yet. A field that can't be read
        // won't tell more by waiting (it used to be looked at for all of the 5 s, the phone held meanwhile)
        Pasted::Unchanged | Pasted::Unreadable if settled => Some(seen),
        // never asked: iOS asks for every paste of ours, so nothing may have been pasted at all
        Pasted::Unchanged if late => Some(Pasted::Missing),
        // never asked, field unreadable, and overlays weren't read in full: we cannot rule out an unseen paste prompt
        Pasted::Unreadable if late && answered.is_none() && !overlays_complete => Some(Pasted::OverlaysUnreadable),
        _ if late => Some(seen),
        _ => None,
    }
}

/// Compare only the original focused field's raw value, preserving whitespace. Whitespace the field changed (a
/// single-line field turns a pasted newline into a space) makes it [`Pasted::Trimmed`], not missing
pub(super) fn paste_seen(now: Option<&str>, old: &str, wanted: &str) -> Pasted {
    let Some(now) = now else { return Pasted::Unreadable };
    let shown = input::bare(wanted);
    if input::newly_typed(old, now, wanted) {
        Pasted::Typed
    } else if input::typed_but_whitespace(old, now, wanted) {
        Pasted::Trimmed
    } else if now == old && !shown.is_empty() && input::bare(old).contains(&shown) {
        Pasted::Unchanged
    } else if !shown.is_empty() && input::bare(now).contains(&shown) && !now.starts_with(old) {
        Pasted::Unreadable // a selection may have been replaced
    } else {
        Pasted::Missing
    }
}

pub(super) fn append_seen(
    field: Option<&ictl_ax::Element>,
    object: ictl_ax::ObjectRef,
    old: &str,
    wanted: &str,
) -> Pasted {
    match field {
        Some(f) if f.object == Some(object) => paste_seen(Some(shown_text(f)), old, wanted),
        Some(_) => Pasted::Missing,
        None => Pasted::Unreadable,
    }
}

/// The on-screen keyboard is up: a Keyboard element, or its keys (the keyboard's process reads as the app's own
/// elements at times, then no Keyboard is made of them, `ictl_ax::node`). The Keyboard may have no keys: those of a
/// sheet another process shows (the App Store's "Write a Review") can't be placed on the screen (#502)
pub(super) fn keyboard_up(tree: &Tree) -> bool {
    tree.has_keyboard() || tree.elements.iter().filter(|e| e.kind == "Key").count() >= 8
}

/// Typed text has somewhere to go: the keyboard is up, or a field of another process's sheet is being edited. The keys
/// over such a sheet are at times among SpringBoard's elements only, not the app's (#502); over the app's own fields
/// they always are the app's
pub(in crate::tools) fn takes_typing(screen: &ictl_device::ax::AxScreen, tree: &Tree) -> bool {
    use ictl_ax::node;
    let app = screen.app.first().map(ictl_ax::Element::pid);
    keyboard_up(tree)
        || screen.app.iter().any(|e| Some(e.pid()) != app && node::editing(e) && node::is_text_input(node::kind(e)))
}

/// [`takes_typing`] says no: `what` to do about it, and the way out when the keyboard is there but can't be read
pub(super) fn no_keyboard(what: &str) -> Error {
    let switch = crate::protocol::env::SKIP_KEYBOARD_CHECK;
    Error::preflight(ictl_l10n::trf!(
        "{what}。如果截图里键盘已经开着，是没读到它：可以请用户在设置文件里加 {switch}=1 并重启服务，跳过这项检查（对所有输入生效，之后不再核对输入框内容）",
        "{what}. If a screenshot shows the keyboard is already up, it couldn't be read: the user can set {switch}=1 in the settings file and restart the service to skip this check (it applies to all typing, and fields are no longer read back)"
    ))
}

/// The paste prompt's "Allow Paste" button ("“Notes” would like to paste from “dtpasteboardd”"), when it is up. Known
/// by its text in Chinese and English; in any other language by its place: the prompt's two buttons are Allow and
/// Don't Allow, Allow first (on the left side by side, on top stacked). The prompt is known by the process name in it
pub(super) fn paste_allow(tree: &Tree) -> Option<(f64, f64)> {
    let at = tree.elements.iter().position(|e| e.kind == "Alert")?;
    let alert = &tree.elements[at];
    if !alert.label.contains("dtpasteboardd") {
        return None;
    }
    let r = alert.visible;
    let inside = |e: &&elements::Element| {
        let (x, y) = (e.center.0 as f64, e.center.1 as f64);
        x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h
    };
    let buttons: Vec<_> = tree.elements[at + 1..].iter().filter(|e| e.kind == "Button").filter(inside).collect();
    let named = buttons.iter().find(|e| matches!(e.label.as_str(), "允许粘贴" | "Allow Paste" | "允許貼上"));
    let first = || (buttons.len() == 2).then(|| *buttons.iter().min_by_key(|e| (e.center.1, e.center.0)).unwrap());
    named.copied().or_else(first).map(|e| (e.center.0 as f64, e.center.1 as f64))
}

/// Injectable operations for [`run_native_home_outcome`] so tests pin every ordering invariant (`close_ax` before Home and
/// before the swipe-up fallback, waiting [`HOME_ANIMATION`] after the leave action returns before any AX poll, and
/// leaving `HOME_SETTLE` intact).
pub(super) trait NativeHomeOps: super::LeaveOps {
    fn alert(&mut self) -> impl std::future::Future<Output = crate::error::Result<Option<String>>>;
    fn open_hid(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn press_home(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn swipe_up(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn reached_home(&mut self) -> impl std::future::Future<Output = bool>;
    fn foreground(&mut self) -> impl std::future::Future<Output = String>;
}

/// [`run_native_home_outcome`] without its `app_switch_unconfirmed`, for the tests that pin the order of steps.
#[cfg(test)]
pub(super) async fn run_native_home<Ops: NativeHomeOps>(
    watched: bool,
    ops: Ops,
) -> crate::error::Result<(String, bool)> {
    let (text, alert_reported, _) = run_native_home_outcome(watched, ops).await?;
    Ok((text, alert_reported))
}

/// Core state machine for [`Daemon::native_home`]:
/// 1. Check blocking system alerts first when `!watched` (so Home isn't pressed under an alert).
/// 2. Open the HID session first (case #157: opening an idle HID session takes ~0.6 s and must not consume
///    `HOME_ANIMATION`).
/// 3. Via [`super::close_ax_and_leave`], close `remoteAXService`, press Home, and wait out [`HOME_ANIMATION`]
///    (600 ms after Home returns) without sending any AX request — cancelling any in-flight tap-triggered `treeDump`
///    and avoiding a fresh outgoing-app dump while iOS suspends the app, while also leaving `HOME_SETTLE` untouched.
/// 4. If Home didn't reach SpringBoard, repeat the same `close_ax_and_leave(HOME_ANIMATION)` sequence for the
///    bottom-edge swipe-up fallback.
///
/// Returns `(text, alert_reported, app_switch_unconfirmed)`.
pub(super) async fn run_native_home_outcome<Ops: NativeHomeOps>(
    watched: bool,
    mut ops: Ops,
) -> crate::error::Result<(String, bool, bool)> {
    if !watched && let Some(text) = ops.alert().await? {
        return Ok((
            ictl_l10n::trf!(
                "{},按 Home 不会生效,没有按;{TAP_ALERT}",
                "{}, pressing Home would have no effect, not pressed; {TAP_ALERT_EN}",
                blocking(&text)
            ),
            true,
            true,
        ));
    }
    // the HID session opened first, the wait below counted after the press: opening it (the screen stream, about
    // 0.6 s after the daemon left it idle) used up the whole wait, and an app launched right after a Home on the
    // home screen was sent back there (7 times in 8; 0 in 8 with the session already open)
    ops.open_hid().await?;
    super::close_ax_and_leave(HOME_ANIMATION, &mut ops, async |o| o.press_home().await).await?;
    if ops.reached_home().await {
        return Ok((ictl_l10n::tr!("已按 home", "Pressed home").into(), false, false));
    }
    super::close_ax_and_leave(HOME_ANIMATION, &mut ops, async |o| o.swipe_up().await).await?;
    if ops.reached_home().await {
        let text = ictl_l10n::tr!(
            "已按 home(Home 键没反应,改为从屏幕底部上滑)",
            "Pressed home (the key did nothing, swiped up from the bottom edge instead)"
        );
        return Ok((text.into(), false, false));
    }
    if let Some(text) = ops.alert().await? {
        return Ok((
            ictl_l10n::trf!(
                "{},按 Home 没有生效,先点弹窗上的按钮",
                "{}, pressing Home had no effect; first tap a button on the alert",
                blocking(&text)
            ),
            true,
            true,
        ));
    }
    let app = ops.foreground().await;
    let text = ictl_l10n::trf!(
        "已按 home,但前台还是 {app},先截图看看",
        "Pressed home, but the foreground is still {app}; take a screenshot"
    );
    Ok((text, false, true))
}

struct DaemonNativeHomeOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl super::LeaveOps for DaemonNativeHomeOps<'_> {
    async fn close_ax(&mut self) {
        self.daemon.close_ax(self.g).await;
    }

    async fn sleep(&mut self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

impl NativeHomeOps for DaemonNativeHomeOps<'_> {
    async fn alert(&mut self) -> crate::error::Result<Option<String>> {
        Ok(self.daemon.native_alert(self.g).await?.1)
    }

    async fn open_hid(&mut self) -> crate::error::Result<()> {
        self.daemon.hid(self.g).await?;
        Ok(())
    }

    async fn press_home(&mut self) -> crate::error::Result<()> {
        self.daemon.hid_do(self.g, |h| Box::pin(h.press(Button::Home))).await
    }

    async fn swipe_up(&mut self) -> crate::error::Result<()> {
        let s = self.daemon.screen(self.g).await?;
        let (from, to) = ((s.width / 2.0, s.height - 2.0), (s.width / 2.0, s.height * 0.55));
        self.daemon.hid_do_rotated(self.g, None, move |h| Box::pin(h.drag(from, to, 0.25))).await
    }

    async fn reached_home(&mut self) -> bool {
        self.daemon.native_reached_home(self.g).await
    }

    async fn foreground(&mut self) -> String {
        self.daemon.native_foreground(self.g).await.unwrap_or_default()
    }
}

impl Daemon {
    /// Home, natively: not pressed under a system alert (it would do nothing), and confirmed by the home screen
    /// coming to the front; when the key does nothing, a swipe up from the bottom edge does it. The bool: the text
    /// reports a system alert ([`crate::protocol::Outcome::alert_reported`])
    pub(crate) async fn native_home(&self, g: &mut Inner, watched: bool) -> crate::error::Result<(String, bool, bool)> {
        run_native_home_outcome(watched, DaemonNativeHomeOps { daemon: self, g }).await
    }

    /// Whether the home screen comes to the front within [`HOME_SETTLE`]
    async fn native_reached_home(&self, g: &mut Inner) -> bool {
        let deadline = Instant::now() + HOME_SETTLE;
        loop {
            if self.native_foreground(g).await.is_ok_and(|b| b == SPRINGBOARD) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    /// A tap at a point through HID, the interface's rotation read first
    pub(crate) async fn native_tap(&self, g: &mut Inner, x: f64, y: f64) -> crate::error::Result<()> {
        self.native_tap_with_rotation(g, x, y, None).await
    }

    /// Like [`Self::native_tap`], reusing an already-measured interface `rotation` to avoid a duplicate lockdown query.
    pub(crate) async fn native_tap_with_rotation(
        &self,
        g: &mut Inner,
        x: f64,
        y: f64,
        rotation: Option<Rotation>,
    ) -> crate::error::Result<()> {
        self.hid_do_rotated(g, rotation, move |h| Box::pin(h.tap(x, y))).await
    }

    pub(crate) async fn native_long_press_with_rotation(
        &self,
        g: &mut Inner,
        x: f64,
        y: f64,
        seconds: f64,
        rotation: Option<Rotation>,
    ) -> crate::error::Result<()> {
        self.hid_do_rotated(g, rotation, move |h| Box::pin(h.long_press(x, y, seconds))).await
    }

    /// Typing, natively: the text is pasted, the paste prompt answered, and the field read back before the
    /// pasteboard is put back and Return pressed. As keys only with `IPHONE_CONTROL_TYPE_KEYS`
    /// ([`Self::native_type_keys`]): HID keys follow the keyboard currently active on the phone, so a composing
    /// keyboard (such as Simplified Pinyin) is detected before typing or via marked-text controls during read-back,
    /// and keys that don't read back as committed text are taken back and pasted
    pub(crate) async fn native_type(
        &self,
        g: &mut Inner,
        text: &str,
        submit: bool,
        outcome: &mut crate::protocol::Outcome,
    ) -> crate::error::Result<String> {
        // Always consume `typing_into` here: `dispatch.rs` preserves it across `TypeText`, so going straight to paste
        // (e.g. non-ASCII text with `submit: true`) must not leave a stale field cached.
        let left = g.cache.typing_into.take();
        let initial_preflight = if self.cfg.skip_keyboard_check {
            None
        } else {
            match Box::pin(self.native_type_keys(g, left, text, submit, &mut outcome.field_verified)).await {
                KeyTypeOutcome::Done(done) => return done,
                KeyTypeOutcome::Paste(preflight) => preflight,
            }
        };
        run_native_type_with(
            text,
            submit,
            self.cfg.skip_keyboard_check,
            outcome,
            DaemonNativeTypeOps { daemon: self, g, initial_preflight },
        )
        .await
    }

    /// `IPHONE_CONTROL_TYPE_KEYS`: the keys for `text` in that layout, when it is set, every character has a key, and
    /// keys haven't missed [`KEY_MISSES_MAX`] times on this device
    fn typing_keys(&self, g: &Inner, text: &str) -> Option<Vec<(u64, Option<u64>)>> {
        let layout = self.cfg.type_keys?.keys();
        if text.is_empty() || g.dev.key_misses >= KEY_MISSES_MAX {
            return None;
        }
        text.chars().map(layout).collect()
    }

    /// The field keys go into, its frontmost app element, and its current text + selection without reading the screen:
    /// `left` (the field the last tap by text was on, or the last typing went into) once it is being edited, waited
    /// for until [`EDITING_WAIT`] after that tap (stopping immediately if an unreadable field such as a password field
    /// is being edited); or else the one of the last fresh read's readable text fields that is being edited. Only
    /// while the app that read was of is in front: another app's field may still say it is edited. None: the screen
    /// has to be read
    async fn editing_field(
        &self,
        g: &mut Inner,
        left: Option<(Instant, ictl_ax::ObjectRef)>,
    ) -> Option<(ictl_ax::ObjectRef, ictl_ax::ObjectRef, FieldState)> {
        let app = g.session.tunnel.as_mut()?.ax_frontmost_app(Duration::from_millis(500)).await.ok()?;
        let front = app.pid;
        if let Some((at, object)) = left.filter(|(at, o)| at.elapsed() < TYPING_INTO_FRESH && o.pid == front) {
            loop {
                if let Some(f) = self.ax_typing_element(g, object).await
                    && ictl_ax::node::editing(&f)
                {
                    if f.enabled && ictl_ax::node::is_readable_text_input(ictl_ax::node::kind(&f)) {
                        return Some((app, object, FieldState::from_element(&f)));
                    }
                    // Editing an unreadable (e.g. SecureTextField) or disabled element: don't spin for EDITING_WAIT
                    break;
                }
                if at.elapsed() >= EDITING_WAIT {
                    break;
                }
                tokio::time::sleep(FIELD_POLL).await;
            }
        }
        let fields: Vec<_> = {
            let read = g
                .cache
                .read
                .as_ref()
                .filter(|r| r.pid == front && r.at.elapsed() <= input::KNOWN_READ_MAX && !r.refs.is_empty())?;
            read.refs.iter().filter(|r| ictl_ax::node::is_readable_text_input(r.kind)).map(|r| r.object).collect()
        };
        if fields.len() > ASK_FIELDS {
            return None;
        }
        for object in fields {
            if let Some(f) = self.ax_typing_element(g, object).await
                && ictl_ax::node::editing(&f)
                && f.enabled
                && ictl_ax::node::is_readable_text_input(ictl_ax::node::kind(&f))
            {
                return Some((app, object, FieldState::from_element(&f)));
            }
        }
        None
    }

    /// Replacing the field's text with keys: checks that the active keyboard isn't composing, then selects all, types
    /// over the selection, and reads back (rejecting uncommitted marked text). HID send errors are propagated instead
    /// of swallowed.
    async fn native_replace_keys(
        &self,
        g: &mut Inner,
        app: ictl_ax::ObjectRef,
        target: ictl_ax::ObjectRef,
        text: &str,
        keys: Vec<(u64, Option<u64>)>,
    ) -> ReplaceKeys {
        let kb_before = self.ax_keyboard_keys(g, app).await;
        if let Some(why) = keyboard_composes(&kb_before) {
            tracing::debug!("active keyboard is composing/non-Latin ({why:?}), pasting replacement instead");
            return ReplaceKeys::Skip;
        }
        if let Err(e) = self.hid_do(g, |h| Box::pin(h.select_all())).await {
            return ReplaceKeys::Err(e);
        }
        if let Err(e) = self.hid_do(g, move |h| Box::pin(h.type_usages(keys, KEY_GAP))).await {
            let e = error_after_keys_sent(e);
            let msg = ictl_l10n::trf!(
                "{e}（按键替换已开始发送，输入框原文字可能已被改写）",
                "{e} (key replacement was already being sent; the original text may have been overwritten)"
            );
            return ReplaceKeys::Err(e.with_message(msg));
        }
        let mut ops = KeysBack { daemon: self, g, app, object: target };
        if verify_replaced_keys(text, &kb_before, &mut ops).await {
            return ReplaceKeys::Replaced;
        }
        record_key_miss(g);
        ReplaceKeys::FallbackPaste
    }

    /// `IPHONE_CONTROL_TYPE_KEYS`: text that layout's keys can give is typed as keys and the field read back, 0.2 to
    /// 0.5 s where a paste takes 3 to 5 s (its prompt takes no tap for a second). Only into a readable field, and only
    /// when the active keyboard is not composing/marked. Falls back cleanly to paste (reusing any preflight screen
    /// snapshot when no keys were sent) when not eligible or after [`take_back`] restores the field. Return is pressed
    /// only after the field read back as committed text.
    pub(super) async fn native_type_keys(
        &self,
        g: &mut Inner,
        left: Option<(Instant, ictl_ax::ObjectRef)>,
        text: &str,
        submit: bool,
        field_verified: &mut Option<bool>,
    ) -> KeyTypeOutcome {
        if self.cfg.skip_keyboard_check {
            return KeyTypeOutcome::Paste(None);
        }
        let Some(keys) = self.typing_keys(g, text) else {
            return KeyTypeOutcome::Paste(None);
        };
        let n = keys.len();
        // the field being edited is asked alone ([`Self::editing_field`]); when that doesn't tell, the screen is read
        // once and reused on paste fallback so password/custom fields and missing-keyboard errors don't read twice
        let (app, object, before_state, preflight_snap) = match self.editing_field(g, left).await {
            Some((app, object, state)) => (app, object, state, None),
            None => {
                let (before, tree) =
                    match (DaemonNativeTypeOps { daemon: self, g, initial_preflight: None }).preflight_screen().await {
                        Ok(pair) => pair,
                        Err(e) => return KeyTypeOutcome::Done(Err(e)),
                    };
                if !keyboard_up(&tree) {
                    return KeyTypeOutcome::Paste(Some((before, tree)));
                }
                let Some(app) = before.app.first().and_then(|e| e.object) else {
                    return KeyTypeOutcome::Paste(Some((before, tree)));
                };
                let Some((object, fallback_state)) =
                    focused_text_field(&before).and_then(|f| Some((f.object?, FieldState::from_element(f))))
                else {
                    return KeyTypeOutcome::Paste(Some((before, tree)));
                };
                // One 10 ms query fetches `SELECTED_TEXT_RANGE` so typing over selected text (e.g. Spotlight) knows
                // the exact expected value
                let state = match self.ax_typing_element(g, object).await {
                    Some(f)
                        if f.focused && f.enabled && ictl_ax::node::is_readable_text_input(ictl_ax::node::kind(&f)) =>
                    {
                        FieldState::from_element(&f)
                    }
                    _ => fallback_state,
                };
                (app, object, state, Some((before, tree)))
            }
        };
        let kb_before = self.ax_keyboard_keys(g, app).await;
        if let Some(why) = keyboard_composes(&kb_before) {
            tracing::debug!("active keyboard is composing/non-Latin ({why:?}), pasting instead");
            return KeyTypeOutcome::Paste(preflight_snap);
        }
        if let Err(e) = self.hid_do(g, move |h| Box::pin(h.type_usages(keys, KEY_GAP))).await {
            return KeyTypeOutcome::Done(Err(e));
        }
        let outcome = {
            let mut ops = KeysBack { daemon: self, g, app, object };
            verify_typed_keys(&before_state, text, n, &kb_before, &mut ops).await
        };
        match outcome {
            KeyVerifyOutcome::Verified => {}
            KeyVerifyOutcome::FallbackPaste => {
                record_key_miss(g);
                return KeyTypeOutcome::Paste(None);
            }
            KeyVerifyOutcome::Unrestored => {
                record_key_miss(g);
                return KeyTypeOutcome::Done(Err(Error::readback(ictl_l10n::trf!(
                    "按键输入了 {n} 个字符，但输入框里不是这段文字，也没能撤回；没有按回车，请查看屏幕",
                    "Typed {n} characters as keys, but the field doesn't show them and they couldn't be taken back; Return not pressed, inspect the screen"
                ))));
            }
        }
        *field_verified = Some(true);
        // Return may send the form or move the focus on: the field is looked for again then
        g.cache.typing_into = (!submit).then(|| (Instant::now(), object));
        if submit && let Err(e) = self.hid_do(g, |h| Box::pin(async move { h.type_ascii("\n").await })).await {
            return KeyTypeOutcome::Done(Err(Error::action(
                Delivery::Sent,
                FailureStage::Send,
                ictl_l10n::trf!("文字已输入,按回车失败:{e}", "Text typed, pressing Return failed: {e}"),
            )));
        }
        KeyTypeOutcome::Done(Ok(ictl_l10n::trf!(
            "已输入 {n} 个字符(按键){}",
            "Typed {n} characters (as keys){}",
            if submit { ictl_l10n::tr!(",并按了回车", " and pressed Return") } else { "" }
        )))
    }

    /// Replaces a single focused, readable field natively ([`Daemon::replace_text`]). Verifies the full value before
    /// sending Return. When `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` is enabled, bypasses pre-paste AX completely (so
    /// walking custom-rendered UIs never dismisses the active keyboard) and runs `Cmd+A` followed by HID Backspace
    /// (`0x2A`) or blind clipboard paste without claiming verified readback.
    pub(crate) async fn native_replace(
        &self,
        g: &mut Inner,
        text: &str,
        submit: bool,
        outcome: &mut crate::protocol::Outcome,
    ) -> crate::error::Result<(String, Delivery)> {
        // Always consume `typing_into` here so paste replacements don't leave a stale field cached
        let left = g.cache.typing_into.take();
        if self.cfg.skip_keyboard_check {
            // Bypass pre-paste AX completely: walking custom-rendered UIs via `remoteAXService` can dismiss the active
            // keyboard before `Cmd+A` + Backspace/paste runs.
            return run_native_replace_blind(
                text,
                submit,
                outcome,
                DaemonNativeTypeOps { daemon: self, g, initial_preflight: None },
            )
            .await;
        }
        // `IPHONE_CONTROL_TYPE_KEYS`, for text keys can give: the field being edited is asked alone
        // ([`Self::editing_field`]); when that doesn't tell, the screen is read
        let mut keys = self.typing_keys(g, text);
        let known = match keys {
            Some(_) => self.editing_field(g, left).await,
            None => None,
        };
        let (before, app, target, old) = match known {
            Some((app, object, state)) => (None, Some(app), object, state.text),
            None => {
                let before = self.ax_snapshot(g, self.ax_wait(), false).await.map_err(Error::preflight)?;
                let tree = self.snapshot_tree(g, &before).await.map_err(Error::preflight)?;
                if !takes_typing(&before, &tree) {
                    return Err(no_keyboard(ictl_l10n::tr!(
                        "屏幕上没有键盘，先点一下要替换的输入框",
                        "No keyboard on screen; tap the field you want to replace first"
                    )));
                }
                // the keys can't be read, so neither can whether they compose (Pinyin): paste
                if !keyboard_up(&tree) {
                    keys = None;
                }
                let app = before.app.first().and_then(|e| e.object);
                let (target, old) = focused_text_field(&before)
                    .and_then(|f| Some((f.object?, shown_text(f).to_owned())))
                    .ok_or_else(|| {
                        ictl_l10n::tr!(
                            "无法确认当前聚焦的是可读的普通输入框，没有替换文字",
                            "Couldn't identify a readable focused text field; no text was replaced"
                        )
                    })
                    .map_err(Error::preflight)?;
                (Some(before), app, target, old)
            }
        };
        let mut keyed = false;
        if old != text {
            let key_res = match (keys, app) {
                (Some(keys), Some(app)) => self.native_replace_keys(g, app, target, text, keys).await,
                _ => ReplaceKeys::Skip,
            };
            let result = match key_res {
                ReplaceKeys::Replaced => {
                    keyed = true;
                    Ok(())
                }
                ReplaceKeys::Err(e) => Err(e),
                ReplaceKeys::Skip | ReplaceKeys::FallbackPaste => {
                    let keys_sent = matches!(key_res, ReplaceKeys::FallbackPaste);
                    async {
                        // Keys that didn't read back may have moved the focus on: select all and paste there would
                        // overwrite the text of the field that took it, so the original one is confirmed focused first,
                        // and the same snapshot is reused as `before` for the paste fallback.
                        let before = if keys_sent
                            && let Some(app) = app
                        {
                            let screen = self.ax_snapshot(g, self.ax_wait(), true).await.map_err(|e| {
                                Error::action(Delivery::Sent, FailureStage::Send, e)
                            })?;
                            if !replacement_target_focused(&screen, app, target)
                                || self.snapshot_tree(g, &screen).await?.alert().is_some()
                            {
                                return Err(Error::readback(ictl_l10n::tr!(
                                    "按键替换后焦点已离开原输入框或被弹窗遮挡，没有再选择或粘贴，请查看手机界面",
                                    "The original field lost focus (or an alert came up) after the key replacement, so nothing more was selected or pasted; inspect the screen"
                                )));
                            }
                            screen
                        } else {
                            match before {
                                Some(b) => b,
                                None => self.ax_snapshot(g, self.ax_wait(), false).await.map_err(|e| {
                                    if keys_sent {
                                        Error::action(Delivery::Sent, FailureStage::Send, e)
                                    } else {
                                        Error::preflight(e)
                                    }
                                })?,
                            }
                        };
                        self.hid_do(g, |h| Box::pin(h.select_all())).await?;
                        let seen = if text.is_empty() {
                            // emptying: Delete takes the selection, nothing is pasted (no paste prompt)
                            self.hid_do(g, |h| Box::pin(h.delete_backward())).await?;
                            self.native_field_emptied(g, target).await.map_err(Error::readback)?
                        } else {
                            self.native_paste(g, text, &before, PasteTarget::Replace(target)).await?.0
                        };
                        if seen != Pasted::Typed {
                            return Err(Error::readback(ictl_l10n::tr!(
                                "替换后无法核对输入框全文，未按回车；请查看手机界面",
                                "Couldn't verify the full field value after the replacement; Return was not pressed"
                            )));
                        }
                        Ok(())
                    }
                    .await
                    .map_err(|e| {
                        if keys_sent {
                            let e = error_after_keys_sent(e);
                            let msg = ictl_l10n::trf!(
                                "{e}（先前的按键替换已发出，输入框原文字可能已被改写）",
                                "{e} (an earlier key replacement was already sent; the original text may have been overwritten)"
                            );
                            e.with_message(msg)
                        } else {
                            e
                        }
                    })
                }
            };
            if let Err(err) = result {
                if let Err(cause) = self.collapse_field_selection(g, target).await {
                    let message = ictl_l10n::trf!(
                        "{err}（无法收起原输入框的选区，请在重试前查看屏幕：{cause}）",
                        "{err} (couldn't collapse the original selection; inspect the screen before retrying: {cause})"
                    );
                    return Err(err.with_message(message));
                }
                return Err(err);
            }
        }
        if submit {
            self.hid_do(g, |h| Box::pin(h.type_ascii("\n")))
                .await
                .map_err(|e| if old == text { e } else { Error::action(Delivery::Sent, FailureStage::Send, e) })?;
        }
        // Return may send the form or move the focus on: the field is looked for again then
        if self.cfg.type_keys.is_some() {
            g.cache.typing_into = (!submit).then(|| (Instant::now(), target));
        }
        let delivery = if old != text || submit { Delivery::Sent } else { Delivery::NotSent };
        let note = if keyed { ictl_l10n::tr!("(按键)", " (as keys)") } else { "" };
        outcome.field_verified = Some(true);
        Ok((input::replaced(text, submit, note), delivery))
    }

    /// After select all and Delete: `target` reads as empty within [`CLEAR_WAIT`]
    async fn native_field_emptied(&self, g: &mut Inner, target: ictl_ax::ObjectRef) -> crate::error::Result<Pasted> {
        let deadline = Instant::now() + CLEAR_WAIT;
        loop {
            let screen = self.ax_snapshot(g, self.ax_wait(), false).await?;
            let seen = replacement_seen(&screen, target, "");
            if seen == Pasted::Typed || Instant::now() >= deadline {
                return Ok(seen);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn collapse_field_selection(&self, g: &mut Inner, target: ictl_ax::ObjectRef) -> crate::error::Result<()> {
        let screen = self.ax_snapshot(g, self.ax_wait(), true).await?;
        if focused_text_field(&screen).and_then(|f| f.object) != Some(target)
            || self.snapshot_tree(g, &screen).await?.alert().is_some()
        {
            return Err(ictl_l10n::tr!("输入焦点已改变或被弹窗遮挡", "Focus changed or an alert is in front").into());
        }
        self.hid_do(g, |h| Box::pin(h.collapse_selection())).await
    }

    /// Answer the system paste prompt and verify the requested edit before restoring the clipboard.
    /// `before`: the screen read before pasting (its app, which SpringBoard's elements are put over when looking for
    /// the prompt alone: [`Self::paste_prompt`])
    async fn native_paste(
        &self,
        g: &mut Inner,
        text: &str,
        before: &ictl_device::ax::AxScreen,
        target: PasteTarget<'_>,
    ) -> crate::error::Result<(Pasted, bool)> {
        run_native_paste(text, before, target, &mut DaemonNativeTypeOps { daemon: self, g, initial_preflight: None })
            .await
    }

    /// The paste prompt's "Allow Paste" ([`paste_allow`]) without reading the app pasted into, which may be stuck
    /// waiting for the answer (a web page). Another app in front (Safari: the prompt puts SpringBoard there) is read
    /// as the app with overlays enabled (zero extra RPCs when SpringBoard is front, heals a stale SpringBoard PID
    /// immediately if SpringBoard restarted); with the same app in front, SpringBoard's elements over it, put over
    /// `before`'s (Notes: the prompt is one of them).
    ///
    /// Uses [`Self::ax_frontmost_pid_typed`] (keeping the 1 s Safari-hang budget) so tunnel/write timeouts drop and
    /// rebuild the tunnel without restarting `axauditd`, while preserving [`super::ax::AxRetryErr`] for
    /// [`Self::unstick_ax_while_pasting`].
    async fn paste_prompt(
        &self,
        g: &mut Inner,
        before: &ictl_device::ax::AxScreen,
    ) -> Result<PastePromptCheck, super::ax::AxRetryErr> {
        run_paste_prompt(before, DaemonPastePromptOps { daemon: self, g }).await
    }

    /// remoteAXService stopped answering after a paste (Safari, iOS 27.2.1, the first paste after the phone sat idle
    /// for minutes: from Cmd-V on, not even the app in front is answered, so the prompt can't be found and the paste
    /// never goes in). axauditd is restarted once ([`Self::restart_stuck_ax`]) and only when `err` is
    /// `DeviceError::AxUnanswered` or `DeviceError::AxEmpty`, after which the prompt reads at once; its elements get
    /// new references, so the field is then known as the focused one (`renewed`). Whether it was restarted now
    pub(super) async fn unstick_ax_while_pasting(
        &self,
        g: &mut Inner,
        renewed: &mut bool,
        err: &super::ax::AxRetryErr,
    ) -> bool {
        let Some((kind, why)) = err.ax_stuck() else {
            return false;
        };
        tracing::debug!("reading the screen after pasting: {why}");
        if *renewed {
            return false;
        }
        let Some(device) = g.conn.device().cloned() else { return false };
        *renewed = Box::pin(self.restart_stuck_ax(g, &device, kind, &why)).await;
        *renewed
    }
}

/// Filters frontmost-app lookup errors during [`Daemon::paste_prompt`]: surfaces `AxUnanswered`/`AxEmpty`,
/// tunnel/write timeouts, and tunnel-open failures to the paste loop, while ignoring protocol errors (e.g. "no
/// frontmost app") and disconnects so polling continues as `Ok(None)`.
pub(super) fn frontmost_retry_to_paste_err(err: super::ax::AxRetryErr) -> Option<super::ax::AxRetryErr> {
    match err {
        super::ax::AxRetryErr::Op(
            DeviceError::AxUnanswered { .. } | DeviceError::AxEmpty(_) | DeviceError::Timeout(_),
        )
        | super::ax::AxRetryErr::Tunnel(_) => Some(err),
        super::ax::AxRetryErr::NotConnected => {
            tracing::debug!("paste prompt: the app in front: phone not connected");
            None
        }
        super::ax::AxRetryErr::Op(other) => {
            tracing::debug!("paste prompt: the app in front: {other}");
            None
        }
    }
}

pub(super) fn focused_text_field(screen: &ictl_device::ax::AxScreen) -> Option<&ictl_ax::Element> {
    let mut fields = screen.app.iter().filter(|e| {
        // Raw AX retains focus and exact text, including whitespace. The element tree has been normalized for display.
        e.focused && matches!(ictl_ax::node::kind(e), "TextField" | "TextView" | "SearchField" | "SecureTextField")
    });
    let f = fields.next()?;
    (fields.next().is_none() && f.enabled && f.visible && ictl_ax::node::kind(f) != "SecureTextField").then_some(f)
}

/// What a field holds: an empty field reads its placeholder as its value natively (Spotlight's empty field reads
/// «搜索»), so that counts as empty. A field holding exactly its placeholder's words reads as empty too: rare, and
/// replacing it with other text still works (only emptying it is then taken as done already)
fn shown_text(f: &ictl_ax::Element) -> &str {
    if !f.placeholder.is_empty() && f.value == f.placeholder { "" } else { &f.value }
}

pub(super) fn replacement_seen(screen: &ictl_device::ax::AxScreen, target: ictl_ax::ObjectRef, text: &str) -> Pasted {
    if focused_text_field(screen).is_some_and(|f| f.object == Some(target) && shown_text(f) == text) {
        Pasted::Typed
    } else {
        Pasted::Missing
    }
}

/// Whether `target` is still the focused readable text field of the frontmost app `app` in `screen`. Keys that
/// replaced a field's text may have moved the focus on: selecting all and pasting again would then overwrite the
/// text of whichever field took it
pub(super) fn replacement_target_focused(
    screen: &ictl_device::ax::AxScreen,
    app: ictl_ax::ObjectRef,
    target: ictl_ax::ObjectRef,
) -> bool {
    screen.app_pid == app.pid && focused_text_field(screen).and_then(|f| f.object) == Some(target)
}

pub(super) trait PastePromptOps {
    fn frontmost_pid(&mut self) -> impl std::future::Future<Output = std::result::Result<i64, super::ax::AxRetryErr>>;
    fn snapshot_app_with_overlays(
        &mut self,
    ) -> impl std::future::Future<Output = std::result::Result<ictl_device::ax::AxScreen, super::ax::AxRetryErr>>;
    fn fetch_overlays(
        &mut self,
        app_pid: i64,
    ) -> impl std::future::Future<Output = Option<ictl_device::ax::AxOverlays>>;
    fn snapshot_tree(&mut self, s: &ictl_device::ax::AxScreen) -> impl std::future::Future<Output = Option<Tree>>;
}

struct DaemonPastePromptOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl PastePromptOps for DaemonPastePromptOps<'_> {
    async fn frontmost_pid(&mut self) -> std::result::Result<i64, super::ax::AxRetryErr> {
        self.daemon.ax_frontmost_pid_typed(self.g, Duration::from_secs(1), false).await
    }

    async fn snapshot_app_with_overlays(
        &mut self,
    ) -> std::result::Result<ictl_device::ax::AxScreen, super::ax::AxRetryErr> {
        self.daemon.ax_snapshot_typed(self.g, self.daemon.ax_wait(), true, false).await
    }

    async fn fetch_overlays(&mut self, app_pid: i64) -> Option<ictl_device::ax::AxOverlays> {
        Some(self.g.session.tunnel.as_mut()?.ax_overlays_report(app_pid).await)
    }

    async fn snapshot_tree(&mut self, s: &ictl_device::ax::AxScreen) -> Option<Tree> {
        self.daemon.snapshot_tree(self.g, s).await.ok()
    }
}

pub(super) async fn run_paste_prompt<Ops: PastePromptOps>(
    before: &ictl_device::ax::AxScreen,
    mut ops: Ops,
) -> std::result::Result<PastePromptCheck, super::ax::AxRetryErr> {
    let s = match ops.frontmost_pid().await {
        Ok(pid) if pid != before.app_pid => ops.snapshot_app_with_overlays().await?,
        Ok(_) => {
            let Some(overlays) = ops.fetch_overlays(before.app_pid).await else {
                return Ok(PastePromptCheck { allow: None, checked: false, overlays_complete: false });
            };
            // When SpringBoard itself is frontmost the paste dialog lives inside `before.app`; for any other app,
            // `before.app` predates Cmd-V and cannot hold the new paste prompt, so keep only its root element for
            // screen-size framing instead of cloning and re-rendering the entire app tree on every overlay poll.
            let is_sb = overlays.springboard_pid == Some(before.app_pid);
            let app = if is_sb { before.app.clone() } else { before.app.first().cloned().into_iter().collect() };
            let mut s = ictl_device::ax::AxScreen {
                app,
                app_complete: before.app_complete,
                app_cutoff: before.app_cutoff,
                overlays: Vec::new(),
                overlays_complete: true,
                overlays_cutoff: None,
                app_pid: before.app_pid,
                springboard_front: before.springboard_front,
                at: before.at,
            };
            s.apply_overlays(overlays);
            s
        }
        Err(err) => match frontmost_retry_to_paste_err(err) {
            Some(e) => return Err(e),
            None => return Ok(PastePromptCheck { allow: None, checked: false, overlays_complete: false }),
        },
    };
    let tree = ops.snapshot_tree(&s).await;
    let allow = tree.as_ref().and_then(paste_allow);
    let overlays_complete = tree.is_some() && overlays_readable_for_prompt(&s);
    Ok(PastePromptCheck { allow, checked: true, overlays_complete })
}

pub(in crate::tools) trait NativePasteOps {
    /// Puts back the pasteboard an earlier paste saved: does nothing when nothing is pending, so the phone's own
    /// clipboard is never overwritten before a paste that then fails.
    fn restore_pasteboard(&mut self) -> impl std::future::Future<Output = ()>;
    /// Cleanup after this paste went out; a secret must not be left on the phone (`restore_pasteboard` otherwise)
    fn scrub_pasteboard(&mut self) -> impl std::future::Future<Output = ()> {
        async { self.restore_pasteboard().await }
    }
    fn send_paste(&mut self, text: &str) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn paste_prompt(
        &mut self,
        before: &ictl_device::ax::AxScreen,
    ) -> impl std::future::Future<Output = std::result::Result<PastePromptCheck, super::ax::AxRetryErr>>;
    /// Lightweight SpringBoard-only paste-prompt check used under `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` (never walks
    /// the frontmost app).
    fn paste_prompt_blind(
        &mut self,
    ) -> impl std::future::Future<Output = std::result::Result<PastePromptCheck, super::ax::AxRetryErr>> {
        async { Ok(PastePromptCheck { allow: None, checked: false, overlays_complete: false }) }
    }
    fn snapshot_screen(
        &mut self,
        overlays: bool,
    ) -> impl std::future::Future<
        Output = crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), super::ax::AxRetryErr>>,
    >;
    fn unstick_ax(
        &mut self,
        renewed: &mut bool,
        err: &super::ax::AxRetryErr,
    ) -> impl std::future::Future<Output = bool>;
    fn tap_prompt(&mut self, x: f64, y: f64) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn now(&self) -> Instant;
    fn sleep(&mut self, dur: Duration) -> impl std::future::Future<Output = ()>;
    /// Whether the daemon is shutting down; when `true`, paste wait loops abort immediately so `restore_pasteboard`
    /// runs before the shutdown connection drain expires.
    fn shutting_down(&self) -> bool {
        false
    }
}

pub(super) trait NativeTypeOps: NativePasteOps {
    fn preflight_screen(
        &mut self,
    ) -> impl std::future::Future<Output = crate::error::Result<(ictl_device::ax::AxScreen, Tree)>>;
    fn press_return(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
}

pub(super) trait NativeReplaceBlindOps: NativePasteOps {
    fn select_all(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn delete_backward(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
    fn press_return(&mut self) -> impl std::future::Future<Output = crate::error::Result<()>>;
}

/// The field typed keys went into ([`Daemon::native_type_keys`], [`Daemon::native_replace_keys`]): read back with
/// selection & keyboard marked-text checks, and keys taken back ([`take_back`])
struct KeysBack<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    app: ictl_ax::ObjectRef,
    object: ictl_ax::ObjectRef,
}

impl TakeBackOps for KeysBack<'_> {
    async fn field_text(&mut self) -> Option<String> {
        TakeBackOps::field_state(self).await.map(|s| s.text)
    }

    async fn field_state(&mut self) -> Option<FieldState> {
        // Once `object` has already been confirmed as the active target (via `editing_field` or `focused_text_field`),
        // read-back accepts `focused && enabled && readable` even for fields that don't expose `IS_EDITING`.
        if let Some(f) = self.daemon.ax_typing_element(self.g, self.object).await
            && f.focused
            && f.enabled
            && ictl_ax::node::is_readable_text_input(ictl_ax::node::kind(&f))
        {
            return Some(FieldState::from_element(&f));
        }
        // the field asked alone doesn't say: the screen's focused field, if it is this one
        let s = self.daemon.ax_snapshot(self.g, self.daemon.ax_wait(), false).await.ok()?;
        focused_text_field(&s).filter(|f| f.object == Some(self.object)).map(FieldState::from_element)
    }

    async fn backspace(&mut self) -> crate::error::Result<()> {
        let key = vec![(ictl_device::hid::KEY_BACKSPACE, None)];
        self.daemon.hid_do(self.g, move |h| Box::pin(h.type_usages(key, Duration::ZERO))).await
    }

    async fn sleep(&mut self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

impl KeyVerifyOps for KeysBack<'_> {
    async fn keyboard_keys(&mut self) -> ictl_ax::KeyboardKeys {
        self.daemon.ax_keyboard_keys(self.g, self.app).await
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct DaemonNativeTypeOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
    /// Optional already-fetched preflight screen from [`Daemon::native_type_keys`] when falling back to paste without
    /// having sent any keys (avoids reading the screen twice for password fields, custom fields, or missing keyboard).
    initial_preflight: Option<(ictl_device::ax::AxScreen, Tree)>,
}

impl NativePasteOps for DaemonNativeTypeOps<'_> {
    async fn restore_pasteboard(&mut self) {
        self.daemon.restore_pasteboard(self.g, false).await;
    }

    async fn send_paste(&mut self, text: &str) -> crate::error::Result<()> {
        self.daemon.hid(self.g).await.map_err(|e| Error::action(Delivery::NotSent, FailureStage::Connect, e))?;
        let r = Box::pin(self.g.session.tunnel.as_mut().expect("hid() 刚建好隧道").paste_text(text)).await;
        self.g.session.hid.used = Some(Instant::now());
        let pending = match r {
            Ok(p) => p,
            Err(e @ (DeviceError::InvalidInput(_) | DeviceError::PasteNotSent(_))) => return Err(Error::preflight(e)),
            Err(e) => {
                self.daemon.drop_tunnel(self.g).await;
                return Err(Error::action(
                    Delivery::Unknown,
                    FailureStage::Send,
                    ictl_l10n::trf!("粘贴失败:{e}", "Paste failed: {e}"),
                ));
            }
        };
        self.g.dev.pending_paste = pending.map(|p| (Instant::now(), p));
        Ok(())
    }

    async fn paste_prompt(
        &mut self,
        before: &ictl_device::ax::AxScreen,
    ) -> std::result::Result<PastePromptCheck, super::ax::AxRetryErr> {
        self.daemon.paste_prompt(self.g, before).await
    }

    async fn paste_prompt_blind(&mut self) -> std::result::Result<PastePromptCheck, super::ax::AxRetryErr> {
        let s = self.daemon.ax_alert_snapshot_bounded(self.g, BLIND_AX_WAIT).await?;
        let tree = self.daemon.snapshot_tree(self.g, &s).await.ok();
        let allow = tree.as_ref().and_then(paste_allow);
        let overlays_complete = tree.is_some() && overlays_readable_for_prompt(&s);
        Ok(PastePromptCheck { allow, checked: true, overlays_complete })
    }

    async fn snapshot_screen(
        &mut self,
        overlays: bool,
    ) -> crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), super::ax::AxRetryErr>> {
        match self.daemon.ax_snapshot_typed(self.g, self.daemon.ax_wait(), overlays, false).await {
            Ok(s) => {
                let tree = self.daemon.snapshot_tree(self.g, &s).await.map_err(Error::readback)?;
                Ok(Ok((s, tree)))
            }
            Err(err) => Ok(Err(err)),
        }
    }

    async fn unstick_ax(&mut self, renewed: &mut bool, err: &super::ax::AxRetryErr) -> bool {
        self.daemon.unstick_ax_while_pasting(self.g, renewed, err).await
    }

    async fn tap_prompt(&mut self, x: f64, y: f64) -> crate::error::Result<()> {
        self.daemon.native_tap(self.g, x, y).await
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    async fn sleep(&mut self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

impl NativeTypeOps for DaemonNativeTypeOps<'_> {
    async fn preflight_screen(&mut self) -> crate::error::Result<(ictl_device::ax::AxScreen, Tree)> {
        if let Some(cached) = self.initial_preflight.take() {
            return Ok(cached);
        }
        let before = self.daemon.ax_snapshot(self.g, self.daemon.ax_wait(), false).await.map_err(Error::preflight)?;
        let tree = self.daemon.snapshot_tree(self.g, &before).await.map_err(Error::preflight)?;
        Ok((before, tree))
    }

    async fn press_return(&mut self) -> crate::error::Result<()> {
        self.daemon.hid_do(self.g, |h| Box::pin(async move { h.type_ascii("\n").await })).await
    }
}

impl NativeReplaceBlindOps for DaemonNativeTypeOps<'_> {
    async fn select_all(&mut self) -> crate::error::Result<()> {
        self.daemon.hid_do(self.g, |h| Box::pin(h.select_all())).await
    }

    async fn delete_backward(&mut self) -> crate::error::Result<()> {
        self.daemon.hid_do(self.g, |h| Box::pin(h.delete_backward())).await
    }

    async fn press_return(&mut self) -> crate::error::Result<()> {
        NativeTypeOps::press_return(self).await
    }
}

pub(in crate::tools) async fn run_native_paste<Ops: NativePasteOps>(
    text: &str,
    before: &ictl_device::ax::AxScreen,
    target: PasteTarget<'_>,
    ops: &mut Ops,
) -> crate::error::Result<(Pasted, bool)> {
    // a paste through the WDA-down path may still wait to be put back
    ops.restore_pasteboard().await;
    ops.send_paste(text).await?;
    let result = async {
        let pasted = ops.now();
        let mut deadline = pasted + PASTE_WAIT;
        // when the paste prompt was last answered, and when it was first seen
        let mut answered: Option<Instant> = None;
        let mut seen: Option<Instant> = None;
        // axauditd was restarted meanwhile: the elements have new references, the field is the focused one
        let mut renewed = false;
        let shutdown_err = || {
            Error::readback(ictl_l10n::tr!(
                "守护进程正在退出，已中止粘贴等待并清理剪贴板；请先查看屏幕再决定下一步",
                "Daemon is shutting down; aborted paste wait and scrubbed the pasteboard — inspect the screen before continuing"
            ))
        };
        let typed = loop {
            if ops.shutting_down() {
                return Err(shutdown_err());
            }
            let late = ops.now() >= deadline;
            // Check SpringBoard via lightweight `paste_prompt` on every iteration (even after `answered`):
            // an app pasting into a web page waits for the prompt and hangs full AX reads, and if a prompt
            // stayed up or reappeared after the first tap, catching it here avoids blocking `ax_snapshot_with`
            // AND lets `ax_snapshot_with` below skip the redundant overlay walk (`overlays: false`).
            let prompt_check = match ops.paste_prompt(before).await {
                Ok(p) => p,
                Err(err) => {
                    if ops.shutting_down() {
                        return Err(shutdown_err());
                    }
                    if !ops.unstick_ax(&mut renewed, &err).await && late {
                        return Err(Error::readback(err.into_read_error()));
                    }
                    ops.sleep(PASTE_POLL).await;
                    continue;
                }
            };
            if ops.shutting_down() {
                return Err(shutdown_err());
            }
            let mut prompt = prompt_check.allow;
            let mut overlays_ok = prompt_check.overlays_complete;
            if prompt.is_none()
                && answered.is_none()
                && ops.now().saturating_duration_since(pasted) < PROMPT_GRACE
                && !late
            {
                ops.sleep(PASTE_POLL).await;
                continue;
            }
            let mut screen = None;
            if prompt.is_none() {
                match ops.snapshot_screen(!prompt_check.checked).await? {
                    Ok((s, tree)) => {
                        prompt = paste_allow(&tree);
                        if !prompt_check.checked || s.springboard_front {
                            overlays_ok = overlays_readable_for_prompt(&s);
                        }
                        screen = Some(s);
                    }
                    // `unstick_ax_while_pasting` restarts `axauditd` only for `AxUnanswered`/`AxEmpty`;
                    // protocol errors, disconnect, and tunnel timeouts keep polling until `deadline`.
                    Err(err) => {
                        if ops.shutting_down() {
                            return Err(shutdown_err());
                        }
                        let restarted = ops.unstick_ax(&mut renewed, &err).await;
                        let read_err = err.into_read_error();
                        tracing::debug!("reading the field after pasting: {read_err}");
                        if !restarted && late {
                            return Err(Error::readback(read_err));
                        }
                        ops.sleep(PASTE_POLL).await;
                        continue;
                    }
                }
            }
            if ops.shutting_down() {
                return Err(shutdown_err());
            }
            if prompt.is_some() && !late {
                let first_seen = *seen.get_or_insert_with(|| ops.now());
                if let Some(left) = PROMPT_SHOWN.checked_sub(ops.now().saturating_duration_since(first_seen))
                    && !left.is_zero()
                {
                    let wait = left.min(deadline.saturating_duration_since(ops.now()));
                    if !wait.is_zero() {
                        ops.sleep(wait).await;
                        continue;
                    }
                }
            }
            if let Some((x, y)) = prompt {
                if ops.shutting_down() {
                    return Err(shutdown_err());
                }
                tracing::debug!(
                    "paste prompt answered {:.2} s after pasting",
                    ops.now().saturating_duration_since(pasted).as_secs_f64()
                );
                ops.tap_prompt(x, y).await.map_err(|e| Error::action(Delivery::Sent, FailureStage::Send, e))?;
                let now = ops.now();
                answered = Some(now);
                // pushed back once at most: a prompt that comes back each time it is answered can't hold it forever
                let latest = pasted + PASTE_WAIT + PASTE_AFTER_ANSWER;
                deadline = deadline.max((now + PASTE_AFTER_ANSWER).min(latest));
                ops.sleep(Duration::from_millis(300)).await;
                if ops.shutting_down() {
                    return Err(shutdown_err());
                }
                if ops.now() >= deadline {
                    break Pasted::Missing;
                }
                continue;
            }
            let Some(screen) = screen else { continue };
            let focused = focused_text_field(&screen);
            let seen = match target {
                PasteTarget::Append(Some((_, old))) if renewed => paste_seen(focused.map(shown_text), old, text),
                PasteTarget::Append(Some((object, old))) => append_seen(focused, object, old, text),
                PasteTarget::Append(None) => Pasted::Unreadable,
                PasteTarget::Replace(_) if renewed => {
                    if focused.is_some_and(|f| shown_text(f) == text) {
                        Pasted::Typed
                    } else {
                        Pasted::Missing
                    }
                }
                PasteTarget::Replace(object) => replacement_seen(&screen, object, text),
            };
            let answered_for = answered.map(|t| ops.now().saturating_duration_since(t));
            if let Some(done) = paste_outcome(seen, answered_for, overlays_ok, ops.now() >= deadline) {
                break done;
            }
            ops.sleep(Duration::from_millis(250)).await;
        };
        Ok((typed, answered.is_some()))
    }
    .await;
    ops.scrub_pasteboard().await;
    result
}

/// Native paste ops specialized for `iphone_fill_secret` (`1C`): uses zero-residual [`Tunnel::paste_secret`] and
/// mandatory [`Daemon::scrub_secret_pasteboard`] once the secret went out (before it, only an earlier paste's pending
/// restore is put back, so the user's own clipboard is never wiped to make room for a fill that may not happen).
struct DaemonNativeSecretPasteOps<'a> {
    daemon: &'a Daemon,
    g: &'a mut Inner,
}

impl NativePasteOps for DaemonNativeSecretPasteOps<'_> {
    async fn restore_pasteboard(&mut self) {
        self.daemon.restore_pasteboard(self.g, false).await;
    }

    async fn scrub_pasteboard(&mut self) {
        if self.g.dev.pending_paste.is_some() {
            self.daemon.scrub_secret_pasteboard(self.g).await;
        } else {
            self.restore_pasteboard().await;
        }
    }

    async fn send_paste(&mut self, text: &str) -> crate::error::Result<()> {
        self.daemon.hid(self.g).await.map_err(|e| Error::action(Delivery::NotSent, FailureStage::Connect, e))?;
        let r = Box::pin(self.g.session.tunnel.as_mut().expect("hid() 刚建好隧道").paste_secret(text)).await;
        self.g.session.hid.used = Some(Instant::now());
        let pending = match r {
            Ok(p) => p,
            Err(e @ (DeviceError::InvalidInput(_) | DeviceError::PasteNotSent(_))) => {
                return Err(crate::tools::secret::redact_secret_from_error(Error::preflight(e), text));
            }
            Err(e) => {
                self.daemon.drop_tunnel(self.g).await;
                let err = Error::action(
                    Delivery::Unknown,
                    FailureStage::Send,
                    ictl_l10n::trf!("密钥粘贴失败：{e}", "Secret paste failed: {e}"),
                );
                return Err(crate::tools::secret::redact_secret_from_error(err, text));
            }
        };
        self.g.dev.pending_paste = Some((Instant::now(), pending));
        Ok(())
    }

    async fn paste_prompt(
        &mut self,
        before: &ictl_device::ax::AxScreen,
    ) -> std::result::Result<PastePromptCheck, super::ax::AxRetryErr> {
        self.daemon.paste_prompt(self.g, before).await
    }

    async fn snapshot_screen(
        &mut self,
        overlays: bool,
    ) -> crate::error::Result<std::result::Result<(ictl_device::ax::AxScreen, Tree), super::ax::AxRetryErr>> {
        match self.daemon.ax_snapshot_typed(self.g, self.daemon.ax_wait(), overlays, false).await {
            Ok(s) => {
                let tree = self.daemon.snapshot_tree(self.g, &s).await.map_err(Error::readback)?;
                Ok(Ok((s, tree)))
            }
            Err(err) => Ok(Err(err)),
        }
    }

    async fn unstick_ax(&mut self, renewed: &mut bool, err: &super::ax::AxRetryErr) -> bool {
        self.daemon.unstick_ax_while_pasting(self.g, renewed, err).await
    }

    async fn tap_prompt(&mut self, x: f64, y: f64) -> crate::error::Result<()> {
        self.daemon.native_tap(self.g, x, y).await
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    async fn sleep(&mut self, dur: Duration) {
        self.daemon.sleep_until_shutdown(dur).await;
    }

    fn shutting_down(&self) -> bool {
        self.daemon.shutting_down()
    }
}

/// Core state machine for native `iphone_fill_secret`: runs controlled paste with `PasteTarget::Append(None)` (never
/// reads back password field contents), always scrubs the pasteboard on exit, redacts any secret text from errors, and
/// rejects unconfirmed overlay reads instead of blindly pressing Return.
pub(in crate::tools) async fn run_native_fill_secret_paste<Ops: NativePasteOps>(
    secret: &str,
    before: &ictl_device::ax::AxScreen,
    ops: &mut Ops,
) -> crate::error::Result<()> {
    let (seen, _) = run_native_paste(secret, before, PasteTarget::Append(None), ops)
        .await
        .map_err(|e| crate::tools::secret::redact_secret_from_error(e, secret))?;
    match seen {
        Pasted::OverlaysUnreadable => Err(Error::readback(ictl_l10n::tr!(
            "密钥粘贴已发出，但未能完整读取系统弹窗覆盖层，无法确认“允许粘贴”是否已响应（剪贴板已清理）；请先查看屏幕再决定下一步",
            "Secret paste was sent, but system overlays could not be read in full to confirm whether “Allow Paste” was answered (pasteboard scrubbed); inspect the screen before continuing"
        ))),
        Pasted::Missing => Err(Error::readback(ictl_l10n::tr!(
            "密钥粘贴未能在时限内确认完成（剪贴板已清理）；请先查看屏幕再决定下一步",
            "Secret paste could not be confirmed within the timeout (pasteboard scrubbed); inspect the screen before continuing"
        ))),
        Pasted::Unreadable | Pasted::Typed | Pasted::Trimmed | Pasted::Unchanged => Ok(()),
    }
}

impl Daemon {
    /// Executes controlled zero-residual secret paste on iOS 27+ Native control (`1C`):
    /// skips `native_type_keys` and `run_native_paste_blind`, always scrubs `g.dev.pending_paste` and the device
    /// pasteboard on every path, and presses Return only when `submit` is true and the paste succeeded.
    pub(in crate::tools) async fn native_fill_secret_paste(
        &self,
        g: &mut Inner,
        secret: &str,
        before: &ictl_device::ax::AxScreen,
        submit: bool,
        _permit: ictl_tasks::SensitivePermit,
    ) -> crate::error::Result<()> {
        let res = {
            let mut ops = DaemonNativeSecretPasteOps { daemon: self, g };
            run_native_fill_secret_paste(secret, before, &mut ops).await
        };
        // Belt-and-suspenders guarantee: never leave a secret-bearing PendingRestore in `g.dev.pending_paste`.
        if g.dev.pending_paste.is_some() {
            self.scrub_secret_pasteboard(g).await;
        }
        res?;
        g.cache.typing_into = None;
        if submit {
            self.hid_do(g, |h| Box::pin(async move { h.type_ascii("\n").await })).await.map_err(|e| {
                let err = Error::action(
                    Delivery::Sent,
                    FailureStage::Send,
                    ictl_l10n::trf!("密钥已填入，按回车失败：{e}", "Secret filled, pressing Return failed: {e}"),
                );
                crate::tools::secret::redact_secret_from_error(err, secret)
            })?;
        }
        Ok(())
    }
}

/// Blind HID paste path used when `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` is enabled:
/// writes the pasteboard and sends HID `Cmd+V` with zero pre-paste AX, polls SpringBoard overlays via
/// [`NativePasteOps::paste_prompt_blind`] within [`BLIND_PROMPT_WAIT`] to auto-tap "Allow Paste" if visible,
/// degrades gracefully if AX fails or the prompt never appears, and restores the pasteboard immediately only when
/// "Allow Paste" was tapped **and** subsequently observed gone on a complete overlay read (leaving `pending_paste`
/// intact for [`PASTE_RESTORE_AFTER`] otherwise so an external caller can tap the prompt without losing clipboard
/// contents).
async fn run_native_paste_blind<Ops: NativePasteOps>(text: &str, ops: &mut Ops) -> crate::error::Result<bool> {
    ops.restore_pasteboard().await;
    ops.send_paste(text).await?;
    let result = async {
        let pasted = ops.now();
        let latest = pasted + PASTE_WAIT + PASTE_AFTER_ANSWER;
        let mut deadline = pasted + BLIND_PROMPT_WAIT;
        let mut answered: Option<Instant> = None;
        let mut seen: Option<Instant> = None;
        let mut prompt_cleared = false;
        loop {
            let now = ops.now();
            if prompt_cleared && answered.is_some_and(|t| now.saturating_duration_since(t) >= PASTE_SAME_SETTLE) {
                break Ok(true);
            }
            let (prompt, overlays_complete) = match ops.paste_prompt_blind().await {
                Ok(check) => (check.allow, check.overlays_complete),
                Err(err) => {
                    tracing::debug!("blind paste prompt check failed: {}", err.into_read_error());
                    (None, false)
                }
            };
            if prompt.is_some() {
                prompt_cleared = false;
                if ops.now() >= latest {
                    break Ok(false);
                }
                let first_seen = *seen.get_or_insert_with(|| ops.now());
                // Once AX sees "Allow Paste", extend deadline enough to satisfy PROMPT_SHOWN before tapping.
                deadline = deadline.max((first_seen + PROMPT_SHOWN).min(latest));
                if ops.now() < deadline
                    && let Some(left) = PROMPT_SHOWN.checked_sub(ops.now().saturating_duration_since(first_seen))
                    && !left.is_zero()
                {
                    ops.sleep(Duration::from_millis(150).min(left)).await;
                    continue;
                }
            }
            if let Some((x, y)) = prompt {
                tracing::debug!(
                    "blind paste prompt answered {:.2} s after pasting",
                    ops.now().saturating_duration_since(pasted).as_secs_f64()
                );
                ops.tap_prompt(x, y).await.map_err(|e| Error::action(Delivery::Sent, FailureStage::Send, e))?;
                let now = ops.now();
                answered = Some(now);
                prompt_cleared = false;
                deadline = deadline.max((now + PASTE_SAME_SETTLE).min(latest));
                ops.sleep(Duration::from_millis(300)).await;
                continue;
            }
            if answered.is_some() && overlays_complete {
                prompt_cleared = true;
            }
            let now = ops.now();
            if now >= deadline {
                break Ok(answered.is_some() && prompt_cleared);
            }
            ops.sleep(PASTE_POLL.min(deadline - now)).await;
        }
    }
    .await;
    if matches!(result, Ok(true)) {
        ops.scrub_pasteboard().await;
    }
    result
}

pub(super) async fn run_native_replace_blind<Ops: NativeReplaceBlindOps>(
    text: &str,
    submit: bool,
    outcome: &mut crate::protocol::Outcome,
    mut ops: Ops,
) -> crate::error::Result<(String, Delivery)> {
    ops.select_all().await?;
    let mut note = String::new();
    let mut prompt_unconfirmed = false;
    if text.is_empty() {
        ops.delete_backward().await.map_err(|e| Error::action(Delivery::Sent, FailureStage::Send, e))?;
    } else {
        let confirmed = run_native_paste_blind(text, &mut ops).await.map_err(error_after_keys_sent)?;
        if confirmed {
            note += ictl_l10n::tr!("(已替你点了「允许粘贴」)", " (“Allow Paste” was tapped for you)");
        } else {
            prompt_unconfirmed = true;
            outcome.paste_prompt_unconfirmed = true;
            note += &unconfirmed_paste_note(submit);
        }
    }
    note += ictl_l10n::tr!(
        "(无法核对输入框内容，请查看屏幕确认)",
        " (field contents could not be verified; inspect the screen)"
    );
    let submitted = submit && !prompt_unconfirmed;
    if submitted {
        ops.press_return().await.map_err(|e| Error::action(Delivery::Sent, FailureStage::Send, e))?;
    }
    outcome.field_verified = Some(false);
    Ok((input::replaced(text, submitted, &note), Delivery::Sent))
}

#[cfg(test)]
pub(super) async fn run_native_type<Ops: NativeTypeOps>(
    text: &str,
    submit: bool,
    field_verified: &mut Option<bool>,
    ops: Ops,
) -> crate::error::Result<String> {
    let mut outcome = crate::protocol::Outcome { field_verified: *field_verified, ..Default::default() };
    let result = run_native_type_with(text, submit, false, &mut outcome, ops).await;
    *field_verified = outcome.field_verified;
    result
}

pub(super) async fn run_native_type_with<Ops: NativeTypeOps>(
    text: &str,
    submit: bool,
    skip_keyboard_check: bool,
    outcome: &mut crate::protocol::Outcome,
    mut ops: Ops,
) -> crate::error::Result<String> {
    let n = text.chars().count();
    let mut note = String::new();
    let mut prompt_unconfirmed = false;
    if skip_keyboard_check {
        // Bypass pre-paste AX (`preflight_screen`) completely: walking custom-rendered UIs via `remoteAXService`
        // can dismiss the active keyboard before HID `Cmd+V` runs.
        if !text.is_empty() {
            outcome.field_verified = Some(false);
            let prompt = run_native_paste_blind(text, &mut ops).await?;
            if prompt {
                note += ictl_l10n::tr!("(已替你点了「允许粘贴」)", " (“Allow Paste” was tapped for you)");
            } else {
                prompt_unconfirmed = true;
                outcome.paste_prompt_unconfirmed = true;
                note += &unconfirmed_paste_note(submit);
            }
            note += ictl_l10n::tr!(
                "(无法核对输入框内容，请查看屏幕确认)",
                " (field contents could not be verified; inspect the screen)"
            );
        }
    } else {
        let (before, before_tree) = ops.preflight_screen().await?;
        if !takes_typing(&before, &before_tree) {
            return Err(no_keyboard(ictl_l10n::tr!(
                "屏幕上没有键盘(没有输入框获得焦点),什么都没输;先点一下输入框,截图确认键盘出来了再输入",
                "No keyboard on screen (no text field has focus), nothing typed; tap a text field first and check with a screenshot that the keyboard is up"
            )));
        }
        let old = focused_text_field(&before).and_then(|f| Some((f.object?, shown_text(f))));
        if !text.is_empty() {
            let (typed, prompt) = run_native_paste(text, &before, PasteTarget::Append(old), &mut ops).await?;
            if prompt {
                note += ictl_l10n::tr!("(已替你点了「允许粘贴」)", " (“Allow Paste” was tapped for you)");
            }
            match typed {
                Pasted::Typed => outcome.field_verified = Some(true),
                Pasted::Trimmed | Pasted::Unreadable => {
                    note += ictl_l10n::tr!(
                        "(无法核对输入框内容，请查看屏幕确认)",
                        " (field contents could not be verified; inspect the screen)"
                    )
                }
                // the same text, selected, replaced by the paste (a search field keeping the last search)
                Pasted::Unchanged => {
                    note += ictl_l10n::tr!(
                        "(输入框里原来就是这段文字,粘贴后看不出变化,截图确认)",
                        " (the field already held this text, so the paste shows no change; check with a screenshot)"
                    )
                }
                Pasted::OverlaysUnreadable => {
                    return Err(Error::readback(ictl_l10n::trf!(
                        "粘贴了 {n} 个字符，但无法核对输入框内容且系统覆盖层未能读全（可能弹出了「允许粘贴」未被确认）{}；请查看屏幕确认",
                        "Pasted {n} characters, but neither the field nor system overlays could be read in full (an “Allow Paste” prompt may be waiting){}; inspect the screen",
                        if submit { ictl_l10n::tr!("，没有按回车", "; Return not pressed") } else { "" }
                    )));
                }
                Pasted::Missing => {
                    return Err(Error::readback(ictl_l10n::trf!(
                        "粘贴了 {n} 个字符,但 {} 秒内输入框里没有这段文字{};截图看看:输入框可能没有焦点,或 App 不接受粘贴",
                        "Pasted {n} characters, but the field didn't show the text within {} s{}; take a screenshot: the field may not have focus, or the app doesn't take pastes",
                        PASTE_WAIT.as_secs(),
                        if submit { ictl_l10n::tr!(",没有按回车", ", Return not pressed") } else { "" }
                    )));
                }
            }
        }
    }
    let submitted = submit && !prompt_unconfirmed;
    if submitted {
        ops.press_return().await.map_err(|e| {
            if text.is_empty() {
                return e;
            }
            Error::action(
                Delivery::Sent,
                FailureStage::Send,
                ictl_l10n::trf!("文字已输入{note},按回车失败:{e}", "Text typed{note}, pressing Return failed: {e}"),
            )
        })?;
    }
    Ok(ictl_l10n::trf!(
        "已输入 {n} 个字符{note}{}",
        "Typed {n} characters{note}{}",
        if submitted { ictl_l10n::tr!(",并按了回车", " and pressed Return") } else { "" }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    /// The cleanup before a native secret fill only puts back an earlier paste's saved clipboard; the phone's
    /// own clipboard is never wiped to make room for a secret that may not go out.
    #[tokio::test]
    async fn secret_fill_cleanup_before_the_send_leaves_the_phones_clipboard_alone() {
        let d = crate::core::tests::test_daemon("secret-fill-pasteboard");
        let scrubs = || d.test_secret_scrub_calls.load(Ordering::SeqCst);
        let mut guard = d.inner.lock().await;
        {
            let mut ops = DaemonNativeSecretPasteOps { daemon: &d, g: &mut guard };
            assert!(ops.g.dev.pending_paste.is_none());
            ops.restore_pasteboard().await;
            assert_eq!(scrubs(), 0, "nothing pending: the pre-paste cleanup must not scrub the pasteboard");
            ops.scrub_pasteboard().await;
            assert_eq!(scrubs(), 0, "no secret went out: the cleanup after the send must not scrub either");
        }

        // an earlier secret paste still pending is scrubbed by both the pre-paste cleanup and the forced one
        for forced in [false, true] {
            guard.dev.pending_paste =
                Some((Instant::now(), ictl_device::PendingRestore::for_test_secret("secret value")));
            let before = scrubs();
            let mut ops = DaemonNativeSecretPasteOps { daemon: &d, g: &mut guard };
            if forced {
                ops.scrub_pasteboard().await;
            } else {
                ops.restore_pasteboard().await;
            }
            assert_eq!(scrubs(), before + 1, "a pending secret is scrubbed (forced: {forced})");
            assert!(ops.g.dev.pending_paste.is_none(), "the pending secret is taken (forced: {forced})");
        }
    }
}
