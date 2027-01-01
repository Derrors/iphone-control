---
description: "Full iphone-control CLI reference covering setup, daemon, service, viewer, wifi, instance, task, update, doctor, and shell completions."
---

# CLI

Every command is `iphone-control <command>`. `--help` shows help, `--version` the version. Output follows your system locale (`zh*` for Simplified Chinese, otherwise English); set `IPHONE_CONTROL_LANG=en` or `zh` to override (the first-run guide also asks).

`iphone-control` with no command runs the [first-run guide](./getting-started#first-run) the first time; once set up, it shows the status (and starts the daemon first if it isn't running).

## Global options

These go before the command, for example `iphone-control --socket /path/ctl.sock mcp`.

| Option | Environment variable | Meaning |
|---|---|---|
| `--data-dir <dir>` | `ICTL_DATA_DIR` | Data directory; defaults in [Configuration](./configuration#directories-and-control-socket) |
| `--socket <path>` | `ICTL_SOCKET` | The daemon's control socket; defaults in the same place |
| `--instance <name>` | `IPHONE_CONTROL_INSTANCE` | Run for this named instance, see [Instances](./instances); a `--socket` on the command line wins over an instance named in the environment or the settings file |

## Running

| Command | What it does |
|---|---|
| `daemon` | The long-running daemon. Usually started by the background service; you can also run it in a terminal |
| `mcp [--mode <drive\|dry_run\|guide\|read_only>] [--url <viewer> [--ca <PEM>]]` | MCP stdio server, started by the AI client. `--mode` (defaults to `IPHONE_CONTROL_MODE` or `drive`) sets the progressive safety control mode (`dry_run` zero-side-effect rehearsal, `guide` observe + annotate only, `read_only` strict read-only). With `--url` (or `IPHONE_CONTROL_URL` set), bridges to another machine's viewer `/mcp` (non-`drive` modes forward `X-Ictl-Mode` and fail closed against older viewers that do not advertise support instead of silently degrading to `drive`): for a phone on that machine and a client that only starts a command. With a task's token (`IPHONE_CONTROL_TASK_TOKEN`) only that is sent, otherwise the login from `IPHONE_CONTROL_VIEWER_TOKEN`; a command under `task run --url` has these set, so a plain `iphone-control mcp` works there |
| `mcp-config` | Prints the command that registers the MCP server with Claude Code (`--socket <absolute path> mcp --local`; a named instance's server is `iphone-<name>`), with a program path that stays the same across upgrades (Homebrew's `opt` link) |
| `mcp --local` | Only `--socket`: `IPHONE_CONTROL_URL`, `IPHONE_CONTROL_CA` and `IPHONE_CONTROL_INSTANCE` in the settings file or the environment are ignored |

## Shell completion

`iphone-control completions <bash|zsh|fish>` writes a completion script to stdout, including the current build's subcommands, options and enum values. It does not read the settings file, acquire a device maintenance lock, or connect to the daemon or a phone. Descriptions follow your system locale; prefix the command with `IPHONE_CONTROL_LANG=en` or `zh` to override.

```bash
# Bash: enable in the current session
mkdir -p ~/.config/iphone-control
iphone-control completions bash > ~/.config/iphone-control/completion.bash
source ~/.config/iphone-control/completion.bash

# Zsh: save in a custom completion directory
mkdir -p ~/.zsh/completions
iphone-control completions zsh > ~/.zsh/completions/_iphone-control

# Fish: use its automatically loaded completion directory
mkdir -p ~/.config/fish/completions
iphone-control completions fish > ~/.config/fish/completions/iphone-control.fish
```

For Zsh, add `fpath=(~/.zsh/completions $fpath)` before `compinit` in `~/.zshrc`, and make sure `autoload -Uz compinit; compinit` runs. For Bash, put the `source` line above in `~/.bashrc` to load completions on startup. Regenerate the completion file for your shell after upgrading. If you use a custom Fish configuration directory, use its `completions` subdirectory.

## Host software updates

Run `iphone-control update` to check the publisher's latest stable release. It reports when you are up to date. When an upgrade is available, it first says what it will do (from which version to which, and whether the background service restarts), asks whether to continue, then upgrades through the installation method of the running executable. In a script or without a terminal, add `-y` / `--yes` to upgrade without asking.

| Installation | What `iphone-control update` does |
| --- | --- |
| Managed per-user service installed by the signed release script | Verifies the publisher's signature, installs the update, then restarts the service and checks its health; if the new version doesn't start within 60 seconds, the old one is put back. Let AI tasks finish and close direct device clients you started by hand in a terminal (`viewer`, `wda-bridge`) first; a Viewer running as a background service is stopped for the upgrade and started again afterwards; an MCP server only counts while a tool call runs, so an idle one can stay open and its next call reaches the new daemon. If you pinned a version with `--version`, run `iphone-control update unpin` when you are ready to upgrade. |
| Homebrew | Runs the Homebrew upgrade through the tap bound to this installation. The tap determines which version is available. A running `brew services` service is restarted afterwards. |
| Debian / Ubuntu package | Downloads the matching `.deb` for the target version and host architecture from the same publisher, checks the publisher's signature for it, then installs it with apt through `sudo` (asks for your password). The package's systemd user service is restarted afterwards if it was running. A package held with `apt-mark hold` isn't upgraded; release it with `sudo apt-mark unhold iphone-control` first. |
| Source builds, script installs without a managed service, or unrecognized installations | Shows instructions for a manual upgrade. A development build without a publisher displays guidance locally. |

Restarting the background service interrupts running AI tasks and the control page's picture. After a Homebrew or apt upgrade the command checks that the service now runs the new version; if it can't confirm that, it prints the restart command to run by hand. Reopen Viewer and reconnect your MCP client to use the new executable there too.

Use `iphone-control update check` for a version check only, or `iphone-control update check --json` for machine-readable output. This check and **About & updates** in Viewer share the local release cache. If the network check fails, the previous successful record is kept. A red dot on the ⓘ button beside **Settings** indicates a newer release. Open the panel to read the release notes and copy the update command for the current executable into a local terminal.

Viewer needs a login token (see `viewer` below). Anyone with a token, a read-only one too, can read installation information and request a version check; upgrades and policy changes are only done from a terminal on this machine.

Managed services check in the background by default. `update apply` installs without asking (managed services), and `update recover` finishes an interrupted replacement. There is no command to go back to the previous version: to run an older one, uninstall with the release's install script and `--uninstall` (settings and device data are kept), then install that version with `--version vX.Y.Z`. Uninstalling also removes the control page's service (set it up again with `iphone-control service viewer install`) and is refused while named instances remain: remove them first with `iphone-control instance remove <name>`. If you currently run the 0.2.2 CLI, use `iphone-control update check` and follow the command it shows to upgrade to a version with the new `iphone-control update` command.

Run `iphone-control update policy auto-patch` to opt in to installing compatible patches when idle. Nothing is installed while an AI task is under way (a paused one counts), and direct device clients started by hand (`viewer`, `wda-bridge`) must exit before the service can restart; a Viewer running as a background service is stopped and started again for it; an idle MCP server doesn't hold it up, a tool call under way is waited for. If the new daemon fails its health checks the updater restores the old executable and holds the failed version for an explicit retry. `update policy notify` checks without installing; `update policy manual` removes the scheduled job.

If the new executable cannot start, invoke `<prefix>/bin/.iphone-control-update/recovery update recover` directly ([on Windows](../deploy/windows#update-and-uninstall) the folder is another). For a custom socket, add `--socket <path>` before `update`.

## Background service

The daemon runs as a per-user service: launchd on macOS, a systemd user service on Linux. It starts when you log in and restarts after a crash. No root needed.

| Command | What it does |
|---|---|
| `service install` | Set up the service and start it; if one exists, just start it |
| `service uninstall` | Stop and remove the service this program set up; data is kept. A service that came with Homebrew or the .deb isn't removed: it is disabled, or you're told how to stop it |
| `service start` / `stop` | Start or stop it |
| `service restart` | Restart it, after editing `~/.config/iphone-control/env` |
| `service status` | Which service is set up, whether the daemon is running, and whether the viewer service is set up and running |
| `service viewer install` | Set up the viewer as a service of its own that starts at login, and start it. Its port and whether it is open to the local network come from `IPHONE_CONTROL_VIEWER_PORT`, `IPHONE_CONTROL_VIEWER_LAN` and `IPHONE_CONTROL_VIEWER_LAN_HOSTS` in the settings file. It keeps this shell's `PATH` so the viewer finds `claude` and `codex`; install again if that changes. On Windows it uses your user's `PATH` instead |
| `service viewer uninstall` / `start` / `stop` / `restart` | Remove, start or stop the viewer service; `restart` after changing those settings. An update stops it first and starts it again afterwards (an automatic update waits while an AI task runs) |

These commands find the service set up by the one-command install, `iphone-control service install`, `brew services` or the .deb, and act on whichever is there.

## Setup and signing {#setup}

| Command | What it does |
|---|---|
| `setup` | Runs the whole guide again: language, proxy, background service, pairing, Developer Mode, Apple ID, signing and installing WDA, auto-unlock, notifications, MCP registration, and optional Wi-Fi control. Done steps are skipped; on iOS 27 and later (native control) the Apple ID and WDA steps are too. The phone part only acts on the controlled device |
| `setup --reconfigure` | Set up one part again, picked from a menu: all of it, language, proxy, background service, Apple ID (sign in again and re-sign WDA), phone (pairing, Developer Mode, WDA, plus optional Wi-Fi setup), auto-unlock passcode, notifications, MCP registration (Claude Code, Codex) |
| `pair [--device <UDID or name>]` | USB pairing only, without an interactive terminal, for scripts and agents. Succeeds at once if this computer already has a pairing record for the phone; otherwise the phone asks "Trust This Computer?", and the command exits with a non-zero status while *Trust* hasn't been tapped. Without `--device` it picks `IPHONE_UDID`, then the controlled device, then the only one connected |
| `pair --wait [--timeout <seconds>]` | The same, and waits until *Trust* is tapped on the phone, up to 300 seconds by default. Temporary errors are retried; it exits at once if the phone refuses pairing or isn't connected over USB |
| `login [email]` | Sign in to the Apple ID (devices on WDA only). The password and code are only typed here; without an email it asks for one. Also offers two non-login maintenance flags: `--reprovision-anisette` (discard the old anisette state and provision a fresh one from the configured address) and `--confirm-anisette-origin` (record that the existing state came from the configured address when known; see [Instances](./instances)) |
| `sign` | Sign and install WDA now (devices on WDA only), same as `resign --force`. Registers the device with the Apple ID |
| `resign [--force]` | Re-sign only when fewer than `RESIGN_MIN_DAYS` days remain; `--force` re-signs now. Without `--force` it doesn't register a device that has never had WDA |

In setup menus, use ↑/↓ to move and Enter to confirm, or type a number and press Enter. Confirmation prompts also accept ←/→. Esc dismisses the guide. Ctrl+C interrupts it with exit status 130. Both preserve saved steps. A `>` marker identifies the selection without relying on color. After resizing the terminal, the next key redraws the menu at the new width.

With `TERM=dumb`, redirected output or a terminal that is too small when the menu starts, menus use the original numbered/text prompts. Shrinking an active menu preserves its input and pauses confirmation until the window is enlarged; cancellation remains available. Setup still requires stdin to be a terminal; it cannot run unattended through a pipe. These shortcuts apply to menus only; passwords stay hidden.

Cancellation preserves saved settings and discards unsaved changes. In the full guide, language and proxy settings are saved together, so cancelling at the proxy step also discards the language choice made just before it.

## Checking state

| Command | What it does |
|---|---|
| `status` | State, phone, how the device was chosen, time left on the profile, auto-unlock, notifications, recent log |
| `status --all` | Every instance, one line each |
| `doctor [--json] [--raw]` | Layer-by-layer checks with a fix for each failure; redacts device IDs and network addresses by default so output is safe to paste, pass `--json` for structured JSON (`summary.ok`), pass `--raw` for unredacted output |
| `diagnose [-o <file>]` | Collect a strictly whitelisted, always-redacted diagnostic bundle (`.tar.gz` containing doctor output, daemon snapshot, sanitized config/state, stripped task summary, and log tails; never screenshots, passcodes, credentials, or task payloads); falls back offline if the daemon is unreachable |

## Several devices

See [Several Devices](./multi-device).

| Command | What it does |
|---|---|
| `devices` | Lists USB and authorized Wi-Fi devices, their links and auto-unlock status |
| `wifi` | Lists devices enabled for Wi-Fi control, including offline devices |
| `wifi on [UDID]` | Enrolls a paired device (iOS 17 or later) over USB with Developer Mode enabled. This instance saves the grant for future Wi-Fi connections |
| `wifi off [UDID]` | Revokes wireless access. Use the UDID when the phone is offline |
| `select <UDID\|name\|auto>` | Control another device, remembered across restarts; `auto` goes back to automatic choice (not beside named instances) |
| `instance add <name> --device <UDID>` | Add a named instance, see [Instances](./instances); `--port`, `--force`, `-y` / `--yes`, `--resume` |
| `instance list` | List the instances |
| `instance remove <name> [--purge]` | Stop and remove a named instance |

Over Wi-Fi, iOS 27 and later is controlled natively. On iOS 17–26 (or with the WDA backend forced), WDA listens only on the phone's address inside the authenticated tunnel, out of reach of the local network; switching between USB and Wi-Fi launches WDA again, which takes about 10–60 seconds, during which reading the screen and tapping fail.

On Linux the daemon finds Wi-Fi-enabled phones on the local network itself and keeps them alive, so usbmuxd needn't support network devices, and usbmuxd exiting after the last phone is unplugged doesn't matter. The phone and the computer must share a subnet; in a container, use `--network host`. On macOS the network devices the system usbmuxd finds are used (`ICTL_WIFI_DISCOVERY`, see [Configuration](./configuration)).

To enable Wi-Fi for a named instance’s device, run `iphone-control --instance ipad wifi on`. Run `iphone-control --instance ipad wifi` to list that instance’s grants.

On macOS, if the device disappears after unplugging, reconnect it over USB. In Finder, open the iPhone's General tab, select “Show this iPhone when on Wi-Fi” and click Apply. Check this option even if `doctor` reads `EnableWifiConnections=true` from the phone. Corporate and guest networks can assign devices on the same Wi-Fi name to different subnets. Retry on a shared subnet that allows devices to reach each other.

## Auto-unlock

See [Auto-unlock](./auto-unlock). `--device` takes a UDID or name, and the device must be connected; without it, the controlled device is used.

| Command | What it does |
|---|---|
| `passcode set [--device <device>]` | Save this device's passcode and turn auto-unlock on |
| `passcode clear [--device <device>]` | Delete this device's passcode |
| `passcode clear --all` | Delete every device's passcode |
| `unlock-reset [--device <UDID>]` | Turn auto-unlock back on for this device after it was disabled (only the device that failed is). It doesn't check the passcode, so make sure it's right first |

## Other

| Command | What it does |
|---|---|
| `notify-test [event]` | Send test notifications: one per event type, or one type (`resign`, `session`, `pin`, `pin-recovered`, `unlock`, `offline`, `online`, `cert`, `daemon`, `task-waiting`) |
| `element-at <x> <y> [--json]` | Query the topmost UI element at screen point `(x, y)` in points; uses a single native `HIT_TEST` RPC on iOS 27 and later (no full tree walk) and falls back to the current WDA tree on iOS 17–26; pass `--json` for structured metadata |
| `install-app <path>` | Install an already-signed `.ipa` file or `.app` bundle onto the controlled device (installs only, does not sign, and needs no Apple ID login; relative paths are resolved against the current directory and must exist on the daemon's machine) |
| `pull <remote_path> [local_dest]` | Pull a single regular file (≤ 256 MiB, streaming SHA-256, USB & Wi-Fi) from the controlled device's `/var/mobile/Media` over AFC; defaults to `./<basename>` when `local_dest` is omitted. The daemon itself remains unconditionally jailed inside `<data_dir>/files/`; the CLI stages via `<data_dir>/files/.cli-staging/`, commits safely (refusing symlinks), and cleans up when it ends or is stopped with Ctrl-C (what a killed command leaves is removed by a later `pull` or `push` that runs while no other transfer does) |
| `push <local_src> <remote_path>` | Push a single local regular file (≤ 256 MiB, symlinks refused) over AFC into an allowlisted device Media directory (`/Downloads/`, `/PublicStaging/`, `/DCIM/`, `/Books/`, `/Documents/`, `/Recordings/`), verified with SHA-256 and staged through `<data_dir>/files/.cli-staging/`, which is cleaned up as for `pull` |
| `wda-bridge [--port <port>]` | Expose WDA on `127.0.0.1` (devices on WDA only) (default port 8100) for other tools. WDA has no authentication and every local user can reach it, so stop it when done |
| `record [-o <file>] [-d <secs>]` | Record the phone's native HEVC screen directly into a standard fMP4 (`hvc1`/`hvcC`, zero `ffmpeg` required; local daemon + iOS 27+ native stream only, private `0600` file with `O_NOFOLLOW` symlink protection; defaults to `./iphone-record-<timestamp>.mp4`). Finishes cleanly on Ctrl-C or `--duration`; waits up to 100 ms on cold start for `tkhd` rotation metadata and cleanly flushes prior frames if bitrate/resolution changes mid-stream |
| `viewer [--port <port>] [--lan] [--lan-host <name>…] [--tls auto\|on\|off] [--tls-cert <PEM> --tls-key <PEM>] [--mcp on\|off]` | Control page in the browser, **behind a login**: every HTTP visit (from this machine too; one forwarded by frp or another reverse proxy looks just like it) needs the token, and `viewer token` shows it with links that log in; a browser stays logged in for 30 days, programs and MCP clients send `Authorization: Bearer <token>`. The same port also serves MCP over HTTP at `/mcp` (see [Connect an AI Client](./mcp-clients#connect-by-url-http); `--mcp off` turns it off). The page is at `http://127.0.0.1:8200/` (default port); with `--lan` also at `https://<this machine's address>:8200/` on the local network (same port; `http://` from the network is sent to `https://`). The certificate is a self-signed one made on this machine (kept in `viewer-tls/` in the data directory and reused), so the first time the browser warns that it isn't trusted: check that the SHA-256 fingerprint matches the one printed at startup or by `service status`, then go on. With a certificate of your own (`--tls-cert`/`--tls-key`: mkcert, `tailscale cert`…) there is no warning. With `--tls off` the network gets plain HTTP and the picture falls back to MJPEG (browsers only offer WebCodecs on localhost or HTTPS). The page is in English or Chinese (follows `IPHONE_CONTROL_LANG`, switchable on the page). **Screen:** the live picture works like a touchscreen: click to tap, drag to swipe, hold to long-press, scroll with the mouse wheel or trackpad, plus a text field and the hardware buttons. On iOS 27 and later the finger follows the pointer as it moves (over CoreDevice HID, which keeps the phone awake for 120 seconds after the last touch by default, configurable via `IPHONE_CONTROL_HID_IDLE_SECS`); older versions get the whole gesture on release. Everything goes through the daemon like an MCP call, so it queues with the agent and unlocks the phone first. On iOS 27 and later the picture is the phone's own video; otherwise it comes from WDA (none until WDA is ready), as H.264 or MJPEG; see [Picture](#viewer-picture) below. Touch is available when the frame matches the measured size and orientation. After rotating or switching devices, start a new gesture on the updated picture. Settings at the bottom of the sidebar controls the theme and text size. The picture has its own zoom controls, the − and + above it (pinching doesn't zoom, so a drag can't turn into one). **Device panel:** state and readiness checks, installed apps, on-screen elements. The page follows the device the daemon controls: switch on the page or anywhere else, and the picture and panels move over; see [Several Devices](./multi-device#control-page). **AI tasks:** type a task and a local agent carries it out (Claude Code or Codex `>= 0.160.0`, whichever is on `PATH`; picked on the page; both run isolated with only the phone MCP tools and no local shell or file tools). Before it starts you can limit it to some apps with the App button next to the agent; in any other app each step waits for you, and `iphone_uninstall_app` always pauses for confirmation regardless of scope. You can pause, take over and hand back, or stop it, and it asks on the page before paying, deleting or sending messages. The token is the key: keep it to yourself. See [Viewer and Remote Use](./remote) |
| `viewer token [--new]` | Show the viewer's `owner` login token, links that log in on this machine and the local network, and the command to connect to its HTTP MCP; `--new` replaces it: browsers and MCP clients that used the old one need the new one. Tokens are kept in `viewer-tokens.json` in the data directory (0600); changes take effect at once, without restarting the viewer |
| `viewer token add <name> [--read-only]`, `list`, `show <name> [--new]`, `remove <name>` | Named tokens, one per person or device, say; the page's task log records which token paused, took over or confirmed. A `--read-only` token can watch the picture, the device's state and tasks; every action is refused and the page hides them. `list` doesn't show the tokens themselves; the last token that may operate stays |
| `task run [--title <title>] [--owner <name>] [--app <app>…] [--mode <drive\|dry_run\|guide\|read_only>] [--record] [--record-out <file>] -- <command>` | AI tasks for other agent platforms: opens a task on the controlled device and runs the command in it. An `iphone-control mcp` the command starts takes part (through `IPHONE_CONTROL_TASK_TOKEN`): the control page shows every step and can pause, take over and stop it, and it waits for you before paying or sending a message. The task ends when the command does, with the command's exit code as its result; to write its own summary the command runs `task finish [--failed] <summary>`. When the task is stopped elsewhere, so is the command; Ctrl-C stops the task. `--owner` is who the page shows as carrying it out (default `external`). `--mode` (defaults to `IPHONE_CONTROL_MODE` or `drive`) sets the task's initial control mode (`drive`, `dry_run`, `guide`, or `read_only`; in non-`drive` modes a person can interact with the phone directly from the viewer or CLI while device switching stays locked). `--app` (repeatable, name or bundle ID) limits the task to those apps: in any other app, or to open a link that isn't a web page, each step waits for you first. `--record` (local daemon + iOS 27+ native stream only, not supported with `--url`) records the screen in the background to `<data_dir>/tasks/<id>.mp4` (or `--record-out <file>`, which implies `--record`), flushing cleanly before exit without affecting the task exit code if recording fails. **With the phone on another machine**, add `--url https://<that machine>:8200` (and `--ca cert.pem` for a self-signed certificate) and put the login token in `IPHONE_CONTROL_VIEWER_TOKEN`: the task is opened through that machine's viewer, and the command gets the task's token and `IPHONE_CONTROL_MCP_URL`, for its agent to connect to MCP over HTTP (see [Connect an AI Client](./mcp-clients#connect-by-url-http)). The login token isn't passed to the command, so the agent can't pause, confirm, or switch its own task mode; `task finish` in the command works as usual |
| `task mode <drive\|dry_run\|guide\|read_only> [id]` | Switch a running AI task's control mode live (omitting `id` targets the active task; supports `--url`). Human-only — refused when invoked by the agent inside the task; switching from a non-`drive` mode back to `drive` forces the agent to re-observe the screen before acting |
| `task say <id> <words>` | Tell a running task something (“use the second account”, “skip the coupon page”) without stopping it: the AI sees it at its next tool call, and an action it was about to do waits, not done. Sent while paused or taken over, it arrives once the task runs again. Like the controls, only for a person |
| `task list` / `task events <id>` | Recent tasks (`--json` for programs); follow a task's events, one JSON per line |
| `task replay <id\|file.jsonl> [--json]` | Replay a finished task's trajectory, 6-stage step latency breakdown (separating human wait from pure automation time), and P50/P90/Max percentiles; falls back offline to `<data_dir>/tasks/<id>.jsonl` and supports `--url` |
| `task export <id\|file.jsonl> [-o <file>] [--raw]` | Export a self-contained offline HTML audit report for a finished task (default `./task-<id>-report.html`, atomic `0600`, zero `<script>`, zero external links, strict CSP, secondary redaction on by default; `--raw` skips redaction with a warning banner); also supports `--url` or the Web Viewer's “Export report” button |
| `task pause\|resume\|takeover\|handback\|stop <id>`, `task approve\|reject <id> [--step <n>]` | Control a task from the command line, like the buttons on the control page; `--step` answers only that step's confirmation. Only for a person: from inside the task (the agent's environment or a process it started) they are refused, except `stop`. Every `task` subcommand (`list` and `events` too) takes `--url <viewer> [--ca <PEM>]` (or `IPHONE_CONTROL_URL`) to work on another machine's phone through its viewer, with the login token in `IPHONE_CONTROL_VIEWER_TOKEN`; a command under `task run --url` has no login, so an agent is refused there as well |

The `debug` subcommand for diagnostics isn't compiled by default; see the [contributing guide](https://github.com/Derrors/iphone-control/blob/main/CONTRIBUTING.md#testing-on-a-real-phone).

## Notes

- **Need the daemon running:** the phone part of `setup`, `status`, `doctor`, `sign`, `resign`, `devices`, `wifi`, `select`, `element-at`, `install-app`, `pull`, `push`, `unlock-reset`, `wda-bridge`, `record`, `viewer`, `task`, and MCP tool calls.
- **Need an interactive terminal:** `iphone-control` with no command (the first time), `setup`, `login`, `passcode set`.
- **Settings:** every command except `completions` reads `~/.config/iphone-control/env` when it starts; a variable already in the environment wins. See [Configuration](./configuration#settings-file).

## The control page's picture {#viewer-picture}

![Control page live video automatic selection and fallback: iOS 27+ prefers phone hardware HEVC or on-demand H.264 transcode; iOS 17–26 encodes H.264 via macOS VideoToolbox or Linux ffmpeg; falls back to deduplicated MJPEG without an encoder](/diagrams/viewer-video-en-light.svg){.light-only}
![Control page live video automatic selection and fallback: iOS 27+ prefers phone hardware HEVC or on-demand H.264 transcode; iOS 17–26 encodes H.264 via macOS VideoToolbox or Linux ffmpeg; falls back to deduplicated MJPEG without an encoder](/diagrams/viewer-video-en-dark.svg){.dark-only}

| Video path | When used | Frame rate & bandwidth | Host CPU | Low-bandwidth mode |
|---|---|---|---|---|
| **HEVC iPhone** (phone hardware stream) | iOS 27+ and a browser with WebCodecs HEVC decoding (macOS Chrome / Safari) | ~60 fps native resolution; ~150–600 KB/s scrolling, ~15–250 KB/s still | Near zero | Lowers phone bitrate cap 6 → 2 Mbit/s (shared by all pages watching that phone; ~0.5 s picture reset on toggle) |
| **HEVC → H.264 transcode** | iOS 27+ in a browser without HEVC (Firefox / most Linux Chrome) with ffmpeg installed | Smooth, low latency; one shared GPU-accelerated transcoder per device and quality mode, with GOP replay so new tabs open immediately (from `v0.4.0`; `v0.3.8` and earlier transcode per tab) | GPU decode & encode when available; software x264 caps the long edge at 1280px (no 30fps frame-holding, reporting real SPS coded dimensions) | Shared by low-bandwidth viewers on that device (QP 26, long edge capped at 1280px) |
| **Host H.264** | iOS 17–26 (WDA), or forced encoder; macOS calls VideoToolbox directly (no ffmpeg), Linux and Windows use ffmpeg | ~1/15 of MJPEG (near zero still, ~300–450 KB/s scrolling); within 1 frame of MJPEG latency | Minimal on GPU; higher on x264 | Per-page only (raises QP 20 → 26) |
| **MJPEG fallback** (`/stream`) | Linux / Windows without ffmpeg, no working encoder, or older browser without WebCodecs | ~4–10 MB/s scrolling; skips duplicate still frames and sends only the newest frame on slow links | Minimal | Not applicable |

- **Encoder probe order (H.264):** `viewer` probes encoders in the background at startup and prints the winner in the terminal: native VideoToolbox on macOS (hardware JPEG decode too, with ffmpeg's VideoToolbox as fallback); on Linux, NVENC (NVIDIA), VAAPI (AMD and Intel; GPU decodes JPEG and HEVC too), QSV (Intel), and V4L2 (ARM boards such as Raspberry Pi); on Windows, NVENC (NVIDIA, GPU JPEG decode first then CPU) and QSV (Intel); otherwise x264 in software. Probe results are cached in `video-encoder.json` in the data directory (keyed by ffmpeg version and GPU/platform candidate fingerprint) so restarts skip re-probing (from `v0.4.0`); if a tab opens before a cold probe finishes, it waits briefly or upgrades automatically from MJPEG once ready. On Linux the user must be in the `render` group to use the GPU (`doctor` checks this).
- **Slow links stay responsive:** the page reports received bytes every 100 ms; when the link cannot keep up, fewer frames are encoded so the frame rate drops instead of lagging behind (e.g. a 200 KB/s link catches up within ~0.6 s after scrolling stops).
- **Active path & device behavior:** shown live under the picture, e.g. `Live · Native · HEVC iPhone 312 KB/s` or `Live · WDA · H.264 VAAPI 254 KB/s`. While watching the phone's HEVC stream, the phone does not auto-lock and the Dynamic Island shows it is being viewed; this ends after 120 s of inactivity by default (configurable with `IPHONE_CONTROL_HID_IDLE_SECS`). Screen rotation updates within ~1–2 s.
- **Settings:** `IPHONE_CONTROL_VIEWER_CODEC` (`auto` / `device` / `mjpeg` or a specific encoder), `IPHONE_CONTROL_VIEWER_QP`, `ICTL_FFMPEG` — see [Configuration](./configuration). On Linux install ffmpeg with `sudo apt install ffmpeg` (recommended by the `.deb`); on Windows use `winget install Gyan.FFmpeg`; nothing to install on macOS.
