"""Offline unit tests for packaging/release.py using temporary Ed25519 keys only."""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

PACKAGING = Path(__file__).resolve().parent
if str(PACKAGING) not in sys.path:
    sys.path.insert(0, str(PACKAGING))

import installer
import release


REPO = "example/iphone-control"
VERSION = "1.2.3"
TAG = f"v{VERSION}"


def generate_ed25519_keypair(directory: Path, name: str = "key") -> tuple[str, str]:
    """Generate a throwaway PKCS#8 Ed25519 private PEM and its 64-hex raw public key."""
    key_path = directory / f"{name}.pem"
    subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key_path],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    der = subprocess.check_output(["openssl", "pkey", "-in", key_path, "-pubout", "-outform", "DER"],
                                  stderr=subprocess.DEVNULL)
    spki = bytes.fromhex("302a300506032b6570032100")
    assert der.startswith(spki) and len(der) == len(spki) + 32
    return key_path.read_text(), der[len(spki):].hex()


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(tempfile.TemporaryDirectory())).resolve()
        self.dist = self.root / "dist"
        self.dist.mkdir()

        # Put a failing `gh` stub ahead of system PATH so no test can ever invoke real `gh` or touch the network.
        self.stubs = self.root / "stubs"
        self.stubs.mkdir()
        gh_stub = self.stubs / "gh"
        gh_stub.write_text("#!/bin/sh\necho 'real gh must never be invoked in offline tests' >&2\nexit 99\n")
        gh_stub.chmod(0o755)

        self.key_pem, self.pub_hex = generate_ed25519_keypair(self.root, "primary")

        # Isolated environment: explicitly clear ambient secrets (including ICTL_UPDATE_SIGNING_KEY and GITHUB_TOKEN).
        safe_path = str(self.stubs) + os.pathsep + os.environ.get("PATH", "/usr/bin:/bin")
        base_env = {
            "PATH": safe_path,
            "HOME": str(self.root),
            "GITHUB_REPOSITORY": REPO,
            "GITHUB_REF_NAME": TAG,
            "ICTL_UPDATE_PUBLISHER": REPO,
            "ICTL_UPDATE_PUBLIC_KEYS": self.pub_hex,
            "ICTL_UPDATE_TAP": "",
            "ICTL_UNATTENDED_TAG": "",
        }
        self.stack.enter_context(patch.dict(os.environ, base_env, clear=True))
        assert "ICTL_UPDATE_SIGNING_KEY" not in os.environ

    def run_cli(self, *argv: str, extra_env: dict[str, str] | None = None) -> str:
        out = io.StringIO()
        with contextlib.ExitStack() as s:
            if extra_env:
                s.enter_context(patch.dict(os.environ, extra_env))
            s.enter_context(patch.object(sys, "argv", ["release.py", *argv]))
            s.enter_context(contextlib.redirect_stdout(out))
            release.main()
        return out.getvalue()

    def test_config_validates_publisher_keys_and_tap(self):
        # Single key and empty tap succeed.
        self.assertEqual(release.config(), (REPO, self.pub_hex))

        # Multiple pinned keys and valid Homebrew tap succeed.
        _, second_pub = generate_ed25519_keypair(self.root, "second")
        both = f"{self.pub_hex},{second_pub}"
        with patch.dict(os.environ, {"ICTL_UPDATE_PUBLIC_KEYS": both, "ICTL_UPDATE_TAP": "example/homebrew-tap"}):
            self.assertEqual(release.config(), (REPO, both))

        # Publisher mismatch or bad slug fails.
        for bad_pub in ("", "other/iphone-control", "bad slug/repo", "../escape"):
            with self.subTest(publisher=bad_pub), patch.dict(os.environ, {"ICTL_UPDATE_PUBLISHER": bad_pub}):
                with self.assertRaisesRegex(ValueError, "ICTL_UPDATE_PUBLISHER"):
                    release.config()

        # Malformed public keys fail (empty, uppercase, wrong length, trailing comma, mixed bad key).
        for bad_keys in ("", self.pub_hex.upper(), self.pub_hex[:-1], f"{self.pub_hex},", f"{self.pub_hex},deadbeef"):
            with self.subTest(keys=bad_keys), patch.dict(os.environ, {"ICTL_UPDATE_PUBLIC_KEYS": bad_keys}):
                with self.assertRaisesRegex(ValueError, "ICTL_UPDATE_PUBLIC_KEYS"):
                    release.config()

        # Malformed tap fails.
        for bad_tap in ("not-a-slug", "owner/tap/extra", "-bad/tap"):
            with self.subTest(tap=bad_tap), patch.dict(os.environ, {"ICTL_UPDATE_TAP": bad_tap}):
                with self.assertRaisesRegex(ValueError, "ICTL_UPDATE_TAP"):
                    release.config()

    def test_homebrew_formula_updates_only_to_newer_stable_tags(self):
        formula = "\n".join(
            f'url "https://github.com/{REPO}/releases/download/v1.2.3/asset-{i}.tar.gz"' for i in range(4)
        )
        self.assertTrue(release.homebrew_candidate_is_newer("v1.2.4", formula))
        self.assertTrue(release.homebrew_candidate_is_newer("v1.2.4", None))
        self.assertFalse(release.homebrew_candidate_is_newer("v1.2.3", formula))
        self.assertFalse(release.homebrew_candidate_is_newer("v1.2.2", formula))
        with self.assertRaisesRegex(ValueError, "existing Homebrew formula"):
            release.homebrew_candidate_is_newer("v1.2.4", formula.replace("v1.2.3", "vbad"))
        with self.assertRaisesRegex(ValueError, "stable release tags"):
            release.homebrew_candidate_is_newer("v1.2.4-rc.1", formula)
        with self.assertRaisesRegex(ValueError, "stable release tags"):
            release.homebrew_candidate_is_newer("v1.2.4-rc.1", None)

        # CLI `homebrew-check` handles first publish (missing formula), newer/same/older existing formulas,
        # prereleases, and refuses broken symlinks.
        missing = self.root / "Formula/iphone-control.rb"
        self.assertEqual(self.run_cli("homebrew-check", "v1.2.4", str(missing)).strip(), "publish")
        with self.assertRaisesRegex(ValueError, "stable release tags"):
            self.run_cli("homebrew-check", "v1.2.4-rc.1", str(missing))

        missing.parent.mkdir(parents=True)
        missing.write_text(formula)
        self.assertEqual(self.run_cli("homebrew-check", "v1.2.4", str(missing)).strip(), "publish")
        self.assertEqual(self.run_cli("homebrew-check", "v1.2.3", str(missing)).strip(), "skip")
        self.assertEqual(self.run_cli("homebrew-check", "v1.2.2", str(missing)).strip(), "skip")

        broken_link = self.root / "Formula/broken.rb"
        broken_link.symlink_to(self.root / "Formula/nonexistent.rb")
        with self.assertRaises(FileNotFoundError):
            self.run_cli("homebrew-check", "v1.2.4", str(broken_link))

    def test_validate_checks_cargo_tag_and_optional_manifests(self):
        fake_root = self.root / "repo"
        (fake_root / ".claude-plugin").mkdir(parents=True)
        server_json = fake_root / "server.json"
        plugin_json = fake_root / ".claude-plugin/plugin.json"
        cargo_out = json.dumps({"packages": [{"name": "iphone-control", "version": VERSION}]}).encode()

        with patch.object(release, "ROOT", fake_root), \
             patch.object(subprocess, "check_output", return_value=cargo_out) as mock_cargo:
            # Missing optional manifests still pass when tag matches Cargo version.
            self.run_cli("validate")
            mock_cargo.assert_called_once_with(
                ["cargo", "metadata", "--no-deps", "--format-version=1"], cwd=fake_root)

            # Matching optional manifests pass.
            server_json.write_text(json.dumps({"version": VERSION}))
            plugin_json.write_text(json.dumps({"version": VERSION}))
            self.run_cli("validate")

            # Mismatched Git tag fails.
            with self.assertRaisesRegex(ValueError, "release tag must match"):
                self.run_cli("validate", extra_env={"GITHUB_REF_NAME": "v9.9.9"})

            # Mismatched server.json fails.
            server_json.write_text(json.dumps({"version": "0.0.1"}))
            with self.assertRaisesRegex(ValueError, "server.json version must match"):
                self.run_cli("validate")
            server_json.write_text(json.dumps({"version": VERSION}))

            # Mismatched .claude-plugin/plugin.json fails.
            plugin_json.write_text(json.dumps({"version": "0.0.2"}))
            with self.assertRaisesRegex(ValueError, r"\.claude-plugin/plugin\.json version must match"):
                self.run_cli("validate")

    def test_installer_builds_executable_pinned_wrapper(self):
        out = self.dist / "install.sh"
        self.run_cli("installer", str(out))
        text = out.read_text()
        mode = stat.S_IMODE(out.stat().st_mode)
        self.assertEqual(mode, 0o755)
        prefix = "#!/bin/sh\nexec python3 - \"$@\" <<'ICTL_INSTALLER'\n"
        suffix = "\nICTL_INSTALLER\n"
        self.assertTrue(text.startswith(prefix))
        self.assertTrue(text.endswith(suffix))
        embedded = text[len(prefix):-len(suffix)]
        self.assertIn(f"PUBLISHER = {REPO!r}", embedded)
        self.assertIn(f"PUBLIC_KEYS = {self.pub_hex!r}", embedded)
        self.assertNotIn('PUBLISHER = ""', embedded)
        self.assertNotIn('PUBLIC_KEYS = ""', embedded)
        compile(embedded, "embedded-installer.py", "exec")

    def test_windows_installer_is_bound_to_the_signed_archive(self):
        archive = self.dist / f"iphone-control-{TAG}-windows-x86_64.tar.gz"
        archive.write_bytes(b"windows archive")
        out = self.dist / "install.ps1"
        with self.assertRaisesRegex(ValueError, "verification failed"):
            self.run_cli("windows-installer", str(self.dist), str(out))  # nothing signed yet
        self.run_cli("sign", str(self.dist), "windows-x86_64", extra_env={"ICTL_UPDATE_SIGNING_KEY": self.key_pem})
        self.run_cli("windows-installer", str(self.dist), str(out))
        text = out.read_text()
        for line in (f"$publisher = '{REPO}'", f"$version = '{VERSION}'", f"$size = {len(b'windows archive')}",
                     f"$sha256 = '{hashlib.sha256(b'windows archive').hexdigest()}'"):
            self.assertIn(line, text)
        self.assertTrue(text.isascii(), "Windows PowerShell reads a file without a byte order mark as ANSI")

    def test_manifest_data_computes_fields_and_enforces_size_limits(self):
        payload = b"archive bytes for manifest test"
        asset = self.dist / f"iphone-control-{TAG}-linux-x86_64.tar.gz"
        asset.write_bytes(payload)

        data = release.manifest_data(REPO, TAG, "linux-x86_64", asset, True)
        self.assertEqual(data, dict(
            schema=1,
            publisher=REPO,
            version=VERSION,
            target="linux-x86_64",
            asset=asset.name,
            sha256=hashlib.sha256(payload).hexdigest(),
            size=len(payload),
            unattended=True,
        ))

        empty = self.dist / "empty.tar.gz"
        empty.write_bytes(b"")
        with self.assertRaisesRegex(ValueError, "exceeds client limits"):
            release.manifest_data(REPO, TAG, "linux-x86_64", empty, False)

        # Sparse oversize file (128 MiB + 1) triggers size limit without allocating blocks or RAM.
        huge = self.dist / "huge.tar.gz"
        with huge.open("wb") as f:
            f.truncate(128 * 1024 * 1024 + 1)
        with self.assertRaisesRegex(ValueError, "exceeds client limits"):
            release.manifest_data(REPO, TAG, "linux-x86_64", huge, False)

    def test_sign_and_sha_verify_stable_archive_unattended_and_scrub_signing_key(self):
        # Pin two keys and sign with the second key to test multi-key pinning.
        second_pem, second_pub = generate_ed25519_keypair(self.root, "rotated")
        pinned = f"{self.pub_hex},{second_pub}"

        target = "linux-x86_64"
        archive = self.dist / f"iphone-control-{TAG}-{target}.tar.gz"
        archive.write_bytes(b"fake tarball payload")
        manifest = self.dist / f"iphone-control-{TAG}-{target}.manifest.json"
        sig = Path(str(manifest) + ".sig")

        # Observe child process env during openssl pkeyutl: ICTL_UPDATE_SIGNING_KEY must already be popped.
        real_run = subprocess.run
        child_saw_key = []

        def spy_run(cmd, *args, **kwargs):
            child_saw_key.append("ICTL_UPDATE_SIGNING_KEY" in os.environ)
            return real_run(cmd, *args, **kwargs)

        with patch.dict(os.environ, {
            "ICTL_UPDATE_PUBLIC_KEYS": pinned,
            "ICTL_UPDATE_SIGNING_KEY": second_pem,
            "ICTL_UNATTENDED_TAG": TAG,
        }), patch.object(subprocess, "run", side_effect=spy_run):
            self.run_cli("sign", str(self.dist), target)
            self.assertNotIn("ICTL_UPDATE_SIGNING_KEY", os.environ, "signing key must be popped after sign()")

        self.assertEqual(child_saw_key, [False, False],
                         "neither openssl pkey nor pkeyutl subprocess may inherit ICTL_UPDATE_SIGNING_KEY")
        verified = installer.verify_manifest(self.dist, manifest, sig, REPO, pinned, VERSION, target)
        self.assertEqual(verified["sha256"], hashlib.sha256(archive.read_bytes()).hexdigest())
        self.assertIs(verified["unattended"], True)
        # the name 0.2.3 to 0.5.3 ask for
        for suffix in ("", ".sig"):
            self.assertEqual(Path(f"{archive}.manifest.json{suffix}").read_bytes(),
                             Path(str(manifest) + suffix).read_bytes())
        self.assertIs(verified["rollback_compatible"], True)
        self.assertEqual(verified["rollback_from"], "0.2.2")

        # `sha` subcommand verifies signature + digest and prints exact sha256.
        with patch.dict(os.environ, {"ICTL_UPDATE_PUBLIC_KEYS": pinned}):
            printed = self.run_cli("sha", str(self.dist), target)
            self.assertEqual(printed.strip(), verified["sha256"])

            # Tampered signature is refused by `sha`.
            good_sig = sig.read_bytes()
            sig.write_bytes(b"\x00" * 64)
            with self.assertRaisesRegex(ValueError, "verification failed"):
                self.run_cli("sha", str(self.dist), target)
            sig.write_bytes(good_sig)

            # Tampered manifest payload is refused by `sha`.
            good_manifest = manifest.read_bytes()
            tampered = json.loads(good_manifest)
            tampered["sha256"] = "0" * 64
            manifest.write_text(json.dumps(tampered, separators=(",", ":")) + "\n")
            with self.assertRaisesRegex(ValueError, "verification failed"):
                self.run_cli("sha", str(self.dist), target)
            manifest.write_bytes(good_manifest)

            # Mismatched pinned key is refused by `sha`.
            _, unrelated_pub = generate_ed25519_keypair(self.root, "unrelated")
            with self.assertRaisesRegex(ValueError, "verification failed"):
                self.run_cli("sha", str(self.dist), target, extra_env={"ICTL_UPDATE_PUBLIC_KEYS": unrelated_pub})

        # Without matching ICTL_UNATTENDED_TAG, `unattended` must be False.
        with patch.dict(os.environ, {
            "ICTL_UPDATE_PUBLIC_KEYS": pinned,
            "ICTL_UPDATE_SIGNING_KEY": self.key_pem,
            "ICTL_UNATTENDED_TAG": "v0.0.1",
        }):
            self.run_cli("sign", str(self.dist), target)
        data_non_unattended = json.loads(manifest.read_text())
        self.assertIs(data_non_unattended["unattended"], False)

    def test_sign_rejects_unpinned_non_ed25519_missing_key_and_prerelease_tags(self):
        target = "macos-arm64"
        archive = self.dist / f"iphone-control-{TAG}-{target}.tar.gz"
        archive.write_bytes(b"payload")
        manifest = self.dist / f"iphone-control-{TAG}-{target}.manifest.json"
        sig = Path(str(manifest) + ".sig")

        # Non-stable tags rejected for sign, sign-deb, and sha.
        for bad_tag in ("v1.2.3-rc.1", "v01.2.3", "1.2.3"):
            for cmd, tgt in (("sign", target), ("sign-deb", "linux-x86_64"), ("sha", target)):
                with self.subTest(bad_tag=bad_tag, cmd=cmd):
                    with self.assertRaisesRegex(ValueError, "only stable release manifests may be signed"):
                        self.run_cli(cmd, str(self.dist), tgt, extra_env={"GITHUB_REF_NAME": bad_tag})

        # Missing ICTL_UPDATE_SIGNING_KEY fails cleanly (ambient key was cleared in setUp).
        with self.assertRaises(KeyError):
            self.run_cli("sign", str(self.dist), target)
        self.assertFalse(sig.exists())

        # Unpinned Ed25519 key is rejected before writing .sig, and still popped from os.environ.
        wrong_pem, _ = generate_ed25519_keypair(self.root, "wrong")
        with patch.dict(os.environ, {"ICTL_UPDATE_SIGNING_KEY": wrong_pem}):
            with self.assertRaisesRegex(ValueError, "does not match pinned Ed25519 keys"):
                self.run_cli("sign", str(self.dist), target)
            self.assertNotIn("ICTL_UPDATE_SIGNING_KEY", os.environ)
        self.assertFalse(sig.exists())

        # Non-Ed25519 (EC P-256) key is rejected by SPKI prefix check before writing .sig.
        ec_path = self.root / "ec.pem"
        subprocess.run(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256",
                        "-out", ec_path], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        with patch.dict(os.environ, {"ICTL_UPDATE_SIGNING_KEY": ec_path.read_text()}):
            with self.assertRaisesRegex(ValueError, "does not match pinned Ed25519 keys"):
                self.run_cli("sign", str(self.dist), target)
        self.assertFalse(sig.exists())

    def test_sign_deb_signs_amd64_and_arm64_without_legacy_fields_or_unattended(self):
        for target, arch in (("linux-x86_64", "amd64"), ("linux-aarch64", "arm64")):
            with self.subTest(target=target):
                deb = self.dist / f"iphone-control_{VERSION}_{arch}.deb"
                deb.write_bytes(f"fake deb for {arch}".encode())
                with patch.dict(os.environ, {
                    "ICTL_UPDATE_SIGNING_KEY": self.key_pem,
                    "ICTL_UNATTENDED_TAG": TAG,
                }):
                    self.run_cli("sign-deb", str(self.dist), target)
                manifest = self.dist / f"{deb.name}.manifest.json"
                sig = Path(str(manifest) + ".sig")
                data = installer.verify_manifest(self.dist, manifest, sig, REPO, self.pub_hex,
                                                 VERSION, target, deb.name)
                self.assertEqual(data["asset"], deb.name)
                self.assertEqual(data["sha256"], hashlib.sha256(deb.read_bytes()).hexdigest())
                self.assertIs(data["unattended"], False, "deb manifests never set unattended=True")
                self.assertNotIn("rollback_compatible", data)
                self.assertNotIn("rollback_from", data)

    def test_upload_skips_identical_rejects_modified_and_uploads_new_assets_offline(self):
        new_file = self.dist / "new-asset.tar.gz"
        new_file.write_bytes(b"brand new bytes")
        same_file = self.dist / "existing-same.tar.gz"
        same_file.write_bytes(b"already published bytes")
        diff_file = self.dist / "existing-diff.tar.gz"
        diff_file.write_bytes(b"rebuilt different bytes")

        remote_store = {
            same_file.name: b"already published bytes",
            diff_file.name: b"original published bytes",
        }
        uploaded = []
        downloaded = []

        def fake_check_output(cmd, *args, **kwargs):
            self.assertEqual(cmd, ["gh", "release", "view", TAG, "--json", "assets"])
            return json.dumps({"assets": [{"name": n} for n in remote_store]}).encode()

        def fake_run(cmd, *args, **kwargs):
            self.assertEqual(cmd[:2], ["gh", "release"])
            if cmd[2] == "download":
                pattern = cmd[cmd.index("--pattern") + 1]
                dest_dir = Path(cmd[cmd.index("--dir") + 1])
                downloaded.append(pattern)
                (dest_dir / pattern).write_bytes(remote_store[pattern])
            elif cmd[2] == "upload":
                uploaded.append((cmd[3], Path(cmd[4]).name))
            else:
                self.fail(f"unexpected gh command: {cmd}")
            return subprocess.CompletedProcess(cmd, 0)

        with patch.object(subprocess, "check_output", side_effect=fake_check_output), \
             patch.object(subprocess, "run", side_effect=fake_run):
            # 1. Uploading new + identical existing asset: uploads ONLY new_file, skips same_file after digest match.
            self.run_cli("upload", str(new_file), str(same_file))
            self.assertEqual(downloaded, [same_file.name])
            self.assertEqual(uploaded, [(TAG, new_file.name)])

            # 2. Uploading an existing asset whose bytes differ must abort without calling `gh release upload`.
            uploaded.clear()
            downloaded.clear()
            with self.assertRaisesRegex(ValueError, f"existing release asset differs: {diff_file.name}"):
                self.run_cli("upload", str(diff_file))
            self.assertEqual(downloaded, [diff_file.name])
            self.assertEqual(uploaded, [], "must never overwrite differing published asset")


if __name__ == "__main__":
    unittest.main()
