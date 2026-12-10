# `ictl-daemon` Legacy `state.json` Fixtures

These files store real historical `state.json` payloads captured directly from untouched historical encoder code (never hand-written).

## Fixed Synthetic Inputs

- Synthetic device UDIDs:
  - Device A: `00008130-00000000000000AA`
  - Device B: `00008020-00000000000000BB`
- Neutral logical data directory: `/data/ictl` (state file `/data/ictl/state.json`)
- Synthetic Apple signing metadata:
  - `team_id`: `"TEAM0000AA"`
  - `wda_bundle`: `"com.example.WebDriverAgentRunner.xctrunner"`
  - `profile_expires`: `1800000000`
- Fixed timestamps (UTC):
  - `RESIGN_AT`: `1796551200` (`2026-12-06 10:00:00` UTC)
- Synthetic screen sizes:
  - Device A: `430.0 × 932.0`
  - Device B: `768.0 × 1024.0`
- Synthetic background WDA PIDs and tunnel address:
  - `v0.2.4`: Device A PID `1024` (singular `detached_wda`, no binding map)
  - `v0.3.2`: Device A PID `2001`, Device B PID `2002` (loopback USB)
  - `v0.3.8`: Device A PID `3001` (loopback `127.0.0.1`), Device B PID `3002` (Wi-Fi tunnel `fd35:a1::1`)

## Provenance & Reproduction

| Fixture | Historical Schema Highlights | Tag / Commit | Untouched Source & Calls |
|---|---|---|---|
| `legacy_state_v0_1_3.json` | Only `team_id`, `wda_bundle`, `profile_expires`, `screen`, `screen_udid`, `last_resign`, `selected_udid` (no `screens`, no `resign_result`, no `detached_*`) | `v0.1.3` (`6812bee`) | `crates/ictl-daemon/src/core.rs`: construct `Persisted` with `eventlog::format_utc(1796551200)` for `last_resign` (`"2026-12-06 10:00:00 成功"`), then call `Persisted::save` |
| `legacy_state_v0_2_4.json` | Adds `screens`, `resign_result`, and singular `detached_wda` (no `detached_wdas` / `loopback_wdas` / `tunnel_wdas`) | `v0.2.4` (`c0259b2`) | `crates/ictl-daemon/src/core.rs`: construct `Persisted` with `detached_wda` for Device A (PID `1024`), call `record_screen`, `record_resign(1796551200, Some("signing timeout".into()))`, and `Persisted::save` |
| `legacy_state_v0_3_2.json` | Adds per-device `detached_wdas` and `loopback_wdas` alongside `detached_wda` | `v0.3.2` (`e993319`) | `crates/ictl-daemon/src/core/persist.rs`: call `record_screen` (A, B), `record_resign(1796551200, None)`, `record_detached` (A=2001, B=2002), and `Persisted::save` |
| `legacy_state_v0_3_8.json` | Adds `tunnel_wdas`, `wifi_udids`, `wifi_blocked`, and `button_ways` | `v0.3.8` (`044ca91`) | `crates/ictl-daemon/src/core/persist.rs`: call `record_screen` (A, B), `record_resign(1796551200, None)`, `set_wifi` (A, B), `block_wifi_udid` (B), `record_detached` (A=3001 on `127.0.0.1`, B=3002 on `fd35:a1::1`), `record_ways` (A: `home_via_xctest = true`), and `Persisted::save` |

### Reproduction Steps

1. Create detached `git worktree` checkouts at `6812bee` (`v0.1.3`), `c0259b2` (`v0.2.4`), `e993319` (`v0.3.2`), and `044ca91` (`v0.3.8`).
2. In each worktree, add a temporary unit test invoking only the untouched `Persisted` constructor/mutators and `Persisted::save` listed above with the fixed synthetic inputs (all timestamps are deterministic integers; `v0.1.3` and `v0.2.4` use their own locked `Cargo.lock` dependencies).
3. Run `cargo test --locked -p ictl-daemon --lib -- <test_name> --exact` in each worktree to emit the four JSON files.
4. Restore every worktree cleanly (`git checkout -- .`) and diff the emitted files byte-for-byte against `crates/ictl-daemon/testdata/legacy_state_*.json`.
