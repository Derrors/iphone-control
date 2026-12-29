---
description: "Troubleshoot iphone-control with status and doctor: fix USB/Wi-Fi pairing, Developer Mode, iOS 27 native control, WDA signing, and lock-screen issues."
---

# FAQ

Start with these two commands; they explain most problems:

```bash
iphone-control status    # daemon and device state, recent log
iphone-control doctor    # checks each layer and prints a fix for every failure (--json for scripts)
iphone-control diagnose  # collects a redacted .tar.gz bundle for bug reports (works offline too)
```

## States

Messages follow your system locale (English by default, or Simplified Chinese for `zh*`), or `IPHONE_CONTROL_LANG=en|zh` when set. The table shows the English wording. The daemon re-checks every 10 seconds and moves on by itself once the cause is fixed.

| `status` shows | Meaning | What to do |
|---|---|---|
| Phone not connected | usbmuxd sees no phone | Check the cable and unlock the phone; on Linux, make sure the system usbmuxd is installed (`sudo apt install usbmuxd`). With several devices, a selected device that isn't connected also shows this: check the `Device` line of `status`, or run `select auto`; see [Several devices](../guide/multi-device) |
| Not paired | No pairing record | Run `setup --reconfigure`, pick *Phone*, and tap *Trust* on the phone |
| Developer Mode is off | Developer Mode is off | *Settings → Privacy & Security → Developer Mode*. The toggle only appears after the phone has been seen by a developer tool; running `setup --reconfigure` and picking *Phone* takes care of that |
| The phone is locked, the tunnel can't be opened | Not unlocked since the last reboot | Unlock it once by hand; the state stays until then and the daemon keeps retrying |
| Preparing the phone (mounting the developer disk image, connecting to the accessibility service) | Native control (iOS 27 and later) getting ready | Wait, usually a few seconds to half a minute; keep the phone unlocked |
| Preparing the phone failed, retrying later: … | Native control isn't ready | Read the error after the colon and run `doctor`; see [Native control doesn't get ready](#native-control) |
| WDA not signed and installed yet | WDA not installed | Run `sign` or `setup` |
| Starting WDA | Starting WDA (up to about 2 minutes) | Wait. On iOS 27 and later, taps, swipes and screenshots already work through the HID fallback, querying Lockdown `SpringBoardServices` first for the four-way orientation (falling back to screenshot verification against an orientation from the last 30 seconds only if SpringBoard does not answer), and an unknown screen size returns an error; see [Tools](../guide/tools#when-wda-is-down-the-hid-fallback). On older iOS, wait for WDA |
| WDA is stuck at the “Enable UI Automation” passcode prompt | The phone asks for the passcode for "XCTest" | Enter the passcode on the phone. This happens after a reboot, and sometimes after the daemon is restarted several times in a row. The daemon retries every 5 seconds, each launch waiting about 25 seconds for the prompt, and notifies you once |
| WDA failed to start, retrying later: … | Other failure | Read the error after the colon and run `doctor`. Retries back off up to 5 minutes |
| Ready | Everything works | — |
| This device is controlled by the instance X | Another instance ([Instances](../guide/instances)) holds the device's lease | Have that instance let go of it (`--instance X select` another device, or `instance remove X`) and this one takes over by itself; or select another device for this one |
| With named instances the default instance only controls the device selected for it | Beside named instances the default one doesn't choose a device by itself | `iphone-control select <UDID>` (not another instance's device) |

## The phone isn't detected

- **No usbmuxd on Linux:** the daemon uses the system usbmuxd and doesn't start one itself. `sudo apt install usbmuxd` (the .deb pulls it in). If you ran `sudo systemctl mask usbmuxd` for the Docker deployment, run `sudo systemctl unmask usbmuxd` first.
- **The daemon isn't running:** check with `iphone-control service status` and start it with `iphone-control service start`. Running `iphone-control` also starts the service when it isn't running.
- **Another tool holds the phone:** go-ios, pymobiledevice3 and similar tools conflict.
- **Cable:** some cables only charge. If `lsusb` shows no Apple device (`05ac`), try another cable or port.
- **After re-plugging:** USB hotplug wakes supervision immediately via `usbmuxd Listen`; native control (iOS 27+) and re-attaching a running background WDA usually recover in a few seconds, while a WDA cold start takes 10–60 seconds.
- **Drops about once a minute while charging:** with *Settings → Battery → Charging → 80% Limit* on, the phone keeps starting and stopping charging near 80%, and each switch renegotiates USB-C power, which drops USB for 3–5 seconds. Set the limit to 100% on a phone used for automation.
- **On a Mac:** usbmuxd is part of macOS; if `doctor` can't reach it, run `sudo launchctl kickstart -k system/com.apple.usbmuxd`. See [macOS](../deploy/macos).

## Wi-Fi control issues {#wifi}

- **Device disappears or isn't found after unplugging:** phone and host must be on the same LAN subnet with no AP/client isolation; in a container on Linux, use `--network host`. Linux discovers wireless devices directly in the daemon, while macOS uses system usbmuxd by default (controlled by `ICTL_WIFI_DISCOVERY`, see [Configuration](../guide/configuration)). On macOS, if the device disappears after unplugging, plug it back in over USB, open the iPhone in Finder → *General*, check *Show this iPhone when on Wi-Fi*, and click *Apply*.
- **Received a "Wi-Fi offline" alert (`offline`):** an iPhone or iPad may suspend Wi-Fi listening when asleep (Wi-Fi offline uses the same `offline` notification as USB, with Wi-Fi-specific wording). Wake the screen or plug USB back in and the daemon usually recovers automatically; if it doesn't on a Mac, see the next item.
- **Still unreachable on a Mac after unlocking the phone:** once a phone drops off Wi-Fi, the usbmuxd built into macOS sometimes doesn't list it again for a long time, so the daemon can't find it. Make sure the phone is unlocked and on the same Wi-Fi as the Mac, and wait about 30 seconds. If `doctor` still says *no Wi-Fi endpoint in usbmuxd*, add the line `ICTL_WIFI_DISCOVERY=self` to `~/.config/iphone-control/env` and run `iphone-control service restart`: the daemon then finds the phone itself, no cable needed. To go back, remove the line and restart again.
- **Received a "Wi-Fi connection blocked" alert (`wifi-identity`):** the TLS public key presented over Wi-Fi did not match the device key pinned by `wifi on` (possible MITM, IP reassigned to another device, or device re-paired). Wireless connections are blocked immediately; reconnect over USB, verify the device, re-pair if needed, and run `iphone-control wifi on`.
- **Brief failures when switching between USB and Wi-Fi on iOS 17–26:** WDA restarts on link handoff (~10–60 s) and actions fail meanwhile; WDA listens only inside the authenticated tunnel and is not directly reachable on the LAN.
- **Further diagnostics:** run `iphone-control wifi` to inspect authorized wireless devices, and `iphone-control doctor` for layer-by-layer network discovery, pairing, and link checks.

## Native control doesn't get ready {#native-control}

iOS 27 and later are controlled natively by default, which needs only pairing, Developer Mode, the developer disk image and the accessibility service. When `status` keeps saying *Preparing the phone failed*:

- **The disk image doesn't download:** it comes from GitHub; set a proxy if needed (`iphone-control setup --reconfigure`, pick *Proxy*).
- **The phone is locked:** keep it unlocked while it gets ready.
- **Still stuck:** run `doctor` to see which layer fails and [open an issue](https://github.com/Derrors/iphone-control/issues/new/choose). Meanwhile you can go back to WDA with `ICTL_IOS_BACKEND=wda` in `~/.config/iphone-control/env` and `iphone-control service restart` (needs an Apple ID; see the next section).

## WDA won't start

For devices on WDA only: iOS 26 and earlier, or with `ICTL_IOS_BACKEND=wda`.

- **"Untrusted developer":** after the first install, trust your Apple ID under *Settings → General → VPN & Device Management* (the phone needs internet).
- <a id="cert"></a>**Signing certificate revoked:** `status` says `unexpected response` although the profile is still valid; tapping the WebDriverAgentRunner icon on the device says the app can't be verified.
  - Why: every install (each machine, each data directory) has its own signing key and certificate, and a free Apple ID holds at most two certificates at a time. Signing somewhere new for the first time (another machine, moving from Docker to a native install, a deleted data directory) or with the same Apple ID in a sideloading tool such as AltStore or SideStore creates a certificate; when the team is full an old one is revoked, and apps signed with it won't start on any device.
  - The daemon handles it: when a device refuses to start WDA and its WDA wasn't signed with this machine's certificate, or this machine's certificate is no longer in the Apple ID's team, it re-signs that device automatically (at most once per device every 6 hours) and sends a notification. `doctor` shows both checks.
  - By hand: `iphone-control sign` re-signs the controlled device; the control page also offers "Re-sign and install WDA" when WDA fails to start.
  - Don't sign with the same Apple ID in two places at once: stop old deployments you no longer use, or give them different Apple IDs.
- **Expired signature:** free signatures last 7 days and are renewed automatically. `status` shows the time left; `resign --force` re-signs now.
- **Apple ID session expired:** you get a notification. Run `iphone-control setup --reconfigure` and pick *Apple ID* to sign in again and re-sign WDA.
- **Developer Disk Image fails:** the first line of `status` says `WDA failed to start, retrying later: Developer Disk Image: …`, with details in `logs/daemon.log`; `doctor` has no separate check for it. Downloading needs GitHub; set a proxy (`iphone-control setup --reconfigure`, pick *Proxy*), or point `ICTL_DDI_DIR` at a directory extracted from Xcode; see [Configuration](../guide/configuration#advanced).

## Login

- **Can't type the code:** `login`, `setup` and the first run of `iphone-control` are interactive; run them in a terminal, not from a script or a pipe.
- **Anisette errors:** when the default public anisette server has a transient hiccup or timeout, the daemon backs off and retries automatically (up to 3 attempts), and the daily session check re-checks in 1 hour rather than raising a false "session expired" alert. If it stays unreachable, retry later or run your own and set `ICTL_ANISETTE_URL`.

## AI clients

- **The MCP tools are missing:** run `iphone-control setup --reconfigure` and pick *MCP registration*, or run `iphone-control mcp-config` to print the registration command, then start a new session.
- **"The daemon is busy and this action waited in the queue...":** an action queued for over 30 seconds and was dropped rather than tapping a screen that changed. Take a screenshot and retry.
- **An action reports that the WDA connection dropped:** the request was already sent, so it may have happened. It isn't redone, to avoid tapping or typing twice. Take a screenshot first.
- **Taps do nothing:** a system alert may be covering the screen; the result says so (`a system alert is on screen: "…"`). Dismiss it first.
- **Typed text is incomplete:** `iphone_type_text` reads the field back and fixes it; if it still reports a mismatch, the app rewrites the field while typing — type shorter pieces.
- **Viewer Codex or Claude Code task fails or ignores `~/.codex/config.toml`:** built-in viewer agents run isolated with only the phone MCP tools (no local shell or filesystem tools). Codex requires `>= 0.160.0` and ignores `~/.codex/config.toml` — configure its model/provider with `IPHONE_CONTROL_CODEX_*` environment variables (see [Configuration](../guide/configuration)). Claude Code disables built-in tools, hooks, auto-memory and Chrome integration while keeping your local login and provider config.

## The control page asks for a login, or says the token is wrong

Every HTTP visit needs a login, on this machine too. On the machine with the phone run `iphone-control viewer token` and open the link it prints (or paste the token on the login page). Back at the login page after being logged in: the token was replaced or removed (`viewer token show <name> --new`, `remove`), or an upgrade retired legacy `v1`/`v2` cookies (log in once again to receive a 30-day `v3` cookie). After 20 wrong tokens in a minute, wrong ones are refused for the rest of it (you are asked to try again later); the right token still gets in, so someone trying tokens can't lock you out. A read-only token can watch but not act; the page says "Read-only". See [Viewer and Remote Use](../guide/remote).

## The browser warns about the certificate on the local network

With `--lan` the viewer uses a self-signed certificate made on that machine, so the browser warns the first time. In the warning's certificate details, check that the SHA-256 fingerprint matches what `iphone-control service status` (or the viewer at startup) shows, then go on. A new IP address for the machine makes a new certificate, to check again. To skip the warning, use a certificate of your own with `--tls-cert`/`--tls-key` (mkcert, `tailscale cert`).

## Can't reach the viewer, `/mcp` or `task --url` from another machine

- 401: no login token, or a wrong one. The CLI and `mcp --url` read `IPHONE_CONTROL_VIEWER_TOKEN`; MCP clients send `Authorization: Bearer <token>`; an agent with only its task's token gets 401 once the task ended.
- A certificate error: a self-signed certificate has to be trusted. Give iphone-control commands `--ca cert.pem` (`IPHONE_CONTROL_CA`) and Node-based clients `NODE_EXTRA_CA_CERTS=cert.pem`; the certificate is `~/.local/share/iphone-control/viewer-tls/cert.pem` on the machine with the phone.
- Refused or timing out: the viewer needs `--lan`, and only takes connections from local-network addresses (Tailscale's 100.64/10 included). If this computer uses a proxy, add that machine's address to `NO_PROXY`.
- 403: a read-only token can't act, or `Host` isn't one of that machine's names or addresses (add one with `--lan-host`).

## No picture on the control page after switching devices

The picture area says why: not connected; pairing or Developer Mode still needed (run `iphone-control setup --reconfigure` and pick *Phone*); WDA starting (usually 10–60 seconds); or it needs unlocking. When the new device has no WDA yet and an Apple ID is signed in, click *Sign and install WDA*; it takes about 1–2 minutes, keep the phone unlocked. Without an Apple ID, run `iphone-control setup --reconfigure` and pick *Apple ID*. Switching is refused while an AI task runs, and when `IPHONE_UDID` is set. See [Several devices](../guide/multi-device).

## The control page's picture stutters or uses a lot of traffic

On iOS 27 and later with a browser that decodes HEVC, the line under the picture says "HEVC iPhone" and the picture runs at about 60 frames a second; if your browser can't decode HEVC, use Chrome or Safari on a Mac. Look at the encoding shown under the picture. If it says MJPEG, install ffmpeg and restart `iphone-control viewer`: the picture switches to H.264 at about 1/15 of the traffic. The terminal says which encoder it uses when it starts, and `doctor` checks ffmpeg and access to the GPU. On a very slow link the frame rate drops but the picture doesn't fall further behind; turn on "Low-bandwidth mode" in the control page's Settings for about half the traffic (HEVC and H.264 alike), and for H.264 you can also raise `IPHONE_CONTROL_VIEWER_QP` a little (e.g. `24`). See [the control page's picture](../guide/cli#viewer-picture).

## WDA restarts every few minutes while the control page is open

Version 0.2.2 and earlier did this when the picture came from WDA's screenshots (below iOS 27, or a browser that can't decode HEVC and gets H.264 or MJPEG): WDA scaled down and re-encoded every frame, used more CPU than iOS allows a process (80 % averaged over a minute) and was killed. The daemon logs "WDA unavailable" and starts it again about 10 seconds later, and actions fail meanwhile. Later versions take the picture at full size, so WDA passes on the screenshot the phone encodes in hardware and stays under the limit. On an older version, close the control page when you aren't watching; on iOS 27 and later with a browser that decodes HEVC, the phone's own video never had this problem.

If it still happens on a newer version, look on the phone under Settings → Privacy & Security → Analytics & Improvements → Analytics Data for reports starting with `WebDriverAgentRunner-Runner.cpu_resource_fatal` (with the developer tools on, `iphone_crash_reports` reads them too) and [open an issue](https://github.com/Derrors/iphone-control/issues) with the phone model, iOS version and the encoding shown under the picture.

## "Paired computer" icon stays and the phone won't auto-lock

The HID fallback, taps, swipes and buttons under native control on iOS 27 and later (they go through HID too), and the control page while it shows the phone's own video (iOS 27 and later) open a screen mirroring session; it closes automatically after 120 seconds without use by default (configurable with `IPHONE_CONTROL_HID_IDLE_SECS`; after the page closes). If the icon doesn't go away, restart the daemon (`iphone-control service restart`).

## Received an unexpected daemon restart alert (`daemon`)

The daemon records a running marker in `run-state.json` and clears it on a normal exit, `service restart`, or upgrade. If the process crashes, is killed with `SIGKILL`, or exits via the watchdog after a device call hangs for 10 minutes, the next instance restarted by launchd, systemd, or Windows Task Scheduler records the incident and sends a `daemon` alert (with a 30-minute cooldown to prevent floods in a crash loop). Inspect `iphone-control status`, `~/.local/share/iphone-control/logs/daemon.log`, and the service log (`journalctl --user -u iphone-control` on Linux, `~/Library/Logs/iphone-control/daemon.log` on macOS, `%USERPROFILE%\.config\iphone-control\service\iphone-control.log` on Windows).

## `doctor` warns about removed settings

If `~/.config/iphone-control/env` or the environment still has a non-empty value for a setting removed in an earlier release (such as retired experiment flags or deprecated variables), daemon startup logs and `iphone-control doctor` print a gentle `⚠️` warning without failing or affecting operation. Remove the obsolete line from `~/.config/iphone-control/env` and run `iphone-control service restart` to clear the warning.

## Reporting a problem

[Open an issue](https://github.com/Derrors/iphone-control/issues/new/choose) with the phone model, iOS version, how you installed it (one command / `install.ps1`, Homebrew, `.deb` or source), and either `iphone-control doctor` output or the redacted `.tar.gz` archive produced by `iphone-control diagnose`. `doctor` redacts device IDs and network addresses by default (pass `--raw` locally when full output is needed), and `diagnose` always redacts sensitive data and never includes screenshots, passcodes, Apple ID credentials, tokens, or task payloads; still remove any private data before pasting extra logs by hand.
