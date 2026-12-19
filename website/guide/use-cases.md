---
description: iphone-control 典型使用场景、实战 Prompt 示例，以及与 Appium/WDA、macOS iPhone 镜像、Xcode 模拟器的方案对比。
---

# 使用场景与方案对比

装好 iphone-control 后，除了简单点按，它最常被用在下面四类场景中。所有场景都可以在 Linux 或 macOS 上以单个 Rust 二进制运行，支持 USB 与 Wi-Fi，iOS 27 及以上手机端零安装、免 Apple ID。

## 典型场景

### 1. 给 Claude Code / Codex / Cursor 配一台无线真机

在桌面 AI 编程助手里直接操控手边的真实 iPhone 或 iPad：查那些没有开放 API 的 App、整理手机上的信息、批量调整设置，或者替你走完冗长表单。

- 手机插线时执行一次 `iphone-control wifi on`，之后拔掉数据线即可通过 Wi-Fi 持续连接。
- 在 Claude Code 中安装附带的官方 Agent Skill，显著减少盲目截图与点击失误：
  ```text
  /plugin install iphone-control --marketplace Derrors/iphone-control
  ```
- 开启[浏览器控制台](./remote)观看 ~60 fps 实时画面，AI 走偏时无需打断任务，直接用 `task say` 或在页面里发话纠偏；涉及支付、删除、发送消息等敏感操作时，由人工把关确认。

### 2. 闲置旧 iPhone + Linux 小主机 / NAS 打造远程真机终端

不必专门准备一台 Mac。把闲置的 iPhone 或 iPad 接到家里常开的 Linux 小主机、树莓派或 NAS 上：

- 守护进程以 `systemd` 用户服务后台常驻，手机拔插、USB/Wi-Fi 切换、重启或偶发 `axauditd`/WDA 卡死都能自动恢复。
- 按需开启 `iphone-control viewer --lan` 提供局域网 HTTPS 控制台和远程 HTTP MCP（`/mcp`），支持普通操作令牌和只读令牌（`viewer token add`）。
- 配置 [Bark 或 Telegram 通知](./notifications)，手机离线、重启后等待首次解锁或异常重启时第一时间提醒你。

### 3. 免 Mac 的真机 UI 自动化与 WebView 调试

面向独立开发者和移动测试团队，在 Linux 机器上直接对真实 iOS 设备做 UI 巡检、真机截图验证与内嵌网页调试：

- 通过 `iphone_batch`（单次最多 20 步）、`iphone_wait_for`（等待文本出现或消失）和 `iphone_scroll_collect`（一次收集长列表）把重复路径压缩到极少往返。
- 显式开启 `IPHONE_CONTROL_DEV_TOOLS=1` 后，额外获得 6 个开发者工具：安装/卸载 App、实时抓取系统日志、拉取崩溃报告，以及通过 **Web Inspector** 列出 Safari / `WKWebView` 页面并执行 JavaScript（开启前请先阅读[安全与隐私](./security)）。

### 4. 多台真机并行驱动

单守护进程可在多台 USB/Wi-Fi 设备间按需切换（见[多台设备](./multi-device)）；如果需要让多个 AI agent 同时各自控制一台手机、互不干扰，使用[命名实例](./instances)：

```bash
iphone-control instance add phone2 --device <UDID>
iphone-control --instance phone2 mcp-config
```

每个实例拥有独立的守护进程、socket、控制台端口与任务状态，共享签名凭据和控制台登录体系。

## 可以试试这样让 AI 干活

以下提示词可直接发给接入了 `iphone-control` 的 Claude Code、Codex 或 Cursor：

- **信息整理（只读安全）**：*「打开设置 → 电池，查看过去 24 小时耗电排名前三的 App，把百分比和我的建议整理成摘要，最后回到主屏幕。」*
- **长列表采集**：*「打开备忘录，用 `iphone_scroll_collect` 浏览最近 20 条标题，找出所有包含“发票”或“报销”的条目并列出，不要修改任何内容。」*
- **带运行中纠偏的探索任务**：*「打开地图搜索附近的咖啡馆，列出评分最高的三家。」*（任务跑起来后，如果发现选错筛选条件，直接在控制台或用 `iphone-control task say <id> "改成只看步行 10 分钟内的"` 插话引导）
- **真机 WebView 调试**（开启 `IPHONE_CONTROL_DEV_TOOLS=1`）：*「在 Safari 打开我的局域网测试页，用 Web Inspector 检查控制台报错和页面标题，再截一张图发给我。」*
- **无元素树画面（游戏 / 地图 / 播放器）**：*「先截图看当前地图画面，放大右上角按钮区域确认坐标后再点击切换到卫星视图。」*

## 与其他 iOS 自动化方案对比

| 能力 | **iphone-control** | Appium / Xcode WDA | macOS iPhone 镜像类工具 | Xcode 模拟器 / `devicectl` |
| --- | --- | --- | --- | --- |
| **Linux 宿主机支持** | 支持（x86_64 与 arm64） | 需要 macOS 编译签名 WDA | 不支持（仅 macOS Sequoia） | 不支持（需 macOS + Xcode） |
| **免 Xcode / 付费开发者账号** | 支持 | 签名 WDA 需要 Xcode | 支持 | 不支持 |
| **手机端零安装 / 免 Apple ID** | **iOS 27+ 免安装免账号**（iOS 17–26 用自动续签 WDA） | 需在手机安装 WDA | 支持 | 模拟器 / Xcode runner |
| **真机 USB 与 Wi-Fi** | **同时支持**（Linux 守护进程自行发现 Wi-Fi） | 以 USB / 手动配置为主 | 经连续互通 Wi-Fi | USB / 局域网 |
| **多台真机并行控制** | **支持**（`instance add` 独立实例） | 每台单独维护 WDA 较重 | 同一时间仅单窗口镜像 | 多模拟器 / Xcode |
| **AI Agent 专用优化** | `then` 回传、`batch`、`scroll_collect`、官方 Agent Skill | 通用 WebDriver 协议 | 依赖像素截屏与桌面事件 | 面向构建调试，非通用 App 操控 |
| **实时画面与运行中人工纠偏** | **~60 fps 控制台 + `task say` 插话 + 敏感确认** | 无内置控制台与纠偏 | 占用桌面鼠标焦点 | 无 |
| **无人值守自恢复** | 拔插、换线、重启、WDA/axauditd 卡死自动恢复 | 需人工重启 | 宿主机锁屏或切换窗口即中断 | 手动 |

::: tip 什么时候选其他方案？
- 如果你的目标只是 **Swift / UIKit 源码编译与模拟器单测**，Xcode 自带工具链更合适。
- 如果你必须在 **Windows** 上运行，目前只能[从源码编译，属于实验性支持](../deploy/windows)：没有安装包和后台服务，Wi-Fi 也还没验证。
- 如果只需要触发固定且已提前编排好的 iOS 内部动作，系统的「快捷指令」往往更轻量。
:::

下一步：[快速开始](./getting-started) 或查看[工具一览](./tools)。
