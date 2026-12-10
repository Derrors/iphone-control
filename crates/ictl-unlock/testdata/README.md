# `ictl-unlock` Legacy `UNLOCK-DISABLED` Fixtures

These files store real historical `logs/UNLOCK-DISABLED` payloads captured directly from untouched historical encoder code (never hand-written).

## Fixed Synthetic Inputs

- Synthetic device UDIDs:
  - Device A: `00008130-00000000000000AA`
  - Device B: `00008020-00000000000000BB`
- Reason string: `"still locked after entering the whole passcode"`
- Neutral logical data paths:
  - Disable records directory: `/data/ictl/secrets/unlock-disabled`
  - Legacy flag / shadow file: `/data/ictl/logs/UNLOCK-DISABLED`
- Note on timestamps: `write_flag` (on `v0.3.2`) and `DisableStore::now()` (on `v0.3.8`) stamp the current `SystemTime` Unix seconds directly into the file (`1796881855` / `1796881872` at capture time). Re-running the encoders produces the exact same header/reason structure with the wall-clock Unix second at generation time.

## Provenance & Reproduction

| Fixture | Format | Tag / Commit | Untouched Source & Call |
|---|---|---|---|
| `unlock_disabled_v0_3_2.txt` | Pre-multi-instance single global flag (`<unix_secs> <reason>\n`, no `ictl-shadow v2` header) | `v0.3.2` (`e993319`) | `crates/ictl-unlock/src/lib.rs`: `write_flag(&UnlockConfig { disabled_flag: "/data/ictl/logs/UNLOCK-DISABLED", .. }, "still locked after entering the whole passcode")` |
| `unlock_disabled_shadow_v2_device.txt` | Scoped `v2` device shadow (`ictl-shadow v2 <UDID>\n<unix_secs> <reason>\n`) | `v0.3.8` (`044ca91`) | `crates/ictl-unlock/src/disable.rs`: `DisableStore::new("/data/ictl/secrets/unlock-disabled", "/data/ictl/logs/UNLOCK-DISABLED").device("00008130-00000000000000AA").disable("still locked after entering the whole passcode")` |
| `unlock_disabled_shadow_v2_legacy.txt` | No-device `v2` shadow written after migrating a `v0.3.2` flag (`ictl-shadow v2\n<unix_secs> an older version's flag, now LEGACY\n`) | `v0.3.8` (`044ca91`) | `crates/ictl-unlock/src/disable.rs`: place `unlock_disabled_v0_3_2.txt` at `/data/ictl/logs/UNLOCK-DISABLED` and call `DisableStore::migrate()` |

### Reproduction Steps

1. Create detached `git worktree` checkouts at `v0.3.2` (`e993319`) and `v0.3.8` (`044ca91`).
2. On `v0.3.2`, invoke `write_flag(&cfg, "still locked after entering the whole passcode")` inside a temporary test in `crates/ictl-unlock/src/lib.rs` via `cargo test --offline --locked -p ictl-unlock` and copy the resulting `UNLOCK-DISABLED` file to `unlock_disabled_v0_3_2.txt`.
3. On `v0.3.8`, inside a temporary test in `crates/ictl-unlock/src/disable.rs` via `cargo test --offline --locked -p ictl-unlock`:
   - Call `store.device("00008130-00000000000000AA").disable("still locked after entering the whole passcode")` and copy `logs/UNLOCK-DISABLED` to `unlock_disabled_shadow_v2_device.txt`.
   - On a fresh temp root, place `unlock_disabled_v0_3_2.txt` at `logs/UNLOCK-DISABLED`, call `store.migrate()` (asserting `Migration::Legacy`), and copy the rewritten `logs/UNLOCK-DISABLED` to `unlock_disabled_shadow_v2_legacy.txt`.
4. Restore both detached worktrees cleanly (`git checkout -- .`) and compare headers and reason lines byte-for-byte (ignoring only the wall-clock Unix seconds prefix).
