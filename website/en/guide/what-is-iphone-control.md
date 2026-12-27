---
description: What is iphone-control? A single Rust binary MCP server for controlling real iPhones and iPads over USB or Wi-Fi from Linux, macOS, or Windows 11 (experimental) — native on iOS 27+, auto-resigning WDA on iOS 17–26.
---

# What is iphone-control?

iphone-control lets an AI agent such as Claude or Codex operate a real iPhone or iPad over USB or Wi-Fi from a Linux machine, a Mac, or Windows 11 (experimental): look at the screen, tap buttons, type, open apps — like a person holding the phone.

It works as a set of [MCP](https://modelcontextprotocol.io) (Model Context Protocol) tools, so any MCP client — Claude Code, Codex, Claude Desktop, Cursor and others — can use it directly.

The core is device control: a long-running daemon owns the phone and keeps serving with the browser's control page closed. The control page and remote access are optional; see [Viewer and Remote Use](./remote).

## What you can do with it

- Let an agent get things done on the phone: look things up, fill in forms, change settings, play games.
- Test your own app or website on a real device; a Linux box will do, no Mac needed.
- Turn a spare iPhone into a device you can script over USB or Wi-Fi — or drive several devices in parallel with named instances.
- Watch ~60 fps live video and act on the phone from a control page in the browser, or hand tasks to a local Claude Code or Codex and pause, steer mid-run, take over or confirm each step; from the local network and other machines too, see [Viewer and Remote Use](./remote) and [Use Cases & Comparison](./use-cases).

## How it works

![Architecture: AI clients use iphone-control mcp over stdio, and the optional control page serves browsers and remote agents over HTTPS; both talk to the daemon over a Unix socket. The daemon is the core: it drives the iPhone or iPad over USB or Wi-Fi, natively on iOS 27 and later and through WebDriverAgent on iOS 17–26, and keeps running with the control page closed](/architecture-light.svg){.light-only}
![Architecture: AI clients use iphone-control mcp over stdio, and the optional control page serves browsers and remote agents over HTTPS; both talk to the daemon over a Unix socket. The daemon is the core: it drives the iPhone or iPad over USB or Wi-Fi, natively on iOS 27 and later and through WebDriverAgent on iOS 17–26, and keeps running with the control page closed](/architecture-dark.svg){.dark-only}

- A **daemon** runs all the time and owns the phone: it pairs, mounts the Developer Disk Image, opens a tunnel, and picks the right control route by iOS version; USB plug and unplug events wake it immediately via `usbmuxd`, and once Wi-Fi control is authorized it discovers and keeps wireless devices alive on Linux too.
- The **MCP server** is started by the AI client on demand as a thin client that forwards tool calls to the daemon.

### Comparing the two control routes

| | iOS 27 and later: Native control (default, recommended) | iOS 17–26: WebDriverAgent |
|---|---|---|
| Installed on phone | **Nothing** — uses system accessibility, HID and CoreDevice directly | Signed [WebDriverAgent](https://github.com/appium/WebDriverAgent) installed on the phone |
| Apple ID & signing | **None** | Free Apple ID; auto re-signed before the 7-day profile expires |
| After a phone reboot | Unlock once by hand (BFU) | BFU unlock + one passcode prompt for UI Automation |
| Time to ready | A few seconds to ~30 s | 10–60 s on cold start; seconds when re-attaching background WDA |
| Control page video | Phone's hardware HEVC (~60 fps, zero host encoding) | WDA MJPEG → host H.264 (no ffmpeg needed on macOS) |
| Switching routes | Set `ICTL_IOS_BACKEND=wda` to fall back to WDA (with HID fallback while WDA restarts) | Always uses WDA, actively maintained |

## Compatibility

| | |
|---|---|
| Host | Linux, x86_64 or arm64: one-command install, Homebrew or a .deb (Debian 12+, Ubuntu 22.04+), with the system usbmuxd; or build from source with Rust 1.89+<br>macOS 11+, Apple Silicon or Intel (Intel packages from 0.2.14): one-command install or Homebrew, or build from source, see [macOS](../deploy/macos)<br>Windows 11, x86_64: experimental, one-command install or build from source, see [Windows](../deploy/windows) |
| Phone | iPhone or iPad, iOS 17 or later. **iOS 27 or later recommended** (native control); iOS 17–26 through WebDriverAgent |
| Verified on | iPhone 18 Pro Max, iOS 27.2.1, native control / WDA / Wi-Fi (macOS Darwin 27.2.0 / Apple Silicon, 2026-12)<br>iPhone 15 Pro Max, iOS 27.2.1, native control (Linux)<br>iPhone 15 Pro Max, iOS 27.0.1, WDA (Linux, macOS)<br>iPhone 12 mini, iOS 26.4.1 (Linux)<br>iPad mini 5, iOS 26.6.1 / 26.7.3 (Linux) |
| Account | None on iOS 27 and later (native control); on iOS 26 and earlier a free Apple ID, a dedicated one recommended |

Other models and iOS versions should work but are untested — [reports](https://github.com/Derrors/iphone-control/issues) are welcome.

::: tip Output language
The CLI, `doctor` output and MCP tool results follow your system locale (`zh*` for Simplified Chinese, otherwise English); set `IPHONE_CONTROL_LANG=en` or `zh` to override, see [Configuration](./configuration).
:::

## Limitations

**Things you do on the phone**

- It does not bypass any iOS security: trusting the computer and enabling Developer Mode each need you on the phone once; with WDA, so do trusting the developer certificate and enabling UI automation.
- After the phone reboots, the first unlock (BFU) always needs a person; iOS requires this. With WDA, the passcode is also entered once more to allow UI automation.

**Usage**

- One daemon controls one iPhone or iPad at a time (see [Several devices](./multi-device)); to drive several devices concurrently, create a [named instance](./instances) for each device. Don't run two copies of iphone-control, or other usbmuxd-based tools, against the same device.
- Games, maps and video have no element tree; agents work from screenshots and coordinates there.
- Native control (iOS 27 and later): rows off the screen aren't listed, so a long list has to be scrolled to them first; text is pasted (or typed as keys with `IPHONE_CONTROL_TYPE_KEYS`), and the daemon taps *Allow Paste* itself and puts the pasteboard back afterwards.
- On iOS 26 and earlier everything goes through WebDriverAgent, with no HID fallback, and actions fail while it restarts.
- With WDA: free Apple ID profiles last 7 days. Re-signing is automatic, but an expired Apple ID session needs `login`.
- With WDA, Apple ID logins use a public third-party anisette server by default; set `ICTL_ANISETTE_URL` to use your own, see [Configuration](./configuration).

**macOS**

- Intel Mac packages come with 0.2.14 and later; they are cross-compiled on Apple Silicon and were only tested under Rosetta, not yet on a real Intel Mac.
- The prebuilt binary isn't notarized; a copy downloaded with a browser needs its quarantine flag removed first.
- Set the phone's charging limit to 100%: with the 80% limit, USB drops about once a minute.

Other differences from Linux: [macOS known differences](../deploy/macos#known-differences).

Next: [Getting Started](./getting-started).
