"""Checks that Cargo.lock does not re-introduce pruned vulnerable dependencies.

    python3 tests/check_cargo_lock.py

Guards ADR D25 (vendor/apple-codesign feature trimming): ensures transitive crates pruned
by `apple-codesign` `default-features = false` (notably `spake2` / `curve25519-dalek` for
RUSTSEC-2026-0620 and `p256` / `elliptic-curve` / `crypto-bigint < 0.7` for RUSTSEC-2026-0387)
cannot silently flow back into the workspace lockfile at vulnerable versions. No dependencies beyond the standard library.
"""

import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LOCK = os.path.join(ROOT, "Cargo.lock")

FORBIDDEN_CRATES = (
    "spake2",
    "p256",
    "elliptic-curve",
    "apple-xar",
    "apple-flat-package",
    "serde_yaml",
    "unsafe-libyaml",
    "p12",
    "dialoguer",
    "figment",
    "xml-rs",
    "bzip2-sys",
    "lzma-sys",
)


def parse_packages(path: str) -> list[tuple[str, str]]:
    packages: list[tuple[str, str]] = []
    cur_name: str | None = None
    cur_version: str | None = None

    def flush() -> None:
        nonlocal cur_name, cur_version
        if cur_name is not None and cur_version is not None:
            packages.append((cur_name, cur_version))
        cur_name = None
        cur_version = None

    with open(path, encoding="utf-8") as f:
        for line in f:
            trimmed = line.strip()
            if trimmed == "[[package]]":
                flush()
            elif trimmed.startswith("name = "):
                cur_name = trimmed[len("name = ") :].strip('"')
            elif trimmed.startswith("version = "):
                cur_version = trimmed[len("version = ") :].strip('"')
    flush()
    return packages


def main() -> int:
    packages = parse_packages(LOCK)
    if len(packages) <= 100:
        print(f"error: unexpectedly small Cargo.lock ({len(packages)} packages)", file=sys.stderr)
        return 1

    violations: list[str] = []
    for forbidden in FORBIDDEN_CRATES:
        versions = [v for n, v in packages if n == forbidden]
        if versions:
            violations.append(f"forbidden crate `{forbidden}` present in Cargo.lock: {versions}")

    # RemotePairing uses Ed25519 and X25519 through idevice. Only allow the reviewed
    # patched version. The unused signing stack (spake2) stays forbidden.
    # https://rustsec.org/advisories/RUSTSEC-2026-0620.html
    unreviewed = [v for n, v in packages if n == "curve25519-dalek" and v != "5.1.0"]
    if unreviewed:
        violations.append(f"unapproved curve25519-dalek versions: {unreviewed}")

    legacy_cb = [
        v for n, v in packages if n == "crypto-bigint" and (v.startswith("0.5.") or v.startswith("0.6."))
    ]
    if legacy_cb:
        violations.append(f"vulnerable legacy `crypto-bigint` present in Cargo.lock: {legacy_cb}")

    if violations:
        for msg in violations:
            print(f"FAIL: {msg}", file=sys.stderr)
        return 1

    print(f"Cargo.lock ok: {len(packages)} packages, 0 pruned/vulnerable crates")
    return 0


if __name__ == "__main__":
    sys.exit(main())
