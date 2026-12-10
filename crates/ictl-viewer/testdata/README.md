# `ictl-viewer` Auth Legacy Fixtures

`auth_legacy_fixtures.json` stores real historical session cookies and single-token file payloads captured directly from untouched historical encoder code (never hand-computed HMACs).

## Fixed Synthetic Inputs

- `owner` (`operate`): `0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef` (64-hex synthetic token)
- `tv` (`view`): `fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210` (64-hex synthetic token)
- Default scope: `Scope { instance: "default", id: "default", port: 8202 }`
- Named scope: `Scope { instance: "ipad", id: "3f2a", port: 8203 }`
- Fixed `v3` issuance timestamp: `1750000000` (`2025-06-15T17:46:40Z`)
- Neutral logical data path: `/data/ictl`

## Provenance & Reproduction

| Fixture | Format | Tag / Commit | Untouched Source & Call |
|---|---|---|---|
| `v1_default_owner`, `v1_default_tv_secure` | Static `v1` cookie (no expiry) | `v0.3.2` (`e993319`), cross-checked against `8a6ee57` | `apps/iphone-control/src/viewer/auth.rs`: `Auth::load("/data/ictl", 8202)` → `Auth::set_cookie("owner", false)` / `Auth::set_cookie("tv", true)` |
| `v2_default_owner`, `v2_default_tv_secure`, `v2_named_ipad_owner` | Scoped static `v2` cookie (no expiry) | `v0.3.8` (`044ca91`) | `apps/iphone-control/src/viewer/auth.rs`: `Auth::load_for("/data/ictl", scope)` → `Auth::set_cookie(...)` |
| `v3_default_owner`, `v3_default_tv_secure`, `v3_named_ipad_owner` | Timestamped `v3` cookie (`<iat>.<hmac>`, 30-day server expiry) | `main` (`0cfb66f`) | `crates/ictl-viewer/src/auth.rs`: `Auth::load_for("/data/ictl", scope)` → `Auth::set_cookie_at(..., 1750000000)` |
| `legacy_single_token_file` | Pre-multi-token `/data/ictl/viewer-token` (`0600`) | `8a6ee57` | `apps/iphone-control/src/viewer/auth.rs`: `replace("/data/ictl")` / `write_private("/data/ictl/viewer-token", token.as_bytes())` + `load_or_create("/data/ictl")` |

To reproduce any cookie fixture on an untouched checkout of `v0.3.2` (`e993319`) or `v0.3.8` (`044ca91`):

1. Create a detached `git worktree` at `v0.3.2` (or `v0.3.8`).
2. Write `viewer-tokens.json` with the two synthetic entries above (`owner`, `tv`) into a temp directory.
3. Call `Auth::load(dir, 8202)` (on `v0.3.2`) or `Auth::load_for(dir, scope)` (on `v0.3.8`) followed by `set_cookie("owner", false)` / `set_cookie("tv", true)` via `cargo test --offline --locked -p iphone-control`.
4. Compare the emitted `Set-Cookie` header byte-for-byte with `auth_legacy_fixtures.json`.

For `8a6ee57` (the single commit before `831275b` introduced `viewer-tokens.json`), its workspace `Cargo.lock` pins older `aes 0.9.2` not present in the offline cache; `apps/iphone-control/src/viewer/auth.rs` itself depends only on `ring` and `ictl-l10n` and is compiled verbatim via `#[path]` to verify both the `viewer-token` on-disk bytes and byte-identical `v1` cookie output against `v0.3.2`.
