"""Checks shared static brand/architecture assets and landing page metadata/links.

    python3 tests/check_assets.py

Ensures duplicated static assets kept for standalone local previews (`landing/serve.py`)
and plugin packaging (`.claude-plugin/icon.png`) stay byte-identical with `website/public/`,
and catches broken/out-of-bounds relative asset paths, missing `google-site-verification`,
or conflicting `hreflang="x-default"` tags in `landing/`. No dependencies beyond stdlib.
"""

import hashlib
import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LANDING_ROOT = os.path.realpath(os.path.join(ROOT, "landing"))

# Groups of files that must stay byte-identical across website, landing, and plugin metadata.
IDENTICAL_GROUPS: tuple[tuple[str, ...], ...] = (
    (
        ".claude-plugin/icon.png",
        "landing/assets/crab-512.png",
        "website/public/iphone-control.png",
    ),
    (
        "landing/assets/crab.svg",
        "website/public/logo.svg",
    ),
    (
        "landing/assets/arch-en-light.svg",
        "website/public/architecture-light.svg",
    ),
    (
        "landing/assets/arch-zh-light.svg",
        "website/public/architecture-zh-light.svg",
    ),
)

LANDING_PAGES = (
    "landing/index.html",
    "landing/en/index.html",
)

MANIFESTS = (
    "landing/site.webmanifest",
    "landing/en/site.webmanifest",
)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def check_identical_groups(errors: list[str]) -> None:
    for group in IDENTICAL_GROUPS:
        digests: dict[str, str] = {}
        for rel in group:
            full = os.path.join(ROOT, rel)
            if not os.path.isfile(full):
                errors.append(f"missing asset: {rel}")
                continue
            digests[rel] = sha256_file(full)
        if len(set(digests.values())) > 1:
            detail = ", ".join(f"{k}={v[:12]}" for k, v in digests.items())
            errors.append(f"asset mismatch (must be byte-identical): {detail}")


def check_relative_target(source_rel: str, ref: str, errors: list[str]) -> None:
    clean = ref.split("#", 1)[0].split("?", 1)[0]
    if not clean:
        return
    base_dir = os.path.dirname(os.path.join(ROOT, source_rel))
    joined = os.path.normpath(os.path.join(base_dir, clean))
    resolved = os.path.realpath(joined)
    try:
        inside = os.path.commonpath([LANDING_ROOT, resolved]) == LANDING_ROOT
    except ValueError:
        inside = False
    if not inside:
        errors.append(f"{source_rel}: relative path escapes landing/ root: {ref!r}")
        return
    if not os.path.exists(resolved):
        errors.append(f"{source_rel}: missing relative target: {ref!r} -> {os.path.relpath(resolved, ROOT)}")


def expected_gsc_token(errors: list[str]) -> str | None:
    cfg = os.path.join(ROOT, "website", ".vitepress", "config.mts")
    text = open(cfg, encoding="utf-8").read()
    m = re.search(r"google-site-verification['\"]\s*,\s*content:\s*['\"]([^'\"]+)['\"]", text)
    if not m:
        errors.append("website/.vitepress/config.mts: missing google-site-verification token")
        return None
    return m.group(1)


def check_landing_pages(errors: list[str]) -> None:
    gsc = expected_gsc_token(errors)
    x_defaults: dict[str, str] = {}
    for rel in LANDING_PAGES:
        full = os.path.join(ROOT, rel)
        if not os.path.isfile(full):
            errors.append(f"missing landing page: {rel}")
            continue
        text = open(full, encoding="utf-8").read()
        for ref in re.findall(r'(?:src|href)="([^"]+)"', text):
            if ref.startswith(("http://", "https://", "#", "mailto:")):
                continue
            check_relative_target(rel, ref, errors)
        if gsc is not None:
            m = re.search(r'<meta\s+name="google-site-verification"\s+content="([^"]+)"', text)
            if not m:
                errors.append(f"{rel}: missing google-site-verification meta tag")
            elif m.group(1) != gsc:
                errors.append(f"{rel}: google-site-verification={m.group(1)!r} != config.mts {gsc!r}")
        en_m = re.search(r'<link\s+rel="alternate"\s+hreflang="en"\s+href="([^"]+)"', text)
        xm = re.search(r'<link\s+rel="alternate"\s+hreflang="x-default"\s+href="([^"]+)"', text)
        if not xm:
            errors.append(f"{rel}: missing hreflang=\"x-default\" link")
        else:
            x_defaults[rel] = xm.group(1)
            if en_m and xm.group(1) != en_m.group(1):
                errors.append(
                    f"{rel}: hreflang=\"x-default\" ({xm.group(1)}) must match hreflang=\"en\" ({en_m.group(1)}) like VitePress"
                )
    if len(set(x_defaults.values())) > 1:
        detail = ", ".join(f"{k}={v}" for k, v in x_defaults.items())
        errors.append(f"conflicting hreflang=\"x-default\" across landing pages: {detail}")


def check_manifests(errors: list[str]) -> None:
    for rel in MANIFESTS:
        full = os.path.join(ROOT, rel)
        if not os.path.isfile(full):
            errors.append(f"missing manifest: {rel}")
            continue
        try:
            data = json.loads(open(full, encoding="utf-8").read())
        except json.JSONDecodeError as e:
            errors.append(f"{rel}: invalid JSON: {e}")
            continue
        for icon in data.get("icons", []):
            src = icon.get("src")
            if isinstance(src, str) and not src.startswith(("http://", "https://")):
                check_relative_target(rel, src, errors)


def main() -> int:
    errors: list[str] = []
    check_identical_groups(errors)
    check_landing_pages(errors)
    check_manifests(errors)
    if errors:
        for e in errors:
            print(f"FAIL: {e}", file=sys.stderr)
        return 1
    total_assets = sum(len(g) for g in IDENTICAL_GROUPS)
    print(f"assets ok: {len(IDENTICAL_GROUPS)} groups ({total_assets} files), {len(LANDING_PAGES)} landing pages, {len(MANIFESTS)} manifests")
    return 0


if __name__ == "__main__":
    sys.exit(main())
