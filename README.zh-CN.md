<div align="center">
  <a href="https://github.com/Derrors/iphone-control">
    <img src="docs/images/banner.zh-CN.svg" alt="iphone-control：让 AI agent 通过 USB 或 Wi-Fi 操作真实的 iPhone 与 iPad" width="100%">
  </a>

  <h3>给你的 AI agent 一部真 iPhone。</h3>

  <p>
    一个 Rust 二进制，支持 Linux、macOS 与 Windows 11（实验性），经 USB 或 Wi-Fi 控制 iPhone 和 iPad。<br>
    不要 Xcode，不要付费开发者账号，不越狱；iOS 27 起连 Apple ID 都不用。
  </p>

  <p>
    <a href="https://github.com/Derrors/iphone-control/releases/latest"><img src="https://img.shields.io/github/v/release/Derrors/iphone-control?style=flat&labelColor=17150F&color=F04A1E" alt="Release"></a>
    <img src="https://img.shields.io/badge/iOS-27%2B%20%E6%8E%A8%E8%8D%90%20%C2%B7%2017%2B%20%E5%8F%AF%E7%94%A8-2A251B?style=flat&labelColor=17150F&logo=apple&logoColor=FCF7EC" alt="iOS：推荐 27+，17+ 可用">
    <img src="https://img.shields.io/badge/platform-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows%2011%20(%E5%AE%9E%E9%AA%8C%E6%80%A7)-5C564A?style=flat&labelColor=17150F" alt="平台：Linux、macOS 与 Windows 11（实验性）">
    <a href="LICENSE"><img src="https://img.shields.io/github/license/Derrors/iphone-control?style=flat&labelColor=17150F&color=F6C445" alt="License"></a>
    <br>
    <a href="https://glama.ai/mcp/servers/Derrors/iphone-control"><img src="https://glama.ai/mcp/servers/Derrors/iphone-control/badges/score.svg" alt="Derrors/iphone-control MCP server"></a>
    <a href="https://mcpservers.org/servers/derrors/iphone-control"><img src="https://mcpservers.org/badge.svg" alt="Listed on mcpservers.org"></a>
    <a href="https://mcprush.com/to/iphone-control-mcp?ref=badge"><img src="https://mcprush.com/badge/iphone-control-mcp/score.svg" alt="Iphone Control MCP on mcprush"></a>
    <a href="https://m8ven.ai/mcp/derrors-iphone-control-1pcmse?s=readme"><img src="https://m8ven.ai/badge/mcp/derrors-iphone-control-1pcmse?variant=verified" alt="M8ven verified"></a>
    <a href="https://serverdex.io/server/io-github-derrors-iphone-control?utm_source=badge"><img src="https://serverdex.io/brand/badge.svg" alt="iphone-control — listed on Serverdex" height="20"></a>
  </p>

  <p>
    <a href="#快速开始"><strong>快速开始</strong></a> ·
    <a href="https://derrors.github.io/iphone-control/"><strong>文档</strong></a> ·
    <a href="https://github.com/Derrors/iphone-control/releases">版本发布</a> ·
    <a href="https://github.com/Derrors/iphone-control/discussions">讨论区</a> ·
    <a href="README.md">English</a>
  </p>
</div>

https://github.com/user-attachments/assets/c30c1eff-f016-4837-b8bc-9b90bc41b01a

<p align="center"><sub>Linux 上的 Claude Code 经 Wi-Fi 控制 iPhone 15 Pro Max（iOS 27 原生控制）：在地图里搜索，运行中用 <code>say</code> 改了要查的地点，接着改闹钟，删除前停下来等人确认。</sub></p>

## 亮点

<p align="center">
  <img src="docs/images/features.zh-CN.svg" alt="设备控制（核心）：iOS 27 原生控制、USB 与 Wi-Fi 控制、19 个工具与批处理、多设备与多实例并行、人工把关与运行中纠偏、无人值守与自检告警。接入：本机接入、远程接入。控制台（可选）：60 fps 实时控制台" width="900">
</p>

- **手机上什么都不用装（iOS 27+）**：原生控制，读界面用系统的无障碍服务，点按和按键走 HID，启动 App 走 CoreDevice，几秒就绪。iOS 17–26 用 WebDriverAgent，用免费 Apple ID 签名，到期前自动重签。
- **USB 或 Wi-Fi**：插线时运行一次 `wifi on`，拔线后几秒内同一个 MCP 会话就切到 Wi-Fi 继续。
- **为 agent 设计**：19 个 MCP 工具。可以按文字点元素，输入的文字会读回核对，每个操作都能顺带返回稳定后的屏幕，`iphone_batch` 一次最多执行 20 步。
- **人始终说了算**：运行中的任务可以随时暂停、接管或插话改方向。付款、删除、发消息前必须等你确认，agent 也不能批准自己的任务。
- **无人值守**：拔插、重启、断连、USB 和 Wi-Fi 互切后都能自动恢复。可以经 Telegram 或 Bark 告警，`doctor` 逐层体检。
- **横向扩展**：可以在多台设备间切换，也可以给每台设备建一个独立的命名实例，让多个 agent 同时干活。
- **可选的控制台**：在浏览器里看实时画面，iOS 27+ 直接用手机的硬件视频，约 60 fps。可以在画面上点按，把任务交给本机的 Claude Code 或 Codex，也可以经 HTTPS 向别的机器提供 MCP。

## 方案对比

| | **iphone-control** | Appium / Xcode WDA | iPhone 镜像类工具 | 模拟器 / `devicectl` |
| --- | :---: | :---: | :---: | :---: |
| 能在 Linux 上运行 | ✅ | ❌ 编译 WDA 需 macOS | ❌ | ❌ |
| 免 Xcode、免付费账号 | ✅ | ❌ | ✅ | ❌ |
| 手机上不装任何东西 | ✅ iOS 27+ | ❌ | ✅ | — |
| 真机 USB 与 Wi-Fi | ✅ | 以 USB 为主 | Wi-Fi | 仅 `devicectl` |
| 多台并行 | ✅ | ⚠️ 配置繁重 | ❌ | 仅模拟器 |
| 实时画面，运行中给 agent 改方向 | ✅ | ❌ | ⚠️ 占用桌面 | ❌ |
| 无人值守自恢复 | ✅ | ❌ | ❌ | ❌ |

更多见[使用场景与方案对比](https://derrors.github.io/iphone-control/guide/use-cases)。

## 工作原理

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="website/public/architecture-zh-dark.svg">
    <img src="website/public/architecture-zh-light.svg" alt="架构：AI 客户端经 stdio 调用 iphone-control mcp，可选的控制台经 HTTPS 服务浏览器和远程 agent，两者都经 Unix socket 交给守护进程。守护进程是核心：经 USB 或 Wi-Fi 操作 iPhone 或 iPad，iOS 27 起用原生控制，iOS 17–26 用 WebDriverAgent，控制台关着也照常运行" width="900">
  </picture>
</p>

手机由一个常驻的后台守护进程独占。本机的 AI 客户端经 stdio（`iphone-control mcp`）接入；别的机器经可选控制台提供的 HTTP MCP 接入，或者用 `mcp --url`。控制台关着时守护进程照常运行。

> [!TIP]
> **能用 iOS 27 及以上就用。**不用登录 Apple ID、不用签名，重启后也不用在手机上输「UI 自动化」的密码。

## 快速开始

需要一部 iOS 17 及以上的 iPhone 或 iPad，一根能**传数据**的线，以及一台 Mac（macOS 11+）、Linux 机器（x86_64 或 arm64）或 Windows 11 电脑（x86_64，实验性）。iOS 26 及以下还要一个免费 Apple ID，建议专门注册一个。

**1. 安装**

```bash
# macOS 或 Linux：签名安装脚本（校验 Ed25519 清单与 SHA-256）
curl -fsSLo iphone-control-install.sh https://github.com/Derrors/iphone-control/releases/latest/download/install.sh && sh iphone-control-install.sh

# Windows 11，实验性（PowerShell，不要用管理员身份）
irm https://github.com/Derrors/iphone-control/releases/latest/download/install.ps1 | iex

# Homebrew
brew install derrors/tap/iphone-control && brew services start iphone-control

# Debian 12+ / Ubuntu 22.04+（从 Releases 下载 .deb，会一并装上 usbmuxd）
sudo apt install ./iphone-control_<版本>_amd64.deb && systemctl --user enable --now iphone-control
```

<details>
<summary>安装细节</summary>

- 在 macOS 和 Linux 上，安装脚本下载适合本机的发行包并校验，需要 Python 3 和 OpenSSL 3。它装到 `~/.local/bin`，并注册用户级后台服务（macOS 用 launchd，Linux 用 systemd）。请用普通用户运行。
- 升级运行 `iphone-control update`；卸载运行 `sh iphone-control-install.sh --uninstall`，数据会保留。
- 国内网络下载 Release 慢的话，先在终端里设好 `HTTPS_PROXY` 再运行。
- Linux 需要系统的 `usbmuxd`（`sudo apt install usbmuxd`）。
- Windows 11 是实验性支持，需要苹果的「Apple 设备」应用，见 [Windows](https://derrors.github.io/iphone-control/deploy/windows)。
- Intel Mac 的包是交叉编译的，只在 Rosetta 下测过。
- 从上游 v0.2.0 迁移，见[旧版说明](https://derrors.github.io/iphone-control/guide/getting-started#legacy-script)。

</details>

**2. 接好手机，运行设置引导**

```bash
iphone-control
```

引导会带你完成配对、开发者模式、后台服务，并注册到 Claude Code 和 Codex；iOS 26 及以下还会给 WebDriverAgent 签名。自动解锁、通知和 Wi-Fi 是可选步骤。设置好以后，同一条命令显示状态。

**3. 直接吩咐 agent**

> *「打开设置 → 电池，告诉我过去 24 小时耗电最多的三个 App，然后回到主屏幕。」*

**可选**

- **无线控制**：手机插线时运行 `iphone-control wifi on`，然后拔线。
- **Claude Code 插件**：`/plugin install iphone-control --marketplace Derrors/iphone-control`，会装上附带的 [Agent Skill](skills/iphone-control/SKILL.md)。
- **控制台**：运行 `iphone-control viewer`，打开 http://127.0.0.1:8200，用 `iphone-control viewer token` 打印的链接登录。见[控制台与远程使用](https://derrors.github.io/iphone-control/guide/remote)。

## MCP 工具

| 分组 | 工具 |
| --- | --- |
| 看 | `iphone_status` · `iphone_screenshot`（可局部放大） · `iphone_list_elements` · `iphone_wait_for` · `iphone_wait_auth` |
| 操作 | `iphone_tap` · `iphone_tap_element` · `iphone_swipe` · `iphone_long_press` · `iphone_type_text` · `iphone_press_button` |
| App | `iphone_list_apps` · `iphone_launch_app` · `iphone_terminate_app` · `iphone_open_url` |
| 流程 | `iphone_batch`（最多 20 步） · `iphone_scroll_collect` |
| 设备 | `iphone_list_devices` · `iphone_select_device` |

操作类工具支持 `then: "elements" | "screenshot"`，会等界面稳定后返回屏幕。截图的像素就是点击坐标。设置 `IPHONE_CONTROL_DEV_TOOLS=1` 会增加 6 个[开发者工具](docs/tools.md#developer-tools-opt-in)：日志、崩溃报告、安装和卸载 App、Web Inspector。开启前请先看[安全说明](SECURITY.md#developer-tools)。完整参数见 [docs/tools.md](docs/tools.md)。

## 常用命令

| 命令 | 作用 |
| --- | --- |
| `iphone-control` | 首次运行是设置引导，之后显示状态 |
| `iphone-control doctor [--json]` | 逐层体检，每项失败都给出修复办法（`--json` 输出结构化 JSON，默认已脱敏） |
| `iphone-control diagnose` | 一键收集脱敏排障诊断包（`.tar.gz`，守护进程离线时也能采集） |
| `iphone-control devices` / `select` | 列出设备、切换要控制的设备 |
| `iphone-control wifi on` | 允许无线控制（插线时运行一次） |
| `iphone-control instance add` | 为多一台设备加一个独立实例 |
| `iphone-control viewer` | 启动浏览器控制台和远程 MCP |
| `iphone-control task run -- <命令>` | 把别的 agent 平台作为任务运行，每一步都看得到 |
| `iphone-control update` | 检查并安装签名更新 |

全部命令见 [CLI 参考](https://derrors.github.io/iphone-control/guide/cli)。设置在 `~/.config/iphone-control/env`（见[配置](https://derrors.github.io/iphone-control/guide/configuration)）。状态在 `~/.local/share/iphone-control`，请备份，不要提交或分享。

## 文档

[快速上手](https://derrors.github.io/iphone-control/guide/getting-started) ·
[AI 客户端](https://derrors.github.io/iphone-control/guide/mcp-clients) ·
[工具](https://derrors.github.io/iphone-control/guide/tools) ·
[多台设备](https://derrors.github.io/iphone-control/guide/instances) ·
[自动解锁](https://derrors.github.io/iphone-control/guide/auto-unlock) ·
[通知](https://derrors.github.io/iphone-control/guide/notifications) ·
[macOS](https://derrors.github.io/iphone-control/deploy/macos) ·
[Windows](https://derrors.github.io/iphone-control/deploy/windows) ·
[从源码编译](https://derrors.github.io/iphone-control/deploy/source) ·
[常见问题](https://derrors.github.io/iphone-control/troubleshoot/faq) ·
[局限](https://derrors.github.io/iphone-control/guide/what-is-iphone-control#limitations)

开发者：[架构](docs/architecture.md) · [设计决策](docs/decisions.md) · [更新日志](CHANGELOG.zh-CN.md) · [参与贡献](CONTRIBUTING.md)

> [!WARNING]
> iphone-control 让 agent 完全控制你的手机。请在 MCP 客户端里保持工具调用确认，只用于你自己的设备和账号。开启自动解锁前请先读 [SECURITY.md](SECURITY.md)。本项目与 Apple 无关。

## 致谢

基于 [idevice](https://github.com/jkcoxson/idevice)、[Impactor](https://github.com/claration/impactor) 和 [WebDriverAgent](https://github.com/appium/WebDriverAgent) 构建。

## 许可证

[MIT](LICENSE)。第三方组件及其许可见 [THIRD_PARTY.md](THIRD_PARTY.md)。
