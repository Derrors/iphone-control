---
description: "在 Windows 11 上从源码编译并运行 iphone-control（实验性），经 USB 连接，走苹果自己的设备服务。"
---

# Windows（实验性）

iphone-control 可以在 Windows 11 上编译和运行。目前没有安装包，实际使用也远少于 Linux 和 macOS。

## 还缺什么

- **没有后台服务：** `iphone-control service install` 会拒绝，改用任务计划程序，见[下文](#登录时启动)。
- **不能自己升级：** `iphone-control update check` 能用，安装不行，要拉取源码重新编译。
- **Wi-Fi 没有验证过：** 请用线连接。
- **停止 AI 任务时**会结束 agent 和它启动的程序，父进程已经退出的除外。

## 需要什么

- x86_64 的 Windows 11
- 苹果的设备服务：Microsoft Store 里的「[Apple 设备](https://apps.microsoft.com/detail/9np83lwlpz9k)」应用。使用 iphone-control 时让它开着：商店版只在应用打开时运行这个服务
- [MSYS2](https://www.msys2.org/)，以及其中 UCRT64 环境的 Rust 和 C 编译器
- 一部 iPhone 或 iPad，一根能**传数据**的线。建议 iOS 27 及以上

## 编译

在 **MSYS2 UCRT64** 终端里：

```bash
pacman -S --needed git mingw-w64-ucrt-x86_64-rust mingw-w64-ucrt-x86_64-gcc
git clone https://github.com/Derrors/iphone-control && cd iphone-control
cargo build --release --locked -p iphone-control
```

编译出的程序是 `target\release\iphone-control.exe`，可以拷到任意位置。

## 运行

插上手机，解锁并点「信任」。如果装「Apple 设备」之前手机就插着，要重新插一次。然后在终端里：

```powershell
iphone-control.exe daemon
```

另开一个终端，`iphone-control.exe status` 会显示手机是否就绪。其余用法和别的系统一样：[接入 AI 客户端](../guide/mcp-clients)，或用 `iphone-control.exe viewer` 打开控制台。

设置从 `%USERPROFILE%\.config\iphone-control\env` 读，数据放在 `%USERPROFILE%\.local\share\iphone-control`。存令牌和密码的文件只有你的用户、SYSTEM 和管理员能打开。

## 登录时启动

```powershell
$exe = "C:\path\to\iphone-control.exe"
Register-ScheduledTask -TaskName "iphone-control daemon" -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME) -Action (New-ScheduledTaskAction -Execute conhost.exe -Argument "--headless `"$exe`" daemon") -Settings (New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0)
```
