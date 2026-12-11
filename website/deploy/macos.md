---
description: "在 macOS（Apple Silicon 与 Intel）上部署和运行 iphone-control 的注意事项、Homebrew 安装与已知差异。"
---

# macOS

iphone-control 也能直接跑在 Mac 上：用 macOS 自带的 usbmuxd，不需要 Xcode，也不需要付费开发者账号。和 Linux 上基本一样，区别见文末的[已知差异](#已知差异)。

::: info 验证情况
已在 Apple Silicon Mac 上验证：2026-12-07 在 macOS（Darwin 27.2.0 / arm64）+ iPhone 18 Pro Max（iOS 27.2.1）上完成 v0.3.8 回归，覆盖 iOS 27 原生控制、WDA 签名与后台拉起、VideoToolbox 硬件 H.264（免 ffmpeg）、USB/Wi-Fi 无线控制与热切回、`libproc` 回环自控拦截、launchd 服务与 `kill -9` 异常重启自感知（更早于 2026-11-03 在 M3 Pro / macOS 26.6.2 + iPhone 15 Pro Max / iOS 27.0.1 验证过开着 Finder 连续操作与 30 分钟隧道长测）。多台设备同时接入时的切换回归，以及真实 Intel Mac（0.2.14 起提供 Apple Silicon 交叉编译包，目前仅在 Rosetta 下跑过测试）尚未实测。验证步骤和结果见 [macOS 真机验证](https://github.com/Derrors/iphone-control/blob/main/docs/dev/macos-verification.md)。
:::

## 需要

- macOS 11 及以上的 Mac，Apple Silicon 或 Intel（Intel 的包从 0.2.14 起提供；更早的版本要从源码编译，需 Xcode 命令行工具和 Rust 1.89 以上）。用脚本安装时，PATH 中需要有 Python 3 和 OpenSSL 3。
- 一部 iPhone 或 iPad，用能**传数据**的线连接。推荐 iOS 27 及以上（原生控制）；iOS 17 起都能用
- iOS 26 及以下还要一个免费 Apple ID（建议专门注册一个）

## 安装

### 一行命令（推荐）

```bash
curl -fsSLo iphone-control-install.sh https://github.com/Derrors/iphone-control/releases/latest/download/install.sh && sh iphone-control-install.sh
```

它会下载最新版本，用 Python 3 和 OpenSSL 3 验证发行清单签名和安装包 SHA-256，装到 `~/.local/bin/iphone-control`，再装一个 launchd 用户服务（`~/Library/LaunchAgents/io.github.derrors.iphone-control.plist`）。守护进程在登录后自动启动，崩溃后自动重启，读取 `~/.config/iphone-control/env`，日志在 `~/Library/Logs/iphone-control/daemon.log`。给脚本传入 `--version vX.Y.Z` 可指定带 macOS 签名清单的发行版，`--prefix 目录` 可装到 `目录/bin`，`--no-service` 可只装程序。

上游 v0.2.0 的安装和迁移步骤见[旧版脚本说明](../guide/getting-started#legacy-script)。

### Homebrew

```bash
brew install derrors/tap/iphone-control
brew services start iphone-control      # 守护进程常驻，登录后自动启动
```

服务同样读取 `~/.config/iphone-control/env`，日志在 `$(brew --prefix)/var/log/iphone-control.log`。设置模板在 `$(brew --prefix)/opt/iphone-control/share/iphone-control/env.example`。

### 从源码编译

需要 Xcode 命令行工具和 Rust 1.89 以上，M3 Pro 上约 2 分半：

```bash
xcode-select --install                                         # 已经装过会提示
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh  # 装好后按提示重开终端
git clone https://github.com/Derrors/iphone-control && cd iphone-control
cargo install --path apps/iphone-control --locked              # 装到 ~/.cargo/bin/iphone-control
iphone-control --version
```

后台服务由下面的设置引导装好。

## 运行

**全程用普通用户运行，不要加 sudo。** macOS 自带的 usbmuxd 一直在运行，守护进程直接用它。以 root 运行时数据目录和控制接口会换成按 Linux 设的系统路径（`/var/lib`、`/run`），一行命令的脚本也会拒绝以 root 运行。

用数据线接上手机，然后：

```bash
iphone-control
```

第一次运行会一步步带你完成设置：语言、代理、后台服务、配对、开发者模式（iOS 26 及以下还有 Apple ID、签名安装 WDA）、自动解锁和通知（可选）、注册到 Claude Code 和 Codex。手机上要做的事见[快速开始](../guide/getting-started#first-run)。如果这部手机已经在 Finder 里信任过这台 Mac，配对这一步会直接显示「已配对」。设置好以后再运行 `iphone-control` 只显示状态。

### 手动做

引导做的事都能单独做：

```bash
iphone-control daemon        # 在一个终端里前台运行守护进程（不装后台服务时）
iphone-control setup         # 另开一个终端，重走引导，做过的步骤跳过
iphone-control mcp-config    # 打印注册 MCP 的命令，复制运行即可
```

`mcp-config` 打印的命令形如 `claude mcp add iphone -s user -e IPHONE_CONTROL_LANG=zh -- /Users/you/.local/bin/iphone-control --socket /Users/you/.local/share/iphone-control/ctl.sock mcp --local`（含当前 `IPHONE_CONTROL_LANG` 与 `--local`，确保只连本机 socket）。Homebrew 装的，程序路径是 `/opt/homebrew/opt/iphone-control/bin/iphone-control`，升级后不变。其他客户端见[接入 AI 客户端](../guide/mcp-clients)。

### 配置

设置在 `~/.config/iphone-control/env`，引导和 `iphone-control setup --reconfigure` 会写好它。手改之后运行 `iphone-control service restart`。变量说明见[配置](../guide/configuration#settings-file)。

### 保持运行

一行命令、Homebrew 或引导装的后台服务，登录后自动启动守护进程，不用再管：

```bash
iphone-control service status     # 服务和守护进程是否在运行
iphone-control service restart    # 重启，比如改了设置之后
```

Mac 睡眠时守护进程会暂停。长时间无人值守时，在一个终端里运行 `caffeinate -i` 并让它一直开着，防止睡眠。

## 让 USB 连接稳定

- **把手机的充电上限改成 100%**：设置 → 电池 → 充电。开着「80% 上限」时，手机在 80% 附近反复开始、停止充电，每次 USB-C 都会重新协商供电，USB 断开 3～5 秒，大约每分钟一次。守护进程能自己重连，但正在执行的操作会失败。
- 长时间运行时 Mac 最好接上电源。
- Finder 可以一直开着、停在手机页面，不会抢连接。

## 日常命令

```bash
iphone-control status    # 状态、描述文件还剩多久、最近日志
iphone-control doctor    # 逐层诊断
```

看 macOS 系统服务的日志时要写全路径 `/usr/bin/log`：zsh 有一个同名的内置命令 `log`，直接写 `log stream` 会报 `too many arguments`。

usbmuxd 本身出问题（`doctor` 报连不上 usbmuxd）时重启它：

```bash
sudo launchctl kickstart -k system/com.apple.usbmuxd
```

## 升级

升级前先看[更新日志](https://github.com/Derrors/iphone-control/blob/main/CHANGELOG.zh-CN.md)里的升级注意事项。

受管脚本安装等 AI 任务做完，再运行 `iphone-control update`：作为后台服务运行的 Viewer 会在升级时自动停下、升级后再启动，空闲的 MCP 客户端也不用关（它只在调用工具时占着）；在终端里手动开着的 `viewer`、`wda-bridge`、`task run` 要先关掉。Homebrew 安装也可使用这条命令，它会通过对应的 tap 升级磁盘上的程序。`brew services` 在运行的话，升级后会重启它。在 MCP 客户端里重连一次（Claude Code 里运行 `/mcp`），就能用上新版的工具。

源码安装请运行以下命令。

```bash
cd iphone-control && git pull
cargo install --path apps/iphone-control --locked
iphone-control service restart
```

## 卸载

签名脚本安装的，运行 `sh iphone-control-install.sh --uninstall`，若安装时指定了前缀，传入相同的前缀。v0.2.0 使用[该版本的卸载脚本](../guide/getting-started#legacy-script)。Homebrew：`brew services stop iphone-control && brew uninstall iphone-control`。从源码编译的：`iphone-control service uninstall && cargo uninstall iphone-control`。

都会保留数据目录和设置。要彻底删除：

```bash
rm -rf ~/.local/share/iphone-control ~/.config/iphone-control   # 会删掉 Apple ID 会话和签好的 WDA
```

用过 WDA 的话，在手机上删除 WebDriverAgent 这个 App，「VPN 与设备管理」里的描述文件会随它一起消失。

## 已知差异

| | Linux | macOS |
|---|---|---|
| 安装 | 一行命令、Homebrew、deb 或从源码编译 | 一行命令、Homebrew 或从源码编译（Apple Silicon 和 Intel 的包） |
| 常驻 | systemd 用户服务 | launchd 用户服务 |
| usbmuxd | 系统包，插上手机时由 udev 拉起 | macOS 自带，一直在运行 |
| Wi-Fi 发现与保活（`ICTL_WIFI_DISCOVERY`） | 默认 `self`（守护进程自行经 Bonjour 发现并保活，无需 usbmuxd 支持网络设备） | 默认 `usbmuxd`（复用系统 usbmuxd 列出的网络设备与保活，避免双保活冲突） |
| 数据目录 | `~/.local/share/iphone-control` | 同左（不是 Mac 习惯的 `~/Library/Application Support`） |
| 控制接口 | `$XDG_RUNTIME_DIR/iphone-control/ctl.sock` | `~/.local/share/iphone-control/ctl.sock` |
| 配对记录 | `/var/lib/lockdown` | `/var/db/lockdown`（和 Finder 共用） |
| 控制台 H.264 画面 | 需安装 `ffmpeg`（优先显卡硬编） | 本程序直调 VideoToolbox，**无需安装 ffmpeg**（仅 HEVC 转码 H.264 需 ffmpeg） |
| 本机 HTTP 防自控 | 通过 `/proc` 识别调用方进程 | 通过 `libproc` 识别调用方进程 |

还没在 Mac 上验证过的：Xcode 的「设备与模拟器」窗口开着时会不会抢连接、手机第一次在这台 Mac 上配对的流程、iPad、接多台设备、真正的 Intel Mac（Intel 的包只在 Rosetta 下测过）。遇到问题欢迎[反馈](https://github.com/Derrors/iphone-control/issues)。
