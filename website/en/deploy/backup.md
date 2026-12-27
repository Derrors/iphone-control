---
description: "Understand what iphone-control stores in its local data directory and how to back up or migrate Apple ID sessions, signing keys, and config."
---

# Data and Backups

## What's in the data directory

| Path | Contents | If lost |
|---|---|---|
| `account/` | Apple ID session, signing key and certificate (WDA only) | Log in again; a new certificate is created |
| `wda/` | Signed WebDriverAgent (WDA only) | Re-signed automatically |
| `ddi/` | Developer Disk Image cache | Downloaded again |
| `secrets/passcodes/` | Per-device passcodes (only with auto-unlock) | Run `passcode set` again |
| `secrets/unlock-disabled/` | Per-device auto-unlock disabled records | Losing these removes a safeguard: a device that previously failed auto-unlock could retry a wrong passcode |
| `viewer-tokens.json` | The viewer's login tokens (keep them like passwords, out of backups that sync elsewhere) | The viewer makes a new `owner` on its next start; browsers and MCP clients that logged in need the new one |
| `viewer-tls/` | The self-signed certificate and key for the viewer's HTTPS on the local network (secret too) | Made again with a new fingerprint: browsers warn once more, and `--ca` needs the new certificate |
| `mcp-devices.json` | Last-observed device per HTTP MCP token (per instance, so device-switch protection survives viewer restarts and session rebuilds) | Nothing to back up; losing it just asks clients to observe the device again before acting |
| `video-encoder.json` | Cached H.264 encoder probe result for the control page | Nothing to back up; re-probed automatically on startup |
| `tasks/` | The last 50 AI tasks | The page no longer shows earlier tasks; nothing else |
| `hid-open/` | Which phones have the screen media stream open (empty files) | Nothing to back up |
| `run-state.json` | Daemon live-run marker, watchdog exit record, and abnormal-restart alert cooldown state | Nothing to back up |
| `state.json` | Signed WDA details (Team ID, bundle id, profile expiry), selected device, each device's screen size, last signing result, Wi-Fi enrollment and block lists (legacy 0.3.x keys are no longer written; upgraded in one direction on load) | The daemon starts as if WDA isn't signed: run `sign` or `setup` again, `select` again if you had selected a device, and `wifi on` again for wireless devices |
| `wda-adopt/` | Background WDA adoption records (per UDID, shared across instances) | Nothing to back up; the daemon launches WDA fresh when needed |
| `devices/` | Per-device lease lock files (`<UDID>.lock`) shared across named instances | Nothing to back up; recreated on demand |
| `instances/<name>/` | Per-instance data directory for each [named instance](../guide/instances) (its own `state.json`, `mcp-devices.json`, `tasks/`, `logs/`, `wda/`, `ddi/`, etc.) | Loses that instance's selection, Wi-Fi grants, task logs, and WDA/DDI caches; shared account, passcodes, and viewer tokens at the root stay intact |
| `logs/` | Event log `daemon.log` (the legacy `UNLOCK-DISABLED` shadow for 0.3.2 and earlier is no longer written; upgraded once on load and removed) | The logs don't matter; active disabled records live in `secrets/unlock-disabled/` |

Location: `~/.local/share/iphone-control` (mode 0700 on Linux and macOS alike; `%USERPROFILE%\.local\share\iphone-control` with a protected ACL on Windows), whether installed with the one command, Homebrew, the `.deb`, `install.ps1`, or from source. Pairing records aren't in it; the system usbmuxd or Apple Devices service keeps them, in `/var/lib/lockdown` on Linux, `/var/db/lockdown` on macOS (shared with Finder), and `%ProgramData%\Apple\Lockdown` on Windows. Settings are in `~/.config/iphone-control/env` (`%USERPROFILE%\.config\iphone-control\env` on Windows), which holds notification secrets: don't share it either. When using [named instances](../guide/instances), their registrations and per-instance overrides live under `~/.config/iphone-control/instances/`.

::: danger These are secrets
The data directory can log in to your Apple ID developer account, connect to the phone without confirmation, and — with auto-unlock — contains the passcode in plain text. Never commit or share it, and keep backups encrypted.
:::

## Back up

```bash
iphone-control service stop
# If you run named instances, stop their services first (or wait until all tasks finish)
tar czf iphone-control-data.tar.gz -C ~/.local/share iphone-control
tar czf iphone-control-config.tar.gz -C ~/.config iphone-control   # includes env and instances/
sudo tar czf lockdown.tar.gz /var/lib/lockdown                     # pairing records, Linux only
iphone-control service start
```

If the daemon runs in the foreground, stop it with Ctrl-C in its terminal first. On macOS, pairing records belong to the system and don't need a backup; on a new Mac, tap *Trust* on the phone once more.

## Move to a new host

Install on the new host first (see [Getting Started](../guide/getting-started#install)), but don't run `iphone-control` yet. Restore the data directory and config directory (`~/.config/iphone-control`, or just `env` for a single instance; plus `/var/lib/lockdown` on Linux) to the same locations, then run `iphone-control`. No new login is needed, and no new pairing if you restored the pairing records. If you migrated named instances, recreate or start their service units on the new host (e.g. via `instance add --resume` where needed).

## Moving from the Docker deployment

There is no Docker image since 0.2.0. Your data is in `./data` next to the compose file (or wherever `DATA_DIR` pointed), owned by root. After installing the new version, and before running `iphone-control` for the first time:

```bash
docker compose down                                  # in the directory of your old compose.yaml
mkdir -p ~/.local/share
sudo cp -a ./data ~/.local/share/iphone-control
sudo chown -R "$(id -un)": ~/.local/share/iphone-control
```

If `~/.local/share/iphone-control` already exists (for example because you already ran `iphone-control`), run `iphone-control service stop`, rename it to keep it, then copy.

- Move the settings from `.env` to `~/.config/iphone-control/env` (same `KEY=value` format) with mode 0600; see [Configuration](../guide/configuration#settings-file). Or just run `iphone-control` and let the guide ask again.
- The container's pairing records are in `./data/lockdown/`, which the system usbmuxd doesn't read. On the first run the phone asks "Trust This Computer?" once more, and the guide walks you through it.
- `ICTL_MANAGE_USBMUXD` and `ICTL_USBMUXD_BIN` are gone. On Linux, install the system usbmuxd (`sudo apt install usbmuxd`; the .deb pulls it in). If you ran `sudo systemctl mask usbmuxd` for Docker, run `sudo systemctl unmask usbmuxd` first.
