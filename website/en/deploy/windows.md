---
description: "Install and run iphone-control on Windows 11 (experimental), through Apple's own device service."
---

# Windows (experimental)

iphone-control runs on Windows 11 with the same background service, updates and commands as on Linux and macOS, but it has had far less use there.

## What is different

- **Only tested with an iPhone on iOS 27**, mostly with a cable and briefly over Wi-Fi. iPads, and iOS 26 and earlier (which need WebDriverAgent), have not been tried.
- **Stopping an AI task** ends the agent and what it started, except programs whose parent has already exited.

## You need

- Windows 11 on x86_64
- Apple's device service: the [Apple Devices](https://apps.microsoft.com/detail/9np83lwlpz9k) app from the Microsoft Store (`winget install --id 9NP83LWLPZ9K --source msstore`). The Store version serves the phone only while the app is open; the background service opens it when it starts
- An iPhone or iPad and a cable that carries **data**. iOS 27 or later is recommended
- **Optional: `ffmpeg`** (`winget install Gyan.FFmpeg`): when the control page encodes or transcodes to H.264 (browsers without HEVC or WDA video), `viewer` probes **NVENC** (NVIDIA) and **QSV** (Intel) hardware encoding first and falls back to software **x264** when neither GPU is available; it also accelerates iOS 27+ visual settling. See [the control page's picture](../guide/cli#viewer-picture)

## Install

In PowerShell, not as administrator:

```powershell
irm https://github.com/Derrors/iphone-control/releases/latest/download/install.ps1 | iex
```

It downloads the release, checks it against the SHA-256 of the signed archive, installs it to `%LOCALAPPDATA%\Programs\iphone-control` for your user, adds that to your `PATH` and sets up the background service. Open a new terminal to run `iphone-control` by name.

Connect the phone, unlock it, and run the setup guide in the new terminal:

```powershell
iphone-control
```

It takes you through pairing (tap **Trust** on the phone), turning on Developer Mode, which restarts the phone, and registering with Claude Code or Codex. On iOS 26 and earlier it also signs in to an Apple ID and installs WebDriverAgent. What to do on the phone at each step is in [Getting Started](../guide/getting-started#first-run).

If the phone was plugged in before Apple Devices was installed, plug it in again. `iphone-control status` says when the phone is ready. The rest works as on the other systems: [connect another AI client](../guide/mcp-clients), or open the control page with `iphone-control viewer`.

Settings are read from `%USERPROFILE%\.config\iphone-control\env`, and data is kept in `%USERPROFILE%\.local\share\iphone-control`. Only your user, SYSTEM and the administrators can open the files with tokens and passcodes.

## The background service

`iphone-control service install`, `start`, `stop`, `restart`, `status` and `uninstall` work as on the other systems, and so do the same commands after `service viewer` (`service status` shows both). Each service is a task in Task Scheduler that starts when you log on and starts the program again 10 seconds after a failure. The logs are `iphone-control.log` and `iphone-control-viewer.log` in `%USERPROFILE%\.config\iphone-control\service`.

If you made a task by hand for an earlier version, remove it first:

```powershell
Unregister-ScheduledTask -TaskName "iphone-control daemon"
```

## Update and uninstall {#update-and-uninstall}

`iphone-control update` installs the latest release after checking its signature, and puts the old one back if the new one doesn't start. `iphone-control update policy auto-patch` does that by itself for the patch releases that allow it. Without the background service, run the install command again instead.

If an update is interrupted, the hourly check puts the old version back. To do it yourself:

```powershell
& "$env:LOCALAPPDATA\Programs\iphone-control\.iphone-control-update\recovery.exe" update recover
```

To uninstall, close the AI clients that use iphone-control and [remove named instances](../guide/instances), then run the following. Your settings and data are kept. If you installed to another folder, add the same `-Prefix`.

```powershell
& ([scriptblock]::Create((irm https://github.com/Derrors/iphone-control/releases/latest/download/install.ps1))) -Uninstall
```

`-NoService` instead installs without the background service, and `-Prefix <folder>` installs to another folder. A folder that other users of the computer can write to is refused, which includes most folders made directly on a second drive.

## Build from source

With [MSYS2](https://www.msys2.org/), in its **UCRT64** terminal:

```bash
pacman -S --needed git mingw-w64-ucrt-x86_64-rust mingw-w64-ucrt-x86_64-gcc
git clone https://github.com/Derrors/iphone-control && cd iphone-control
cargo build --release --locked -p iphone-control
```

The program is `target\release\iphone-control.exe`. Copy it where you like and run `iphone-control.exe service install` there. `iphone-control update` doesn't replace a program you built: pull and build again.
