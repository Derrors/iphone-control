---
description: "Complete reference for all 22 core iphone-control MCP tools and 8 opt-in developer tools (logs, crash reports, app install/remove, Web Inspector, and sandboxed AFC file transfer)."
---

# Tools

The MCP server provides 22 tools, 30 with the [developer tools](#developer-tools-opt-in). Coordinates are in **points**, matching the pixels of a full-screen screenshot (430×932 on an iPhone 15 Pro Max), so the agent can tap what it reads off a screenshot. Coordinates follow the screen orientation: after a rotation the same spot has different coordinates, so take a new screenshot. Screen sizes differ per device; an iPad mini 5 is 768×1024 in portrait.

## Looking at the screen

| Tool | What it does |
|---|---|
| `iphone_status` | Ready or not, native or WDA, locked or not, foreground app, screen size |
| `iphone_screenshot` | Screenshot; with `x`, `y`, `width`, `height` it returns an enlarged region for small text and icons. `grid` overlays a point-coordinate grid; `mark_last_tap` marks the last tap or long press with a red cross |
| `iphone_list_elements` | Elements with text: type, text, center, size; `filter` by text or type. Structured output includes `matched_count` in the observed tree and `truncated` when `limit` omitted matches; when a native accessibility read stops early, it also sets `incomplete: true` and `incomplete_reason` (`element_limit` / `timeout` / `depth_limit` / `unreadable` / `overlays_incomplete`); when the complete, unfiltered tree exposes almost no granular UI controls (such as games, maps, or custom-drawn canvases), it sets `sparse_tree: true` and suggests switching to `iphone_screenshot(grid=true)`. These fields are also returned with action and batch `then: "elements"`. |
| `iphone_wait_for` | Wait for text to appear by default, with optional `kind` (element type), `id` (exact accessibility identifier), `match` (`auto` / `exact` / `contains`), and `within` / `within_kind` (scope matches to a row, dialog, or container); `text` may be `""` when `kind` or `id` is given. With `state: "disappeared"`, wait for a screen without a match. Edited values in input fields do not count. `timeout` defaults to 5 seconds, max 30 |
| `iphone_wait_auth` | Pause automation and send a redacted `auth-required` notification so a person can complete Face ID / Touch ID / password / 2FA / sign-in on the phone (`reason` required ≤ 200 chars, `timeout` default 120 s in 10–600 s, optional `expect_text` completes as soon as matched); polls off-lock, releases idle native HID sessions when no viewer is open, tolerates `Takeover`/`Paused`, wakes immediately on `stop`/`say`, and returns the updated `screen_gen` |
| `iphone_list_apps` | Installed apps; read-only, no `then` |
| `iphone_annotate` | Draw a click-through point-coordinate overlay on the live Web Viewer screen (`box` / `point` / `arrow` / `clear`, amber dashed `guide` style, redacted `label`, `ttl_ms` 500–30000 ms defaulting to 4000 ms, capped at 8 active overlays) without touching the phone or bumping `screen_gen`; allowed in `drive` / `dry_run` / `guide`, refused in `read_only`; also usable in `iphone_batch` with `{{var}}` |

With [auto-unlock](./auto-unlock) on, `iphone_screenshot`, `iphone_list_elements` and `iphone_wait_for` unlock a locked phone first only in the default `drive` mode; in `dry_run`, `guide` and `read_only` modes they never touch or unlock a locked phone and fail preflight asking you to unlock it manually. They are marked read-only because they don't change what's on screen. `iphone_status`, `iphone_wait_auth` and `iphone_list_apps` never unlock it.

## Acting

| Tool | What it does |
|---|---|
| `iphone_tap` | Tap coordinates; `count` taps the same point several times (double tap, entries that need quick repeated taps) |
| `iphone_scroll_collect` | Scroll through a list, collect matching rows and optionally stop when text appears. Swipes in the middle of the screen; on an iPad split view (Settings, Mail) `x` picks the column to scroll, such as the sidebar. On pause or takeover, a connected caller receives the rows collected so far and the stop reason `interrupted`. The phone stays on the final viewport. |
| `iphone_tap_element` | Tap by text, with optional `kind` (element type), `id` (exact accessibility identifier), `match` (`auto` / `exact` / `contains`; `text` may be `""` when `kind` or `id` is given), `within` / `within_kind` (scope matches to a row, table, or dialog container, e.g. tap Delete only in Alice's row), and optional `method` (`auto` default / `hid` coordinate tap / `ax` iOS 27+ Native accessibility perform-press action; rejected at preflight on WDA devices while still enforcing sensitive-button confirmation); if the center is covered by a floating bar or the keyboard it taps a visible part, and if it's fully covered it doesn't tap. With `scroll` (`down` / `up`) it scrolls slowly and looks again when the element isn't on screen, until it is found, the list ends or `max_scrolls` (default 8) is reached |
| `iphone_long_press` | Long press; `seconds` defaults to 1, max 10 |
| `iphone_swipe` | Swipe; returns once the list has stopped scrolling. `seconds` defaults to 0.3, max 10. `hold` holds still at the start for that many seconds before moving, to drag things that need a long press first (home-screen icons, reorderable rows); about 0.6 works; `seconds + hold` is at most 10 |
| `iphone_pinch` | Two-finger pinch zoom and/or clockwise rotation centered at `(x, y)`: `scale` (`0.1..=10.0`, default `1.0`, `>1` zooms in, `<1` zooms out), `rotation_deg` (`-360..=360`, default `0`), `seconds` (`0.1..=10.0`, default `0.35`). Computes an adaptive safe radius within screen margins and rejects edge-too-close or no-op parameters at preflight; uses multi-touch CoreDevice HID with two-finger release recovery on iOS 27+ and WDA W3C two-finger actions on iOS 17–26; also usable in `iphone_batch` with `{{var}}` |
| `iphone_type_text` | Type into the focused field (Chinese supported), read it back and fix dropped characters; `submit` presses Return. Pass `secret: true` for passwords or verification codes: text is typed on the phone as usual, but AI task logs and the viewer show `••••••` instead. `replace: true` replaces the text of a focused, readable field (empty `text` empties it) and verifies the whole value before pressing Return; natively the old text is selected and pasted over, so a failure leaves it there (unless `IPHONE_CONTROL_TYPE_KEYS` already sent keystrokes before a later failure), while through WDA the field is cleared first and after a failure the old text is gone |
| `iphone_fill_secret` | Fill a live, focused, enabled iOS `SecureTextField` from an opaque daemon-local secret handle (`env://ICTL_SECRET_<NAME>`, opt-in via `IPHONE_CONTROL_ALLOW_SECRET_HANDLES=1`, optional `submit: true`) so secret plaintext never enters LLM context, wire payloads, or task logs. Refuses plain text fields even if labeled “Password” and never falls back to blind typing (ignores `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK`); inside AI tasks requires zero-plaintext human confirmation with TOCTOU foreground/field/mode re-verification; immediately scrubs host memory and the device pasteboard on iOS 27+ native paste; supports zero-side-effect `dry_run` rehearsals and static-handle `iphone_batch` steps (disallowing `{{var}}` handle interpolation) |
| `iphone_press_button` | `home`, `volume_up`, `volume_down`, `lock` |
| `iphone_launch_app` / `iphone_terminate_app` | Launch / quit an app by name (e.g. `Settings`) or bundle id. Name lookup checks exact display names first, then 32 built-in Apple system app aliases across English, Simplified Chinese, and Traditional Chinese (e.g. `Settings`/`设置`/`設定`, `Photos`/`相册`, `Messages`/`信息`), then case-insensitive substring match (ignoring hidden system services). If the target app is already in the foreground (except SpringBoard), `iphone_launch_app` checks for blocking alerts and short-circuits without relaunching |
| `iphone_open_url` | Open a link or URL scheme |
| `iphone_batch` | Run a structured batch in one call (up to 20 expanded nodes total, `when` nested up to depth 3, no loops), stopping at the first error. Alongside actions and `wait`, supports `assert` (`present`/`absent` with `timeout=0` instant tree lookup or `0–10` s wait; stops with `assertion_failed`), `when` (instant `present`/`absent` branching into `then_steps` / optional `else_steps`, counting unchosen branch nodes in `skipped_steps`), `read_field` (extract `value_or_label`/`value`/`label`/`id`/`kind`/`x`/`y`/`width`/`height`/`center_x`/`center_y` into `into`, up to 16 vars, ≤ 1024 chars each, hard-refusing `value`/`value_or_label` on `SecureTextField`, with optional `required=false` + `default`), and `{{var}}` runtime interpolation (exact single placeholder `"{{cx}}"` for numeric fields, re-validated and enforced through all daemon execution-point gates; bound variables return in `structuredContent.batch.vars`). When every step is a top-level static coordinate tap (no `assert`/`when`/`read_field`/`{{var}}`), `one_gesture` runs them in one gesture. `stop_on_app_change` stops when another app unexpectedly comes to the front; client cancellation or a controlled-device switch also stops remaining steps |

Taps, long presses, swipes, text input and `iphone_batch` report the delivery status of the requested input in `structuredContent.delivery` (when using `then` or `expect_*`, screen readback and assertion outcomes are reported in `readback` / `expectation`; batches also report per-step progress in `structuredContent.batch` and hard-stop on any `unknown` step). Screen observations and action tools also return a monotonic `structuredContent.screen_gen`; passing it as `expect_screen_gen` rejects stale actions at preflight (`stale_screen: true`, `delivery: "not_sent"`):

| `delivery` value | Meaning | What the agent should do |
|---|---|---|
| `sent` | Input was dispatched to the device | Continue, or check `readback` for the resulting screen |
| `not_sent` | Failed before dispatch (locked, queue timeout, rejected), or rehearsed in `dry_run` mode (with `dry_run: true`) | Input definitely did not happen; safe to reconsider, switch to `drive`, or retry |
| `unknown` | Connection dropped or timed out after sending | **Do not blindly retry** — inspect the screen first because it may have taken effect |

In `dry_run` mode, device-mutating calls run preflight checks and draw a blue dashed preview overlay in the Web Viewer without sending any input to the phone, bumping `screen_gen`, or running settle/alert checks; structured output sets `dry_run: true` and `delivery: "not_sent"` (with `expectation.skipped: "dry_run"` when `expect_*` is passed), and `iphone_batch` marks those steps `status: "dry_run"` and continues rehearsing subsequent steps. In `guide` mode, mutations are refused at preflight while observations and `iphone_annotate` stay allowed; `read_only` refuses both mutations and `iphone_annotate`.

### Choosing a row or dialog

For a specific row, try `{"text":"Delete","within":"Alice","match":"exact"}`. To target a dialog, use `{"text":"Cancel","within_kind":"Alert"}`. You can combine both scope options. Supply nonempty scope strings. Always provide `text`, using `""` with `kind` or `id` for a target without text. A scope can match several rows. The scope and its identifying anchor are excluded from the targets. One exception: a control that carries the title itself (a native Settings row is a single switch named “VPN”) is found by `{"text":"","kind":"Switch","within":"VPN"}` when nothing else in the row matches.

Both tools prefer an exact scope. Without `match: "exact"`, a substring such as “Alice” in “Alice Chen” can also match. Scrolling looks for an exact scope first. Scoped taps read a fresh screen even with `reuse_elements`. On a flat accessibility tree the daemon can infer a row from nearby controls: a button goes with the title next to it. When that is ambiguous (several items on one line that positions do not separate, or a wide screen without container boundaries), nothing is tapped, a wait for `disappeared` does not succeed, and the message says why. Use `id` or `within_kind` then. Update the daemon before using scopes.

## Several devices

Only one device is controlled at a time; every other tool acts on it. With one device connected you can ignore these.

| Tool | What it does |
|---|---|
| `iphone_list_devices` | Every iPhone/iPad connected over USB or Wi-Fi: name, model, iOS version, UDID; marks the one being controlled and whether it has an auto-unlock passcode (`links: true` also lists USB/Wi-Fi links) |
| `iphone_select_device` | Switch to another device (UDID or name; known/paired offline devices can also be pre-selected by UDID to take over once online), remembered across restarts; `auto` goes back to automatic choice. The new device is ready in seconds with native control, 10–60 s with WDA. Not possible when `IPHONE_UDID` is set |

Details: [Several devices](./multi-device).

## Developer tools (opt-in)

Set `IPHONE_CONTROL_DEV_TOOLS=1` for the MCP server to get eight more tools. They are off by default, so agents that don't need them don't pay for their descriptions.

| Tool | What it does |
|---|---|
| `iphone_app_logs` | Read the phone's log (default, Error and Fault levels; Debug and Info would slow the phone down), filtered by app or process, text, time, or incremental cursor `after_seq` (oldest-first pagination returning structured `cursor`/`more`/`dropped`/`cursor_reset` fields without duplicates or gaps). Recording starts with the first call: call it, reproduce the problem, call it again. The buffer is limited, and the result says how far back it reaches |
| `iphone_crash_reports` | List crash reports, or read one |
| `iphone_install_app` | Install a signed `.ipa` or `.app` (a path on the machine that runs the daemon) |
| `iphone_uninstall_app` | Remove an app and its data. Takes only a bundle ID or the full display name (case-insensitive); anything else, or a name several apps share, is refused and the candidates are listed. Never the WebDriverAgent runner |
| `iphone_web_targets` | List inspectable web pages and WebViews (Safari tabs, debug builds of hybrid apps); the app must be in the foreground |
| `iphone_web_eval` | Run JavaScript in a page and get the result as JSON: faster, cheaper and more accurate than screenshots for web content |
| `iphone_pull` | Pull a single regular file (≤ 256 MiB, streaming SHA-256, USB & Wi-Fi) from `/var/mobile/Media` over AFC into the host sandbox `<data_dir>/files/` (optional relative `local_path`, defaulting to `pull/<basename>`; rejects `..` and symlinks; pulling from `/DCIM` or `/PhotoData` in an AI task always requires confirmation) |
| `iphone_push` | Push a single regular file from the host sandbox `<data_dir>/files/` over AFC into an allowlisted device directory (`/Downloads/`, `/PublicStaging/`, `/DCIM/`, `/Books/`, `/Documents/`, `/Recordings/`; ≤ 256 MiB, SHA-256 verified; always requires confirmation inside an AI task) |

None of these tools unlock the phone. Read [Security](./security) before turning them on.

## See the screen after an action: `then`

The tools under *Acting* (except `iphone_scroll_collect`, which returns its collected rows and final screen anyway) accept `then`: it waits for the screen to settle and returns it, saving a round trip.

| Parameter | Meaning |
|---|---|
| `then` | `elements` (element list) or `screenshot` |
| `then_filter` | Only elements containing this text (or of this type) |
| `then_region` | Only an enlarged `[x, y, width, height]` region of the screenshot, e.g. a game board |
| `then_settle` | How long to wait for the screen to settle, in seconds (default 1.5, max 10) |
| `expect_screen_gen` | Positive integer `screen_gen` expected before dispatch; mismatches fail closed at preflight (`stale_screen: true`, `delivery: "not_sent"`) |
| `expect_text` | Post-action assertion that this text appears on screen (excluding editable field values); fails with `stage: "readback"` while keeping real `delivery` |
| `expect_disappeared` | Post-action assertion that this text disappears from a complete, uncovered screen; checked before `expect_text` within the shared `expect_timeout` |
| `expect_timeout` | Timeout in seconds for `expect_text` / `expect_disappeared` (0 to 30, default 3; 0 checks a single snapshot) |

The result says how long it waited, whether the page is probably still loading, and whether a dialog is in the way. Even without `then`, it warns when a system alert covers the screen.

## Native control and WDA

iOS 27 and later are controlled natively by default. The tools and their results are the same, so agents needn't care, with a few differences:

| Aspect | Native control (iOS 27+) | WebDriverAgent (iOS 17–26) |
|---|---|---|
| Off-screen list rows | Not listed; scroll first (`iphone_scroll_collect` or `iphone_tap_element` with `scroll`) | Listed, but cannot be tapped until scrolled into view |
| Text input | Pasted via pasteboard; daemon taps *Allow Paste*, verifies and restores pasteboard; `replace: true` leaves original text on paste failure. With `IPHONE_CONTROL_TYPE_KEYS`, non-composing keyboards type as keys and read back first (if key replacement fails after keys went out, the old text may already be overwritten) | Typed via WDA; `replace: true` clears first, so failure leaves the field empty |
| Element granularity | Often merges a whole row into one element ("Wi-Fi, Home-WiFi"); shorter list, substring matching still works | Lists nested labels, icons and chevrons separately |

## When WDA is down: the HID fallback

For devices on WDA only. When WDA can't be reached, screenshots, taps, swipes and buttons go through CoreDevice HID, with these limits:

- It needs iOS 27 or later (that is, a device with `ICTL_IOS_BACKEND=wda`). Older iOS has no such path, and actions fail while WDA restarts.
- **Landscape:** before each touch, the daemon first queries Lockdown `SpringBoardServices` over its warm connection for the exact four-way orientation (~7 ms, no screenshot needed); only when SpringBoard does not answer does it fall back to taking a screenshot to check aspect ratio against a matching orientation observed in the last 30 seconds, refusing to tap blindly otherwise. Screenshots and buttons are unaffected.
- **Screen size:** while WDA is down, taps and swipes return an error if there is no record of this device's size. Wait for WDA to come up once, or set [`SCREEN_W`/`SCREEN_H`](./configuration#advanced).
- **No redo:** if a request already reached WDA and the connection then dropped or the response was incomplete, it doesn't fall back to HID, because the action may have happened and redoing it would tap or type twice. The tool returns an error; the agent should take a screenshot first.

## In an AI task: `iphone_confirm`

When the agent works in an [AI task](./remote#for-agent-platforms-ai-tasks) (one the control page gave it, or one `task run` started), its tool list has one more, `iphone_confirm`: before paying, deleting, sending a message or changing account or privacy settings it asks you with it and waits for your answer, on the control page or with `iphone-control task approve`/`reject`; when you reject, it stops and doesn't do the step. A task limited to some apps also stops and asks in any other app, and inside any task `iphone_uninstall_app` always pauses for human confirmation regardless of `--app` scope. While a task runs, other clients can look but not act on the phone.

All parameters: [docs/tools.md](https://github.com/Derrors/iphone-control/blob/main/docs/tools.md) in the repository.
