---
description: "在 Windows 11 上安装并运行 iphone-control（实验性），经 USB 连接，走苹果自己的设备服务。"
---

# Windows（实验性）

iphone-control 可以在 Windows 11 上运行，后台服务、升级和命令都和 Linux、macOS 上一样，但实际使用远少于它们。

## 有什么不同

- **Wi-Fi 没有验证过：** 请用线连接。
- **停止 AI 任务时**会结束 agent 和它启动的程序，父进程已经退出的除外。

## 需要什么

- x86_64 的 Windows 11
- 苹果的设备服务：Microsoft Store 里的「[Apple 设备](https://apps.microsoft.com/detail/9np83lwlpz9k)」应用（`winget install --id 9NP83LWLPZ9K --source msstore`）。商店版只在应用打开时连接手机，后台服务启动时会打开它
- 一部 iPhone 或 iPad，一根能**传数据**的线。建议 iOS 27 及以上

## 安装

在 PowerShell 里运行，不要用管理员身份：

```powershell
irm https://github.com/Derrors/iphone-control/releases/latest/download/install.ps1 | iex
```

它下载发行包，按已签名压缩包的 SHA-256 校验，为当前用户装到 `%LOCALAPPDATA%\Programs\iphone-control`，加进 `PATH`，并装好后台服务。新开一个终端就能直接运行 `iphone-control`。

插上手机，解锁并点「信任」。如果装「Apple 设备」之前手机就插着，要重新插一次。`iphone-control status` 会显示手机是否就绪。其余用法和别的系统一样：[接入 AI 客户端](../guide/mcp-clients)，或用 `iphone-control viewer` 打开控制台。

设置从 `%USERPROFILE%\.config\iphone-control\env` 读，数据放在 `%USERPROFILE%\.local\share\iphone-control`。存令牌和密码的文件只有你的用户、SYSTEM 和管理员能打开。

## 后台服务

`iphone-control service install`、`start`、`stop`、`restart`、`status`、`uninstall`，以及 `service viewer` 下的同名命令，用法和别的系统一样。每个服务是任务计划程序里的一个任务，登录时启动，程序出错退出 10 秒后重新启动。日志在 `%USERPROFILE%\.config\iphone-control\service\iphone-control.log`。

如果给以前的版本手工建过任务，先删掉它：

```powershell
Unregister-ScheduledTask -TaskName "iphone-control daemon"
```

## 升级和卸载

`iphone-control update` 校验签名后安装最新版本，新版本起不来就换回旧的。`iphone-control update policy auto-patch` 会自动安装补丁版本。

卸载前先关掉在用 iphone-control 的 AI 客户端，再运行下面的命令。设置和数据会保留。

```powershell
& ([scriptblock]::Create((irm https://github.com/Derrors/iphone-control/releases/latest/download/install.ps1))) -Uninstall
```

换成 `-NoService` 则安装时不装后台服务，`-Prefix <目录>` 装到别的目录。

## 从源码编译

用 [MSYS2](https://www.msys2.org/)，在它的 **UCRT64** 终端里：

```bash
pacman -S --needed git mingw-w64-ucrt-x86_64-rust mingw-w64-ucrt-x86_64-gcc
git clone https://github.com/Derrors/iphone-control && cd iphone-control
cargo build --release --locked -p iphone-control
```

编译出的程序是 `target\release\iphone-control.exe`，拷到任意位置，在那里运行 `iphone-control.exe service install`。自己编译的程序不能用 `iphone-control update` 升级，要拉取源码重新编译。
