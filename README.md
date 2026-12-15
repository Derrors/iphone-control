<div align="center">
  <a href="https://github.com/Derrors/iphone-control">
    <img src="docs/images/banner.svg" alt="iphone-control: Let AI agents operate real iPhones and iPads over USB or Wi-Fi" width="100%">
  </a>

  <h3>Give your AI agent a real iPhone.</h3>

  <p>
    One Rust binary for Linux and macOS. Controls iPhones and iPads over USB or Wi-Fi.<br>
    No Xcode, no paid developer account, no jailbreak. From iOS 27 on, no Apple ID either.
  </p>

  <p>
    <a href="https://github.com/Derrors/iphone-control/releases/latest"><img src="https://img.shields.io/github/v/release/Derrors/iphone-control?style=flat" alt="Release"></a>
    <img src="https://img.shields.io/badge/iOS-27%2B%20recommended%20%C2%B7%2017%2B%20supported-black?style=flat&logo=apple" alt="iOS: 27+ recommended, 17+ supported">
    <img src="https://img.shields.io/badge/platform-Linux%20%C2%B7%20macOS-blue?style=flat" alt="Platform: Linux and macOS">
    <a href="LICENSE"><img src="https://img.shields.io/github/license/Derrors/iphone-control?style=flat" alt="License"></a>
    <br>
    <a href="https://glama.ai/mcp/servers/Derrors/iphone-control"><img src="https://glama.ai/mcp/servers/Derrors/iphone-control/badges/score.svg" alt="Derrors/iphone-control MCP server"></a>
    <a href="https://mcpservers.org/servers/derrors/iphone-control"><img src="https://mcpservers.org/badge.svg" alt="Listed on mcpservers.org"></a>
    <a href="https://mcprush.com/to/iphone-control-mcp?ref=badge"><img src="https://mcprush.com/badge/iphone-control-mcp/score.svg" alt="Iphone Control MCP on mcprush"></a>
    <a href="https://m8ven.ai/mcp/derrors-iphone-control-1pcmse?s=readme"><img src="https://m8ven.ai/badge/mcp/derrors-iphone-control-1pcmse?variant=verified" alt="M8ven verified"></a>
    <a href="https://serverdex.io/server/io-github-derrors-iphone-control?utm_source=badge"><img src="https://serverdex.io/brand/badge.svg" alt="iphone-control — listed on Serverdex" height="20"></a>
  </p>

  <p>
    <a href="#quick-start"><strong>Quick Start</strong></a> ·
    <a href="https://derrors.github.io/iphone-control/en/"><strong>Documentation</strong></a> ·
    <a href="https://github.com/Derrors/iphone-control/releases">Releases</a> ·
    <a href="https://github.com/Derrors/iphone-control/discussions">Discussions</a> ·
    <a href="README.zh-CN.md">简体中文</a>
  </p>
</div>

https://github.com/user-attachments/assets/c30c1eff-f016-4837-b8bc-9b90bc41b01a

<p align="center"><sub>Claude Code on Linux drives an iPhone 15 Pro Max (iOS 27, native control) over Wi-Fi. It searches Maps, is redirected mid-run with <code>say</code>, edits an alarm, and stops for human approval before deleting it.</sub></p>

## Highlights

<p align="center">
  <img src="docs/images/features.svg" alt="Device control (core): native on iOS 27+, USB &amp; Wi-Fi control, 18 MCP tools &amp; batch, multi-device &amp; parallel, human in control, runs unattended. Access: on this machine, remotely. Control page (optional): 60 fps control page" width="900">
</p>

- **Nothing to install on the phone (iOS 27+).** The phone is controlled natively: its accessibility service reads the screen, HID sends touches and keys, and CoreDevice launches apps. It is ready in seconds. iOS 17–26 uses WebDriverAgent, which is signed with a free Apple ID and re-signed automatically before it expires.
- **USB or Wi-Fi.** Pair wirelessly on iOS 27+ with `remote pair`, or run `wifi on` once over USB and unplug. Your MCP session continues over Wi-Fi.
- **Built for agents.** There are 18 MCP tools. Elements can be tapped by their text, and typed text is read back to check it. Any action can return the settled screen. `iphone_batch` runs up to 20 steps in one call.
- **A person stays in charge.** You can pause, take over or redirect a running task. The agent has to wait for your approval before it pays, deletes or sends anything, and it can't approve its own task.
- **Runs unattended.** It recovers from replugs, reboots, lost connections and USB/Wi-Fi handoffs. It can send Telegram or Bark alerts and run a health check on every layer (`doctor`).
- **Scales out.** Switch between devices, or give each device its own named instance so several agents work at the same time.
- **Optional control page.** Watch the live screen in a browser, at about 60 fps of the phone's own hardware video on iOS 27+. You can tap on it, hand tasks to a local Claude Code or Codex, and serve MCP over HTTPS to other machines.

## How it compares

| | **iphone-control** | Appium / Xcode WDA | iPhone Mirroring tools | Simulator / `devicectl` |
| --- | :---: | :---: | :---: | :---: |
| Runs on Linux | ✅ | ❌ macOS to build WDA | ❌ | ❌ |
| No Xcode or paid account | ✅ | ❌ | ✅ | ❌ |
| Nothing installed on the phone | ✅ iOS 27+ | ❌ | ✅ | — |
| Real device over USB and Wi-Fi | ✅ | USB, mostly | Wi-Fi | `devicectl` only |
| Several devices in parallel | ✅ | ⚠️ heavy setup | ❌ | Simulators only |
| Live view and redirecting the agent mid-run | ✅ | ❌ | ⚠️ takes over the desktop | ❌ |
| Unattended self-recovery | ✅ | ❌ | ❌ | ❌ |

More in [Use cases & comparison](https://derrors.github.io/iphone-control/en/guide/use-cases).

## How it works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="website/public/architecture-dark.svg">
    <img src="website/public/architecture-light.svg" alt="Architecture: AI clients use iphone-control mcp over stdio, and the optional control page serves browsers and remote agents over HTTPS; both talk to the daemon over a Unix socket. The daemon is the core: it drives the iPhone or iPad over USB or Wi-Fi, natively on iOS 27 and later and through WebDriverAgent on iOS 17–26, and keeps running with the control page closed" width="900">
  </picture>
</p>

A background daemon owns the phone. AI clients on the same machine connect over stdio (`iphone-control mcp`). Other machines connect over HTTP MCP through the optional control page, or with `mcp --url`. The daemon keeps running when the control page is closed.

> [!TIP]
> **Use iOS 27 or later if you can.** You skip the Apple ID sign-in and signing, and there is no "Enable UI Automation" passcode after a reboot.

## Quick Start

You need an iPhone or iPad on iOS 17 or later and a cable that carries **data**. You also need a Mac (macOS 11+) or a Linux machine (x86_64 or arm64). On iOS 26 and earlier you also need a free Apple ID; use one made just for this.

**1. Install**

```bash
# macOS or Linux: signed installer (verifies the Ed25519 manifest and SHA-256)
curl -fsSLo iphone-control-install.sh https://github.com/Derrors/iphone-control/releases/latest/download/install.sh && sh iphone-control-install.sh

# Homebrew
brew install derrors/tap/iphone-control && brew services start iphone-control

# Debian 12+ / Ubuntu 22.04+ (.deb from Releases; installs usbmuxd too)
sudo apt install ./iphone-control_<version>_amd64.deb && systemctl --user enable --now iphone-control
```

<details>
<summary>Installer details</summary>

- The installer downloads the build for your machine and verifies it, which needs Python 3 and OpenSSL 3. It installs to `~/.local/bin` and registers a per-user service (launchd on macOS, systemd on Linux). Run it as your regular user.
- Upgrade with `iphone-control update`. Uninstall with `sh iphone-control-install.sh --uninstall`; your data is kept.
- Linux needs the system `usbmuxd` (`sudo apt install usbmuxd`).
- Intel Mac builds are cross-compiled and have been tested under Rosetta only.
- Coming from upstream v0.2.0? See the [legacy instructions](https://derrors.github.io/iphone-control/en/guide/getting-started#legacy-script).

</details>

**2. Run setup**

On iOS 27+ with Developer Mode enabled, join the same LAN and run setup without a cable to choose wireless pairing. Otherwise connect over USB first.

```bash
iphone-control
```

The guide walks you through pairing, Developer Mode, the background service and registering with Claude Code and Codex. On iOS 26 and earlier it also signs WebDriverAgent. Auto-unlock, alerts and Wi-Fi are optional steps. After the first run, the same command shows the status.

**3. Ask your agent**

> *"Open Settings → Battery, tell me the three apps that used the most battery in the last 24 hours, then go back to the Home Screen."*

**Optional extras**

- **Cable-free pairing on iOS 27+ with native control.** With the daemon running, run `iphone-control remote pair --name MyMac`. On the phone open Settings → Privacy & Security → Developer Mode → Other Devices, choose MyMac, confirm, and enter the six digits shown in the terminal. The daemon connects automatically. The LAN must allow mDNS and peer connections.
- **Enable Wi-Fi over USB.** Run `iphone-control wifi on` with the phone plugged in, then unplug.
- **Claude Code plugin:** `/plugin install iphone-control --marketplace Derrors/iphone-control`. It installs the bundled [Agent Skill](skills/iphone-control/SKILL.md).
- **Control page:** run `iphone-control viewer`, open http://127.0.0.1:8200 and log in with the link from `iphone-control viewer token`. See [Viewer and remote use](https://derrors.github.io/iphone-control/en/guide/remote).

## MCP tools

| Group | Tools |
| --- | --- |
| Look | `iphone_status` · `iphone_screenshot` (with region zoom) · `iphone_list_elements` · `iphone_wait_for` |
| Act | `iphone_tap` · `iphone_tap_element` · `iphone_swipe` · `iphone_long_press` · `iphone_type_text` · `iphone_press_button` |
| Apps | `iphone_list_apps` · `iphone_launch_app` · `iphone_terminate_app` · `iphone_open_url` |
| Flow | `iphone_batch` (up to 20 steps) · `iphone_scroll_collect` |
| Devices | `iphone_list_devices` · `iphone_select_device` |

Action tools accept `then: "elements" | "screenshot"` and return the screen once it has settled. Screenshot pixels are the same as tap coordinates. Setting `IPHONE_CONTROL_DEV_TOOLS=1` adds six [developer tools](docs/tools.md#developer-tools-opt-in): logs, crash reports, installing and removing apps, and Web Inspector. Read the [security notes](SECURITY.md#developer-tools) first. Full reference: [docs/tools.md](docs/tools.md).

## Common commands

| Command | Purpose |
| --- | --- |
| `iphone-control` | First-run setup, then status |
| `iphone-control doctor` | Check every layer and suggest a fix for each failure |
| `iphone-control devices` / `select` | List devices and switch between them |
| `iphone-control remote pair` / `remote list` | Pair without USB on iOS 27+ or check discovery |
| `iphone-control remote off <UDID>` / `remote on <UDID>` | Disable or resume RemotePairing for a paired phone |
| `iphone-control remote unpair <UDID>` | Delete the local record, then remove this computer on the phone |
| `iphone-control wifi on` | Allow wireless control (run once over USB) |
| `iphone-control instance add` | Add an isolated instance for one more device |
| `iphone-control viewer` | Start the browser control page and remote MCP |
| `iphone-control task run -- <cmd>` | Run another agent platform as a task you can follow |
| `iphone-control update` | Check for and install a signed update |

All commands are in the [CLI reference](https://derrors.github.io/iphone-control/en/guide/cli). Settings live in `~/.config/iphone-control/env` ([configuration](https://derrors.github.io/iphone-control/en/guide/configuration)). State lives in `~/.local/share/iphone-control`; back it up, and never commit or share it.

## Documentation

[Getting started](https://derrors.github.io/iphone-control/en/guide/getting-started) ·
[AI clients](https://derrors.github.io/iphone-control/en/guide/mcp-clients) ·
[Tools](https://derrors.github.io/iphone-control/en/guide/tools) ·
[Several devices](https://derrors.github.io/iphone-control/en/guide/instances) ·
[Auto-unlock](https://derrors.github.io/iphone-control/en/guide/auto-unlock) ·
[Notifications](https://derrors.github.io/iphone-control/en/guide/notifications) ·
[macOS](https://derrors.github.io/iphone-control/en/deploy/macos) ·
[Build from source](https://derrors.github.io/iphone-control/en/deploy/source) ·
[FAQ](https://derrors.github.io/iphone-control/en/troubleshoot/faq) ·
[Limitations](https://derrors.github.io/iphone-control/en/guide/what-is-iphone-control#limitations)

For developers: [Architecture](docs/architecture.md) · [Decisions](docs/decisions.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md). The architecture and design documents are in Chinese for now.

> [!WARNING]
> iphone-control gives an agent full control of your phone. Keep tool-call confirmation on in your MCP client, and use it only with devices and accounts you own. Read [SECURITY.md](SECURITY.md) before you turn on auto-unlock. This project is not affiliated with Apple.

## Acknowledgements

Built on [idevice](https://github.com/jkcoxson/idevice), [Impactor](https://github.com/claration/impactor) and [WebDriverAgent](https://github.com/appium/WebDriverAgent).

## License

[MIT](LICENSE). Third-party components and their licenses are listed in [THIRD_PARTY.md](THIRD_PARTY.md).
