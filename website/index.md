---
layout: home

hero:
  name: iphone-control
  text: 让 AI agent 操作真实的 iPhone
  tagline: 在 Linux 或 macOS 上通过 USB 或 Wi-Fi 稳定、高效地控制真实 iPhone 与 iPad，以 MCP 工具交给 Claude Code、Codex 等 AI。单个 Rust 二进制，不需要 Xcode，不需要付费开发者账号，不越狱；iOS 27 起连 Apple ID 都不用。
  image:
    src: /logo.svg
    alt: iphone-control
  actions:
    - theme: brand
      text: 什么是 iphone-control？
      link: /guide/what-is-iphone-control
    - theme: alt
      text: 快速开始
      link: /guide/getting-started
    - theme: alt
      text: GitHub
      link: https://github.com/Derrors/iphone-control

features:
  - icon: ⚡
    title: iOS 27 原生控制，手机免安装
    details: iOS 27 及以上默认走系统无障碍、HID 与 CoreDevice：手机上什么都不装，不用 Apple ID、不用签名，几秒就绪；iOS 17–26 经 WebDriverAgent 自动续签，持续维护
  - icon: 📶
    title: USB 与 Wi-Fi 无线控制
    details: 经 USB 配对启用后即可拔线走 Wi-Fi，iOS 27+ 与 iOS 17–26 均支持（WDA 仅监听认证隧道内地址）；Linux 守护进程自行发现并保活无线设备，不依赖 usbmuxd
  - icon: 🤖
    title: 为 AI agent 设计的 MCP 工具
    details: 18 个核心 MCP 工具（截图、元素树、语义点击、滑动、输入中文、批处理、列表采集、等待）加 6 个可选开发者工具（日志、崩溃、装卸 App、Web Inspector JS），操作后可顺带返回稳定后的界面，少走往返
  - icon: 📱
    title: 多设备切换与多实例并行
    details: 既可随时在多台 USB / Wi-Fi 设备间切换，也可通过命名实例为每台设备配独立守护进程与端口，让多个 AI agent 同时各控一台真机、互不干扰
  - icon: 🙋
    title: 人工把关与运行中插话
    details: AI 任务可随时暂停、接管、停止，还能在不中断任务的情况下实时发话纠偏；付款、删除、发消息前强制人工确认，Agent 无法批准自己的任务
  - icon: 🔁
    title: 无人值守自愈与告警
    details: 常驻守护进程独占手机，拔插、换线、重启、断连后自动恢复，不开控制台也照常服务；支持逐位核对自动解锁、分层自检（doctor）与 Bark / Telegram 告警
  - icon: 🖥️
    title: 可选 60fps 控制台与远程接入
    details: 浏览器里看手机原生实时画面（iOS 27+ 约 60 fps）、直接操控、下达任务；可对局域网开放 HTTPS 与 HTTP MCP（/mcp），支持命名和只读令牌，默认不开端口
  - icon: 📦
    title: 一个 Rust 二进制，开箱即用
    details: 支持 Linux（x86_64 / arm64）与 macOS（Apple Silicon / Intel）。一行签名安装脚本、Homebrew 或 .deb 即装即用，自带交互引导、签名自更新与官方 Agent Skill
---
