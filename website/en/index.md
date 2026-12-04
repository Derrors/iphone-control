---
layout: home

hero:
  name: iphone-control
  text: Let AI agents use a real iPhone
  tagline: Control real iPhones and iPads over USB or Wi-Fi from Linux or macOS, reliably and fast, and hand them to Claude Code, Codex and other AI agents as MCP tools. One Rust binary — no Xcode, no paid developer account, no jailbreak, and from iOS 27 no Apple ID either.
  image:
    src: /logo.svg
    alt: iphone-control
  actions:
    - theme: brand
      text: What is iphone-control?
      link: /en/guide/what-is-iphone-control
    - theme: alt
      text: Getting Started
      link: /en/guide/getting-started
    - theme: alt
      text: GitHub
      link: https://github.com/Derrors/iphone-control

features:
  - icon: ⚡
    title: Native on iOS 27+, nothing installed
    details: Uses system accessibility, HID and CoreDevice directly on iOS 27+ — nothing installed on the phone, no Apple ID, no signing, ready in seconds. iOS 17–26 stays maintained via auto-resigning WebDriverAgent
  - icon: 📶
    title: USB and Wi-Fi control
    details: Enable Wi-Fi once over USB, then unplug and keep controlling wirelessly on both iOS 27+ and iOS 17–26 (WDA stays inside the authenticated tunnel). On Linux, the daemon discovers and keeps Wi-Fi phones alive without usbmuxd
  - icon: 🤖
    title: MCP tools built for agents
    details: 18 core MCP tools (screenshots, element tree, semantic tap, swipe, typing, batching, scroll-collect, wait-for) plus 6 opt-in developer tools (logs, crashes, app install/uninstall, Web Inspector JS), with post-action settled-screen readback to cut round trips
  - icon: 📱
    title: Multi-device & parallel instances
    details: Switch between connected USB and Wi-Fi devices on the fly, or run isolated named instances with their own daemons and ports so multiple AI agents each drive a device at the same time
  - icon: 🙋
    title: Human control & live steering
    details: Pause, take over, stop, or steer a running AI task mid-flight without stopping it. Paying, deleting or sending waits for your OK, and an agent cannot approve its own task
  - icon: 🔁
    title: Unattended reliability & alerts
    details: A long-running daemon owns the phone and recovers from replugging, reboots and lost connections with the control page closed; includes verified auto-unlock, layer-by-layer diagnostics (doctor) and Bark/Telegram alerts
  - icon: 🖥️
    title: Optional 60fps viewer & remote MCP
    details: Watch native live video in a browser (~60 fps on iOS 27+), act on the screen and hand out tasks; open HTTPS and HTTP MCP (/mcp) to the local network with named and read-only tokens — no ports open by default
  - icon: 📦
    title: One Rust binary, ready fast
    details: Runs on Linux (x86_64 / arm64) and macOS (Apple Silicon / Intel). Install via the signed one-liner, Homebrew or .deb, with guided terminal setup, signed self-updates and an official Agent Skill
---
