---
description: "Environment variables and ~/.config/iphone-control/env settings for iphone-control: locale, proxy, iOS backend, Wi-Fi discovery, HID idle timeouts, and dev tools."
---

# Configuration

Everything is configured with environment variables, and all of them are optional.

## Settings file {#settings-file}

Settings go in `~/.config/iphone-control/env`, one `KEY=value` per line, mode 0600 (it holds notification secrets: don't commit or share it). The first-run guide of `iphone-control` and `iphone-control setup --reconfigure` write it for you; you can also edit it by hand, following the template. The template is `packaging/env.example` in the repository, and a copy is installed:

- One-command install: `~/.config/iphone-control/env.example` (on Windows `%USERPROFILE%\.config\iphone-control\env.example`)
- Homebrew: `$(brew --prefix)/opt/iphone-control/share/iphone-control/env.example`
- .deb: `/usr/share/doc/iphone-control/env.example`

The daemon reads the file when it starts, and so does every other command (`login`, `notify-test`, `mcp-config`, and the `mcp` server the AI client starts), so there is no need to load it into your shell first. A variable that is already in the environment wins, so a value you set on the command line overrides the file.

After editing it by hand, restart the daemon:

```bash
iphone-control service restart
```

## Common

### Basics and MCP

| Variable | Default | Meaning |
|---|---|---|
| `HTTP_PROXY` / `HTTPS_PROXY` | direct | Proxy for Apple, anisette, Developer Disk Image and notification traffic |
| `IPHONE_CONTROL_LANG` | system locale | Language: `zh` or `en`. When unset, follows the system locale (`LC_ALL`, `LC_MESSAGES`, `LANG`, plus `LANGUAGE` when `LANG` is neither `C` nor `POSIX`: `zh*` for Simplified Chinese, otherwise English). Applies to tool descriptions and results, CLI output, logs and notifications. The MCP server and the CLI each send their own setting and the daemon answers in it; logs and notifications follow the daemon's own setting. See the note below the table |
| `IPHONE_CONTROL_DEV_TOOLS` | off | `1` adds the [developer tools](./tools#developer-tools-opt-in) to the MCP server: logs, crash reports, installing and removing apps, Web Inspector (JavaScript in web pages and WebViews), and sandboxed AFC file transfer. See [Security](./security) for the risks. See the note below the table |
| `IPHONE_CONTROL_MODE` | `drive` | Progressive safety control mode (default for `mcp` and `task run`; CLI `--mode` wins): `drive` (default, full control), `dry_run` (zero-side-effect rehearsal with blue dashed viewer overlays, never sending mutations to the phone), `guide` (observe and `iphone_annotate` screen overlays only, refusing mutations), or `read_only` (strict read-only, refusing both mutations and annotations). Effective mode inside an AI task is always the stricter of task mode and request mode (monotonic, never escalates), and humans can switch a running task's mode from the Web Viewer or `iphone-control task mode` |
| `IPHONE_CONTROL_INSTANCE` | empty | Like `--instance`: the named instance (one daemon per device, registered by `instance add`) the CLI and the MCP server use; without it the default instance. `daemon` and `viewer` don't take it, only `--instance` on their command line (the default instance's services read the shared settings too) |

### Control page and remote access

| Variable | Default | Meaning |
|---|---|---|
| `IPHONE_CONTROL_VIEWER_PORT` | `8200` | The viewer's port, like `viewer --port` (the viewer service reads it too) |
| `IPHONE_CONTROL_VIEWER_LAN` | off | Set to `1` to open the viewer to the local network too, like `viewer --lan`, over HTTPS there. As on this machine, it needs the login token (`iphone-control viewer token`) |
| `IPHONE_CONTROL_VIEWER_LAN_HOSTS` | empty | With `--lan`, more host names the page answers to, comma-separated, like `--lan-host` |
| `IPHONE_CONTROL_VIEWER_TLS` | `auto` | The viewer's HTTPS, like `--tls`: `auto` turns it on when open to the network or given a certificate; `on`, `off`. `http://127.0.0.1` on this machine always works |
| `IPHONE_CONTROL_VIEWER_TLS_CERT`, `IPHONE_CONTROL_VIEWER_TLS_KEY` | empty | The viewer's own certificate and key (PEM), like `--tls-cert`, `--tls-key`; without them a self-signed one made on this machine |
| `IPHONE_CONTROL_VIEWER_MCP` | `on` | MCP over HTTP on the viewer's port (`/mcp`), like `--mcp`; `off` turns it off |
| `IPHONE_CONTROL_VIEWER_CODEC` | `auto` | The control page's picture: `auto` uses the phone's own video (HEVC) on iOS 27 and later, else H.264 (on macOS with VideoToolbox directly; on Linux and Windows when ffmpeg is installed), GPU encoding first (NVENC/VAAPI/QSV/V4L2 on Linux, NVENC/QSV on Windows); `device` only the phone's own video, MJPEG where it can't be used; `mjpeg` only MJPEG; or name one of `nvenc`, `vaapi`, `qsv`, `v4l2m2m`, `videotoolbox`, `x264`. `iphone-control viewer` says which one it uses when it starts, see [CLI](./cli#viewer-picture) |
| `IPHONE_CONTROL_VIEWER_QP` | `20` | H.264 quality, 1 to 51: lower is sharper and larger. `20` looks like the source in normal use; `24` saves about a third of the traffic, small text blurs a little while scrolling fast |
| `IPHONE_CONTROL_CODEX_MODEL`, `IPHONE_CONTROL_CODEX_EFFORT` | empty | The model and reasoning effort (such as `high`) of tasks the control page gives to Codex; Codex's own defaults when not set. These tasks don't read `~/.codex/config.toml`, so they are set here |
| `IPHONE_CONTROL_CODEX_BASE_URL`, `IPHONE_CONTROL_CODEX_API_KEY` | empty | A model service of your own for these tasks: its address (compatible with the OpenAI Responses API, such as `http://127.0.0.1:8317/v1`) and its key. With an address the Codex login isn't used; the key is only used together with an address |
| `IPHONE_CONTROL_VIEWER_TOKEN` | empty | Only on another machine: the token `mcp --url` and `task … --url` (`run`, `list`, `pause` and every other subcommand) log in to that machine's viewer with (shown there by `iphone-control viewer token`). It isn't passed to the command `task run` starts |
| `IPHONE_CONTROL_URL` | empty | Like `--url`: another machine's viewer (`mcp`, `task`). `task run --url` sets it for its command; to another machine only `https://` is taken |
| `IPHONE_CONTROL_CA` | empty | Like `--ca`: trust this certificate (the other machine's self-signed `viewer-tls/cert.pem`) |

### Device and maintenance

| Variable | Default | Meaning |
|---|---|---|
| `IPHONE_UDID` | automatic | Pin the device to control. Unset: the controlled device is kept until it disconnects, and you can switch with the `select` command or the `iphone_select_device` tool. When set, switching is refused |
| `RESIGN_MIN_DAYS` | `2` | Re-sign when fewer days than this remain (WDA devices only) |
| `RESIGN_CHECK_HOURS` | `6` | How often to check; it is also checked within a minute after the phone reconnects or you switch devices (WDA devices only) |
| `ICTL_WIFI_HANDOFF_SECS` | 30 | Seconds to wait for the same phone after USB disconnects. |
| `ICTL_WIFI_DISCOVERY` | `auto` | Who finds phones on Wi-Fi. `self`: the daemon looks for them on the local network (Bonjour) and keeps them alive, so usbmuxd needn't support network devices; `usbmuxd`: the network devices usbmuxd lists. `auto` is `self` on Linux and `usbmuxd` on macOS |
| `OFFLINE_ALERT_MIN` | `10` | Notify after the phone has been offline this many minutes; `0` disables |
| `IPHONE_CONTROL_HID_IDLE_SECS` | `120` | Seconds without a touch before closing an idle HID session under native control or HID fallback (stops the screen media stream so the phone can auto-lock); range `10`–`3600`. Lower lets the phone lock sooner; higher avoids rebuilding the stream between AI thinking turns. Under native control, the accessibility session idle timeout (default 180 s) is also kept at least this long |
| `IPHONE_CONTROL_MEDIA_MODE` | `full` | CoreDevice HID keepalive media mode on iOS 27+: `full` (default, audio + HEVC video) or `audio_only` (audio-only keepalive when no viewer or `record` session is attached, avoiding 60 fps hardware HEVC encoding to cut heat and bandwidth; automatically upgrades to `full` when a viewer or recording attaches, closes the video stream after a 250 ms debounce once all viewers exit so the next touch lazily reopens in `audio_only`, and automatically falls back to `full` on non-primary foldable displays; unrecognized values warn and fall back to `full`) |
| `IPHONE_CONTROL_AX_TIMEOUT_MS` | `4000` | Per-request reply timeout in milliseconds for iOS 27+ native accessibility (`remoteAXService`) calls; range `1000`–`60000`. When the frontmost app's main thread stalls briefly (for example during a Debug cold launch), `axauditd` waits on the app before answering; a first request timeout retries once on a fresh session before restarting `axauditd`. Raising this value also scales the tree-walk and handshake budgets accordingly |
| `IPHONE_CONTROL_GUARD_SENSITIVE` | on | In AI tasks, verify the live target before tapping, long-pressing, tapping a sequence, or starting a swipe/drag on high-risk payment, deletion, reset/erase, or send buttons (for example `Agree and pay`, `极速支付`, `免密支付`, `永久删除`, `Erase All Content and Settings`, `抹掉所有内容和设置`, `Reset All Settings`, `Delete Photo`, `Send (2)`) and pause for human confirmation. Set `0`, `false`, or `off` to disable (keyboard editing keys, text inputs, negation/settings-navigation/description text, and `send code` / `发送验证码` are excluded; generic `OK` / `Confirm` / `确认` / `确定` buttons are only guarded when an enclosing element carries a risk keyword; does not cover `TypeText`/`ReplaceText` with `submit: true`) |
| `IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS` | `120` | Fail-closed timeout in seconds for AI task human-confirmation prompts: if unanswered when the countdown expires, only that step is automatically denied (recording a `confirm_timeout` event) and the task returns to `Running` rather than terminating. The 30 s unanswered notification still fires when configured, and the countdown pauses while you take over (`Takeover`) and resumes on handback. Positive integers are clamped to `15`–`3600` (with a warning if out of range); set `0` to disable the timeout and wait indefinitely |
| `IPHONE_CONTROL_PRIVACY_GUARD` | on | Privacy guard for sensitive apps and credentials (applies to AI tasks and non-exempt standalone MCP; human viewer UI and `Takeover` stay exempt): protects Apple Wallet/Passwords, major password managers, 2FA authenticators, wallets, and banking apps (excluding WeChat) by default — hard-denying standalone MCP (while preserving escape hatches such as `PressButton`, `TerminateApp`, `Touch(Up)`, `Status`, and `ForegroundApp`) and requiring per-task in-memory human confirmation in AI tasks (never persisted to disk). Also enables RGB8 gray-box screenshot masking on OTP/protected-app notification banners and App Switcher cards, context-gated OTP redaction (`[OTP_REDACTED]`) across all output and search/oracle paths (`list_elements`, `element_at`, `scroll_collect`, `wait_for`, `tap_element`, `alert_check`, `settle`, `app_logs`, `crash_reports`), and zero-plaintext gating on `SecureTextField` / verification-code inputs (hard-denied for standalone MCP, zero-plaintext confirmation in AI tasks). Set `0`, `false`, `no`, or `off` to disable. Note: when `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK=1` is enabled, pre-paste field-level password probing is skipped by design while app-level `PrivacyCheck::Foreground` still enforces protected-app boundaries |
| `IPHONE_CONTROL_ALLOW_SECRET_HANDLES` | off | Enable opaque secret handle filling via `iphone_fill_secret` (`env://ICTL_SECRET_<NAME>`, `[A-Z0-9_]` only, max 128 chars): enabled only by `1`/`true`/`on`/`yes` (unrecognized values warn and fail closed). Secrets stay strictly in the daemon environment (`ICTL_SECRET_<NAME>`); `task run` and Web Viewer agent subprocesses strip both this flag and every `ICTL_SECRET_*` variable, and `diagnose` bundles redact them to `<set (secret handle)>` without leaking plaintext or length. Strictly requires a live, focused, enabled `SecureTextField`, asks for zero-plaintext human confirmation with TOCTOU re-verification inside AI tasks, and immediately scrubs host memory and the device pasteboard after native paste |
| `IPHONE_CONTROL_PROTECTED_APPS` | empty | Additional apps protected by the privacy guard: comma-separated exact bundle IDs or trailing `.*` prefixes (for example `com.mybank.*,com.corp.vault`), case-insensitive |
| `IPHONE_CONTROL_UNPROTECT_APPS` | empty | Apps permanently exempted from the privacy guard: comma-separated **exact** bundle IDs only (for example `com.alipay.iphoneclient`); wildcard entries containing `*` are rejected with a warning |
| `IPHONE_CONTROL_CALL_GUARD` | on | Incoming / active phone call guard: when `com.apple.InCallService` is frontmost or a top incoming-call banner shows paired accept + decline controls, blocks device actions at preflight (`delivery: "not_sent"`), atomically pauses active AI tasks (emitting both `state: "paused"` and `control`), and pushes a PII-free `call-paused` notification (human viewer controls, `Takeover`, `Touch(Up)`, and read-only calls stay exempt). Set `0`, `false`, `no`, or `off` to disable |
| `IPHONE_CONTROL_BANNER_GUARD` | `block` | Top push notification banner guard mode (checked only when taps, long presses, tap sequences, or `Swipe` **start** points land in the top 30% of the oriented screen — zero extra RTT for middle/lower screen taps; excludes system `Alert`/`Sheet` modals and navigation/status bars): `block` (default, refuse tap without leaking banner text), `dismiss` (fast upward swipe to dismiss, recheck overlays and foreground app, bump `screen_gen`, then continue), or `off`. Unrecognized values log a warning and fall back to `block` |
| `IPHONE_CONTROL_TAP_KNOWN` | off | `1`: under native control, a tap by text whose target the last read had asks that element alone (same kind, text and place) and asks the phone which element is on top at the tap point (the target or its text; for UIKit's own rows and buttons, which answer with an element the read doesn't list, that element asked alone has to be a plain piece of the target). When both check out, it taps without reading the screen again (about 0.1 s instead of 0.35 s) and the result says so; otherwise (changed, moved, covered by a keyboard or alert, a read older than 2 minutes) it reads the screen as before. The target is the one the last read had: an element with the same text that appeared since isn't considered |
| `IPHONE_CONTROL_TYPE_KEYS` | empty | Type text as keys under native control: the layout the phone reads a hardware keyboard by, `us` or `de`. Text whose characters all have a key in it (excluding straight quotes `'` and `"`, which iOS Smart Punctuation turns into curly quotes) is typed as keys and read back from the field alone (about 0.2 to 0.5 s; a paste takes 3 to 5 s). On iOS, hardware keys follow the currently active on-screen keyboard: composing keyboards (Pinyin, Japanese, Korean…) are detected and pasted directly, and if typed keys don't read back as committed text (for example a layout mismatch or uncommitted marked text) the characters that arrived are taken back one at a time (only those, never text that was there before) and the text is pasted. After 3 such misses on the current device everything is pasted until that device reconnects, you switch devices, or the daemon restarts. Fields that can't be read back (passwords) and other text are pasted as before, and Return is pressed only after the read-back matched. Match the layout to the phone's active non-composing keyboard, and turn off auto-correction on the phone. Empty: all text is pasted |
| `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` | off | `1` / `true` / `yes` / `on`: unconditional blind-paste mode under iOS 27+ native control, for custom-rendered input modals (such as Lynx / Flutter / custom WebView overlays) or external-keyboard sessions where a pre-paste AX walk hides the soft keyboard or finds none. When enabled, **all** native `iphone_type_text` calls (including `replace: true`) skip pre-paste AX keyboard/focus checks, disable `IPHONE_CONTROL_TYPE_KEYS`, and skip field readback (`readback.field` is always `unverified`; `replace: true` sends `Cmd+A` + Backspace/paste blindly), sending clipboard + HID `Cmd+V` directly and polling SpringBoard overlays within a bounded budget for “Allow Paste”. The pasteboard is restored immediately and Return is pressed (when `submit: true`) only after “Allow Paste” is tapped and confirmed gone; otherwise (including AX timeout or apps configured to Allow pasting in iOS Settings so no prompt appears) the clipboard stays preserved for 45 s, Return is omitted, and `paste_prompt_unconfirmed: true` is returned |
| `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS` | on | Under native control (iOS 27 and later), auto-unlock confirms digit 1 and the final digit individually while tapping the middle digits (digit 2 through second-to-last) in one HID session with a single confirmation read (each tap still checks live screen rotation and aborts immediately on rotation change or send failure). After persisting the disabled marker, only a single-digit miss clears the marker and retries digit-by-digit; missing two or more digits, an unreadable field, or any other mismatch keeps auto-unlock disabled. Set `0`, `false`, `no`, or `off` to revert to digit-by-digit confirmation (WDA always confirms digit by digit) |

The AI client starts the MCP server, and variables set in its registration win over the settings file. The guide and `iphone-control mcp-config` put the active `IPHONE_CONTROL_LANG` (`zh` or `en`) and, when enabled, `IPHONE_CONTROL_DEV_TOOLS=1` into the registration command, so after changing either one, register again: run `iphone-control setup --reconfigure`, pick MCP registration, and open a new session.

For clients configured with JSON, see [Connect an AI Client](./mcp-clients#claude-desktop-cursor-and-others).

Notification variables: see [Notifications](./notifications).

## Advanced

| Variable | Meaning |
|---|---|
| `ICTL_ANISETTE_URL` | Your own anisette server (the default is a public third-party one; see [Security](./security)) |
| `ICTL_ANISETTE_CA` | Optional PEM file of custom CA certificate(s) for a self-hosted HTTPS/WSS anisette server using a self-signed or private CA (trusted only for that anisette server, never for Apple endpoints) |
| `ICTL_DDI_URL` | Developer Disk Image download URL; the default is a community-maintained mirror. The classic personalized image for iOS 17–26 is downloaded from the sibling `Xcode_iOS_DDI_Personalized` directory |
| `ICTL_DDI_DIR` | A Developer Disk Image directory you extracted from Xcode. The daemon doesn't download anything or delete its files, and the error names any missing file. iOS 17–26 take the classic personalized image (`BuildManifest.plist`, `Image.dmg`, `Image.dmg.trustcache`); iOS 26 falls back to the five files of the cryptex image when it doesn't mount. When unset, the `ddi/` cache in the data directory is used (`ddi/personalized/` for the classic image), and it is deleted and downloaded again after 3 failed mounts in a row |
| `ICTL_IOS_BACKEND` | How phones on iOS 27 and later are driven. `auto` (the default) and `native`: natively, without WDA: HID for touches, the accessibility service to read the screen, the pasteboard to type. `wda`: still through WDA. iOS 26 and earlier always use WDA |
| `IPHONE_CONTROL_DISPLAY` | Which display native control (iOS 27 and later) screenshots and touches. `auto` (the default): the display in use, so a foldable iPhone follows folding and unfolding; a phone with one display is unaffected. A `displayId` (`2`) or a unique ID (as `xcrun devicectl device info displays` lists them) picks one by hand; a value that names no display is logged as a warning and the primary display is used |
| `ICTL_WDA_UNSIGNED` | Path of the unsigned WDA. Default: `wda/WDA-unsigned.ipa` in the data directory, downloaded before the first signing. A path you set yourself is not downloaded |
| `SCREEN_W` / `SCREEN_H` | Screen size in points for the HID fallback, used only while WDA is down and there is no record of this device's size: WDA has never connected, or you switched to a device without one. It applies to every device, so take care with several |
| `ICTL_LOG` | Log filter, e.g. `info,ictl_wda::http=debug` logs every WDA request with its duration |
| `ICTL_FFMPEG` | Path to ffmpeg (the control page's H.264 picture; on macOS only the fallback for VideoToolbox). By default it is looked up on `PATH`, and on macOS in Homebrew's places too |

## Directories and control socket

You normally leave these alone. If you do change them, put them in the [settings file](#settings-file) and don't leave them empty: the daemon, the CLI and the MCP server need the same values. The MCP registration carries `--socket`, so after changing `ICTL_SOCKET`, register again (`setup --reconfigure`, MCP registration).

| Variable | Default | Meaning |
|---|---|---|
| `ICTL_DATA_DIR` | root: `/var/lib/iphone-control`<br>regular user: `$XDG_DATA_HOME/iphone-control`, or `~/.local/share/iphone-control` if unset | Data directory; same as the CLI's `--data-dir` |
| `ICTL_SOCKET` | root: `/run/iphone-control/ctl.sock`<br>regular user: `$XDG_RUNTIME_DIR/iphone-control/ctl.sock`, or in the data directory without that variable (macOS) | The daemon's control socket; same as the CLI's `--socket` |
| `XDG_DATA_HOME` / `XDG_RUNTIME_DIR` | set by the system | Not this project's variables; they only change the two defaults above for a regular user |
