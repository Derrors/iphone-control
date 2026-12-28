# Navigation, Selectors, Scrolling, and Batching

## Disambiguating Duplicate Labels (`kind`, `id`, `match`, `within`, `within_kind`)

Many iOS screens repeat the same visible word across a title, a text field, and an action button (for example `"Search"` as `StaticText`, `SearchField`, and `Button`), or repeat `"Delete"` / switches across list rows. Instead of guessing `index`:

- Filter by element type with `kind` (case-insensitive, e.g. `Button`, `TextField`, `SearchField`, `Cell`, `Switch`, `StaticText`):
  ```json
  {"text": "搜索", "kind": "Button"}
  ```
- Filter by exact accessibility identifier (`id="..."` in `iphone_list_elements`) with `id`; when `id` or `kind` uniquely identifies the target, `text` may be `""`:
  ```json
  {"text": "", "id": "com.apple.settings.general"}
  ```
- Scope matching to a specific row, dialog, or container with `within` and/or `within_kind`:
  ```json
  {"text": "Delete", "within": "Alice", "match": "exact"}
  {"text": "删除", "within_kind": "Alert"}
  {"text": "", "kind": "Switch", "within": "飞行模式"}
  ```
  Use nonempty strings for both scope options. A named row or a title inside a container can identify it. Multiple matching scopes contribute matches in screen-tree order. The scope itself and its identifying anchor are excluded, except when a control carries that title itself (a native Settings row is one `Switch "VPN"`) and nothing else in the row matches. On flattened screens the daemon can infer nearby controls on the same row; a control goes with the title next to it. When that is ambiguous (several items on a line that positions do not separate, a wide screen without containers), nothing is tapped, a wait for `disappeared` does not succeed, and the message says so: use an accessibility `id` or `within_kind`.
- Control text matching with `match`:
  - `"auto"` (default): exact label/name first, then case-insensitive substring.
  - `"exact"`: exact label or name only (useful when `"App"` must not match `"Apple Account"`).
  - `"contains"`: substring match without preferring exact.

An exact `within` match takes priority. Unless `match` is `"exact"`, a substring can also match if there is no exact scope. A scroll search keeps looking for the exact scope before settling for a substring. Scoped taps read a fresh screen even in a batch with `reuse_elements`. Update the daemon first. Older daemons reject scoped calls.

The same `kind`, `id`, `match`, `within`, and `within_kind` options work on `iphone_wait_for` (`state: "appeared"` and `"disappeared"`).

## Covered Targets and TOCTOU Protection

- `iphone_tap_element` automatically shifts the tap to an uncovered part of an element when a floating bar or keyboard covers its center, and refuses to tap if the element is completely covered.
- Before sending the tap, the daemon verifies that the target point is within bounds and that the screen context (foreground app and orientation under iOS 27 native control, and cached-tree staleness when reusing elements) has not drifted since the tree was read. If context drifted, nothing is tapped (`tapped_nothing: true`)—re-read the screen before acting.

## Launching Apps (`iphone_launch_app`)

- App name lookup checks exact display names first, then 32 built-in Apple system app aliases across English, Simplified Chinese, and Traditional Chinese (e.g. `Settings`/`设置`/`設定`, `Photos`/`相册`, `Messages`/`信息`), then case-insensitive substring match (ignoring hidden system services).
- If the target app is already in the foreground (except SpringBoard), `iphone_launch_app` checks for a blocking alert and short-circuits without relaunching.

## Long Lists & iPad Split Views

- **Tap an off-screen list item:** pass `scroll: "down"` (or `"up"`) and `max_scrolls` (default 8, max 15) to `iphone_tap_element`. On iOS 27 native control, off-screen rows are not listed at all until scrolled into view.
- **Read/collect a list without tapping:** use `iphone_scroll_collect` with optional `filter`, `until`, `max_scrolls`, and `limit`.
- **iPad split views (Settings, Mail):** swiping at screen center scrolls the detail pane, not the sidebar. Pass an explicit `x` inside the sidebar column to `iphone_scroll_collect` (or swipe inside that column).

## Batching (`iphone_batch`)

- Use `iphone_batch` (up to 20 steps) when every step is predictable (opening a menu tree, entering a keypad code, filling a known form).
- Set `reuse_elements: true` only when consecutive `iphone_tap_element` steps do not change the layout (e.g. pressing keys on one numeric keypad).
- Set `one_gesture: true` when all steps are `iphone_tap` on one keyboard or keypad (much faster, especially for WebViews that ignore `iphone_type_text`).
- Put `then: "elements"` or `then: "screenshot"` on the batch call itself rather than individual steps.
