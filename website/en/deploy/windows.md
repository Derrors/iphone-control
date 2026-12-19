---
description: "Build and run iphone-control on Windows 11 from source (experimental), over USB through Apple's own device service."
---

# Windows (experimental)

iphone-control can be built and run on Windows 11. There are no packages yet, and it has had far less use than Linux and macOS.

## What is missing

- **No background service:** `iphone-control service install` refuses. Use Task Scheduler instead, see [below](#start-at-logon).
- **No self-update:** `iphone-control update check` works, installing doesn't. Pull and build again.
- **Wi-Fi is untested:** use a cable.
- **Stopping an AI task** ends the agent and what it started, except programs whose parent has already exited.

## You need

- Windows 11 on x86_64
- Apple's device service: the [Apple Devices](https://apps.microsoft.com/detail/9np83lwlpz9k) app from the Microsoft Store. Keep it open while you use iphone-control: the Store version runs the service only with the app
- [MSYS2](https://www.msys2.org/) with its UCRT64 Rust and C compiler
- An iPhone or iPad and a cable that carries **data**. iOS 27 or later is recommended

## Build

In the **MSYS2 UCRT64** terminal:

```bash
pacman -S --needed git mingw-w64-ucrt-x86_64-rust mingw-w64-ucrt-x86_64-gcc
git clone https://github.com/Derrors/iphone-control && cd iphone-control
cargo build --release --locked -p iphone-control
```

The program is `target\release\iphone-control.exe`; copy it where you like.

## Run

Connect the phone, unlock it and tap **Trust**. If the phone was plugged in before Apple Devices was installed, plug it in again. Then, in a terminal:

```powershell
iphone-control.exe daemon
```

In a second one, `iphone-control.exe status` says when the phone is ready. The rest works as on the other systems: [connect an AI client](../guide/mcp-clients), or open the control page with `iphone-control.exe viewer`.

Settings are read from `%USERPROFILE%\.config\iphone-control\env`, and data is kept in `%USERPROFILE%\.local\share\iphone-control`. Only your user, SYSTEM and the administrators can open the files with tokens and passcodes.

## Start at logon

```powershell
$exe = "C:\path\to\iphone-control.exe"
Register-ScheduledTask -TaskName "iphone-control daemon" -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME) -Action (New-ScheduledTaskAction -Execute conhost.exe -Argument "--headless `"$exe`" daemon") -Settings (New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0)
```
