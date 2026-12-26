---
description: "Security and privacy model of iphone-control: local state storage, Wi-Fi TLS public-key pinning, viewer tokens, human approval gates, and opt-in dev tools."
---

# Security and Privacy

iphone-control is a remote control for a phone: whoever can reach it can do anything the owner can do while the phone is unlocked. Treat the host like the phone itself.

This page has the essentials. What is stored, who can reach it and the details of each risk are in the full [SECURITY.md](https://github.com/Derrors/iphone-control/blob/main/SECURITY.md).

## What is stored

- **The data directory** holds the signing key and the Apple ID session (WDA only), and, with auto-unlock on, the passcode in **plain text**. Keep it and its backups as safe as a password. The Apple ID password is never stored. Pairing records aren't in it: the system's usbmuxd keeps them in `/var/lib/lockdown` (Linux) or `/var/db/lockdown` (macOS).
- **The control socket** is a Unix socket with mode 0600, and whoever can connect to it controls the phone: root on the host and the user the daemon runs as.
- **Notification keys** are in the settings file `~/.config/iphone-control/env`, mode 0600.

## Built-in protections

- **No network ports by default.** The daemon talks to the phone through usbmuxd or an explicitly enrolled encrypted Wi-Fi link. Over USB, WDA binds only to the phone's loopback (`127.0.0.1`); over Wi-Fi it binds only to the phone's address inside the authenticated CoreDevice tunnel, so other LAN hosts cannot reach ports 8100 or 9100. `wda-bridge` (USB only) and the live `viewer` are explicit opt-ins that bind `127.0.0.1` by default (`viewer --lan` also opens to the local network over HTTPS for loopback, private, link-local and Tailscale addresses only), and other web pages in your browser can't act through them. `wda-bridge` has no login: every local user can use it, so stop it when done.
- **Wi-Fi TLS public-key pinning and per-device enrollment.** Wireless control must be enabled per device over USB (`iphone-control wifi on`) and can be revoked even while offline (`wifi off <UDID>`). Over Wi-Fi, the daemon pins the paired device's public key, verifies the TLS handshake signature for lockdown and every started service, and refuses unencrypted services; on a mismatch it immediately blocks wireless access for that device and sends a `wifi-identity` alert. On Linux (`ICTL_WIFI_DISCOVERY=self`), Bonjour discovery is listen-only (never announces), accepts only advertisements whose `authTag` matches this host's pairing record, and still relies on pinned TLS for authentication.
- **Full authentication on the viewer and HTTP MCP.** The `viewer` and `/mcp` on its port require a login token for every HTTP request, including from `127.0.0.1` (since reverse proxies such as frp or cloudflared also look local). Browser sessions use 30-day server-enforced `HttpOnly` HMAC cookies (v3; legacy non-expiring v1/v2 cookies have been removed). Tokens live in `viewer-tokens.json` (0600); `viewer token` shows the owner's, `--new` replaces it, and named read-only tokens (`viewer token add <name> --read-only`) can watch only (no taps, `/mcp`, or auto-unlock). Wrong tokens are rate-limited to 20 per minute globally without blocking valid tokens. In cross-host tasks an agent gets only its task token and cannot pause, resume, or approve itself; locally, process-tree checks (`SO_PEERCRED`, `/proc` on Linux, `libproc` on macOS) block agent self-control too.
- **Human approval gates and viewer agent isolation.** Inside an AI task, the daemon enforces three approval gates at execution time: (1) `--app` restricts the task to specific apps and pauses for human approval outside them; (2) `iphone_uninstall_app` always requires human approval whether or not `--app` is set; and (3) `IPHONE_CONTROL_GUARD_SENSITIVE` (enabled by default; set `0`/`false`/`off` to disable) checks the live accessibility tree before taps, named taps, long presses, touch downs, swipe/drag starts, and tap sequences, pausing when the target matches high-risk payment, deletion, or send/publish buttons (or when the tree cannot be read to verify the target). Built-in viewer runners expose only the phone tools: Claude Code disables its built-in tools, user MCP servers, user/plugin hooks, slash commands/skills, and auto-memory while keeping user login and provider settings; Codex (0.160.0+ required) ignores `~/.codex/config.toml` and disables shell, file, web, browser, account apps, plugins, hooks, skills, and sub-agents.
- **No root.** The daemon runs as your regular user, as a per-user service; the install script refuses to run as root.
- **Auto-unlock is off by default**, with per-device passcodes and per-device disabled records, disabling that device after one wrong attempt.
- **Developer tools are off by default.**
- Exact dependency versions. Each release archive and .deb comes with an Ed25519-signed manifest; the installer and `iphone-control update` check its signature, name, size and sha256 before installing (on Windows `install.ps1` checks the size and sha256 only), and the WebDriverAgent download is sha256-checked too.

## Risks to know about

- **The anisette server (WDA only).** Apple ID logins use a public third-party server by default (`mac-ani.jkcoxson.com`). It never gets your password, but it can see when you log in. To avoid it, run your own [anisette-v3-server](https://github.com/Dadoum/anisette-v3-server) and set `ICTL_ANISETTE_URL`.
- **Use a dedicated Apple ID (WDA only).** Native control on iOS 27 and later needs no Apple ID. A separate account contains the damage if the host is compromised.
- **The agent acts with your hands.** It can send messages, buy things and change settings. Outside a task, the server's instruction to ask first is guidance rather than enforcement. Inside an AI task, the daemon enforces out-of-scope app checks (`--app`), unconditional `iphone_uninstall_app` approval, and `IPHONE_CONTROL_GUARD_SENSITIVE` (enabled by default) for payment, deletion, and send/publish buttons. Because sensitive-button matching is heuristic on accessibility labels, unlabeled icons, non-standard wording, or other sensitive actions (such as changing account/privacy settings) may still miss it, so agents are still instructed to call `iphone_confirm` proactively. Your own standing instruction files (`~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`) may still be read by built-in runners.
- **The developer tools add risk while they are on.** `iphone_web_eval` runs JavaScript in any inspectable page, Safari tabs included: it can read cookies and `localStorage` and send requests as the logged-in user. `iphone_install_app` accepts any path on the machine that runs the daemon, and `iphone_uninstall_app` deletes an app and its data. System logs and crash reports go into the agent's context and can contain private data. The `IPHONE_CONTROL_DEV_TOOLS` switch only decides whether the MCP server offers these tools; it is not a permission boundary. Turn it off when done.

## Disclaimer

This project is not affiliated with, endorsed by, or sponsored by Apple Inc. iPhone, iOS and Xcode are trademarks of Apple Inc. Only use it with devices and accounts you own or are authorized to control; automating third-party apps may violate their terms; Apple may limit free developer accounts. The software is provided "as is", without warranty of any kind.

Found a security problem? [Report it privately](https://github.com/Derrors/iphone-control/security/advisories/new).
