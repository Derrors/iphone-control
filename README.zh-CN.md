<div align="center">
  <a href="https://github.com/Derrors/iphone-control">
    <img src="docs/images/banner.zh-CN.svg" alt="iphone-control：让 AI agent 通过 USB 或 Wi-Fi 操作真实的 iPhone 与 iPad" width="100%">
  </a>

  <p align="center">
    让 AI agent 通过 USB 或 Wi-Fi，从 Linux 或 macOS 稳定、高效地操作真实的 iPhone 或 iPad：一个 Rust 二进制，不需要 Xcode，不需要付费开发者账号，不越狱；iOS 27 起连 Apple ID 都不用。
  </p>

  <p align="center">
    <a href="https://github.com/Derrors/iphone-control/releases/latest"><img src="https://img.shields.io/github/v/release/Derrors/iphone-control?style=flat" alt="Release"></a>
    <img src="https://img.shields.io/badge/iOS-27%2B%20%E6%8E%A8%E8%8D%90%20%C2%B7%2017%2B%20%E5%8F%AF%E7%94%A8-black?style=flat&logo=apple" alt="iOS：推荐 27+，17+ 可用">
    <a href="LICENSE"><img src="https://img.shields.io/github/license/Derrors/iphone-control?style=flat" alt="License"></a>
    <br>
    <a href="https://glama.ai/mcp/servers/Derrors/iphone-control"><img src="https://glama.ai/mcp/servers/Derrors/iphone-control/badges/score.svg" alt="Derrors/iphone-control MCP server"></a>
    <a href="https://m8ven.ai/mcp/derrors-iphone-control-1pcmse?s=readme"><img src="https://m8ven.ai/badge/mcp/derrors-iphone-control-1pcmse?variant=verified" alt="M8ven 已验证"></a>
    <a href="https://mcpservers.org/servers/derrors/iphone-control"><img src="https://mcpservers.org/badge.svg" alt="已收录于 mcpservers.org"></a>
    <a href="https://mcprush.com/to/iphone-control-mcp?ref=badge"><img src="https://mcprush.com/badge/iphone-control-mcp/score.svg" alt="Iphone Control MCP on mcprush"></a>
    <a href="https://hol.org/registry/plugins/io.github.derrors%2Fiphone-control?utm_source=hol_marketplace&utm_medium=plugins_badge&utm_campaign=plugins&utm_content=io.github.derrors%2Fiphone-control"><img src="https://img.shields.io/endpoint?url=https%3A%2F%2Fhol.org%2Fapi%2Fregistry%2Fbadges%2Fplugin%3Fslug%3Dio.github.derrors%252Fiphone-control%26metric%3Drelease" alt="HOL Guard"></a>
  </p>

  <p align="center">
    <a href="#快速开始"><strong>🚀 快速开始</strong></a>
    &nbsp;·&nbsp;
    <a href="https://derrors.github.io/iphone-control/"><strong>📖 文档</strong></a>
    &nbsp;·&nbsp;
    <a href="https://github.com/Derrors/iphone-control/releases">📦 版本发布</a>
    &nbsp;·&nbsp;
    <a href="https://github.com/Derrors/iphone-control/issues">🐛 问题反馈</a>
    &nbsp;·&nbsp;
    <a href="https://github.com/Derrors/iphone-control/discussions">💬 讨论区</a>
    &nbsp;·&nbsp;
    <a href="README.md">🌐 English</a>
  </p>
</div>

https://github.com/user-attachments/assets/c30c1eff-f016-4837-b8bc-9b90bc41b01a

<p align="center">
  <sub>Claude Code 从 Linux 经 Wi-Fi 无线控制真实 iPhone 15 Pro Max（iOS 27.2.1 原生控制）：先在地图中搜索并在运行中插话改查浅草寺，再在时钟里创建闹钟、运行中将 07:30 改为 08:15（<code>say</code>），并在删除前暂停等待人工确认。空闲等待段已加速；画面为手机端约 60 fps 硬件 HEVC 实时流。</sub>
</p>

## 简介

iphone-control 在 Linux 或 macOS 上用**一个 Rust 二进制**让 AI agent 直接、稳定地操作真实的 iPhone 和 iPad——支持 **USB 和 Wi-Fi 无线连接**，不需要 Xcode，不需要付费 Apple 开发者账号，也不越狱。基于 [idevice](https://github.com/jkcoxson/idevice)、[Impactor](https://github.com/claration/impactor) 和 [WebDriverAgent](https://github.com/appium/WebDriverAgent) 构建，是 [iphone-control-toolkit](https://github.com/Derrors/iphone-control-toolkit) 的继任者，MCP 工具保持兼容。

它分三层，核心是设备控制：

| 层 | 做什么 | 要不要开控制台 |
| --- | --- | --- |
| **设备控制**（核心） | 常驻守护进程经 USB 或 Wi-Fi 独占手机，提供 MCP 工具；拔插、换线、重启后自动恢复；支持多实例同时控制多台设备；AI 任务的暂停、运行中插话、接管和人工确认 | 不要 |
| **接入** | 本机的 AI 客户端经 stdio 接入；别的机器经 HTTP MCP（`/mcp`）、`mcp --url` 接入 | 本机不要，远程要开控制台服务 |
| **控制台**（可选） | 浏览器里看实时画面（iOS 27+ 约 60 fps）、直接操作、下达并实时纠偏 AI 任务 | 就是它 |

设备控制有两条路线，按 iOS 版本自动选：

- **iOS 27 及以上：原生控制（默认）**。读界面用系统的无障碍服务，点按、滑动、按键走 HID，启动 App 走 CoreDevice。手机上什么都不装，不用 Apple ID、不用签名，几秒就绪，控制台画面直接取手机硬件视频（约 60 fps）。
- **iOS 17–26：WebDriverAgent**。用免费 Apple ID 签名后装到手机上，7 天到期前自动重签。支持 USB 与 Wi-Fi（WDA 只监听认证隧道内地址）。这条路线继续维护。

> [!TIP]
> **推荐用 iOS 27 及以上的设备**，或者把手机升级到 iOS 27：不用登录 Apple ID、不用签名，重启后也不用在手机上输「UI 自动化」的密码，更没有签名过期、证书被吊销、WebDriverAgent 卡死这类问题。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="website/public/architecture-zh-dark.svg">
    <img src="website/public/architecture-zh-light.svg" alt="架构：AI 客户端经 stdio 调用 iphone-control mcp，可选的控制台经 HTTPS 服务浏览器和远程 agent，两者都经 Unix socket 交给守护进程。守护进程是核心：经 USB 或 Wi-Fi 操作 iPhone 或 iPad，iOS 27 起用原生控制，iOS 17–26 用 WebDriverAgent，控制台关着也照常运行" width="900">
  </picture>
</p>

## 功能特性

<p align="center">
  <img src="docs/images/features.zh-CN.svg" alt="设备控制（核心）：iOS 27 原生控制、USB 与 Wi-Fi 控制、18 个工具与批处理、多设备与多实例并行、人工把关与运行中纠偏、无人值守与自检告警。接入：本机接入、远程接入。控制台（可选）：60 fps 实时控制台" width="900">
</p>

**设备控制（核心）**

- **单二进制、跨平台免 Xcode**：Rust 编写，支持 Linux（`x86_64` / `arm64`）和 macOS（Apple Silicon / Intel），自带交互式引导、签名自更新（`iphone-control update`）、Homebrew tap 与 `.deb` 包
- **USB 与 Wi-Fi 无线控制**：首次经 USB 运行 `iphone-control wifi on` 授权后，拔掉数据线几秒内自动切到 Wi-Fi 并保持同一 MCP 会话——iOS 27+（原生）与 iOS 17–26（认证隧道内 WDA）均支持；Linux 守护进程自行发现并保活无线设备，不依赖 `usbmuxd`
- **看屏幕、点屏幕**：截图（附带结构化坐标信息，支持局部放大）、点击、滑动、长按、输入文字（支持中文并读回校验防丢字）、硬件按键
- **按界面元素操作**：读元素树、按文字/`kind`/`id` 语义点击（自动避开悬浮栏和键盘，点击前二次校验位置与前台 App）、启动和结束 App、打开链接、等某段文字出现或消失
- **省往返、省 Token**：任何操作都可以等界面稳定后顺带返回操作后的样子（`then: "elements" | "screenshot"`），说明界面变没变、是否还在加载、有没有弹窗挡着；`iphone_batch` 一次执行最多 20 步，`iphone_scroll_collect` 一次滑完并收集长列表
- **多台设备——可切换，也可并行**：单实例随时在多台 USB / Wi-Fi 设备间切换（`select` / `iphone_select_device`），也可以通过命名实例（`instance add`）为每台设备配独立守护进程与端口，让多个 AI agent 同时各控一台真机、互不干扰
- **人工把关与运行中插话**：AI 任务可以随时暂停、接管、停止，还能在不中断任务的情况下**实时发话纠偏**（`task say` 或控制台输入，AI 在下一次工具返回时立即看到）；付款、删除、发消息之前强制人工确认，Agent 不能批准自己的任务
- **无人值守**：拔插、USB/Wi-Fi 换线、手机重启、连接中断后自动恢复，不开控制台也一直提供服务；WebDriverAgent 卡死会被重启，签名到期前自动重签
- **可选的自动解锁与告警**：每输一位锁屏密码都核对，错了只试一次就停用；手机离线、重启后需输密码、重签失败、守护进程异常重启时经 Telegram 或 Bark 推送
- **可选开发者工具与分层诊断**：开启 `IPHONE_CONTROL_DEV_TOOLS=1` 增加 6 个工具（App 日志、崩溃报告、装卸 App、Web Inspector 执行 JS）；`doctor` 从 USB/Wi-Fi 起逐层检查，每项失败都给出修复办法

**接入**

- **本机**：Claude Code、Codex 或任何 MCP 客户端经 stdio 接入；附带官方分层 [Agent Skill](skills/iphone-control/SKILL.md)（可直接作为 Claude Code 插件安装）；`task run` 让任何 agent 平台在任务里运行，你能看到每一步
- **远程**：控制台服务同一端口上有 HTTP MCP（`/mcp`），对局域网开放时走 HTTPS、要登录令牌（可以是只读的）；`mcp --url`、`task --url` 操作另一台机器上的手机

**控制台（可选）**

- **实时画面**：iOS 27 起直接用手机自己的硬件视频（约每秒 60 帧，本机零编码），其他情况用 H.264；有弱网模式
- **直接操作**：鼠标像手指一样点按、拖动；看不到的系统弹窗画在画面上，也能点
- **下达并引导任务**：把任务交给本机的 Claude Code 或 Codex，看着它做，随时插话纠偏（`say`）或直接接管

## 为什么选择 iphone-control？

| 能力 | **iphone-control** | Appium / Xcode WDA | macOS iPhone 镜像类工具 | Xcode 模拟器 / `devicectl` |
| --- | --- | --- | --- | --- |
| **在 Linux 上运行** | 支持（x86_64 与 arm64） | 需要 macOS 编译签名 WDA | 不支持（仅 macOS Sequoia） | 不支持（需 macOS + Xcode） |
| **免 Xcode / 免付费开发者账号** | 支持 | 签名 WDA 需要 Xcode | 支持 | 不支持 |
| **手机端零安装 / 免 Apple ID** | **iOS 27+ 免安装免账号**（iOS 17–26 用自动续签 WDA） | 需安装 WDA | 支持 | 模拟器 / Xcode runner |
| **真机 USB 与 Wi-Fi 控制** | **同时支持**（Linux 守护进程自行发现 Wi-Fi） | 以 USB / 手动配置为主 | 经连续互通 Wi-Fi | USB / 局域网 |
| **多台真机并行控制** | **支持**（按设备建独立命名实例 `instance add`） | 每台单独配 WDA 维护重 | 同一时间仅单窗口镜像 | 多模拟器 / Xcode |
| **实时画面与运行中人工纠偏** | **60 fps 控制台 + `task say` 插话 + 敏感确认** | 无内置控制台与纠偏 | 会占用桌面焦点 | 无 |
| **无人值守自恢复** | 拔插、换线、重启与 WDA 卡死自动恢复 | 需手动重启 | 宿主机锁屏/切换即中断 | 手动 |

更多典型用法见[使用场景与方案对比](https://derrors.github.io/iphone-control/guide/use-cases)（闲置 iPhone + Linux 小主机、多机并行、真机测试与 Web Inspector 调试）。

## 快速开始

需要一部 iPhone 或 iPad（推荐 iOS 27 及以上，iOS 17 起都能用）和能**传数据**的线，以及一台 Mac（macOS 11 及以上，Apple Silicon 或 Intel）或一台 Linux 机器。iOS 26 及以下还要一个免费 Apple ID（建议专门注册一个），用来给 WebDriverAgent 签名。

**1. 安装**——macOS / Linux 一行命令安装，或用包管理器：

```bash
# macOS 或 Linux（签名安装脚本，校验 Ed25519 清单与 SHA-256）
curl -fsSLo iphone-control-install.sh https://github.com/Derrors/iphone-control/releases/latest/download/install.sh && sh iphone-control-install.sh

# 或用 Homebrew（macOS / Linux）
brew install derrors/tap/iphone-control && brew services start iphone-control

# 或 Debian 12+ / Ubuntu 22.04+（从 Releases 下载 .deb，会自动装上 usbmuxd）
sudo apt install ./iphone-control_<版本>_amd64.deb && systemctl --user enable --now iphone-control
```

<details>
<summary>安装细节、国内代理、Linux / Intel Mac 说明与 v0.2.0 迁移</summary>

- **安装器会做什么**：下载适合本机的发行包，用 Python 3 和 OpenSSL 3 校验 Ed25519 清单签名与压缩包 SHA-256，安装 `iphone-control` 到 `~/.local/bin`，并注册开机自启的用户级后台服务（macOS 为 launchd，Linux 为 systemd）。以普通用户运行；使用 fork 时从对应 fork 的签名发行版获取脚本。升级运行 `iphone-control update`，卸载运行 `sh iphone-control-install.sh --uninstall`（数据保留）。国内网络下载 Release 慢的话，先在终端设好 `HTTPS_PROXY` 再运行。
- **Linux**：需要系统的 `usbmuxd`（`sudo apt install usbmuxd`，`.deb` 会自动装上）。
- **Intel Mac**：从 0.2.14 起提供，是在 Apple Silicon 上交叉编译的，只在 Rosetta 下跑过测试，还没在真正的 Intel Mac 上用过。
- **v0.2.0 / 旧脚本迁移**：上游 v0.2.0 时尚无签名安装器，见 [v0.2.0 安装与迁移说明](https://derrors.github.io/iphone-control/guide/getting-started#legacy-script)。

</details>

**2. 接好手机，运行首次设置引导：**

```bash
iphone-control
```

第一次运行时，它在终端里一步步带你完成设置：语言、代理、后台服务、配对、开发者模式（iOS 26 及以下还有 Apple ID、签名并安装 WebDriverAgent），可选的自动解锁和通知，最后注册到 Claude Code 和 Codex。按提示在手机上操作即可。做过的步骤会跳过；设置好以后再运行 `iphone-control` 只显示状态。

**3. 打开 Claude Code 或 Codex，直接吩咐它干活：**

开一个新会话，可以试试这些任务：
- *「打开设置 → 电池，看看过去 24 小时耗电前三的 App 并总结给我，最后回到主屏幕。」*
- *「打开时钟，切到秒表并启动。」*
- *「查看备忘录里最近三条笔记的要点并整理成清单，不要修改或删除任何内容。」*
- *「打开 Safari 访问我的局域网调试页，通过 Web Inspector 检查页面元素并截图反馈。」*（需开启 `IPHONE_CONTROL_DEV_TOOLS=1`）

到这里设备控制就完整可用了，控制台不是必需的。

- **无线控制（可选）**：手机插线时运行 `iphone-control wifi on` 启用授权，之后拔线几秒内即可经 Wi-Fi 继续控制。
- **Claude Code 插件（可选）**：在 Claude Code 里安装附带的官方 Agent Skill，获得界面选择、批处理与排错指引：
  ```text
  /plugin install iphone-control --marketplace Derrors/iphone-control
  ```
- **浏览器控制台（可选）**：运行 `iphone-control viewer` 打开控制台（http://127.0.0.1:8200，用 `iphone-control viewer token` 打印的链接登录），在实时画面上直接操作，或把任务交给本机的 Claude Code / Codex 并随时插话纠偏（`task say`）；局域网和别的机器也能用，见[控制台与远程使用](https://derrors.github.io/iphone-control/guide/remote)。

更多：[分步指南](https://derrors.github.io/iphone-control/guide/getting-started) · [使用场景与对比](https://derrors.github.io/iphone-control/guide/use-cases) · [同时控制多台（多实例）](https://derrors.github.io/iphone-control/guide/instances) · [从源码编译](https://derrors.github.io/iphone-control/deploy/source) · [macOS 指南](https://derrors.github.io/iphone-control/deploy/macos) · [其他 MCP 客户端](https://derrors.github.io/iphone-control/guide/mcp-clients)

## MCP 工具

| 工具 | 作用 |
| --- | --- |
| `iphone_status` | 连接状态、是否锁屏、前台 App、屏幕尺寸 |
| `iphone_screenshot` | 截图（单位为点）；给出 `x/y/width/height` 时放大这块区域 |
| `iphone_list_elements` | 带文字的元素和中心点坐标；可按文字或类型筛选 |
| `iphone_tap` / `iphone_tap_element` | 按坐标或按元素文字、`kind`、`id` 点击 |
| `iphone_swipe` / `iphone_long_press` | 滑动（列表停稳后返回）、长按 |
| `iphone_type_text` | 在当前输入框输入文字；输完读回核对，丢字会补上 |
| `iphone_press_button` | `home`、`volume_up`、`volume_down`、`lock` |
| `iphone_list_apps` / `iphone_launch_app` / `iphone_terminate_app` | 按名字或 Bundle ID 管理 App |
| `iphone_open_url` | 打开链接或 URL Scheme |
| `iphone_wait_for` | 等某段文字出现（或用 `state: "disappeared"` 等它消失），代替反复截图 |
| `iphone_scroll_collect` | 一次调用里滑过一个列表、收集各行文字，或滑到某段文字出现为止 |
| `iphone_batch` | 一次执行最多 20 步，出错就停 |
| `iphone_list_devices` | 列出经 USB 或 Wi-Fi 连接的 iPhone/iPad，标出正在控制哪台 |
| `iphone_select_device` | 改为控制另一台，或改回自动选 |

设 `IPHONE_CONTROL_DEV_TOOLS=1` 增加 6 个[开发者工具](docs/tools.md#developer-tools-opt-in)（英文）：日志、崩溃报告、安装和卸载 App，以及 Web Inspector 的两个工具（列出网页、在网页里执行 JavaScript）。默认关闭，开启前先看[安全说明](SECURITY.md#developer-tools)（英文）。

操作类工具可以带 `then: "elements" | "screenshot"`，顺带返回操作后的界面。截图的像素就是点击坐标，agent 看到哪里就能点哪里。游戏、地图、视频自己绘制界面，没有元素树，只能看截图按坐标操作。完整参数见 [docs/tools.md](docs/tools.md)（英文）。

工具说明和结果、命令行输出、日志默认跟随系统语言（`zh*` 为简体中文，其余为英文）；也可以通过 `IPHONE_CONTROL_LANG=zh` 或 `en` 显式指定（见[配置](https://derrors.github.io/iphone-control/guide/configuration)）。

## 常用命令

| 命令 | 作用 |
| --- | --- |
| （不带命令） | 第一次是设置引导；设置好以后显示状态（后台服务没在运行时先启动它） |
| `setup [--reconfigure]` | 重新走一遍设置引导；`--reconfigure` 只改其中一项（语言、代理、后台服务、Apple ID、手机、自动解锁、通知、注册 MCP） |
| `service install\|uninstall\|start\|stop\|restart\|status` | 后台服务（macOS 是 launchd，Linux 是 systemd 用户服务） |
| `daemon` | 常驻守护进程；由后台服务运行，也可以手动启动 |
| `mcp [--url <控制台>]` | MCP 服务，由 AI 客户端拉起；加 `--url` 时转接到另一台机器的控制台 |
| `status` | 守护进程状态、描述文件还剩多久、最近日志 |
| `doctor` | 逐层诊断，每项失败都给出修复办法 |
| `login` | Apple ID 会话失效时重新登录（只有用 WebDriverAgent 的设备需要） |
| `sign` | 立即签名并安装 WebDriverAgent（同上） |
| `resign [--force]` | 快过期才重签 WebDriverAgent（或立即重签）（同上） |
| `passcode set\|clear` | 开启或关闭一台设备的自动解锁（密码按设备分开存） |
| `unlock-reset` | 自动解锁被停用后恢复 |
| `devices` / `select <UDID\|设备名\|auto>` | 列出 USB 和已授权的 Wi-Fi 设备 / 切换控制哪一台 |
| `wifi [on\|off] [UDID]` | 列出已启用 Wi-Fi 控制的设备，或授权 / 撤销无线控制（首次经 USB 授权） |
| `instance add\|list\|remove` | 管理独立命名实例，让多个 agent 同时各自控制不同设备 |
| `notify-test [事件]` | 发送测试通知 |
| `mcp-config` | 打印注册 MCP 的命令 |
| `wda-bridge [--port]` | 把 WebDriverAgent 桥接到 127.0.0.1 给别的工具用，用完就停（只用于 WebDriverAgent 设备） |
| `viewer [--port] [--lan]` | 控制台页面，地址 127.0.0.1:8200，要登录（`viewer token` 显示令牌和登录链接，可以加只读令牌）：实时画面可直接点击、滑动、输入，设备面板，还能把任务交给本机的 Claude Code 或 Codex 执行。`--lan` 对局域网开放（HTTPS），同一个端口上还有 MCP over HTTP（`/mcp`） |
| `task run [--url <控制台>] -- <命令>` | 给别的 agent 平台用的 AI 任务；`--url` 时手机在另一台机器上。`task list`、`say`、`pause`、`approve` 等查看、实时插话和控制任务 |
| `viewer token [add <名字> [--read-only]\|list\|show <名字>\|remove <名字>]` | 控制台的登录令牌：显示 owner 的令牌，或者加有名字的、只读的令牌 |
| `service viewer install\|uninstall\|start\|stop\|restart` | 把控制台装成单独的后台服务 |
| `update [check\|apply\|policy\|unpin\|recover]` | 不带子命令：检查并安装更新；也可以分步做；`unpin` 解除安装时固定的版本（不会因此打开自动更新），`recover` 把中断的替换做完或退回 |
| `completions <shell>` | 生成 Bash、Zsh 或 Fish 的补全脚本 |

全部命令和参数见[命令行](https://derrors.github.io/iphone-control/guide/cli)。

运行 `iphone-control update` 检查最新稳定版。有新版时，受管服务安装签名更新，Homebrew 安装通过原来的 tap 升级，Debian 软件包通过 apt 升级。版本已是最新时会直接提示。源码安装请按[源码升级说明](https://derrors.github.io/iphone-control/deploy/source#升级)操作。

只想检查版本，可打开 Viewer 的「关于与更新」，或运行 `iphone-control update check --json`。受管服务可用 `iphone-control update policy auto-patch` 开启空闲时自动安装签名补丁，用 `iphone-control update policy notify` 改回只检查。升级前请阅读[更新日志](CHANGELOG.zh-CN.md)。

卸载：`sh iphone-control-install.sh --uninstall`、`brew uninstall iphone-control` 或 `sudo apt remove iphone-control`，数据保留。设置在 `~/.config/iphone-control/env`，由设置引导写好；手改后运行 `iphone-control service restart`，见[配置说明](https://derrors.github.io/iphone-control/guide/configuration)。所有状态都在 `~/.local/share/iphone-control`：Apple ID 会话和签名私钥，开启自动解锁时还有锁屏密码。**要备份，不要提交或分享。**

## 文档

| | |
| --- | --- |
| 入门 | [什么是 iphone-control](https://derrors.github.io/iphone-control/guide/what-is-iphone-control) · [使用场景与对比](https://derrors.github.io/iphone-control/guide/use-cases) · [限制](https://derrors.github.io/iphone-control/guide/what-is-iphone-control#限制) · [快速开始](https://derrors.github.io/iphone-control/guide/getting-started) · [接入 AI 客户端](https://derrors.github.io/iphone-control/guide/mcp-clients) · [工具一览](https://derrors.github.io/iphone-control/guide/tools) |
| 使用 | [配置](https://derrors.github.io/iphone-control/guide/configuration) · [命令行](https://derrors.github.io/iphone-control/guide/cli) · [多台设备](https://derrors.github.io/iphone-control/guide/multi-device) · [同时控制多台（多实例）](https://derrors.github.io/iphone-control/guide/instances) · [通知](https://derrors.github.io/iphone-control/guide/notifications) · [自动解锁](https://derrors.github.io/iphone-control/guide/auto-unlock) · [控制台与远程使用](https://derrors.github.io/iphone-control/guide/remote) |
| 安装 | [安装](https://derrors.github.io/iphone-control/guide/getting-started#install) · [从源码编译](https://derrors.github.io/iphone-control/deploy/source) · [macOS](https://derrors.github.io/iphone-control/deploy/macos) · [数据与备份](https://derrors.github.io/iphone-control/deploy/backup) |
| 问题 | [常见问题](https://derrors.github.io/iphone-control/troubleshoot/faq) · [排错（英文）](docs/troubleshooting.md) · [Issues](https://github.com/Derrors/iphone-control/issues) · [讨论区](https://github.com/Derrors/iphone-control/discussions) |
| 安全 | [安全与隐私](https://derrors.github.io/iphone-control/guide/security) · [SECURITY.md](SECURITY.md)：存了什么、谁能访问、怎么报告漏洞 |
| 开发 | [贡献指南](CONTRIBUTING.md) · [架构](docs/architecture.md) · [关键取舍](docs/decisions.md) · [更新日志](CHANGELOG.zh-CN.md) |
| 许可证 | [THIRD_PARTY.md](THIRD_PARTY.md)：vendor 组件、版本和许可证 |

> [!WARNING]
> 这个工具能完全控制你的手机，agent 可能点到付款、删除、发送这类按钮，请在 MCP 客户端里保持工具调用确认。本项目与 Apple 无关；只在你自己的设备和账号上使用。开启自动解锁前请先读 [SECURITY.md](SECURITY.md)。

## 参与贡献

欢迎通过 [Issues](https://github.com/Derrors/iphone-control/issues) 反馈问题、提交 Pull Request，详见[贡献指南](CONTRIBUTING.md)。

## License

[MIT](LICENSE)，第三方组件见 [THIRD_PARTY.md](THIRD_PARTY.md)。
