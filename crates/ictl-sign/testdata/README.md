# `ictl-sign` Code-Signing Golden Fixtures

These golden fixtures prove byte-for-byte signing equivalence across `vendor/apple-codesign` pruning (PR-4C / ADR D25). Every file in this directory was emitted directly by the untouched `main` baseline commit `b9a7ae99e29d93533cb8702691fe77e3c71c6422` (`b9a7ae9`).

## Zero Secrets / Zero Real Device Metadata

- **No private key is stored in the repository.** At test runtime, `crates/ictl-sign/tests/codesign_golden.rs` derives a deterministic test-only RSA-2048 key using a SHA-256 counter DRBG (`TestSha256Drbg`):
  - Block function: `block[i] = SHA-256(seed || u64::to_le_bytes(i))` for `i = 0, 1, 2, ...`, streamed sequentially via `rsa::rand_core::TryRng` / `TryCryptoRng` into `rsa::PrivateKey::new(&mut rng, 2048)` (`rsa = 0.10.0`).
  - Seed string (`TEST_KEY_SEED`): `"iphone-control/pr4c-golden-test-key/v1/not-a-secret"` (public non-secret ASCII label).
- **`test_cert.der` contains only a public self-signed X.509 certificate** (`CN = "Apple Development: Test Fixture (TEAM0000AA)"`, `OU = TEAM0000AA`, `O = "Test Organization"`, `C = US`, 10-year validity). Every test run verifies that `test_cert.der`'s `SubjectPublicKeyInfo` matches the deterministically derived RSA-2048 key.
- All identifiers are synthetic: Team ID `TEAM0000AA`, Bundle IDs `com.example.WebDriverAgentRunner.{xctrunner,}` / `com.example.WebDriverAgentLib` / `com.example.standalone-helper`, no real device UDIDs.

## Fixed Synthetic Inputs

- Fixed UTC signing time (`SigningSettings::set_signing_time`): `1796551200` (`2026-12-06T10:00:00Z`).
- Signing flags matching `ictl-sign` production (`crates/ictl-sign/src/lib.rs`): `set_for_notarization(false)`, `set_shallow(true)`, depth-first `ictl_sign::bundle::collect_sorted` order (`Framework` -> `XCTest` without entitlements -> `App` with entitlements).
- Synthetic 64-bit Mach-O inputs built directly in `codesign_golden.rs` (`build_synthetic_macho`):
  - `.app` main executable: `arm64` `MH_EXECUTE` (`__PAGEZERO`, 16 KiB `__TEXT` with `__text`, final `__LINKEDIT`, `LC_BUILD_VERSION` iOS 17.0.0).
  - `.xctest` and `.framework` binaries: `arm64` `MH_DYLIB` (`__TEXT`, final `__LINKEDIT`, `LC_ID_DYLIB`, `LC_BUILD_VERSION` iOS 17.0.0).
  - `x86_64` slice for `UniversalBinaryBuilder` Fat Mach-O test: `x86_64` `MH_EXECUTE` (4 KiB `__TEXT`, final `__LINKEDIT`, `LC_BUILD_VERSION` iOS 17.0.0).
- Entitlements XML applied only to `.app`: `application-identifier`, `get-task-allow = true`, `keychain-access-groups = ["TEAM0000AA.*"]`.

## Committed Files & SHA-256 Inventory (Baseline `b9a7ae9`)

| File / Manifest Key | Size (bytes) | SHA-256 | Provenance / What It Locks |
|---|---:|---|---|
| `test_cert.der` | 871 | `db379bd0d76647a168b322dc256edee033984b4e4e5e37290a0f46e3003bc8e3` | Public self-signed test X.509 cert DER (fixed serial/validity for deterministic CMS) |
| `app_code_directory.bin` | 526 | `bdd4e2a705cec8b12c51ae159dc908dd1c8d0a1370837ba38606ba70cb0ad2e2` | `.app` `CodeSigningSlot::CodeDirectory` raw bytes |
| `app_entitlements.xml` | 424 | `ea88e4fffffc82a7448cf6099fb208e61809b9d907bc4541a1c27ca22e2333a7` | `.app` `CodeSigningSlot::Entitlements` XML raw bytes |
| `app_entitlements.der` | 161 | `9b24a83621315200b3af88a9620d908c66c57ee4e3fe56a38f90131829c1314a` | `.app` `CodeSigningSlot::EntitlementsDer` DER raw bytes (`plist_der` / `rasn`) |
| `app_requirements.bin` | 120 | `ecd41115360127fef43991df27a896b5f69333efcdea2e6b46f41b650422ecc3` | `.app` `CodeSigningSlot::RequirementSet` raw bytes |
| `app_cms.der` | 1836 | `15f101d31c9f90bfa13ff8051ef83c389171bd5c8d60bb5981dbcb1c9bb8950c` | `.app` `CodeSigningSlot::Signature` CMS SignedData raw bytes |
| `app_code_resources.xml` | 4161 | `834526feb0d818a7736314e44a7ebb1d997066f58df08505c0153a1271d96377` | `.app` `_CodeSignature/CodeResources` XML |
| `xctest_code_directory.bin` | 388 | `a9bbfe2448e599760ec3a7a09ff2c4ecaf7a266e730a2989b0abef8411318496` | `.xctest` `CodeDirectory` raw bytes (signed without entitlements) |
| `xctest_code_resources.xml` | 2708 | `0e4db926e7b2f14590df60b373bf91db4ccf5fffc076e2d5ac1c39eb86a782ec` | `.xctest` `_CodeSignature/CodeResources` XML |
| `framework_code_directory.bin` | 385 | `a856f45ed046ebd53f85894556fc434a2a4efeb74f09884b7dbeef61ddc0b0a5` | `.framework` `CodeDirectory` raw bytes |
| `framework_code_resources.xml` | 1798 | `1dc11a41447364ed568bdb2fdd62d29f073662f6b315cab3f6c130a118d54899` | `.framework` `_CodeSignature/CodeResources` XML |
| `golden_manifest.json` | 2003 | `63edcf9893440a549419daa4b016efca3e3eee07cf3cc20d96a5729d9ddf63d9` | Exact lengths + SHA-256 of all 10 slot/resource files plus the 5 full binaries below |
| `app_signed_macho` (manifest) | 22784 | `cf40cc32f6f047084580442140152c7fbe134721e10129d4a0cc3bc417d43e74` | Full signed `.app` Mach-O binary |
| `xctest_signed_macho` (manifest) | 22784 | `529cb91717485dc743a400838d9e73ccd3058fe4ec55d2c2e0210e98919a9d75` | Full signed `.xctest` Mach-O binary |
| `framework_signed_macho` (manifest) | 22784 | `26a08baa588774987ee9306428ada7ba1be2e0f0e372e9983410c2351d81393b` | Full signed `.framework` Mach-O binary |
| `standalone_signed_macho` (manifest) | 22784 | `e58b117b9b3afb85db3916db28f109ccbc5b744063edaf57b0271388b2bcc35b` | Full standalone signed Mach-O binary (`0o644` -> `0o755`) |
| `fat_universal_macho` (manifest) | 53504 | `593628276c005d1970c89223ebb029fcfdb0503af10d1e9694d9f7d0060d7625` | Full `UniversalBinaryBuilder` arm64 + x86_64 Fat Mach-O binary |

## Regeneration Steps (on Untouched Baseline `b9a7ae9`)

1. Check out baseline commit `b9a7ae99e29d93533cb8702691fe77e3c71c6422` (with zero production or `vendor/` changes), keeping `crates/ictl-sign/tests/codesign_golden.rs` and `crates/ictl-sign/testdata/test_cert.der`.
2. Run:
   ```sh
   ICTL_UPDATE_CODESIGN_GOLDEN=1 cargo test --locked -p ictl-sign --test codesign_golden -- --test-threads=1
   ```
   (Reuses committed `test_cert.der` so the certificate serial/validity and CMS signature remain byte-for-byte identical. Delete `test_cert.der` first only if intentionally rotating the public test certificate.)
3. Run normal verification twice without the env var:
   ```sh
   cargo test --locked -p ictl-sign --test codesign_golden
   ```
   The test signs the entire synthetic bundle twice in fresh temp directories, asserts `run1 == run2` (including PKCS#8 vs PKCS#1 import equivalence), and asserts exact byte-for-byte equality against all files and manifest digests above.
