---
description: "在 Windows 11 上安装并运行 iphone-control（实验性），走苹果自己的设备服务。"
---

# Windows（实验性）

iphone-control 可以在 Windows 11 上运行，后台服务、升级和命令都和 Linux、macOS 上一样，但实际使用远少于它们。

## 有什么不同

- **只用 iOS 27 的 iPhone 验证过：** 主要是接线，Wi-Fi 只简单试过；iPad，以及需要 WebDriverAgent 的 iOS 26 及更早版本都没有试过。
- **停止 AI 任务时**会结束 agent 和它启动的程序，父进程已经退出的除外。

## 需要什么

- x86_64 的 Windows 11
- 苹果的设备服务：Microsoft Store 里的「[Apple 设备](https://apps.microsoft.com/detail/9np83lwlpz9k)」应用（`winget install --id 9NP83LWLPZ9K --source msstore`）。商店版只在应用打开时连接手机，后台服务启动时会打开它
- 一部 iPhone 或 iPad，一根能**传数据**的线。建议 iOS 27 及以上
- **可选：`ffmpeg`**（`winget install Gyan.FFmpeg`）：控制台需要 H.264 编码/转码时（浏览器不支持 HEVC 或 WDA 画面）自动优先探测 **NVENC**（NVIDIA）与 **QSV**（Intel）硬件编码，无对应显卡时自动回退 **x264** 软件编码，并用于 iOS 27+ 画面判稳；详见[控制台的画面](../guide/cli#viewer-picture)

## 安装

在 PowerShell 里运行，不要用管理员身份：

```powershell
irm https://github.com/Derrors/iphone-control/releases/latest/download/install.ps1 | iex
```

它下载发行包，按已签名压缩包的 SHA-256 校验，为当前用户装到 `%LOCALAPPDATA%\Programs\iphone-control`，加进 `PATH`，并装好后台服务。新开一个终端就能直接运行 `iphone-control`。

插上手机并解锁，在新开的终端里运行设置引导：

```powershell
iphone-control
```

它会一步步带你完成配对（在手机上点「信任」）、打开开发者模式（手机会重启一次）、注册到 Claude Code 或 Codex；iOS 26 及以下还要登录 Apple ID、安装 WebDriverAgent。每一步手机上要做的事见[快速开始](../guide/getting-started#first-run)。

如果装「Apple 设备」之前手机就插着，要重新插一次。`iphone-control status` 会显示手机是否就绪。其余用法和别的系统一样：[接入其他 AI 客户端](../guide/mcp-clients)，或用 `iphone-control viewer` 打开控制台。

设置从 `%USERPROFILE%\.config\iphone-control\env` 读，数据放在 `%USERPROFILE%\.local\share\iphone-control`。存令牌和密码的文件只有你的用户、SYSTEM 和管理员能打开。

## 后台服务

`iphone-control service install`、`start`、`stop`、`restart`、`status`、`uninstall` 用法和别的系统一样，`service viewer` 下的同名命令也是（两个服务的状态都看 `service status`）。每个服务是任务计划程序里的一个任务，登录时启动，程序出错退出 10 秒后重新启动。日志是 `%USERPROFILE%\.config\iphone-control\service` 里的 `iphone-control.log` 和 `iphone-control-viewer.log`。

如果给以前的版本手工建过任务，先删掉它：

```powershell
Unregister-ScheduledTask -TaskName "iphone-control daemon"
```

## 升级和卸载 {#update-and-uninstall}

`iphone-control update` 校验签名后安装最新版本，新版本起不来就换回旧的。`iphone-control update policy auto-patch` 会自动安装允许自动升级的补丁版本。没装后台服务的，重新运行安装命令来升级。

升级中断了的话，每小时一次的检查会换回旧版本。也可以自己运行：

```powershell
& "$env:LOCALAPPDATA\Programs\iphone-control\.iphone-control-update\recovery.exe" update recover
```

卸载前先关掉在用 iphone-control 的 AI 客户端，[删掉命名实例](../guide/instances)，再运行下面的命令。设置和数据会保留。装到别的目录的，加上同样的 `-Prefix`。

```powershell
& ([scriptblock]::Create((irm https://github.com/Derrors/iphone-control/releases/latest/download/install.ps1))) -Uninstall
```

换成 `-NoService` 则安装时不装后台服务，`-Prefix <目录>` 装到别的目录。这台电脑上其他用户能写入的目录会被拒绝，直接建在第二块盘上的目录多半属于这种。

## 从源码编译

用 [MSYS2](https://www.msys2.org/)，在它的 **UCRT64** 终端里：

```bash
pacman -S --needed git mingw-w64-ucrt-x86_64-rust mingw-w64-ucrt-x86_64-gcc
git clone https://github.com/Derrors/iphone-control && cd iphone-control
cargo build --release --locked -p iphone-control
```

编译出的程序是 `target\release\iphone-control.exe`，拷到任意位置，在那里运行 `iphone-control.exe service install`。自己编译的程序不能用 `iphone-control update` 升级，要拉取源码重新编译。
