# MCP tools

The MCP server (`iphone-control mcp`) exposes 19 tools (25 with the [developer tools](#developer-tools-opt-in)). The tool descriptions the agent sees, and every result text, follow the system locale (`zh*` for Simplified Chinese, otherwise English), or `IPHONE_CONTROL_LANG=en|zh` when set (see [configuration](https://derrors.github.io/iphone-control/en/guide/configuration)); this page is the English reference. The definitions live in [`crates/ictl-mcp/src/schema.rs`](../crates/ictl-mcp/src/schema.rs).

Coordinates are in **points**, the same unit as the pixels of a full-screen `iphone_screenshot` (for example 430×932 on an iPhone 15 Pro Max), so an agent can read a position off a screenshot and tap it directly. Coordinates follow the current screen orientation: after a rotation the same spot has different coordinates, so take a new screenshot. Screen sizes differ per device (an iPad mini 5 is 768×1024 in portrait); don't assume 430×932.

## Looking at the screen

| Tool | Parameters | Notes |
|---|---|---|
| `iphone_status` | — | Ready (native control or WDA), locked or not, foreground app, screen size, daemon state |
| `iphone_screenshot` | `x`, `y`, `width`, `height` (all optional, points), `grid` (optional, default false), `mark_last_tap` (optional, default false) | Full screen scaled to points. With a region: cropped from the full-resolution capture and enlarged; the result includes the zoom factor, conversion formula, and structured `width`/`height`/`point_width`/`point_height`/`region`/`coordinate_scale` metadata. `grid` and `mark_last_tap` draw guides on the picture, see [Screenshot guides](#screenshot-guides) |
| `iphone_list_elements` | `filter` (default `""`), `limit` (default 150) | Elements that carry text: type, label, id, value, center point and size. `filter` matches type, label, name or value, case-insensitive (for example `SearchField`). Visibility is judged by position, so something hidden behind a dialog can still be listed. When a native accessibility read stops early (element limit, timeout, depth limit, overlays incomplete), the result notes the cutoff and sets `incomplete`/`incomplete_reason` in `structuredContent` |
| `iphone_wait_for` | `text`, `kind` (optional), `id` (optional), `match` (`auto`/`exact`/`contains`, default `auto`), `state` (`appeared` by default, or `disappeared`), `timeout` (seconds, default 5, max 30) | Returns as soon as a matching element appears, or with `state: "disappeared"` as soon as none remains on screen; text typed into input fields does not count. `text` may be `""` when `kind` or `id` is given. Use this instead of polling with screenshots |
| `iphone_wait_auth` | `reason` (required, up to 200 chars), `timeout` (seconds, default 120, range 10–600), `expect_text` (optional, non-empty) | Pauses automation without holding the device lock, closes idle native HID sessions when no viewer is open, sends a redacted `auth-required` notification so a human can complete Face ID / Touch ID / password / 2FA / login on the phone, tolerates `Takeover`/`Paused`, wakes immediately on `stop`/`say`, and returns the updated `screen_gen` once done (never unlocks the phone or leaks unapproved protected-app trees) |
| `iphone_list_apps` | `include_system` (default false) | Name and bundle id of installed apps |

## Acting

| Tool | Parameters | Notes |
|---|---|---|
| `iphone_tap` | `x`, `y`, `count` (default 1, max 10) | For targets without text (icons, games, maps); falls back to HID when WDA is down. `count` taps the same point that many times in one gesture, about 0.1 s apart: 2 is a double tap (also turns on Caps Lock on the keyboard's Shift key); for hidden entries that need several taps in a short time, which separate calls or `iphone_batch` are too slow for |
| `iphone_scroll_collect` | `scroll` (down by default, or up), `filter`, `until`, `max_scrolls` (default 8, max 15), `limit` (default/max 150), `x` | Collects rows in travel order and merges overlapping rows on adjacent screens. Identical accessibility rows can make the overlap ambiguous. Swipes in the middle of the screen, or at `x`: an iPad split view (Settings, Mail) scrolls only the column swiped in, so for the sidebar give an `x` inside it; the column that didn't move isn't collected again. Stops on a visible text match (`found`), an unchanged screen (`end`), `max_scrolls`, or the row `limit`. An interrupted scan returns its collected rows with `interrupted` if the caller is still connected. The matched element includes an uncovered `point` in the final viewport. The phone stays there without a tap. |
| `iphone_tap_element` | `text`, `kind` (optional), `id` (optional), `match` (`auto`/`exact`/`contains`, default `auto`), `index` (default 0), `scroll` (`down` / `up`), `max_scrolls` (default 8, max 15) | Exact label or name first, then substring (or constrained by `kind`, exact accessibility `id`, and `match`; `text` may be `""` when `kind` or `id` is given). If the element's center is covered (floating toolbar, keyboard, overlay), taps an uncovered part of it; if it is fully covered, does not tap and says so. Before tapping, verifies coordinates stay in bounds and (natively) that the foreground app and screen orientation did not flip since the tree was read. With `scroll`, when it isn't on screen (or is fully covered) it scrolls a slow third of the screen at a time without momentum and looks again, until it is found, the screen stops changing (the end of the list) or `max_scrolls` is reached; the result says how many scrolls it took |
| `iphone_long_press` | `x`, `y`, `seconds` (default 1, max 10) | Holds one finger still, then lifts: context menus, home-screen quick actions, text selection |
| `iphone_swipe` | `from_x`, `from_y`, `to_x`, `to_y`, `seconds` (default 0.3, max 10), `hold` (default 0) | Returns after the list has stopped scrolling (up to 2.5 s). Swipe up (`from_y` > `to_y`) to see content further down. `hold` holds the finger still at the start for that many seconds before moving, to drag things that have to be long-pressed first (home-screen icons, reorderable rows); about 0.6 works, under 0.5 usually doesn't pick anything up. `seconds` + `hold` is at most 10 |
| `iphone_type_text` | `text`, `replace` (default false), `submit` (default false), `secret` (default false) | Types into the focused field (Chinese supported); fails if no keyboard is shown. `secret: true` (passwords, verification codes) types the text as usual but keeps it out of an AI task's log and the viewer, which show `••••••` instead. Reads the field back afterwards: dropped trailing characters are typed again; if the field still doesn't match, it reports an error and does not press Return. `replace: true` replaces the whole text of a readable focused field (not a password field), and empty `text` empties it; Return is pressed only once the field reads back as exactly the text. Natively the old text is selected and pasted over, so a failure leaves it there (unless `IPHONE_CONTROL_TYPE_KEYS` already sent keystrokes before a later failure); through WDA the field is cleared first, so after a failure the old text is gone |
| `iphone_press_button` | `button`: `home`, `volume_up`, `volume_down`, `lock` | `home` refuses to act while a system alert is on screen (it would have no effect). Under native control (iOS 27+), buttons go through HID (`home` falls back to swiping up from the bottom if needed). Under WDA, `home` is sent as an IOHID AC Home event and waits until the home screen is in front, `lock` presses the power key over IOHID, and each falls back to the XCTest/WebDriverAgent way if it had no effect |
| `iphone_launch_app` | `app` (bundle id or display name, e.g. `设置`) | Resolves exact display names first, then 32 built-in Apple system app aliases across English, Simplified Chinese, and Traditional Chinese (e.g. `Settings`/`设置`/`設定`, `Photos`/`相册`, `Messages`/`信息`), then case-insensitive substring match (ignoring hidden system services). If the target app is already in the foreground (except SpringBoard), checks for a blocking alert and short-circuits without relaunching; otherwise cold-launches or brings it to the front, waits until it is in the foreground, and returns early if a system alert is blocking it |
| `iphone_terminate_app` | `app` | Force-quits, like swiping it away in the app switcher; unsaved input is lost. No error if it wasn't running |
| `iphone_open_url` | `url` | Web pages open in the default browser; URL schemes open their app |

Taps, long presses, swipes, text input and `iphone_batch` report the delivery of the requested input in `structuredContent.delivery`. With `not_sent` you can reconsider the input and retry. With `unknown`, inspect the phone first because the input may already have taken effect. With `sent`, the input was dispatched. When using `then` or `expect_*`, check `readback` and `expectation` separately (an expectation failure returns an error with `stage: "readback"` while keeping the true `delivery`).

Screen observations (`iphone_screenshot`, `iphone_list_elements`, `iphone_element_at`, `iphone_scroll_collect`, `iphone_status`, `iphone_wait_for`) and action tools also return a monotonic `structuredContent.screen_gen` counter that advances on mutating actions, unlock/lock transitions, display rotation/geometry changes, device switches, and session resets. Pass it as `expect_screen_gen` on the next action to guard against acting on stale coordinates: if the screen has moved on (including while waiting for interactive approval in an AI task), the daemon rejects the request at preflight without sending input (`delivery: "not_sent"`, `stage: "preflight"`, `stale_screen: true`, plus current `screen_gen` and `expected_screen_gen`).

## Several devices

Only one device is controlled at a time; every other tool acts on it. With one device connected nothing changes.

| Tool | Parameters | Notes |
|---|---|---|
| `iphone_list_devices` | `links` (default false) | Every iPhone/iPad connected over USB or Wi-Fi: name, model, iOS version, UDID; marks the one being controlled and whether it has an auto-unlock passcode. With `links: true`, also includes each device's USB and Wi-Fi links |
| `iphone_select_device` | `device`: UDID, device name, or `auto` | Switches to that device and keeps controlling it, also after a restart. A unique substring of the name works too, and a known/paired offline device can be pre-selected by UDID to take over automatically once online. `auto` goes back to automatic choice: the controlled device is kept until it disconnects. Ready in seconds under native control (iOS 27+) or when re-attaching a running background WDA; a cold WDA start takes 10–60 s. Refused when `IPHONE_UDID` is set (or `auto` when named instances exist) |

## Developer tools (opt-in)

With `IPHONE_CONTROL_DEV_TOOLS=1` in the MCP server's environment, six more tools are listed. They are off by default, so agents that don't need them don't pay for their descriptions.

| Tool | Parameters | Notes |
|---|---|---|
| `iphone_app_logs` | `process`, `grep`, `since` (seconds, default 60, at most 3600; omitted with `after_seq` disables the time cutoff), `limit` (default 100, 1 to 1000), `errors_only`, `after_seq` (integer ≥ 0) | The phone's unified log (os_log) at the default, Error and Fault levels, one line per entry: seconds ago, `process[pid]`, level, subsystem, message. Pass the returned `cursor` as `after_seq` to paginate incrementally oldest-first without duplicates or gaps (also returned as structured `cursor`/`more`/`dropped`/`cursor_reset`/`started_now`/`lines`). `process` is an app (name or bundle ID) or a process name. Read-only. See the recording notes below the table |
| `iphone_crash_reports` | `filter`, `name` | Lists crash reports, newest first (at most 50); with `name`, returns that report (`.ips`, cut at 40,000 characters). Read-only |
| `iphone_install_app` | `path` | Installs a signed `.ipa` or `.app` from a path on the machine that runs the daemon. Destructive: it replaces an installed copy of the same app |
| `iphone_uninstall_app` | `app` | Removes an app and its data. `app` must be a bundle ID or the full display name (case-insensitive); an empty, partial or ambiguous name is refused and the candidates are listed. Refuses to remove the WebDriverAgent runner. Inside any AI task, always pauses for human confirmation regardless of `--app` scope. Destructive |
| `iphone_web_targets` | — | Inspectable web pages and WebViews over the Web Inspector service: Safari tabs and inspectable WebViews in apps (debug builds of Capacitor, Cordova, React Native…). One line each: id, type, app, title, URL. Only apps in the foreground answer; needs Settings → Safari → Advanced → Web Inspector. Read-only |
| `iphone_web_eval` | `expression`, `target`, `timeout` (10 s, at most 60) | Runs JavaScript in a page and returns the result as JSON; a promise is awaited, a DOM node comes back as its description (`"<body>"`). `target` is an id from `iphone_web_targets`, or text in the URL or title; it can be left out when there is one page. Destructive: a script can change the page, submit forms and send requests |

How `iphone_app_logs` records:

- The first call starts recording, so earlier lines aren't available: call it once, reproduce the problem, call it again.
- Debug and Info messages are left out, because streaming them makes every process on the phone produce them and slows it down.
- The buffer keeps the last 20,000 lines and at most 8 MB of text, and each message is cut to 600 characters. When it doesn't reach back as far as `since`, the result says how old its oldest line is.
- Recording stops after 15 minutes without a call, when the daemon switches to another device, and when the device goes offline.

See [SECURITY.md](../SECURITY.md#developer-tools) before turning these tools on.

## Tasks

An AI task (docs/task-control.md) is kept by the daemon. While one runs, only requests carrying its token act on the phone; anyone else may look (screenshots, elements, status) but is refused for actions until the user takes over. `iphone-control viewer` starts its agents in a task, and `iphone-control task run -- <command>` does the same for any other agent platform. Both hand the token to this MCP server in `IPHONE_CONTROL_TASK_TOKEN`. A task can be limited to some apps (`task run --app …`): outside them, each action waits for the user to confirm, the same way as `iphone_confirm`; a rejection refuses that step and tells the agent to go back. With the token set, every tool call is first announced to the daemon, which records it as a step for the control page, holds it while the task is paused, taken over or waiting for a confirmation, and refuses it once the task ended; the result is reported back afterwards. One more tool is listed:

| Tool | Parameters | Notes |
|---|---|---|
| `iphone_confirm` | `action`, `detail` | Asks the user to confirm one step (paying, deleting, sending a message, changing account settings…) and waits for the answer, given on the control page or with `iphone-control task approve` / `reject`. A normal result means approved; an error means rejected or the task ended, and the agent must not do the step |

Without the variable, the tool list and every call are unchanged; while a task runs, a plain MCP server's actions are refused with a message that says which task holds the phone.

## Auto-unlock and "read-only" tools

When auto-unlock is configured for the controlled device, a locked phone is unlocked first by the action tools and by `iphone_screenshot`, `iphone_list_elements` and `iphone_wait_for`. `iphone_status`, `iphone_list_apps`, `iphone_list_devices`, `iphone_select_device`, the developer tools and `iphone_press_button` with `lock` never unlock it. Native control unlocks through the accessibility service and HID without WDA; on a device on WDA, while WDA is unavailable nothing is unlocked.

Every tool carries MCP annotations: the six core read-only tools (`iphone_status`, `iphone_screenshot`, `iphone_list_elements`, `iphone_list_apps`, `iphone_wait_for`, `iphone_list_devices`) are `readOnlyHint: true`, as are `iphone_app_logs`, `iphone_crash_reports` and `iphone_web_targets` when developer tools are on, plus `iphone_confirm` inside a task (ten in all). "Read-only" means they don't change what's on screen; with auto-unlock on, `iphone_screenshot`, `iphone_list_elements` and `iphone_wait_for` still unlock the phone first. The action tools are not read-only, and taps, long-presses, `iphone_terminate_app` and `iphone_batch` are also marked `destructiveHint: true`, since what they hit on screen can delete or send things. So are `iphone_web_eval`, `iphone_install_app` and `iphone_uninstall_app`.

## Returning the screen after an action: `then`

The input tools under *Acting* and `iphone_batch` accept the following options. `iphone_scroll_collect` returns its own collection and final match. `iphone_select_device` does not: use `iphone_status` after switching to check that the new device is ready.

| Parameter | Meaning |
|---|---|
| `then` | `none` (default), `elements` (up to 80 elements) or `screenshot` |
| `then_filter` | With `elements`: only elements matching this text or type |
| `then_region` | With `screenshot`: `[x, y, width, height]` to return only an enlarged region (for example a game board) |
| `then_settle` | Seconds to wait for the screen to settle first (default 1.5, max 10) |
| `expect_screen_gen` | Positive integer `screen_gen` expected under the device lock before acting; mismatches fail closed at preflight (`stale_screen: true`, `delivery: "not_sent"`) |
| `expect_text` | Post-action assertion: wait for this text to appear on screen (excluding text typed inside an editable field); fails with `stage: "readback"` while preserving real `delivery` |
| `expect_disappeared` | Post-action assertion: wait for this text to disappear from a complete, uncovered screen; when combined with `expect_text`, disappearance is checked first within the shared `expect_timeout` |
| `expect_timeout` | Shared timeout in seconds for `expect_text` / `expect_disappeared` (0 to 30, default 3; 0 checks a single snapshot) |

"Settled" means two consecutive element trees match and no loading spinner is shown. On screens with few elements (games, maps) it compares screenshots instead. The result says how long it waited, whether something is probably still loading, and whether a dialog is in the way.

If the screen was looked at before the action (a screenshot, the element list, or the previous action's `then`), the result also says whether the screen changed. When exactly the same action (same tool and parameters) leaves the screen unchanged again, from the second time on it says how many times in a row this has happened and to try something else instead, so an agent going round in circles is told so. A different action, different parameters or a changed screen start the count again.

Without `then`, the result still warns when a system alert covers the screen, because taps and swipes would land on the alert.

## Screenshot guides

Both are off by default, work on the full screen and on a region, and change neither the image size nor the coordinate conversion.

- `grid: true` draws a point-coordinate grid with the numbers along the top and left edges. The text says how far apart the lines are (`50 pt grid`). A region too small for a line gets none, and the text doesn't mention a grid.
- `mark_last_tap: true` draws a hollow red cross where the last tap or long press landed, by coordinates or by text, and adds `last tap (x,y)` to the text. The pixel in the middle keeps its color. The mark belongs to the screen the tap was made on: it is gone after the next action that may change the screen (a swipe, Home, launching or quitting an app, submitting text), when the phone is locked or unlocked, and when the screen rotates. Typing without submitting and the volume keys keep it. Nothing is drawn when the point is outside the region.

## Batches: `iphone_batch`

`steps` is a list of up to 20 objects, each `{"tool": <name>, ...parameters}`. Allowed tools: `iphone_tap`, `iphone_tap_element`, `iphone_long_press`, `iphone_swipe`, `iphone_type_text`, `iphone_press_button`, `iphone_launch_app`, `iphone_terminate_app`, `iphone_open_url`, `iphone_wait_for`, and `{"tool": "wait", "seconds": n}` (n ≤ 5).

Steps run in order. The batch stops at the first error, the first `iphone_tap_element` that finds nothing, or any step whose delivery is `unknown`, and reports per-step and aggregate results in `structuredContent.delivery` and `structuredContent.batch` (`total_steps`, `completed_steps`, `skipped_steps`, `failed_step`, `stopped_reason`, `steps`). `expect_screen_gen` is verified before the first device step (or via a guarded status check for all-`wait` batches); `expect_text`, `expect_disappeared` and `then` apply once at the top level after all steps succeed (and are rejected inside individual steps). `reuse_elements: true` lets `iphone_tap_element` reuse the element tree from the last 10 seconds; use it only when the steps don't change the layout (for example pressing keys on the same keypad).

`one_gesture: true` is for a batch made only of `iphone_tap` steps: the points are tapped one after another in a single WDA gesture, one finger per point, about 0.04 s apart, with no wait for the interface in between. Use it to press keys on one keyboard when a field doesn't take `iphone_type_text` (some in-app web views only take key taps): on an iPhone 12 mini, 7 digit keys took 1.9 s instead of 3.6 s, 20 took 4.6 s instead of 9.6 s. Nothing is checked between the taps, so check the result afterwards with `then` or a screenshot. Any other kind of step in the batch is an error and nothing runs. Without WDA it falls back to tapping the points one by one.

`stop_on_app_change: true` stops the batch when another app comes to the front that no step asked for, for example after tapping an ad or when the app crashes. The app in front at the start is noted (the phone is unlocked first if needed) and named on the first line of the result; the daemon then checks it before each step, under the same device lock the step runs under. After `iphone_launch_app`, `iphone_open_url`, `iphone_terminate_app` or Home the batch goes on in the app that came to the front, and stops if that can't be confirmed. After a step that locks the phone, only `wait`, another lock, `iphone_launch_app` and `iphone_open_url` are accepted. It can't be combined with `one_gesture`.

If the MCP client cancels the call, the remaining steps don't run; a request still queued for the device is dropped too. If no device was selected and the controlled device changes during a batch (for example it was unplugged and another one took over), the batch stops with an error.

```json
{
  "steps": [
    {"tool": "iphone_launch_app", "app": "设置"},
    {"tool": "iphone_tap_element", "text": "通用"},
    {"tool": "iphone_tap_element", "text": "关于本机"}
  ],
  "then": "screenshot"
}
```

## Native control and WDA

iOS 27 and later are controlled natively by default; `ICTL_IOS_BACKEND=wda` goes back to WebDriverAgent, which iOS 26 and earlier always use. The tools and their results are the same, so agents needn't care, with a few differences:

- **Rows off the screen aren't listed:** scroll a long list to a row before finding or tapping it by text (WDA lists such rows but can't tap them).
- **Text is pasted:** `iphone_type_text` puts the text on the phone's pasteboard and pastes it; the daemon taps *Allow Paste*, reads the field back and restores the pasteboard at once. With `IPHONE_CONTROL_TYPE_KEYS` (`us` or `de`, matching the active non-composing keyboard's hardware layout), text whose characters all have a key there (excluding straight quotes) is typed as keys and read back instead; composing keyboards (such as Pinyin) fall back to pasting automatically, and keys that don't read back as committed text are taken back before pasting.
- **Coarser elements:** the accessibility service often makes one element of a whole row ("Wi-Fi, Home-WiFi"), so `iphone_list_elements` is shorter than with WDA; finding by contained text still works.

## HID fallback

When WDA can't be reached, screenshots, taps, swipes and buttons fall back to CoreDevice HID (iOS 27 or later). Before each HID touch, orientation is queried first via Lockdown `SpringBoardServices` (accurate across all four orientations without taking a screenshot), falling back to screenshot aspect-ratio verification with a recent WDA orientation only if SpringBoard does not answer. The remaining limits on screen size and redoing an action are in the [Tools guide](https://derrors.github.io/iphone-control/en/guide/tools#when-wda-is-down-the-hid-fallback).

## Tips for agents

- Prefer `iphone_tap_element` over coordinates when the element has text.
- Games, maps and video have no useful element tree: work from screenshots and zoom into small icons with a region.
- Ask the user before anything that pays, deletes, sends a message, or changes account or privacy settings (the server's instructions say the same).
