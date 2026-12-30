# Changelog

**English** | [简体中文](CHANGELOG.zh-CN.md)

What changed in each release, one line per change. Versions follow [Semantic Versioning](https://semver.org/); while at 0.x a minor version may break things, so read *Upgrade notes* first.

## [Unreleased]

### Security

- Added opaque secret handle filling (`iphone_fill_secret`, `1C`, zero new external dependencies, `size_of::<Response>()` unchanged, standard MCP tools 21 → 22 / `BATCH_TOOLS` 16 → 17): opt-in via `IPHONE_CONTROL_ALLOW_SECRET_HANDLES=1` (off by default, fail-closed on invalid values) using strict `env://ICTL_SECRET_<NAME>` handles resolved locally by the daemon into volatile-zeroed `ZeroizingString` buffers so plaintext never enters LLM context, MCP responses, task JSONL, `replay`, offline HTML reports, or `diagnose` bundles (`ICTL_SECRET_*` redacts to `<set (secret handle)>` without length, and both `task run` and Web Viewer agent subprocesses strip `IPHONE_CONTROL_ALLOW_SECRET_HANDLES` and all `ICTL_SECRET_*` variables). Strictly verifies a live, focused, enabled `SecureTextField` (rejecting plain `TextField`s even if labeled “Password” and never allowing blind typing or `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK`), requires zero-plaintext human confirmation with TOCTOU foreground/field/mode re-verification inside AI tasks (`PendingSecretFill` witness with no `allow_clean`), immediately scrubs host memory and device pasteboard on iOS 27+ native paste (`Tunnel::paste_secret` / `scrub_pasteboard`), never reads back password field values (`field_verified: Some(false)`), redacts secrets from upstream errors, and supports zero-side-effect `DryRun` rehearsal annotations.
- Added a default-on privacy guard (`IPHONE_CONTROL_PRIVACY_GUARD`, customizable via `IPHONE_CONTROL_PROTECTED_APPS` and exact-only `IPHONE_CONTROL_UNPROTECT_APPS`) protecting password managers, 2FA authenticators, Apple Wallet/Passwords, wallets, and major banking apps (excluding WeChat) across both AI tasks (single-task in-memory confirmation merged with `--app`, never persisted) and non-exempt standalone MCP (hard-denied at preflight while preserving human viewer, `Takeover`, and escape hatches `PressButton`/`TerminateApp`/`Touch(Up)`/`Status`/`ForegroundApp`); also adds pre-overlay RGB8 gray-box screenshot masking on OTP/protected-app notification banners and App Switcher cards, context-gated `[OTP_REDACTED]` redaction before filtering/matching across all UI/log/crash outputs and blocker names (blocking enumeration oracles without affecting `ictl-unlock`), zero-plaintext password/OTP input gating (`SecureTextField` / `OneTimeCode`), and `CachedShot` isolation so protected or unknown frames never populate shared screenshot cache.
- Dangerous or obfuscated URL schemes (`javascript`, `data`, `file`, `blob`, `vbscript`, `shortcuts`, `workflow`, `itms-services`, and schemes with control characters, whitespace, or non-RFC-3986 syntax) are now hard-denied at preflight across all callers without unlocking the phone (`itms-apps` / `itms-appss` remain allowed); high-risk system/communication schemes (`tel`, `telprompt`, `sms`, `facetime`, `facetime-audio`, `mailto`, `prefs`, `app-prefs`) now require single-shot human confirmation in all AI tasks without widening `--app` scope.
- AI task confirmation prompts now fail closed after 120 seconds by default (`IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS`; positive integers clamp to `15..=3600`, `0` waits indefinitely), pausing the countdown during `Takeover`, auto-denying only that step and returning the task to `Running`.

### Improvements

- Added pure-computation sparse accessibility tree detection (`3B-1`, zero new dependencies, zero `Data`/`Response` size growth): `ictl-ui` computes exact 2D rectangle union coverage and granular interactive control counts on the complete, unfiltered tree (`Tree::coverage` / `Tree::is_sparse`, excluding single giant canvas/map nodes > 40% screen area from both coverage and interactive count, while never flagging `incomplete` trees, loading/spinner screens (`ActivityIndicator`), lock/passcode screens, minimal native login/home pages, or visible alerts/sheets/dialogs/popovers/keyboards); `iphone_list_elements` and `then: "elements"` report `structuredContent.sparse_tree: true` (omitted when false/unknown) alongside bilingual guidance to switch to `iphone_screenshot(grid=true)`.
- Added progressive safety control modes (`drive` / `dry_run` / `guide` / `read_only`) and realtime Web Viewer screen annotations (`2E`, zero new external dependencies, `size_of::<Response>() < 128` unchanged):
  - **Monotonic control-mode lattice (`Drive < DryRun < Guide < ReadOnly`) & fail-closed wire/HTTP enforcement**: configurable via `--mode` / `IPHONE_CONTROL_MODE` on `iphone-control mcp` and `iphone-control task run`, plus human-only dynamic switching via `iphone-control task mode <mode> [id]` and the Web Viewer runbar (transitioning `non-Drive -> Drive` sets `recheck = true` so the agent must re-observe the screen; non-`Drive` running tasks allow direct human click-through in the Viewer/CLI while keeping `SelectDevice` locked). Non-`Drive` envelopes encode in highest-priority `op: "mode_guarded"` (failing closed on pre-2E daemons), and `mcp --url --mode <non-drive>` sends `X-Ictl-Mode` and refuses tool calls against viewers lacking `x-iphone-control-mode-guard: 1`.
  - **Zero-side-effect `DryRun` rehearsal (`DryRunPermit`)**: structurally isolated in `Daemon::handle_dry_run` without entering mutating dispatch, never bumping `screen_gen` or clobbering `g.cache.elements`, still enforcing blocked URLs, `1A` privacy isolation (without mutating `protected_approved`), `call_guard`, and block-only `banner_guard` (never swiping even under `BannerGuardMode::Dismiss`). Emits blue dashed preview overlays in the Viewer, returns `[DRY-RUN]` with `Outcome { dry_run: true }` (`delivery: "not_sent"`), skips `Settle`/`AlertCheck`, sets `expectation.skipped: "dry_run"`, and lets `iphone_batch` record `status: "dry_run"` and continue rehearsing subsequent steps.
  - **Realtime screen annotations (`iphone_annotate`, standard MCP tools 20 → 21, `BATCH_TOOLS` 15 → 16)**: daemon `AnnotationHub` (redacting labels via `redact_diagnostics`, capping 8 active overlays, TTL clamped `500..=30000 ms`, clearing on device switch/detach) streamed over `Request::AnnotationEvents` → Viewer `StateHub` (aborted immediately at 0 SSE viewers or offline) → `event: annotate` SSE → click-through (`pointer-events: none`), XSS-safe (`textContent`-only) SVG overlays (`guide` amber dashed, `dry_run` blue dashed), with full persistence and zero-script HTML audit report / `task replay` support.
- Added three native/dual-stack hardware capabilities (`2D`, zero new external dependencies, `size_of::<Response>() < 128` unchanged):
  - **Two-finger pinch/rotation (`iphone_pinch`, standard MCP tools 19 → 20)**: shared adaptive safe-radius geometry (`ictl_types::PinchPlan`) rejecting edge-too-close centers and no-op parameters at preflight (`Delivery::NotSent`), Native iOS 27+ CoreDevice multi-touch HID (`build_multitouch_report`) with 2-contact `InputRecovery` + `close()`/`finish_contacts` two-finger release recovery across all 4 rotations, WDA iOS 17–26 tick-aligned W3C `/actions` (`finger1`/`finger2`), full `scope_check` / `privacy_check` / `sensitive_check` / `call_guard` / trajectory-wide `banner_guard` coverage, and `iphone_batch` support (mutually exclusive with `one_gesture: true`).
  - **Native accessibility press (`iphone_tap_element(method: "auto" | "hid" | "ax")`)**: fail-closed wire envelope `tap_method` so older daemons reject explicit non-auto methods at parse time (even when combined with `within` or `expect_screen_gen`), exact 1:1 `ax_object` propagation from `ictl-ax` through `ictl-ui::{Node, Element}`, `AXPTranslatorRequest` (`requestType = 7`, `actionType = 5`) keeping the `remoteAXService` session alive on non-zero `AxActionFailed`, explicit preflight refusal (`Delivery::NotSent`) on WDA routes, and D31 compile-time `SensitivePermit` consumption by value in `Daemon::native_ax_press`.
  - **Sandboxed AFC file transfer (`iphone_pull` / `iphone_push` under `IPHONE_CONTROL_DEV_TOOLS=1`, dev tools 6 → 8; plus CLI `iphone-control pull` / `iphone-control push`)**: daemon host I/O unconditionally jailed inside `<data_dir>/files/` (`0700`/`0600`, `O_NOFOLLOW`, atomic `.tmp-afc-*` replace, symlink/traversal refusal, zero escape branches), POSIX device-path normalization and push directory allowlist (`/Downloads/`, `/PublicStaging/`, `/DCIM/`, `/Books/`, `/Documents/`, `/Recordings/`), dual-stack USB + Wi-Fi (`com.apple.afc.shim.remote` / Lockdown `com.apple.afc`) 256 KiB chunked streaming with 256 MiB cap and on-the-fly SHA-256 (`Data::AfcTransfer`), off-lock `Lane::Apart` serialization via `afc_lock`, unconditional AI-task human confirmation for all `AfcPush` and `/DCIM`/`/PhotoData` `AfcPull` (`AlwaysWhenScoped` otherwise), and CLI `.cli-staging/` RAII staging with shell completions.
- Upgraded `iphone_batch` with structured declarative flow control and runtime variable interpolation (`3A-1`), backed by a lightweight zero-poll daemon observation primitive `Request::QueryElement` (reusing `Data::Element` with an optional `absence_unverified` flag and zero `Response` size growth, never bumping `screen_gen`, warming `g.cache.elements`, enforcing `1A` foreground privacy + OTP anti-oracle redaction + unconditional `SecureTextField` value stripping, and intentionally excluded from `ictl_tasks::observes()` so local batch probes cannot clear `must_look_first` after human takeover):
  - Added three batch-only primitives (`assert`, `when`, `read_field`) under strict static quotas (`BATCH_MAX_STEPS = 20` counted across all expanded nodes, `BATCH_MAX_DEPTH = 3`, `BATCH_MAX_VARS = 16`, `BATCH_MAX_VAR_CHARS = 1024`, variable identifier `^[A-Za-z_][A-Za-z0-9_]{0,31}$`, no loops, and strict mutual exclusion with `one_gesture: true`).
  - `assert` checks `present` / `absent` via instant `QueryElement` (`timeout = 0`) or `WaitFor` / `WaitForDisappearance` (`0 < timeout <= 10`), failing closed when `absence_unverified` is true on incomplete/empty trees or ambiguous flat scopes, forwarding `expect_app` and propagating `expect_screen_gen` continuously across all batch steps, and stopping with `assertion_failed` on mismatch; `when` branches on instant `QueryElement` into `then_steps` / optional `else_steps` (failing closed on `state: "absent"` when `absence_unverified` is true) and accounts unchosen branch nodes in `skipped_steps`; `read_field` extracts 11 element/geometry fields into `structuredContent.batch.vars`, hard-refusing `value` / `value_or_label` on `SecureTextField` (`secret_field_redacted`) and values > 1024 chars (`var_too_long`); pure read-only batches skip redundant `Request::Settle` when `then` is requested.
  - Added single-pass `{{var}}` interpolation with lexical preflight declaration checks, exact single-placeholder rules for numeric slots, runtime `unbound_var` / `invalid_var_value` fail-closed guards, full post-interpolation re-validation through daemon execution-point gates (including `1B` URL scheme blocking), and recursive `secret: true` redaction across nested `when` branches in task logs.
- Added zero-`ffmpeg` pure-Rust HEVC screen recording (`iphone-control record [-o FILE] [-d SECS]` and `iphone-control task run --record [--record-out FILE]`) and optional `audio_only` CoreDevice HID keepalive (`IPHONE_CONTROL_MEDIA_MODE=full|audio_only`):
  - `ictl-video::fmp4` muxes iOS 27+ Annex-B HEVC frames straight into standard ISO/IEC 14496-12 + 14496-15 (`hvc1` + `hvcC`) fragmented MP4 (`ftyp` + `moov` + progressive 1 s `moof`/`mdat` fragments) with full H.265 SPS sub-layer PTL and conformance-window cropping, clockwise `tkhd` rotation matrices, clean single-frame flush, and non-corrupting flush on mid-stream SPS/resolution changes.
  - `iphone-control record` lazily creates private `0600` (`O_NOFOLLOW`) output files only after the first valid keyframe, caps framed payloads at 16 MiB with a cancellation-safe incremental reader, holds up to 100 ms on cold start for `ScreenMsg::Info` rotation metadata without dropping frames, and holds the shared maintenance lock like `viewer`; `task run --record` / `--record-out` records locally to `<data_dir>/tasks/<id>.mp4` (or custom path), rejects `--url` up front, and flushes cleanly before `std::process::exit` without altering the task exit code.
  - `IPHONE_CONTROL_MEDIA_MODE=audio_only` (default `full`) skips starting the phone's 60 fps HEVC hardware encoder when no viewer or recording is attached, automatically upgrades to `full` on viewer/`record` attach, closes the video stream after a 250 ms debounce (guarded against ABA reconnects and active held fingers) once all viewers exit, falls back to `full` on non-primary foldable displays, and keeps `clear_left_viewed` on `full` to reliably clear crashed Dynamic Island indicators.
- Added real-device environment guards and human-in-the-loop authentication handoff (`IPHONE_CONTROL_CALL_GUARD`, `IPHONE_CONTROL_BANNER_GUARD`, and `iphone_wait_auth`):
  - Incoming / active phone call guard (`IPHONE_CONTROL_CALL_GUARD`, on by default) intercepts actions preflight (`delivery: "not_sent"`) when `com.apple.InCallService` is frontmost or paired top incoming-call banner controls appear (including before scoped task confirmation prompts), atomically pauses active AI tasks (`state: "paused"` + `control` with `by: "call_guard"` and `recheck`), and pushes a PII-free `call-paused` notification (60 s cooldown), while keeping human viewer controls, `Takeover`, and `Touch(Up)` exempt.
  - Top push notification banner guard (`IPHONE_CONTROL_BANNER_GUARD`, default `block`, optional `dismiss` / `off`) guards top-30% coordinate/element actions (`Swipe` start point only; zero extra RTT on middle/lower screen taps; excludes system `Alert`/`Sheet` modals and navigation/status bars), either refusing safely without leaking banner text or swiping the banner away before rechecking overlays/foreground and anchoring `screen_gen`.
  - Added `iphone_wait_auth` (bringing standard MCP tools to 19): off-lock human authentication handoff that closes idle native HID sessions when no viewer is active, sends a redacted `auth-required` notification, tolerates `Takeover`/`Paused`, wakes immediately on `stop`/`say`/`ctx.gone`, enforces `1A` privacy isolation on unapproved protected apps, and refreshes `screen_gen` and `Task::observed()` on completion.
- Added a monotonic `screen_gen` observation counter across daemon observations/actions and an optional `expect_screen_gen` optimistic concurrency guard (wire-wrapped in `screen_guarded` so older daemons reject it safely): stale actions—including screens that change while waiting for interactive approval—fail closed at preflight with `delivery: "not_sent"`, `stage: "preflight"`, `stale_screen: true`, and current `screen_gen`.
- Action tools and `iphone_batch` now support built-in post-action `expect_text` / `expect_disappeared` assertions with a shared `expect_timeout` (default `3.0` s), reusing fresh element trees where safe and reporting expectation failures with `stage: "readback"` and `structuredContent.expectation` without altering the true `delivery` status.
- Unified `iphone_batch` onto the structured `Delivery` contract (`structuredContent.delivery` + per-step `structuredContent.batch` summary across all outcomes including preflight errors and `one_gesture`), hard-stopping immediately if any step returns `Delivery::Unknown`.
- AI task logs (`tasks/<id>.jsonl`) now record a 6-stage `timings_ms` latency breakdown (`admit`, optional `human_wait`, `lock_wait`, `observe`, `dispatch`, `settle`, `total`) on closing `"step"` events (splitting `TapElement` observation vs tap dispatch and deduplicating nested confirmation waits), plus `ended` on `"done"`.
- Added `iphone-control task replay <id> [--json]` to replay finished tasks (online, offline via `<data_dir>/tasks/<id>.jsonl` or a `.jsonl` path, or over `--url`) with aligned stage tables, deterministic P50/P90/Max percentiles separating human wait from pure automation latency, and Top-3 slowest steps.
- Added `iphone-control task export <id> [-o FILE] [--raw]` and Web Viewer `GET /api/agent/tasks/<id>/export` (plus an Export button on finished live tasks, available to read-only logins, and step duration/stage tooltips) generating self-contained offline HTML audit reports with zero `<script>`, zero external links, strict CSP, and secondary redaction by default (forced in Viewer).
- `iphone-control doctor --json` now outputs a structured, machine-readable diagnostic report (`summary.ok`, sections, checks, hints, and device metadata; redacted by default, pass `--raw` for unredacted output) backed by a single-source `DoctorReport` model (`Data::Doctor`).
- Added `iphone-control diagnose [-o FILE]` to collect a strictly whitelisted, always-redacted `.tar.gz` troubleshooting bundle (doctor output, daemon snapshot, redacted config/state, stripped task summary, and UTF-8-bounded log tails — never screenshots, passcodes, credentials, or task payloads) with automatic offline fallback when the daemon is unreachable.
- `iphone_app_logs` now supports monotonic `after_seq` incremental cursor pagination (oldest-first, omitting `since` disables the 60 s cutoff) and returns structured `cursor` / `more` / `dropped` / `cursor_reset` / `started_now` fields while blocking privacy side channels under `IPHONE_CONTROL_PRIVACY_GUARD`.
- When a phone drops off Wi-Fi on a Mac and stays unreachable after unlocking it, `doctor` and the FAQ now explain how to get it back without a cable (#500).
- When typing is refused because no keyboard was found, the message now names the setting that skips the check, for when the keyboard is in fact open (iOS 27 and later) (#503).

### Fixes

- Typing now works in sheets shown by another process, such as the App Store's “Write a Review”: it was refused with “No keyboard on screen” although the keyboard was open (iOS 27 and later) (#502, #503).
- Stopping the daemon (SIGTERM, `iphone-control service stop`) while a request is still watching the screen (settling after an action, `iphone_wait_for`, waiting for a launched app to come to the front) now ends that wait at once, so the phone's screen media stream stops right away instead of 0.5 to 1 s later (up to 2.8 s after `iphone_launch_app`). While that stream is up, iOS blackens camera frames. The action itself is never cut short (#510).

## [0.6.1] - 2026-12-29

Fixes WebDriverAgent freezing after a few minutes of use on iOS 17–26.

### Fixes

- On iOS 17–26, WebDriverAgent no longer freezes after a few minutes of use, which made the phone unavailable for up to a minute and often asked for the passcode again on the device. A WebDriverAgent that was already running before the update is replaced the next time it restarts (#497).

## [0.6.0] - 2026-12-29

Type on the phone from your browser, faster auto-unlock, stricter approval of web page scripts in AI tasks, and Apple ID sign-in fixed again.

### Upgrade notes

- The control page on the local network (`viewer --lan`) now uses its own long-lived certificate authority. Trust the new `viewer-tls/cert.pem` once in browsers and clients that use `--ca`; after that a new IP address no longer needs a restart or trusting it again (#448).
- In AI tasks, `iphone_web_eval` now always asks a person to approve each script, whether or not the task is limited to certain apps (#444).
- Self-hosted anisette servers now need a certificate that can be verified. If yours uses a self-signed or private one, point `ICTL_ANISETTE_CA` at its CA certificate, or signing in and re-signing stop working (#442).

### New

- `iphone_screenshot` accepts optional `grid` and `mark_last_tap` flags to overlay a point-coordinate grid with edge ticks and a hollow red crosshair where the last tap or long press landed (both off by default, keeping image dimensions and coordinate math unchanged). Update the daemon before using these options (#478).
- `iphone_batch` accepts an optional `stop_on_app_change` flag (off by default) that stops remaining steps and returns the current screen if the foreground app changes unexpectedly between steps, and goes on in the new app after steps that switch apps on purpose. Update the daemon before using it (#478).
- `iphone-control install-app <path>` installs an already-signed `.ipa` or `.app` on the phone, without an Apple ID or the developer tools (#485).
- `iphone-control element-at <x> <y>` says which element is at a point on the screen (#488).
- Opt-in `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` lets typing and replacing work in custom-rendered input modals or when an external keyboard hides the soft keyboard (iOS 27 and later) (#492).
- Limit `iphone_tap_element` and `iphone_wait_for` to a row, dialog or other container with `within` and `within_kind`. Update the daemon before using these options (#476).
- Programs that show the phone in a window can now pass on what you type key by key, shortcuts included, through the control socket's new `keys` request (iOS 27 and later) (#433).
- Click the picture on the control page (or the keyboard pill below it) to type directly onto the phone with your computer's keyboard — including shortcuts (Ctrl maps to Command off a Mac), AltGr/dead keys/ISO layouts, and pasting your computer's clipboard with Ctrl/Cmd+V (iOS 27 and later) (#440, #462).

### Improvements

- Auto-unlock is about a third faster on iOS 27 and later. Set `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS=0` to go back to checking every digit (#474).
- `iphone_tap_element` with `scroll` finds and taps things further down a list sooner on iOS 27 and later (#484).
- Taking a screenshot uses less memory and CPU on the computer (#477, #480).
- Reading the screen puts less load on the app in front on iOS 27 and later (#487).
- The control page's picture arrives with fewer stalls, and dragging on it is smoother (#467, #486).
- The control page stops the video while its tab is in the background and picks it up again when you return (#449).
- On Linux with an AMD graphics card, converting the video for browsers without HEVC support takes much less CPU (#475).
- On Windows, the control page can convert video on NVIDIA and Intel graphics cards; not yet tested on such a computer (#463).
- `iphone-control doctor` no longer holds up other operations while it checks other phones over Wi-Fi (#446).

### Fixes

- The control page shows an iPad mini 6 the right way up and lets you touch it (#438).
- Typing on an iPad no longer fails when iPadOS asks whether to allow the paste (#439).
- Apple ID sign-in no longer fails with SRP `-29004` or `-20970` after Apple's changes in December 2026 (#466).
- A key or button no longer stays held down on the phone when the connection breaks in the middle of a press (#443).
- With `IPHONE_CONTROL_TAP_KNOWN=1`, tapping works on the inner display of an unfolded iPhone (#445).
- When WDA can't start because the phone is locked, the message says so instead of asking you to trust the developer (#445).

## [0.5.5] - 2026-12-24

### New

- Windows 11, still experimental: a one-command install, the background service, named instances and `iphone-control update` now work as on the other systems; see [Windows](https://derrors.github.io/iphone-control/en/deploy/windows).
- In AI tasks, tapping, long-pressing, tapping a sequence, or starting a swipe/drag on high-risk payment, deletion, reset/erase, or send/publish buttons now pauses for explicit confirmation against the live screen; enabled by default and controlled by `IPHONE_CONTROL_GUARD_SENSITIVE` (#430).

### Improvements

- The setup guide now suggests Yes when it asks whether to control the phone over Wi-Fi after unplugging it.
- `iphone-control doctor` now redacts UDIDs, non-loopback IP addresses, URL credentials/queries/fragments, email addresses, and home directories (including Windows user folders) by default; pass `--raw` for unredacted output (#430).
- `iphone_launch_app` and `iphone_terminate_app` now resolve common English, Simplified Chinese, and Traditional Chinese aliases for installed Apple system apps (such as `Photos`/`相册` and `Settings`/`设置`) (#430).
- `iphone_launch_app` now skips relaunching when the target app is already in the foreground with no blocking alert (#430).

### Fixes

- `iphone-control login` no longer fails with HTTP 503 (or SRP `-29004`/403 environment errors) from `gsa.apple.com` when the anisette identity uses the rejected `macOS` spelling or an outdated Mac OS X release; refused identities are replaced with one consistent current Mac client-info/User-Agent pair (#432).

## [0.5.4] - 2026-12-23

Experimental Windows 11 support from source, `install.sh` updater 404 fix, iOS 27+ busy-app tolerance, and safer viewer task controls.

### New

- Experimental Windows 11 support when built from source (MSYS2 UCRT64): the daemon, CLI, MCP server (stdio and HTTP), control page and AI tasks run over USB through Apple's device service (Apple Devices app or iTunes). Prebuilt Windows packages, installers, background services, self-update (`update` is `check`-only) and named instances are not included yet; Wi-Fi, iPad, and iOS 26 or earlier (WDA and signing) are untested on Windows (#428).

### Fixes

- `iphone-control update` works again for installations made with `install.sh`: 0.2.3 to 0.5.3 asked for the signed manifest under a name no release has, and stopped with a 404. Releases now carry it under that name too, so those versions can update (#424).
- iOS 27+: when the foreground app stalls its main thread for a few seconds (for example during a heavy cold launch), native screen reads no longer time out at 2 s and kill `axauditd` on the phone right away. The default per-request accessibility timeout is now 4 s (configurable via `IPHONE_CONTROL_AX_TIMEOUT_MS`, 1000–60000 ms, scaling walk and handshake budgets automatically), and a timed-out request retries once on a fresh session before restarting `axauditd` while still recovering promptly from genuine `axauditd` deadlocks (#416).
- The control page keeps tracking an AI task when a control request fails and waits for the task's status before showing it as paused, taken over or stopped. You can also stop a task while it starts (#414).

## [0.5.3] - 2026-12-20

Fresh Mechanical Crab branding.

### Changed

- The browser console and its login page now use the Mechanical Crab mark, including the tab favicon (#410).

## [0.5.2] - 2026-12-19

Foldable iPhone support, sideways iPhone auto-unlock, opt-in faster taps and key typing on iOS 27+, AI task confirmation notifications and secret typing, plus iOS 26 classic DDI fallback.

### New

- When an AI task waits for your confirmation and nobody answers for a while, a Bark / Telegram notification tells you which task is waiting and what it wants to do, without the details; nothing is sent while you have paused or taken over the task (#400).
- `iphone_type_text` takes `secret: true` for passwords and verification codes: the phone gets the real text, while the task's log and the control page, view-only tokens included, show only `••••••` (#400).
- iOS 27+: `IPHONE_CONTROL_TAP_KNOWN=1` (off by default) lets `iphone_tap_element` tap a target the last screen read had without reading the screen again, once the target asked alone and the element on top at the tap point check out: about 0.1 s a tap instead of 0.35 s. The result says when a tap went this way (#397).
- iOS 27+: with `IPHONE_CONTROL_TAP_KNOWN=1`, taps on UIKit's own list rows and buttons (Settings rows, back buttons) also skip the screen read. The phone answers with an element the read doesn't list there; it is asked alone and counts when it is a plain piece of the target (#402).
- iOS 27+: `IPHONE_CONTROL_TYPE_KEYS=us` or `de` (unset by default: all text is pasted) types text as keys in the active keyboard's hardware layout when every character has a key there (straight quotes excluded so Smart Punctuation can't rewrite them), and reads the field back: about 0.2 to 0.5 s instead of 3 to 5 s for a paste. Composing keyboards (such as Pinyin) fall back to pasting automatically; keys that don't read back as committed text are taken back, never deleting text that was there before, and the text is pasted (#395).

### Fixes

- On a foldable iPhone used unfolded, screenshots show the inner display instead of a black picture, and taps land on it; folding or unfolding while connected switches over by itself (#392).
- On a foldable iPhone's inner display held sideways or upside down, iOS 27 native control reads the home screen in screen coordinates, as on an iPad: `iphone_tap_element` hits home-screen icons and the screen size turns with it (#405).
- Automatic unlocking works on an iPhone held sideways at the lock screen; before, it typed nothing and the phone stayed locked (#393).
- iOS 26: WDA never started on phones that refuse the cryptex developer disk image (iPhone 13, iOS 26.2: `HTTP/2 connection closed by peer`). iOS 26 now mounts the classic personalized image, as iOS 17–18 do, and installs the cryptex image only when that fails; an image already mounted, of either kind, is kept (#406).

## [0.5.1] - 2026-12-12

Faster control over Wi-Fi on Linux.

### Improvements

- On Linux, controlling a phone over Wi-Fi responds noticeably sooner: device queries, connecting to the phone and screenshots on iOS 17–26 (WDA) no longer wait an extra beat on every request; macOS was not affected (#381).

## [0.5.0] - 2026-12-12

Major reliability, security, and performance release: tighter AI task isolation and uninstall confirmation, warm lockdown session reuse for faster device services, improved Wi-Fi, video streaming and Touch ID lock-state handling, trimmed signing dependencies with zero audit exemptions, and one-way storage/session cleanup.

### Improvements

- Consecutive device queries and lockdown-started services (app listing, provisioning profiles, Developer Mode, Web Inspector, crash reports, logs, and tunnels) now reuse the kept authenticated lockdown session instead of opening and pairing a new lockdown connection each time (#366, #372).
- Control page tasks run with Claude Code now pass task-scoped overrides to disable local hooks, slash commands/skills, auto-memory, and Chrome integration, designed to keep inheriting account, model, and provider settings from `~/.claude/settings.json` (#332).
- Uninstalling an app during any AI task now always asks for confirmation on the control page, even when the task is not limited to specific apps (#332).
- Concurrent Chinese and English control page tabs now each stay in their own language for live status updates without doubling daemon queries (#330).
- `iphone_list_apps` now fetches only the required app fields and excludes hidden system services from listings and name lookups while still identifying them accurately when in front (#328).
- On iOS 27+ devices using WDA, the HID fallback path now tries querying SpringBoardServices for interface orientation before taking a screenshot when WDA is unavailable (#328).
- Reduced background CPU and memory usage on iOS 27+ accessibility reads and in the control page's video framing and idle demo timer (#356, #357).
- Trimmed unused modules (`cli`, `remote-signing`, `pfx`, `dmg`, `xar`, `stapling`, `verify`, `reader-inspect`, `os-keychain`, `ecdsa`) behind Cargo features in vendored `apple-codesign`, cutting 77 unused transitive crates from `Cargo.lock` and removing all remaining `cargo-audit` vulnerability exemptions (`RUSTSEC-2026-0620`, `RUSTSEC-2026-0387`); transparent to users (#353).
- Updated underlying dependencies (`hyper` 1.13.1, `rcgen` 0.14.12, `console` 0.16.8, and `getrandom` 0.4.4) (#368).

### Fixes

- On Linux with `umask 0002`, `iphone-control update` and `install.sh` no longer reject user services created by `service install`, viewer, or named-instance setup as untrusted; for a service created before, run `iphone-control service install` again (#325).
- Hardened daemon persistence and signing error handling: unreadable `state.json` files refuse startup instead of being overwritten, corrupt state files are backed up to `.corrupt`, Web Inspector scope prompts no longer block device admission while waiting for confirmation, and transient Apple ID / Anisette failures return errors instead of panicking (#327).
- Detect and rebuild dead CoreDevice tunnels on iOS 27+ without unnecessarily restarting the accessibility service, and improved TCP half-close handling on Wi-Fi WDA connections (#328, #364).
- Fixed HID drag and keyboard error recovery so interrupted drags release at the last delivered coordinates and failed shifted or shortcut keys always release held modifier keys; on Linux Wi-Fi discovery, a fresh Bonjour advertisement arriving during a failed probe now retries promptly (#328).
- Control page SSE and MJPEG streams now recover cleanly after closed connections or dropped feeds instead of stalling silently (#330).
- On macOS, HEVC-to-H.264 VideoToolbox transcoding now records a startup-failure fallback to software encoding across connections and excludes screen-rotation format changes from encoder failure classification (#331).
- Fixed remote MCP bridge (`mcp --url`) handling of large responses, cleaned up leftover agent subprocess groups when AI tasks end, restored terminal echo if interrupted while entering a secret, and fixed named-instance MCP config naming in `viewer token` and `iphone_app_logs` `since` schema typing (#331).
- Switching devices is no longer blocked while a Wi-Fi-to-USB handoff drains, and starting a new task during a drain now fails fast with a switching-devices message instead of waiting up to 15 seconds; transient endpoint-listing errors also back off without repeatedly dropping video streams (#345).
- Low-bandwidth HEVC-to-H.264 streaming no longer holds back the final frame on a still screen and reports actual coded dimensions on rotation, and a stalled screen-stream client can no longer hold the HID session open or lock other viewers to low bitrate indefinitely (#354, #355).
- Kept WDA H.264 streaming closer to live on slow links, fixed stale pending-frame state that could re-encode a frame after encoder restarts or rotation, and fixed `iphone-control viewer token` panicking when piped to commands such as `head` (#371, #375).
- When Safari Web Inspector is turned off on the device, `iphone_web_targets` now returns the hint to turn it on instead of an obscure socket error or a 10–20 s timeout, and `iphone_type_text` on WDA clearly explains mismatches when typing over a non-empty field (#372).
- Fixed Touch ID devices running WDA (such as iPad mini 5 on iPadOS 26) being reported as unlocked while locked with the screen off or notifications showing, and omitted iOS 27+ HID pasteboard fallback hints from `iphone_status` on older iOS versions (#373).

### Upgrade notes

- Downgrading back to 0.3.x is no longer supported; upgrading directly from older versions remains safe.
- The control page no longer accepts legacy non-expiring `v1`/`v2` browser session cookies: browsers logged in before upgrading need to enter their login token once to receive a server-enforced 30-day `v3` session cookie (#347).
- After upgrading, the legacy `logs/UNLOCK-DISABLED` shadow file is removed once migration finishes; auto-unlock disable state is kept solely in per-device records under `secrets/unlock-disabled/` with unchanged safety semantics (#351).
- `state.json` no longer writes legacy compatibility keys (`screen`, `screen_udid`, `last_resign`, `detached_wda`, `detached_wdas`, `loopback_wdas`, `tunnel_wdas`): existing fields migrate one-way on startup (moving background WDA records into `wda-adopt/<UDID>.json`), and automatic-mode resume now reads `last_udid`. If you downgrade back to 0.4.x, automatic mode will not resume the last device (#352).
- Control page tasks run with Claude Code now pass task-scoped flags and `--settings` overrides to disable personal or plugin hooks, slash commands/skills, and auto-memory, designed to keep inheriting account, model, and provider settings from `~/.claude/settings.json` (#332).

## [0.4.1] - 2026-12-08

Security and reliability fixes: control page tasks given to Codex are limited to the phone tools, and control over Wi-Fi recovers faster after unplugging and loses fewer keys and touches.

### Fixes

- Tasks the control page gives to Codex now get only the phone tools: Codex's shell, file, web, browser, app, plugin, hook and sub-agent features are off, and your own Codex configuration isn't read (#321).
- After the cable is unplugged, control over Wi-Fi comes back within seconds when the phone's Wi-Fi side isn't reachable right away, instead of after about a minute; actions waiting for the switch keep waiting (#322).
- On iOS 27+, keys and touches are lost far less often over Wi-Fi: locking the phone after it was idle no longer fails when the link stalls, and auto-unlock rarely has to enter the passcode again (#323).
- On iOS 27+, an action no longer waits 8 seconds when the phone doesn't answer the connection to its accessibility service: the connection is rebuilt after 3, and the log says so (#323).

### Upgrade notes

- Control page tasks with Codex need Codex 0.160.0 or later; an older one is refused with a message. They no longer use the model and reasoning effort in `~/.codex/config.toml`: set `IPHONE_CONTROL_CODEX_MODEL` and `IPHONE_CONTROL_CODEX_EFFORT` in the settings file instead, and `IPHONE_CONTROL_CODEX_BASE_URL` with `IPHONE_CONTROL_CODEX_API_KEY` for a model service of your own (#321).

## [0.4.0] - 2026-12-08

Major architecture, performance, and stability release: faster iOS 27+ native control and shared GPU video transcoding, hardened 24x7 operation and remote HTTP MCP session continuity, tunnel and accessibility stall fixes, and improved auto-unlock reliability.

### Improvements

- Screen reads, screenshots, visual settling on iOS 27+, and consecutive actions on WDA devices are noticeably faster over both USB and Wi-Fi (#275).
- Control page tabs watching an iOS 27+ device through HEVC-to-H.264 transcoding now share one GPU-accelerated transcoder per device and quality mode, open faster via cached encoder probing, and receive live status changes immediately without polling (#275).
- In multi-instance setups, the control page now clearly labels devices controlled by another instance and respects pinned or locked switching rules (#275).
- Remote HTTP MCP sessions (`/mcp` and `mcp --url`) now stay alive for up to 6 hours and reconnect automatically if the viewer restarts or a session expires (#274).
- Remote HTTP MCP sessions (`/mcp` and `mcp --url`) now preserve device-switch protection across viewer restarts and session rebuilds, preventing blind actions if the daemon switched devices meanwhile (#288).
- Control-page tabs watching an iOS 27+ device recover faster after network lag without interrupting other tabs or restarting the encoder (#287, #294).
- Control-page H.264 streaming from WebDriverAgent uses less CPU during motion (#287, #294).
- Wi-Fi device discovery on Linux connects faster on dual-stack networks and recovers more reliably after device sleep or address changes, and LAN control pages stay reachable after host DHCP address changes (#272, #275).
- Updated underlying dependencies (`mdns-sd` 0.22.1, `rmcp` 3.12.1, and routine minor/patch updates) (#278, #279, #280).

### Fixes

- AI tasks started from the control page now follow the page's chosen language even when `~/.claude/settings.json` sets another `language` or the phone's own UI is in another language (#269).
- Stopping the daemon cleanly during restarts or upgrades no longer mislabels active AI tasks as abandoned, and `iphone-control update` now reports failed service restarts instead of exiting successfully (#274).
- Improved tunnel stability and resolved security advisories in the underlying RSA and compression dependencies used for signing and device connections (#272).
- Corrupt task event logs are now quarantined into `tasks/corrupt/` instead of being silently dropped; the control page SSE stream emits explicit offline events when the daemon disconnects; HEVC RTP packet reordering handles out-of-order frames reliably; and iOS 27+ accessibility tree reads enforce a single end-to-end deadline while daemon event log writes move off the main loop (#277).
- Control-page HEVC-to-H.264 video (used on Firefox and most Linux Chrome) no longer holds back the final frame after motion stops (#282).
- A Wi-Fi device dropping out silently can no longer stall the daemon while tearing down the old connection (#282).
- A stalled local client on the daemon socket can no longer block other clients indefinitely (#290).
- An interrupted background WebDriverAgent re-sign no longer prevents future re-signs (#290).
- Control-page H.264 streaming from WebDriverAgent no longer freezes on the penultimate frame if a final browser acknowledgement is lost (#294).
- Control-page login sessions now expire server-side after 30 days (#296).
- Finished or cancelled AI tasks now clean up their HTTP MCP sessions promptly (#296).
- Cancelling an in-flight AI task step now still records the stopped step on the control page instead of leaving it unfinished (#296).
- Fixed frequent iOS 27+ accessibility timeouts and tunnel stalls over USB and Wi-Fi when the screen stream is closed or right after unlocking (#304).
- Commands run with an empty `HOME` environment variable no longer resolve data or maintenance paths relative to the current working directory (#306).
- On iOS 27+, a stalled accessibility connection now rebuilds the tunnel instead of unnecessarily restarting the accessibility service on the phone (#307).
- Updates and `instance remove` no longer spuriously report busy when a short-lived child process briefly inherits a lock descriptor (#309).
- On iOS 27+, reduced occasional ~10+ second accessibility stalls after pressing Home or switching apps (#312).
- On iOS 27+, automatically recover system overlays and paste prompts immediately after a SpringBoard restart, and stop `iphone_type_text` from falsely reporting success or pressing Return when neither the field nor system overlays could be read in full (#313).
- On iOS 27+, auto-unlock now opens the passcode keypad on Home-button iPhones (iPhone SE) even when notifications are on the lock screen (#311).
- On iOS 27+, locking the screen when the HID session is closed now waits briefly for the HID button channel to settle and verifies the phone actually locked before reporting success (returning an error instead of a false success if the press is missed); auto-unlock also clears residual digits and retries once in-call when a passcode digit is confirmed swallowed without being submitted (#317).

## [0.3.8] - 2026-12-05

Faster iOS 27 native control and HEVC visual settling, offline device selection, MCP device-switch guard, and turned iPad fixes.

### New

- `iphone-control select <UDID>` and `iphone_select_device` now accept a known or paired offline device's UDID (such as a sleeping Wi-Fi iPhone), persisting the selection and taking over automatically as soon as it comes online (#264).

### Improvements

- Actions with `then=screenshot` on games, maps and other visually settled screens now reuse the final settled frame instead of capturing a second full-screen screenshot (#264).
- On iOS 27 and later, consecutive taps and swipes in games, maps and other screens with few accessibility elements settle noticeably faster without reconnecting the accessibility service or re-walking the empty tree on every move (#264).
- On iOS 27 and later, visual settling in games, maps and animations is noticeably faster when `ffmpeg` is installed, using the already-open screen video stream instead of polling full-screen PNG screenshots (falling back automatically when `ffmpeg` isn't available) (#265).
- On iOS 27 and later, launching apps, pressing Home, swiping, typing and reusing `then=screenshot` frames are faster across back-to-back actions and longer pauses between AI turns (#265).
- Idle HID and accessibility sessions now stay open longer between AI turns (120 s and 180 s by default) to avoid repeatedly rebuilding the screen media stream; set `IPHONE_CONTROL_HID_IDLE_SECS` (10–3600) to adjust the HID idle timeout (#264).
- Device switches (`select` and `select auto`) now record the caller source (`cli`, `mcp`, or `viewer`) and peer PID in the daemon event log (#264).
- MCP sessions now remember the last controlled device and refuse to send blind taps, swipes, or other actions if the daemon was switched to a different device externally, until the agent inspects the new device or explicitly calls `iphone_select_device` (#264).

### Fixes

- On an iPad held in landscape or upside down, iOS 27 native control now reads the home screen, lock screen and Touch ID prompt in screen coordinates: auto-unlock works again and `iphone_tap_element` hits home-screen icons (#259).

## [0.3.7] - 2026-12-04

Default language follows your system locale, and the bundled Agent Skill can be installed as a Claude Code plugin.

### Upgrade notes

- When `IPHONE_CONTROL_LANG` is not set, output now follows your system locale (`zh*` for Simplified Chinese, otherwise English) instead of always defaulting to Chinese. Setups that ran `iphone-control` setup already saved `IPHONE_CONTROL_LANG` in `~/.config/iphone-control/env` and are unaffected; otherwise set `IPHONE_CONTROL_LANG=zh` to keep Chinese on a non-Chinese locale (#257).

### New

- Install the bundled Agent Skill directly in Claude Code with `/plugin install iphone-control --marketplace Derrors/iphone-control` (#256).

### Improvements

- CLI output, MCP tool texts, logs and the control page now pick Simplified Chinese or English automatically from your system locale (`LC_ALL`, `LC_MESSAGES`, `LANG`, `LANGUAGE`) when `IPHONE_CONTROL_LANG` is unset, and `mcp-config` / setup always write the active `IPHONE_CONTROL_LANG` into MCP registrations so clients that don't inherit shell locale stay consistent (#257).

## [0.3.6] - 2026-12-04

Faster control, most of all over Wi-Fi.

### Improvements

- On iOS 17–26 devices, pressing Home from an app is quicker: it no longer checks for a system alert first; alerts are still checked on the home screen and when a press doesn't return there (#251).
- Back-to-back actions on iOS 17–26 devices are quicker, especially over Wi-Fi, without opening a new connection to WebDriverAgent for each request (#252).
- On iOS 27 and later, touches on the control page, as well as taps and swipes, respond much sooner over Wi-Fi, instead of waiting half a second or more before reaching the phone (#254).

## [0.3.5] - 2026-12-03

Wi-Fi control on Linux, and for iPhones and iPads on iOS 17–26.

### Upgrade notes

- On Linux the daemon now finds Wi-Fi phones itself. If you pointed `USBMUXD_SOCKET_ADDRESS` at a usbmuxd that lists network devices (such as netmuxd), choose one, so that the two don't both keep the same phone connected: set `ICTL_WIFI_DISCOVERY=usbmuxd` to keep using it, or remove `USBMUXD_SOCKET_ADDRESS` and stop it to let the daemon do it (#247).

### New

- Wi-Fi control works on Linux: the daemon finds Wi-Fi-enabled phones on the same subnet and keeps them connected, even after the last phone is unplugged and usbmuxd exits. `ICTL_WIFI_DISCOVERY` chooses who finds them; macOS keeps using its usbmuxd by default (#247).
- iPhones and iPads on iOS 17–26 can be controlled over Wi-Fi too: `wifi on` and the Wi-Fi prompt in `setup` now include them (still enabled over USB). The bundled WebDriverAgent listens only on the phone's address inside the authenticated tunnel, out of reach of the local network. Re-signing, automatic and manual, works over Wi-Fi as well (not yet tested on a real device). Switching between USB and Wi-Fi restarts WebDriverAgent, so the device is unavailable for a few seconds to a minute (#249).

## [0.3.4] - 2026-12-02

Control a paired iPhone over Wi-Fi, and add a word to a running AI task without stopping it.

### New

- After enabling Wi-Fi control over USB (`iphone-control wifi on`), a paired iPhone on the iOS 27+ native backend can stay connected to the same MCP session when unplugged, ready over Wi-Fi within seconds, and switch back to USB when reconnected; `wifi off` revokes it at once (#238, #244).
- Plugging USB back in during a wireless installation keeps the installation and live view running. The viewer retries H.264 when the phone becomes ready and refreshes the open Apps tab after a handoff (#238).
- Tell a running AI task something ("use the second account", "skip the coupon page") without stopping it, from the control page, `iphone-control task say <id> <words>` or `POST /api/agent/tasks/<id>/say`: the AI sees it with its next tool result, even when said while a tool is still running (#242, #243).

## [0.3.3] - 2026-11-29

Several devices at once: give each device its own instance, so two agents can each drive their own phone without affecting each other.

### Upgrade notes

- With named instances, don't downgrade to 0.3.2 or earlier: remove every named instance first (`iphone-control instance remove <name>`) (#232).
- On an iOS 17–26 device, the WebDriverAgent that 0.3.2 left running in the background is started again the first time 0.3.3 controls it, so the device may ask once for its passcode ("Enable UI Automation"); after that, a restart attaches to it again when the phone confirms it is the same process, and starts it again otherwise (#232).
- If an older version had disabled auto-unlock, every device stays disabled after the upgrade until you re-enable each one with `iphone-control unlock-reset --device <UDID>` (#231).

### New

- `iphone-control instance add <name> --device <UDID>` gives another device its own daemon, control socket, control page port and services; `instance list` (or `status --all`) shows every instance and `instance remove` takes one away. Device commands (`status`, `devices`, `doctor`, `mcp`, …) run against an instance with `--instance <name>` (or `IPHONE_CONTROL_INSTANCE`); `update` covers every instance, and a named instance's services are managed by `instance add` and `instance remove`, not `service`; `--instance <name> mcp-config` prints the command that registers an MCP server controlling only that device (#232).
- Instances share the Apple ID, signing certificate, passcodes and the control page login; a device belongs to one instance at a time, and the others show which instance controls it. While named instances exist the default instance stays on the device selected for it (#232, #233).
- `iphone-control update` updates every instance together, refuses while any of them runs a task, and restarts each as it was; `iphone-control update recover` finishes an interrupted update (#232).
- `iphone-control login --reprovision-anisette` (or `--confirm-anisette-origin`) records where the Anisette state came from, which the first `instance add` asks for after a login by an older version (#232).

### Improvements

- When auto-unlock fails on one device, only that device stops unlocking automatically; the others keep going. `iphone-control unlock-reset` re-enables the controlled device, `--device <UDID>` another one (#231).

## [0.3.2] - 2026-11-28

### New

- `iphone_tap_element` and `iphone_wait_for` (as well as `iphone_batch` steps and the control page) now accept optional `kind`, `id`, and `match` (`auto`, `exact`, `contains`) selectors to distinguish controls with the same label, and allow omitting `text` when `kind` or `id` is provided (#229).
- `iphone_screenshot` and actions with `then: "screenshot"` now include structured image geometry (`width`, `height`, `point_width`, `point_height`, `region`, `coordinate_scale`) alongside the image so MCP clients can map zoomed pixels back to screen points without parsing captions (#229).
- Added an official layered Agent Skill (`skills/iphone-control/`) with core workflows, selector guides, text/visual tips and troubleshooting references (#229).

### Improvements

- iOS 27+: when an accessibility tree read stops early due to an element limit, timeout, depth limit or incomplete overlays, element tools now report that the read is incomplete and why instead of silently omitting unseen controls (#229).
- `iphone_tap_element` now checks right before tapping that the target is still within screen bounds and that orientation and (on iOS 27+) the foreground app have not changed, aborting instead of tapping a different screen (#229).
- Multiple open control page tabs now share an on-demand state push stream that pauses redundant polling and sleeps when no tab is active, reducing background load on the daemon (#229).
- macOS: the built-in VideoToolbox H.264 encoder now tags frames with explicit sRGB/BT.709 colorimetry so browsers render live screen colors accurately instead of decoding them as Rec.601 (#229).

## [0.3.1] - 2026-11-28

### Improvements

- Removed settings left set in `~/.config/iphone-control/env` or the daemon's environment (such as `ICTL_WDA_DETACHED` or `ICTL_AGENT_GATE`) now log a startup notice and appear as a non-fatal warning in `iphone-control doctor` instead of being silently ignored (#223).

### Fixes

- Transient failures or timeouts from the public Anisette server or Apple's developer service no longer crash the daemon or trigger a false "Apple ID session expired" notification; requests now retry automatically and routine session checks re-check later (#224).

## [0.3.0] - 2026-11-26

A major architecture, security, stability and performance release: hyper-based control page, direct iOS 27 accessibility tree, instant USB hotplug discovery, abnormal-restart alerting and dozens of reliability fixes.

### New

- Abnormal daemon restarts (crash, `SIGKILL`, power loss or watchdog restart) are detected on the next start, logged and reported through a new `daemon` notification (`iphone-control notify-test daemon`) with crash-loop throttling (#219).

### Improvements

- USB plug and unplug events wake the daemon right away via usbmuxd's `Listen` stream instead of waiting up to 10 seconds for the next poll, while keeping the periodic poll as a fallback (#221).
- On macOS, control requests sent to the viewer's local HTTP API now also identify the calling process (via `libproc`), so an agent on the same machine can no longer pause, resume or approve its own task through the HTTP API either (#215).
- On iOS 27 the screen is read without the detour through WebDriverAgent-style XML: the accessibility tree becomes the element tree directly, the same one WDA's source gives. When auto-unlock fails on such a phone, its message no longer says "WDA unavailable" (#211).
- Slow work that doesn't need the phone no longer holds up taps and reads: `doctor` checks this machine (usbmuxd, the Apple ID, ffmpeg) before it takes the phone, crash reports and uninstalling an app don't take it at all, and the details of a second connected device are read in the background (#207).
- The control page's server now runs on hyper (already in the program through its HTTP client and MCP), in place of the hand-written HTTP/1.1. The login, the checks on each request, HTTPS for the network and the picture and task streams work as before; streams now go out chunked instead of ending at the close (#209).
- Faster in a few places: a scroll search (`iphone_scroll_collect`, `iphone_tap_element` with `scroll`) no longer reads the screen again after each swipe (about 0.3 s a swipe); pasting into a password or web page field returns once the paste prompt was answered instead of after 5 s; the control page is sent gzipped (about 290 KB down to 90 KB); one phone's picture opening slowly no longer holds up another phone's pages; the developer disk image is written to disk as it downloads (#206).
- Several control pages on one phone running WebDriverAgent share one picture stream from the phone instead of opening one each, which could push WebDriverAgent over the CPU limit at which iOS stops it (#188).
- On iOS 17–26 the control page's picture comes through the daemon; apart from `wda-bridge`, only the daemon talks to the phone now (#192).
- The phone's own video on the control page pauses while the phone unlocks itself or the bitrate changes, instead of dropping and reconnecting (#190).
- While nobody watches the control page, the phone's screen video costs less CPU (#187).
- The control page polls less, and not at all from a background tab (#193).

### Fixes

- Long-running AI tasks can no longer grow their event logs without bound (capped at 16,384 events / 16 MiB while keeping start and completion records), and replaying task history no longer holds up other daemon operations (#218).
- iOS 27+: typing into a web page's field (Safari) works: the paste prompt is found and answered without reading the page, which can't be read until it is answered. Before, typing there failed, or the text went in but was reported missing (#213).
- iOS 27+: "Allow Paste" is tapped whatever the phone's language: when its text isn't known, the first of the prompt's two buttons (#213).
- `iphone_tap_element` with `scroll` no longer taps a list that is still creeping to a stop: such a tap only stopped the list, yet was reported as done. It now waits until the element it found stays in place (at most 2 s) before tapping it (#213).
- iOS 27+ on a Mac without ffmpeg: the control page's H.264 route for a browser that can't decode the phone's HEVC is refused instead of answering an empty stream the page kept retrying, and `doctor` says that this picture needs ffmpeg (`brew install ffmpeg`) instead of "no ffmpeg needed" (#213).
- The daemon's log no longer mixes languages when a client uses another language than the daemon: what timed out, and the reasons WDA was unavailable or didn't start, are kept in both languages and shown in the reader's (#208).
- `iphone-control update` says what actually has to stop before an upgrade (AI tasks, a viewer or `wda-bridge` started by hand; the viewer service and idle MCP clients are handled), and `notify-test --help` lists `cert`. The README, the site and the architecture notes match the code again: the tool table includes `iphone_scroll_collect`, notifications do name the device, restarting the daemon doesn't drop MCP clients, and the picture paths are described as they now work (#205).
- iOS 27+: a phone ready for native control is checked every 5 minutes while nobody uses it. When the developer disk image is gone or the tunnel no longer answers, it is prepared again instead of staying "ready" until the next action fails; after mounting the image again, the accessibility service left from before is restarted, as it would no longer read the screen (#204).
- iOS 27+: what a process of the phone is (the app in front, a web page's process) is looked up again after 10 minutes, and SpringBoard's process after a minute or when reading it fails. A daemon running for weeks could otherwise go by a process number another app had taken, or miss alerts after SpringBoard restarted (#204).
- The daemon no longer keeps the events of its last 50 tasks in memory: they are read from the task's log file when a page or `task events` replays them (#204).
- The control page's H.264 picture lost before its first frame (a restart, a dropped connection) is tried again later instead of being given up for good; only a refused one (no encoder, a codec the browser can't decode) is. A retry left over from before switching devices no longer reconnects the picture out of turn (#204).
- AI tasks: while a step waits for your confirmation you can take over first (to look or change something); the question stays, and can be answered while you're in control or after handing back (#201).
- The control page no longer stays on "running" when a task's event stream is closed for good: it follows the task again if it is still there, or marks it stopped. Reconnecting or reloading the page no longer redraws old gesture marks (#201).
- A page or `task events` that fell behind a busy task no longer misses its end and stays open; a task's end stops every step still under way (a step asking to leave the task's scope, and its question, are two), so none keeps spinning; nothing is recorded after the end (#201).
- `task run` waits for what the command started to stop (killing what ignores SIGTERM) before it exits; stopping a group no longer sends a late SIGKILL to a group number that may have been reused (#201).
- The picture of a phone driven by WebDriverAgent ends when you switch to another device, instead of showing the old one (#201).
- The H.264 copy of the phone's own video counts a crashed ffmpeg as a failure and moves on to the next encoder, instead of restarting it for ever (#201).
- `task run --url` stops within 10 seconds of Ctrl-C even if the viewer doesn't answer, and gives up an event stream that goes silent or sends an endless event (#201).
- Only one daemon runs per socket, even when two start at once, and the socket is private from the moment it is created; a lock that can't be taken at all is reported as such instead of as another daemon (#201).
- The control page and the login page only run their own scripts (a Content-Security-Policy with their hashes) and never send a referrer to other sites (the login form still works behind a reverse proxy that strips `Origin`); a client that stops reading no longer holds a connection for good (#202, #220).
- With HTTPS on, the viewer takes actions only from a page served the way it serves it (HTTPS, or plain HTTP from this machine) (#202).
- A viewer stopped while it made its certificate makes a new one on the next start, instead of failing to load a key that doesn't match (#202).
- A token removed with `viewer token remove` is refused at once also within the same second, and `viewer token` commands run at the same time no longer lose each other's changes (#202).
- A setting written twice in `~/.config/iphone-control/env` takes its last value, as the services read it (#202).
- Services install from a program path with spaces, and refuse one with characters systemd or the shell would read as their own; an update that paused the viewer's service starts it again without turning on its start at login; setting up the automatic update job and failing leaves none of its files behind, even when the service manager can't be reached (#202).
- An AI task from the control page works when `IPHONE_CONTROL_URL` is set in the settings file (#202).
- A read-only login no longer sends touches from the picture (each answered with an error) and shows no pointer on it (#202).
- iOS 27+: an ordinary text field showing a time or a fraction ("6:00", "2/4") is no longer taken for the lock screen's passcode field, which made the phone read as locked (#203).
- iOS 27+: an element the phone lists under another flag than its own is no longer left out of the screen with everything under it (#203).
- Malformed answers from the phone (endless or oversized message fragments from the accessibility service, a Web Inspector message split past its limit, a WebDriverAgent answer with an endless head or odd chunks) are refused instead of read for ever or crashing; a WebDriverAgent answer with trailers no longer waits for the timeout (#203).
- `iphone_web_eval`: a page that went away is reported at once instead of after the timeout, and a connection left out of step is opened again for the next call (#203).
- macOS: the built-in video encoder no longer piles up frames for a page that is slow to take them (#203).
- When pressing Home finds a system alert in the way, the daemon's answer now also marks it in its structured result (`alert_reported`), as launching an app or opening a link does; programs reading the result rather than its text missed it (#200).
- A long press falls back to HID like a tap when WebDriverAgent can't be reached (#200).
- Requests that can't run (a tap count of 0, an empty tap sequence, an unknown button, a point that isn't a number) are refused at once, before waiting for the phone and without dropping the cached screen (#200).
- The control page getting ready for a touch no longer counts as acting: it isn't refused while an AI task runs and doesn't make the agent look again after you take over (#200).
- Requests for a list scan sent by a newer client with extra fields are no longer refused by an older daemon (#200).
- Auto-unlock refuses a saved passcode shorter than 4 digits, as `passcode set` does; `state.json` is no longer replaced by an empty file if it can't be written out; notification keys are never shown in debug output (#200).
- iPads with Touch ID in a language other than Chinese or English: the "Touch ID" prompt after swiping up is known as the lock screen, and auto-unlock taps "Use Passcode" on it; the iPad was taken for unlocked and never checked again (#198).
- A malformed accessibility answer from the phone (iOS 27+) can no longer keep the daemon busy for ever; a malformed touch (a coordinate or duration that isn't a number) is refused instead of crashing or tapping the top-left corner (#198).
- The phone's log is read from now on only: the daemon took old lines for new, such as a past "Enable UI Automation" prompt, and `iphone_app_logs` showed them as just logged (#198).
- Re-signing locks down the Apple ID session and a new signing key as soon as they are written, leaves no scratch directory behind when it times out, and never leaves a half-written package (#198).
- macOS: a memory-safety bug in the built-in video encoder's JPEG decoding is fixed (#198).
- iOS 27+: an action that comes while the control page checks the phone in the background no longer leaves the accessibility connection half-read, and those checks no longer restart the phone's accessibility daemon; only actions decide that (#197).
- A task paused for a long time no longer keeps the control page's background checks from running (#197).
- Switching back to a phone made ready in the background takes effect at once even when the daemon was busy at that moment; it could wait 10 seconds. The daemon serves at most 256 clients at once; more wait their turn (#197).
- AI tasks limited to some apps: an action is checked again once it has the phone, in case another app came to the front meanwhile, and `iphone_web_eval` is checked against the app that shows the page (#197).
- `iphone_tap_element`'s scroll search and `iphone_wait_for` stop as soon as the task is paused or taken over or the caller goes away, instead of holding the phone until they time out; the daemon also limits a scroll search to 15 swipes (#197).
- The control page's server refuses malformed requests, so a crafted link can no longer send a browser from it to another site, and it no longer waits for request bodies from someone who isn't logged in (#196).
- AI tasks from the control page: a task whose text starts with `--` is no longer taken as an option by the agent, and the agent no longer gets the task's token on its command line or notification keys in its environment (#196).
- A malformed video report from a page no longer freezes its picture (#196).
- iOS 17–18: the developer disk image is mounted the way these versions need, so WebDriverAgent starts on them again (#186).
- Times in `status`, `doctor` and the event log are shown in local time with the time zone; they were UTC without saying so (#184).
- Errors from `iphone-control update`, `service` and the update panel on the control page follow the chosen language; they were always in English (#184).
- An idle `iphone-control mcp` (kept running by Claude Desktop, Cursor, Claude Code…) no longer keeps updates from installing; its next call reaches the new daemon (#190).
- Phones driven natively (iOS 27+) no longer trigger WebDriverAgent re-signing or the daily Apple ID session check (and its "session expired" warning) when another device once used WebDriverAgent (#187).
- After re-signing, the new WebDriverAgent starts right away (#187).
- A dragged finger held down (`iphone_swipe` with `hold`) is lifted if the drag fails or times out halfway (#187).
- A broken stream from the phone can no longer make the program use unbounded memory (#187).
- Screenshots of a phone driven natively say "via CoreDevice" instead of "via HID" (#187).
- A daemon that ended with the screen media stream open (stuck and restarted, crashed or killed) no longer leaves the phone showing "viewed remotely" and never auto-locking (#193).
- MCP over HTTP (`/mcp`) accepts request bodies sent chunked, as some clients and reverse proxies send them, and ends streamed answers so a proxy can tell their end from a dropped connection (#189).
- The control page's server takes more connections and answers 503 when they are all taken instead of dropping new ones silently (#189).
- At most 4 control pages at once get the phone's own video transcoded to H.264 (browsers without HEVC); more retry until one closes (#193).
- Stopping the viewer (`systemctl stop`, an update, Ctrl-C) also stops the agents of AI tasks started from the page; they kept running on their own (#189).

## [0.2.14] - 2026-11-24

### New

- Intel Macs (macOS 11+) can install with the one-line script or Homebrew and upgrade with `iphone-control update`; these builds haven't been tested on a real Intel Mac yet, so reports are welcome (#182).

### Fixes

- Other devices on the same Wi-Fi can no longer reach WebDriverAgent on the phone; a WebDriverAgent started by an older version restarts once after upgrading (#180).

## [0.2.13] - 2026-11-24

### Fixes

- Automatic unlock works on iPhones set to English, French, German, Spanish and other non-Chinese languages; it used to give up without entering a digit (#174).

## [0.2.12] - 2026-11-24

### New

- Agents can read across several screens of a list and stop at a matching row without tapping it (#170).
- Tap, swipe and text input results now distinguish a sent input from one that never went out or whose delivery is uncertain (#170).

## [0.2.11] - 2026-11-23

### Fixes

- `iphone-control login` and the setup wizard no longer fail with HTTP 403 from Apple before the password is checked. The `X-MMe-Client-Info` header sent to Apple was lowercased (`mac os x`), which Apple now rejects (#171).

## [0.2.10] - 2026-11-22

### Upgrade notes

- MCP tools now refuse an argument they don't take, and do nothing, instead of ignoring it. A misspelt argument, or one from a newer version, used to run the call with the default and report success: `iphone_wait_for` with `state: "disappeared"` answered that the text had appeared (#158). The error names the arguments the tool takes. This includes `then` on tools that don't list it, and on the steps of `iphone_batch` (the batch's own `then` applies).

### New

- `iphone_type_text` supports `replace: true` (empty text empties the field) and verifies the full field value before pressing Return. With native control, when it fails, the old text is left unselected; through WDA (iOS 26 and earlier, or `ICTL_IOS_BACKEND=wda`) the field is cleared first, so a failure there says the old text is gone (#162).
- `iphone_list_elements` reports the match count and whether `limit` truncated the list in its structured result (#159).
- `iphone_wait_for` can wait for text to disappear without mistaking an incomplete screen read for success (#159).

## [0.2.9] - 2026-11-18

### Fixes

- With native control (iOS 27), reading the screen no longer keeps failing until the phone is replugged when the phone's accessibility service stops answering; it is restarted on its own (#152).
- With native control (iOS 27), automatic unlocking no longer fails with "couldn't bring up the passcode keypad" while the keypad is on screen (#154).
- With native control (iOS 27), an app launched right after Home no longer goes back to the home screen, as it often did for the first actions after the daemon started (#155).
- With native control (iOS 27), reading the screen no longer keeps failing when the phone's accessibility service reads every app as empty; it is restarted on its own then too (#156).

## [0.2.8] - 2026-11-18

### New

- `iphone_tap` takes `count` to tap the same point several times in one go, so double taps and entries that need quick repeated taps work (#141).
- `iphone_batch` takes `one_gesture`: a run of coordinate taps, such as keys on a keyboard, goes in one gesture, about twice as fast (#143).
- `iphone_swipe` takes `hold` to hold still before moving, so home-screen icons and other things that need a long press first can be dragged (#144).
- `iphone_tap_element` takes `scroll` (`down` / `up`) and `max_scrolls`: when the element isn't on screen, it scrolls and looks again, and taps it once found (#147).

### Improvements

- When the same action leaves the screen unchanged again and again, the result says how many times in a row and to try something else (#145).
- An action that had to unlock the phone first says so, and how long it took (#135).

### Fixes

- Elements in an app's in-app browser are no longer placed one navigation bar too low, so tapping them by text hits them (#139).
- Launching a system app for the first time no longer hangs for a minute behind its privacy notice and restarts WDA; it says at once that the notice is in the way (#148).
- With native control (iOS 27), a row under the floating search bar of Settings is no longer tapped through the bar, which opened the search (#150).
- `iphone_tap_element` that tapped nothing no longer claims, with `then`, that the action may not have taken effect, and answers sooner (#149).
- A few slow WDA requests no longer add up to a needless WDA restart (#140).

## [0.2.7] - 2026-11-15

### Upgrade notes

- Phones on iOS 27 and later switch to native control. To keep WebDriverAgent, set `ICTL_IOS_BACKEND=wda` in `~/.config/iphone-control/env` (#123).
- Building from source needs Rust 1.89 (#119).
- `ICTL_WDA_DETACHED` is gone: WDA is always launched in the background now. Left in the settings file, it does nothing (#125).

### New

- iOS 27 and later work without WebDriverAgent: no Apple ID, no signing, ready in seconds. iOS 26 and earlier are unchanged (#123).
- Chinese and other non-ASCII text can be typed while WebDriverAgent is down. Tap "Allow Paste" when the phone asks (#118).
- Actions with `then` say whether the screen changed, so an agent can tell when a tap did nothing (#121).

### Improvements

- WDA starts on a locked phone too, and keeps running across daemon restarts and updates (#125).
- Dependencies updated (#119).

### Fixes

- Ctrl+C in setup menus is no longer ignored after a half-typed key on a busy machine (#131).
- `iphone-control status` on a phone under native control shows "native" instead of asking you to install WDA (#127).
- `service stop` and `service uninstall` also end a WDA launched in the background, and each phone keeps its own (#124).
- Text pasted on the phone no longer reaches your Mac through Universal Clipboard (#122).
- With a notification banner up, elements are read from the app instead of the banner (#121).
- Arrow keys in setup menus no longer turn into letters on a busy machine (#120).
- A tap or key that WDA didn't answer in time no longer lands on the screen later (#118).
- Screens with very many elements read faster, and the result says when the list was cut short (#118).
- The first tap after a pause no longer waits for the screen size to be measured (#110).
- The control page retries H.264 or the phone's video after a slow start instead of staying on MJPEG (#109).
- Swipes on the control page return sooner (#108).
- The first Home after a daemon restart is no longer slow on some devices (#107).

## [0.2.6] - 2026-11-14

### New

- Low-bandwidth mode for the control page's picture, in Settings: about half the traffic (#104, #105).

### Improvements

- The control page reuses its connections, so taps and checks over Wi-Fi answer several times faster (#103).

### Fixes

- The phone's video on the control page no longer stutters over Wi-Fi (#100).
- Taps and Home on the control page no longer wait behind the page's background checks (#101).
- Home on the control page responds in about half the time (#102).
- The control page picks up the phone's video again after the phone restarts its stream (#104).

## [0.2.5] - 2026-11-14

### Upgrade notes

- `--url` to another machine needs `https://` (with `--ca` for a self-signed certificate). `http://127.0.0.1` still works (#89).
- A read-only token no longer unlocks the phone (#89).

### Improvements

- The login page matches the control page, with its own light/dark and language switches (#97).
- Ready about 10 s sooner after the daemon or WDA restarts (#90).
- While waiting for the "Enable UI Automation" passcode, the prompt is up on the phone most of the time (#90).
- A stuck WDA is restarted after about 35 s instead of 90 s (#90).
- Commands, MCP calls and the control page wait for a restarting daemon instead of failing (#90).
- Too many wrong login tokens no longer lock out the right one (#89).

### Fixes

- Without WDA, devices below iOS 27 say at once that taps and swipes need it (#98).
- A confirmation no longer undoes your pause or takeover, and two at once are asked in turn (#88).
- A step the agent sent just before you paused, took over or handed back no longer runs after it (#88).
- After you hand back, the agent has to look at the screen before acting (#88).
- Removing or replacing a login token closes everything opened with it within 5 s (#89).
- The control page's agent works in a private directory instead of `/tmp` (#89).
- The control page keeps accepting connections after errors and drops stalled ones (#88).
- Task logs cut short by a power failure are cleaned up (#88).

## [0.2.4] - 2026-11-14

### Upgrade notes

- The control page and its `/mcp` need a login. Run `iphone-control viewer token` and open the link it prints. HTTP MCP clients send `Authorization: Bearer <token>`. The CLI and stdio MCP are unaffected (#79).
- With `--lan`, the page is HTTPS on the local network. Check the certificate fingerprint from `service status` the first time (#76).
- `ICTL_AGENT_GATE` and `ICTL_AGENT_TOKEN` are replaced by `IPHONE_CONTROL_TASK_TOKEN` (#64).

### New

- AI tasks for any agent: `iphone-control task run -- <command>`, steered with `task list`, `events`, `pause`, `resume`, `takeover`, `handback`, `stop`, `approve` and `reject` (#64).
- Limit a task to some apps with `task run --app` or the App button on the control page. Anywhere else, each step waits for you (#69, #70).
- An agent can't pause, approve or otherwise control its own task (#75).
- The control page picks up running tasks after a reload, including ones started elsewhere (#64).
- `viewer --lan` opens the control page to the local network over HTTPS (#72, #76).
- MCP over HTTP at `/mcp` on the control page's port (#77).
- Named and read-only login tokens: `viewer token add <name> [--read-only]` (#80).
- Use another machine's phone: `mcp --url` bridges to its `/mcp`, and `task … --url` runs and controls tasks there (#80, #82).
- `service viewer install` runs the control page as a background service (#74).
- Arrow-key setup menus, and shell completions with `iphone-control completions <shell>` (#71).

### Improvements

- Tasks are kept by the daemon. While one runs, other clients can look but not act (#64).
- The picture zooms only with its − / + buttons, not by pinching (#68).

### Fixes

- Locking takes about 2 s instead of 10 s on some iPhones, and now works on iPads below iOS 27 (#59, #63).
- A WDA that still answers `/status` but nothing else is restarted within about 30 s (#60, #62).
- A failed lock says what each way of locking did, instead of "WDA just dropped" (#61).
- On iOS 27, system alerts missing from the phone's video are drawn on the picture and can be tapped (#67).
- Task summaries on the control page are formatted instead of raw Markdown (#66).
- Every connected device's screen size is remembered, not only the last one's (#86).
- Notifications name the device instead of always saying "iPhone" (#85).
- Updates no longer fail now and then with "Text file busy" (#81).
- `task run` keeps the command's own exit code after `task finish` (#78).
- Holding an arrow key in setup menus no longer prints escape codes (#73).

## [0.2.3] - 2026-11-13

### Upgrade notes

- From 0.2.2, upgrade once by hand: `iphone-control update apply` (script install), `brew upgrade iphone-control`, or `sudo apt install ./<file>.deb`. After that, `iphone-control update` does it (#51).
- `update rollback` is gone. A new version that doesn't start is still replaced by the old one automatically (#52).

### New

- `iphone-control update` checks for and installs the new stable release, through the script's service, Homebrew or the `.deb`. It asks first, and `--yes` skips the question (#51, #52).
- Debian packages are signed, and the signature is checked before installing (#52).

### Fixes

- WDA is no longer killed every 1–2 minutes while the control page shows H.264 or MJPEG (#55).
- Touches on the control page respond quickly again (#54).
- `iphone-control status | head -1` and similar no longer crash with "Broken pipe" (#53).

## [0.2.2] - 2026-11-12

### Upgrade notes

- New script installs use `install.sh` from the signed GitHub Release and need Python 3 and OpenSSL 3. To move an older script install, uninstall it with its own script first. Settings and device data are kept (#44).

### New

- Update checks: `iphone-control update check`, or *About & updates* on the control page (#44).
- Script installs upgrade with `update apply`, and can install signed patches automatically with `update policy auto-patch` (#44).
- A redesigned control page that fits wide and narrow windows, with device names and frames (#45).

### Fixes

- Taps and touches are refused after a device switch, rotation or lost picture, instead of landing in the wrong place (#45).
- Closed or frozen tabs release their picture connections (#45).

## [0.2.1] - 2026-11-12

### New

- On iOS 27 and later, the control page shows the phone's own video: HEVC, about 60 fps, native resolution (#42).
- Elsewhere the picture is H.264 at about 1/15 of the traffic, hardware-encoded where possible (#42).
- Experimental `ICTL_WDA_DETACHED=1` launches WDA in the background, even while the phone is locked (#41).

### Fixes

- On iOS 27 and later, WDA is no longer killed every few minutes while the control page is open (#42).

## [0.2.0] - 2026-11-11

### Upgrade notes

- Docker is no longer released. Stop the container (`docker compose down`) and move to `install.sh`, Homebrew or the `.deb`.
- To keep the Apple ID session, signed WDA and passcodes, copy the container's `./data` to `~/.local/share/iphone-control` first ([how](https://derrors.github.io/iphone-control/en/deploy/backup)). The phone may ask to trust the computer again.
- Settings move from `.env` to `~/.config/iphone-control/env`.
- The daemon no longer runs usbmuxd. On Linux, install the system one (`sudo apt install usbmuxd`), and unmask it if you masked it for the container.
- Register the MCP server again: the first-run guide does it, or run the command `iphone-control mcp-config` prints.

### New

- One-line installs: `install.sh` for macOS (Apple Silicon) and Linux, Homebrew, and a `.deb` for Debian 12+ / Ubuntu 22.04+, each with a background service.
- First-run guide: run `iphone-control` after installing. `setup --reconfigure` redoes any part of it.
- `iphone-control service install|uninstall|start|stop|restart|status`.
- AI tasks on the control page: type a task and Claude Code or Codex does it on the phone. Pause, take over or stop it at any time, and it asks before paying, deleting or sending.
- A revoked signing certificate is detected and the device re-signed automatically.
- The control page follows device switches, explains why there is no picture, and can sign and install WDA.

### Improvements

- New control page: AI assistant, live screen with zoom, and a device panel with apps and elements. In English or Chinese.
- On iOS 27 and later the picture works like a touchscreen: about 20 ms per tap instead of 530 ms.
- The picture runs at about 50 fps.

### Fixes

- The mouse wheel works again on the control page below iOS 27.
- `lock` and `home` are much faster on newer iPhones, and taps no longer take 26 s while something animates.
- Home pressed during an app transition on iPad is retried.
- After a restart, the daemon goes on with the last device that was ready.
- `iphone-control viewer` starts even before the daemon has picked a device.
- Clearer hints when WDA fails with `unexpected response`, Web Inspector is off, or the daemon can't be reached.
- `iphone_app_logs` no longer returns Info lines.

## [0.1.5] - 2026-11-10

### New

- English: `IPHONE_CONTROL_LANG=en` for tools, CLI, logs and notifications.
- `iphone-control viewer`: watch and control the phone in a browser.
- Developer tools, with `IPHONE_CONTROL_DEV_TOOLS=1`: app logs, crash reports, installing and uninstalling apps, and Safari's Web Inspector.

### Fixes

- Scroll bars are left out of element lists in every language.
- `iphone_uninstall_app` refuses partial or ambiguous names.
- App installs and re-signing no longer upload at the same time.
- A stuck daemon exits so its service restarts it.
- Memory no longer grows with the HID fallback, and `usbmuxd.log` is rotated.

## [0.1.4] - 2026-11-07

### Improvements

- `ICTL_DDI_DIR` is never written to; only the default cache is downloaded again after three failed mounts.
- `debug` subcommands need `--features debug-cmds`.

### Fixes

- Security: `zip` updated to 9.4.1 for GHSA-m665-v7pm-7grj and related advisories. Exposure was small.
- An action whose connection dropped is no longer repeated over HID.
- Calls to the phone, usbmuxd and Apple have time limits, so the daemon can't hang on them.
- Re-signing is checked within a minute after reconnecting or switching devices.
- Cancelling an MCP call stops it, including the rest of an `iphone_batch`. A batch also stops if the device changes.
- A timed-out HID session no longer leaves the screen stream running.
- A stale WDA can't look ready early, and errors say when WDA just dropped.
- iPad: auto-unlock works when WDA was started while locked, and sidebar rows can be tapped by name again.
- `doctor` no longer counts an Apple keyboard as a phone.

## [0.1.3] - 2026-11-07

### Upgrade notes

- Auto-unlock passcodes are now per device. Before upgrading, connect only the device whose passcode was saved, or clear it and set each one with `passcode set --device <UDID>`.
- Device selection is shared by all clients, and `select` choices survive restarts.
- In landscape without WDA, don't turn the device to the other landscape side.

### New

- Choose which device to control: `iphone_list_devices` and `iphone_select_device`, or `devices` and `select`.
- Auto-unlock passcodes per device.

### Fixes

- Screen size follows rotation: no stretched screenshots or missing elements, and iPad landscape coordinates are right.
- HID fallback taps and swipes work in landscape, and are refused when the orientation is unknown.
- Auto-unlock on Touch ID devices taps "Use Passcode" first and checks the keypad.
- Control no longer jumps to another device when usbmuxd reorders its list.
- `doctor`, `status` and re-signing read the current device's own WDA profiles.
- `setup` waits for the device before signing, and `open_url` waits for the app before returning.
- Switching devices no longer reuses the previous device's app list and screen size.
- usbmuxd is no longer restarted every 30 s for a missing `IPHONE_UDID`, and a second device is picked up in the container.

## [0.1.2] - 2026-11-04

### New

- Prebuilt macOS binary (Apple Silicon, macOS 11+). It isn't notarized; see the macOS guide.

## [0.1.1] - 2026-11-04

### New

- macOS (Apple Silicon) support, no Xcode needed.

### Improvements

- Tool descriptions explain when to use each tool and what it returns.
- Release files are named `iphone-control-vX.Y.Z-linux-<arch>.tar.gz`.

### Fixes

- `home`, `lock` and waking for auto-unlock work on phones such as the iPhone 12 mini.
- Setups using the system usbmuxd reconnect after a short disconnect.
- `doctor` works on macOS.

## [0.1.0] - 2026-11-02

First public release.

### New

- A daemon that owns the phone: pairing, Developer Mode, disk image, tunnel and WebDriverAgent, recovering from unplugging and reboots.
- MCP server with 15 tools: screenshots, elements, taps, swipes, typing (Chinese too), buttons, apps, URLs, waiting and batches.
- HID fallback while WDA is down.
- WDA signed with a free Apple ID and re-signed before it expires.
- Bark and Telegram notifications, and optional auto-unlock.
- `setup`, `doctor`, `status` and `mcp-config`.
- Docker image and prebuilt Linux binaries.

[Unreleased]: https://github.com/Derrors/iphone-control/compare/v0.6.1...HEAD
[0.6.1]: https://github.com/Derrors/iphone-control/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/Derrors/iphone-control/compare/v0.5.5...v0.6.0
[0.5.5]: https://github.com/Derrors/iphone-control/compare/v0.5.4...v0.5.5
[0.5.4]: https://github.com/Derrors/iphone-control/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/Derrors/iphone-control/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/Derrors/iphone-control/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/Derrors/iphone-control/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/Derrors/iphone-control/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/Derrors/iphone-control/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/Derrors/iphone-control/compare/v0.3.8...v0.4.0
[0.3.8]: https://github.com/Derrors/iphone-control/compare/v0.3.7...v0.3.8
[0.3.7]: https://github.com/Derrors/iphone-control/compare/v0.3.6...v0.3.7
[0.3.6]: https://github.com/Derrors/iphone-control/compare/v0.3.5...v0.3.6
[0.3.5]: https://github.com/Derrors/iphone-control/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/Derrors/iphone-control/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/Derrors/iphone-control/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/Derrors/iphone-control/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/Derrors/iphone-control/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/Derrors/iphone-control/compare/v0.2.14...v0.3.0
[0.2.14]: https://github.com/Derrors/iphone-control/compare/v0.2.13...v0.2.14
[0.2.13]: https://github.com/Derrors/iphone-control/compare/v0.2.12...v0.2.13
[0.2.12]: https://github.com/Derrors/iphone-control/compare/v0.2.11...v0.2.12
[0.2.11]: https://github.com/Derrors/iphone-control/compare/v0.2.10...v0.2.11
[0.2.10]: https://github.com/Derrors/iphone-control/compare/v0.2.9...v0.2.10
[0.2.9]: https://github.com/Derrors/iphone-control/compare/v0.2.8...v0.2.9
[0.2.8]: https://github.com/Derrors/iphone-control/compare/v0.2.7...v0.2.8
[0.2.7]: https://github.com/Derrors/iphone-control/compare/v0.2.6...v0.2.7
[0.2.6]: https://github.com/Derrors/iphone-control/compare/v0.2.5...v0.2.6
[0.2.5]: https://github.com/Derrors/iphone-control/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/Derrors/iphone-control/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/Derrors/iphone-control/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/Derrors/iphone-control/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/Derrors/iphone-control/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Derrors/iphone-control/compare/v0.1.5...v0.2.0
[0.1.5]: https://github.com/Derrors/iphone-control/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/Derrors/iphone-control/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/Derrors/iphone-control/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/Derrors/iphone-control/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/Derrors/iphone-control/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/Derrors/iphone-control/releases/tag/v0.1.0
