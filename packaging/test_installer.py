"""Signed offline install fixture. The service manager, HOME, and network are isolated."""
import contextlib
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import plistlib
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import installer


ROOT = Path(__file__).resolve().parents[1]
REPO = "example/iphone-control"
VERSION = "0.2.1"


class InstallerTest(unittest.TestCase):
    def setUp(self):
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(tempfile.TemporaryDirectory())).resolve()
        self.dist = self.root / "dist"
        self.dist.mkdir()
        self.prefix = self.root / "custom prefix"
        self.config = self.root / "config/iphone-control"
        self.receipt = self.config / "install-receipt.json"
        self.binary = self.prefix / "bin/iphone-control"
        commands = self.root / "commands"
        commands.mkdir()
        self.log = self.root / "calls"
        for cmd in ("systemctl", "pgrep", "launchctl"):
            stub = commands / cmd
            stub.write_text('#!/bin/sh\necho "$0 $*" >> "$INSTALL_LOG"\n'
                            'case "$0 $*" in\n'
                            '  *"launchctl print "*.viewer) if [ -n "$FIXTURE_VIEWER_LOADED" ]; then '
                            'printf "\\tpath = %s\\n" "$FIXTURE_VIEWER_LOADED"; exit; fi; '
                            'echo "Could not find service" >&2; exit 1;;\n'
                            '  *" --user show iphone-control-viewer "*) '
                            'echo "FragmentPath=${FIXTURE_VIEWER_LOADED-$XDG_CONFIG_HOME/systemd/user/iphone-control-viewer.service}";;\n'
                            '  *"launchctl print "*) echo "Could not find service" >&2; exit 1;;\n'
                            '  *" -p LoadState -p ActiveState") echo LoadState=not-found; echo ActiveState=inactive;;\n'
                            '  *" --user show iphone-control "*) echo "FragmentPath=$XDG_CONFIG_HOME/systemd/user/iphone-control.service"; echo DropInPaths=;;\n'
                            '  *pgrep*|*" --user cat "*) exit 1;;\nesac\n')
            stub.chmod(0o755)
        key = self.root / "private.pem"
        subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
        pub = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "DER"])[-32:].hex()
        self.stack.enter_context(patch.dict(os.environ, {
            "HOME": str(self.root), "XDG_CONFIG_HOME": str(self.config.parent), "INSTALL_LOG": str(self.log),
            "PATH": str(commands) + os.pathsep + os.environ["PATH"],
            "ICTL_UPDATE_PUBLISHER": REPO, "GITHUB_REPOSITORY": REPO, "ICTL_UPDATE_PUBLIC_KEYS": pub,
            "ICTL_UPDATE_TAP": "", "GITHUB_REF_NAME": "v" + VERSION,
            "ICTL_UPDATE_SIGNING_KEY": key.read_text(), "ICTL_UNATTENDED_TAG": "",
        }))
        self.stack.enter_context(patch.multiple(installer, PUBLISHER=REPO, PUBLIC_KEYS=pub))
        self.stack.enter_context(patch.object(installer, "download", self.download))
        self.target = installer.release_target(sys.platform, platform.machine(),
                                               lambda: installer.run("arch", "-arm64", "/usr/bin/true"))
        self.name = f"iphone-control-v{VERSION}-{self.target}"
        self.archive = self.dist / (self.name + ".tar.gz")
        self.manifest = self.dist / (self.name + ".manifest.json")
        self.sig = self.dist / (self.name + ".manifest.json.sig")
        self.make_archive()
        self.sign()

    def make_archive(self, bad=""):
        with tarfile.open(self.archive, "w:gz") as tar:
            exe = (b'#!/bin/sh\nif [ "$1" = --version ]; then echo iphone-control 0.2.1; exit; fi\n'
               b'if [ "${FIXTURE_INSTANCE_AWARE:-}" = 1 ]; then\n'
               b'  [ -z "${IPHONE_CONTROL_INSTANCE_ID:-}" ] || exit 93\n'
               b'  inst="${IPHONE_CONTROL_INSTANCE:-}"\n'
               b'  settings="$XDG_CONFIG_HOME/iphone-control/env"\n'
               b'  if [ -z "$inst" ] && [ -f "$settings" ]; then\n'
               b'    inst="$(awk -F= \'$1=="IPHONE_CONTROL_INSTANCE"{print $2; exit}\' "$settings")"\n'
               b'  fi\n'
               b'  if [ -n "$inst" ] && [ "$inst" != default ]; then exit 92; fi\n'
               b'fi\n'
               b'if [ "$1" = --help ]; then exit 0; fi\n'
               b'echo "$*" >> "$INSTALL_LOG"\n'
               b'job="$XDG_CONFIG_HOME/iphone-control/update-job.sh"\n'
               b'case "$*" in "update schedule"|"update policy notify")\n'
               b'  printf "#!/bin/sh\\n# iphone-control update job\\nexe=\'%s\'\\n" "$0" > "$job" && chmod 600 "$job";;\n'
               b'  "update policy manual") rm -f "$job";;\nesac\n'
               b'if [ "$*" = "update check --json" ]; then\n'
               b'  if [ -n "$FIXTURE_CHECK_ERROR" ]; then\n'
               b'    printf \'{"availability":"available","install_method":"managed","error_code":"%s",\' "$FIXTURE_CHECK_ERROR"\n'
               b'    printf \'"guidance":"checked"}\\n\'; exit 1\n'
               b'  fi\n'
               b'  printf \'{"availability":"%s","install_method":"managed","guidance":"checked"}\\n\' '
               b'"${FIXTURE_AVAILABILITY:-available}"\nfi\n')
            for leaf, contents in [("iphone-control", exe), ("env.example", b"# Example\n")]:
                entry = tarfile.TarInfo(f"{self.name}/{leaf}")
                entry.size = len(contents)
                tar.addfile(entry, io.BytesIO(contents))
            if bad:
                entry = tarfile.TarInfo(f"{self.name}/../outside" if bad == "escape" else f"{self.name}/link")
                if bad == "link":
                    entry.type = tarfile.SYMTYPE
                    entry.linkname = "elsewhere"
                tar.addfile(entry)

    def sign(self):
        subprocess.run([sys.executable, ROOT / "packaging/release.py", "sign", self.dist, self.target], check=True)

    def download(self, url, dest, limit):
        if url == f"https://api.github.com/repos/{REPO}/releases/latest":
            dest.write_text(json.dumps(dict(tag_name="v" + VERSION, draft=False, prerelease=False)))
            return dest.stat().st_size
        self.assertTrue(url.startswith(f"https://github.com/{REPO}/releases/download/v{VERSION}/"))
        with (self.dist / url.rsplit("/", 1)[-1]).open("rb") as src, dest.open("xb") as out:
            return installer.copy_limited(src, out, limit)

    def install(self, *args):
        with patch.object(sys, "argv", ["install.sh", "--prefix", str(self.prefix), *args]):
            installer.main()

    def test_release_target(self):
        never, always = (lambda: False), (lambda: True)
        self.assertEqual(installer.release_target("darwin", "arm64", never), "macos-arm64")
        self.assertEqual(installer.release_target("darwin", "x86_64", always), "macos-arm64", "Python under Rosetta")
        self.assertEqual(installer.release_target("darwin", "x86_64", never), "macos-x86_64", "an Intel Mac")
        self.assertEqual(installer.release_target("linux", "x86_64", always), "linux-x86_64")
        self.assertEqual(installer.release_target("linux", "aarch64", never), "linux-aarch64")
        self.assertIsNone(installer.release_target("linux", "armv7l", never))
        self.assertIsNone(installer.release_target("freebsd", "amd64", never))

    def test_install_and_uninstall(self):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            self.install()
        self.assertIn(f"export PATH='{self.binary.parent}':\"$PATH\"", output.getvalue())
        self.assertEqual(json.loads(self.receipt.read_text()), dict(
            schema=1, publisher=REPO, binary_path=str(self.binary), target=self.target, version=VERSION,
            service=installer.service_files(self.config)[0], pinned=False,
            sha256=hashlib.sha256(self.binary.read_bytes()).hexdigest()))
        self.assertIn("update schedule", self.log.read_text())
        self.install()  # upgrades must go through the installed updater
        self.assertIn("update apply", self.log.read_text())
        self.install("--uninstall")
        self.assertFalse(self.binary.exists())
        self.assertFalse(self.receipt.exists())
        self.assertTrue((self.config / "env.example").exists())
        self.assertIn("update policy manual", self.log.read_text())

    def test_service_arguments_are_literal(self):
        binary = self.root / 'custom $(name) " & % path' / "iphone-control"
        launch = plistlib.loads(installer.service_text(binary, "launchd", self.config).encode())
        self.assertEqual(launch["ProgramArguments"], [str(binary), "daemon"])
        self.assertEqual(launch["EnvironmentVariables"]["XDG_CONFIG_HOME"], str(self.config.parent))
        with self.assertRaisesRegex(ValueError, "unsupported character"):
            installer.service_text(binary, "systemd", self.config)
        unit = installer.service_text(self.binary, "systemd", self.config)
        self.assertIn(f'ExecStart="{self.binary}" daemon', unit)
        self.assertIn(f'Environment="XDG_CONFIG_HOME={self.config.parent}"', unit)

    def test_fixed_manual_install(self):
        with patch.dict(os.environ, PATH=str(self.binary.parent) + os.pathsep + os.environ["PATH"]):
            with contextlib.redirect_stdout(io.StringIO()) as output:
                self.install("--version", VERSION, "--no-service")
        self.assertNotIn("export PATH=", output.getvalue())
        data = json.loads(self.receipt.read_text())
        self.assertTrue(data["pinned"])
        self.assertEqual(data["service"], "none")
        self.assertFalse(self.log.exists())
        self.install("--uninstall")

    def test_managed_reinstall_current_ahead_and_pinned(self):
        self.install()
        for status in ("current", "ahead"):
            with patch.dict(os.environ, FIXTURE_AVAILABILITY=status):
                self.install()
        self.assertNotIn("update apply", self.log.read_text())
        self.install("--uninstall")
        self.install("--version", VERSION)
        self.log.write_text("")
        self.install()
        self.assertTrue(json.loads(self.receipt.read_bytes())["pinned"])
        self.assertNotIn("update check", self.log.read_text())
        self.assertNotIn("update apply", self.log.read_text())

    def test_reinstall_keeps_version_when_release_check_fails(self):
        # the CLI exits 1 after printing a report with error_code (cached rate limit, offline)
        self.install()
        self.log.write_text("")
        for code in ("rate_limited", "network"):
            with patch.dict(os.environ, FIXTURE_CHECK_ERROR=code):
                out = io.StringIO()
                with contextlib.redirect_stdout(out):
                    self.install()
                self.assertIn(f"Could not check for a newer release ({code})", out.getvalue())
        self.assertIn("update check", self.log.read_text())
        self.assertNotIn("update apply", self.log.read_text())

    def test_removed_daemon_reinstall_and_uninstall(self):
        with patch.dict(os.environ, FIXTURE_AVAILABILITY="current"):
            self.install()
            _, service = installer.service_files(self.config)
            service.unlink()
            self.install()
            self.assertTrue(service.is_file())
            service.unlink()
            self.log.write_text("")
            self.install("--uninstall")
        self.assertFalse(self.receipt.exists())
        self.assertFalse(self.binary.exists())
        self.assertIn("update policy manual", self.log.read_text())
        self.assertNotIn("bootout", self.log.read_text())
        self.assertNotIn("disable --now iphone-control", self.log.read_text())

    def test_named_instance_setting_cannot_redirect_installer_update_commands(self):
        self.config.mkdir(parents=True)
        (self.config / "env").write_text("IPHONE_CONTROL_INSTANCE=missing-ipad\n")
        with patch.dict(os.environ, FIXTURE_INSTANCE_AWARE="1"):
            self.install()
            # Calling the binary directly (even `--help`) fails when env points at a missing instance.
            self.assertEqual(subprocess.run([self.binary, "--help"], capture_output=True).returncode, 92)
            # Reinstall and uninstall override IPHONE_CONTROL_INSTANCE=default in the child env copy.
            self.install()
            self.install("--uninstall")
        calls = self.log.read_text().splitlines()
        self.assertIn("update schedule", calls)
        self.assertIn("update check --json", calls)
        self.assertIn("update apply", calls)
        self.assertIn("update policy manual", calls)

        # Ambient shell IPHONE_CONTROL_INSTANCE + stale IPHONE_CONTROL_INSTANCE_ID + ICTL_SOCKET
        # are overridden only for update_cli children and never mutate os.environ.
        self.log.write_text("")
        ambient = {
            "FIXTURE_INSTANCE_AWARE": "1",
            "IPHONE_CONTROL_INSTANCE": "missing-ipad",
            "IPHONE_CONTROL_INSTANCE_ID": "stale-id",
            "ICTL_SOCKET": str(self.root / "custom.sock"),
        }
        with patch.dict(os.environ, ambient):
            self.install()
            self.assertEqual(os.environ["IPHONE_CONTROL_INSTANCE"], "missing-ipad")
            self.assertEqual(os.environ["IPHONE_CONTROL_INSTANCE_ID"], "stale-id")
            self.install()
            self.install("--uninstall")
            self.assertEqual(os.environ["IPHONE_CONTROL_INSTANCE"], "missing-ipad")
            self.assertEqual(os.environ["IPHONE_CONTROL_INSTANCE_ID"], "stale-id")

    def test_replaced_service_is_left_alone(self):
        self.install()
        _, service = installer.service_files(self.config)
        service.unlink()
        other = self.root / "foreign service"
        other.write_text("a different service")
        service.symlink_to(other)
        self.log.write_text("")
        for args in ((), ("--uninstall",)):
            with self.assertRaisesRegex(ValueError, "no longer matches"):
                self.install(*args)
        self.assertEqual(self.log.read_text(), "")
        self.assertTrue(service.is_symlink())
        self.assertTrue(self.binary.is_file())

    def test_manual_daemon_removes_only_its_own_schedule_and_policy(self):
        self.install("--no-service")
        subprocess.run([self.binary, "update", "policy", "notify"], check=True)
        job = self.config / "update-job.sh"
        self.assertTrue(job.exists())
        key = hashlib.sha256(os.fsencode(self.binary)).hexdigest()
        policy = self.config / "updates" / REPO / (key + ".json")
        policy.parent.mkdir(parents=True)
        policy.write_text('"notify"')
        other = policy.parent / "other.json"
        other.write_text('"manual"')
        self.install("--uninstall")
        self.assertFalse(policy.exists())
        self.assertFalse(job.exists())
        self.assertTrue(other.exists())
        self.install("--no-service")
        contents = "#!/bin/sh\n# iphone-control update job\nexe=/other/iphone-control\n"
        job.write_text(contents)
        job.chmod(0o600)
        self.log.write_text("")
        self.install("--uninstall")
        self.assertEqual(job.read_text(), contents)
        self.assertNotIn("update policy manual", self.log.read_text())

    def test_uninstall_serializes_with_schedule_reenable(self):
        self.install()
        _, service = installer.service_files(self.config)
        run = subprocess.run

        def reenable_after_manual(args, **kwargs):
            if args == [self.binary, "update", "policy", "manual"]:
                with (self.config / "update-schedule.lock").open("a+b") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    result = run(args, **kwargs)
                run([self.binary, "update", "policy", "notify"], check=True)
                return result
            return run(args, **kwargs)

        with patch.object(subprocess, "run", reenable_after_manual):
            with self.assertRaisesRegex(ValueError, "re-enabled"):
                self.install("--uninstall")
        self.assertTrue(installer.owns_update_job(self.binary, self.config))
        self.assertTrue(service.exists() and self.binary.exists() and self.receipt.exists())

        unlink = Path.unlink
        def check_lock_on_delete(path, *args, **kwargs):
            if path in (self.binary, self.receipt):
                with (self.config / "update-schedule.lock").open("rb+") as lock:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return unlink(path, *args, **kwargs)

        with patch.object(Path, "unlink", check_lock_on_delete):
            self.install("--uninstall")
        self.assertFalse(self.binary.exists() or self.receipt.exists() or (self.config / "update-job.sh").exists())

    def test_cli_recreated_service_must_point_to_this_binary(self):
        binary = self.root / "bin/iphone-control"
        path = self.root / "daemon-service"
        script = f'set -a; f="$HOME/.config/iphone-control/env"; [ -f "$f" ] && . "$f"; set +a; exec "{binary}" daemon'
        path.write_bytes(plistlib.dumps(dict(Label=installer.LABEL, ProgramArguments=["/bin/sh", "-c", script])))
        path.chmod(0o644)
        self.assertTrue(installer.owns_service(path, binary, "launchd"))
        self.assertFalse(installer.owns_service(path, self.binary, "launchd"))
        path.write_text(f"# Written by iphone-control. Settings: ~/.config/iphone-control/env\n"
                        f"[Service]\nExecStart={binary} daemon\n")
        path.chmod(0o644)
        self.assertTrue(installer.owns_service(path, binary, "systemd"))
        self.assertFalse(installer.owns_service(path, self.binary, "systemd"))
        path.chmod(0o664)
        self.assertFalse(installer.owns_service(path, binary, "systemd"))

    def make_instance(self, name, binary):
        registry = self.config / "instances"
        registry.mkdir(parents=True, exist_ok=True)
        (registry / f"{name}.env").write_text("IPHONE_UDID=abc\n")
        kind, service = installer.service_files(self.config)
        if kind == "launchd":
            path = service.with_name(f"{installer.LABEL}.instance.{name}.plist")
            script = f'"{binary}" instance check {name} >/dev/null 2>&1 || exit 0; exec "{binary}" --instance {name} daemon'
            path.write_bytes(plistlib.dumps(dict(ProgramArguments=["/bin/sh", "-c", script])))
        else:
            exe = f'"{binary}"' if any(c.isspace() for c in str(binary)) else str(binary)
            service.with_name("iphone-control@.service").write_text(
                f"[Service]\nExecCondition={exe} instance check %i\nExecStart={exe} --instance %i daemon\n")

    def uninstall(self):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            self.install("--uninstall")
        self.assertFalse(self.binary.exists())
        self.assertFalse(self.receipt.exists())
        return output.getvalue()

    def make_viewer_service(self, binary, kind, path):
        path.parent.mkdir(parents=True, exist_ok=True)
        if kind == "launchd":
            script = f'set -a; f="$HOME/.config/iphone-control/env"; [ -f "$f" ] && . "$f"; set +a; exec "{binary}" viewer'
            path.write_bytes(plistlib.dumps(dict(Label=installer.VIEWER_LABEL, ProgramArguments=["/bin/sh", "-c", script])))
        else:
            exe = f'"{binary}"' if any(c.isspace() for c in str(binary)) else str(binary)
            path.write_text(
                f"# Written by iphone-control. Settings: ~/.config/iphone-control/env (IPHONE_CONTROL_VIEWER_*)\n"
                f"[Service]\nExecStart={exe} viewer\n")
        path.chmod(0o644)

    def test_uninstall_stops_own_viewer_and_leaves_foreign_viewer(self):
        self.install()
        kind, _ = installer.service_files(self.config)
        _, viewer = installer.service_files(self.config, viewer=True)
        self.make_viewer_service(self.binary, kind, viewer)
        self.log.write_text("")
        self.install("--uninstall")
        self.assertFalse(viewer.exists())
        self.assertFalse(self.binary.exists())
        self.assertFalse(self.receipt.exists())
        if kind == "systemd":
            log = self.log.read_text()
            self.assertIn("disable --now iphone-control-viewer", log)
            self.assertLess(log.index("disable --now iphone-control-viewer"), log.index("disable --now iphone-control\n"))

        self.install()
        other = self.root / "other/iphone-control"
        self.make_viewer_service(other, kind, viewer)
        foreign = viewer.read_bytes()
        self.log.write_text("")
        self.install("--uninstall")
        self.assertTrue(viewer.is_file())
        self.assertEqual(viewer.read_bytes(), foreign)
        self.assertNotIn("iphone-control-viewer", self.log.read_text())
        self.assertNotIn(installer.VIEWER_LABEL, self.log.read_text())
        self.assertFalse(self.binary.exists())

    def test_uninstall_refuses_when_named_instances_exist(self):
        self.install()
        _, service = installer.service_files(self.config)
        self.make_instance("ipad", self.binary)
        env = self.config / "instances/ipad.env"
        self.log.write_text("")
        with self.assertRaisesRegex(ValueError, "iphone-control instance remove ipad"):
            self.install("--uninstall")
        self.assertTrue(self.binary.is_file())
        self.assertTrue(self.receipt.is_file())
        self.assertTrue(service.is_file())
        self.assertTrue(env.is_file())
        self.assertEqual(self.log.read_text(), "")

    def test_uninstall_ignores_instances_of_another_installation_and_stray_files(self):
        self.install()
        self.make_instance("ipad", self.root / "other/iphone-control")
        registry = self.config / "instances"
        for name in ("ipad.old.env", "._ipad.env", "default.env", "half.pending"):
            (registry / name).write_text("IPHONE_UDID=abc\n")
        before = sorted(registry.iterdir())
        self.uninstall()
        self.assertEqual(sorted(registry.iterdir()), before)

    def test_uninstall_stops_the_loaded_viewer(self):
        self.install()
        kind, _ = installer.service_files(self.config)
        _, viewer = installer.service_files(self.config, viewer=True)
        self.make_viewer_service(self.binary, kind, viewer)
        # as versions before 0.5.0 left it under umask 0002
        viewer.chmod(0o664)
        self.log.write_text("")
        with patch.dict(os.environ, FIXTURE_VIEWER_LOADED=str(viewer)):
            output = self.uninstall()
        self.assertFalse(viewer.exists())
        self.assertIn("iphone-control service viewer install", output)
        stop = (f"bootout gui/{os.getuid()}/{installer.VIEWER_LABEL}" if kind == "launchd"
                else "disable --now iphone-control-viewer")
        self.assertIn(stop, self.log.read_text())

    def test_uninstall_does_not_stop_a_viewer_loaded_from_elsewhere(self):
        self.install()
        kind, _ = installer.service_files(self.config)
        _, viewer = installer.service_files(self.config, viewer=True)
        self.make_viewer_service(self.binary, kind, viewer)
        self.log.write_text("")
        with patch.dict(os.environ, FIXTURE_VIEWER_LOADED="/elsewhere/viewer"):
            if kind == "launchd":
                with self.assertRaisesRegex(ValueError, "another launch agent"):
                    self.install("--uninstall")
                self.assertTrue(self.binary.exists())
            else:
                self.uninstall()
        self.assertNotIn("bootout", self.log.read_text())
        self.assertNotIn("disable --now iphone-control-viewer", self.log.read_text())

    def test_uninstall_leaves_a_damaged_viewer_service_and_says_so(self):
        _, viewer = installer.service_files(self.config, viewer=True)
        for damaged in (b"", b"\xff\xfe", b'<?xml version="1.0"?><plist><dict><key>La', plistlib.dumps(["x"])):
            with self.subTest(damaged=damaged):
                self.install()
                viewer.write_bytes(damaged)
                self.assertIn(f"Left {viewer} in place", self.uninstall())
                self.assertEqual(viewer.read_bytes(), damaged)

    def test_uninstall_keeps_binary_and_receipt_when_viewer_stop_fails(self):
        self.install()
        kind, service = installer.service_files(self.config)
        _, viewer = installer.service_files(self.config, viewer=True)
        self.make_viewer_service(self.binary, kind, viewer)
        real_run = subprocess.run

        def failing_stop(args, **kwargs):
            if kind == "launchd" and args[:2] == ["launchctl", "print"] and installer.VIEWER_LABEL in args[2]:
                return subprocess.CompletedProcess(args, 0, stdout=f"\tpath = {viewer}\n", stderr="")
            if (kind == "launchd" and args[:2] == ["launchctl", "bootout"] and installer.VIEWER_LABEL in args[2]) or (
                kind == "systemd" and args == ["systemctl", "--user", "disable", "--now", "iphone-control-viewer"]
            ):
                raise subprocess.CalledProcessError(1, args)
            return real_run(args, **kwargs)

        with patch.object(subprocess, "run", failing_stop):
            with self.assertRaises(subprocess.CalledProcessError):
                self.install("--uninstall")
        self.assertTrue(viewer.is_file())
        self.assertTrue(service.is_file())
        self.assertTrue(self.binary.is_file())
        self.assertTrue(self.receipt.is_file())

    def test_cli_recreated_systemd_service_quotes_paths_with_spaces(self):
        binary = self.root / "my tools/bin/iphone-control"
        path = self.root / "daemon-service"
        header = "# Written by iphone-control. Settings: ~/.config/iphone-control/env\n[Service]\n"
        path.write_text(header + f'ExecStart="{binary}" daemon\n')
        path.chmod(0o644)
        self.assertTrue(installer.owns_service(path, binary, "systemd"))
        path.write_text(header + f"ExecStart={binary} daemon\n")
        self.assertFalse(installer.owns_service(path, binary, "systemd"))
        path.write_text(header + f'ExecStart="{binary}" daemon\nExecStart=/other daemon\n')
        self.assertFalse(installer.owns_service(path, binary, "systemd"))

    def test_uninstall_removes_verified_update_files(self):
        self.install()
        receipt = json.loads(self.receipt.read_bytes())
        state = self.binary.parent / ".iphone-control-update"
        state.mkdir(mode=0o700)
        backup = state / "previous"
        backup.write_bytes(b"previous verified executable")
        os.link(backup, state / "recovery")
        old = dict(receipt, sha256=installer.digest(backup), version="0.2.0")
        (state / "previous.json").write_text(json.dumps(dict(before_digest=receipt["sha256"], receipt=old)))
        (state / "outcome.json").write_text(json.dumps(dict(
            status="manual_migration", target_version=VERSION, detail="operator needed",
            suppressed_version=VERSION, migration_source="0.2.0")))
        stage = state / "stage"
        stage.mkdir(mode=0o700)
        (stage / "archive").write_bytes(b"interrupted archive")
        (state / "personal.bak").write_bytes(b"user file")
        other = self.root / "user notes"
        other.write_text("keep")
        (state / "notes").symlink_to(other)
        (state / "swap-link").symlink_to(other)
        self.install("--uninstall")
        self.assertEqual({p.name for p in state.iterdir()}, {"notes", "personal.bak", "swap-link"})
        self.assertEqual(other.read_text(), "keep")

    def test_archive_manifest_still_lets_0_2_2_upgrade(self):
        # 0.2.2's updater needs both fields and its own version in rollback_from; nothing else reads them
        data = installer.verify_manifest(self.root, self.manifest, self.sig, REPO, installer.PUBLIC_KEYS,
                                         VERSION, self.target)
        self.assertIs(data["rollback_compatible"], True)
        self.assertEqual(data["rollback_from"], "0.2.2")

    def test_debian_package_is_signed_for_its_own_name(self):
        command = [sys.executable, ROOT / "packaging/release.py", "sign-deb", self.dist, "linux-x86_64"]
        self.assertNotEqual(subprocess.run(command, capture_output=True).returncode, 0, "no package to sign")
        deb = self.dist / f"iphone-control_{VERSION}_amd64.deb"
        deb.write_bytes(b"debian package bytes")
        subprocess.run(command, check=True)
        manifest = self.dist / (deb.name + ".manifest.json")
        sig = self.dist / (deb.name + ".manifest.json.sig")

        def verify(asset):
            return installer.verify_manifest(self.root, manifest, sig, REPO, installer.PUBLIC_KEYS,
                                             VERSION, "linux-x86_64", asset)

        data = verify(deb.name)
        self.assertEqual((data["sha256"], data["size"], data["unattended"]),
                         (installer.digest(deb), deb.stat().st_size, False))
        self.assertNotIn("rollback_from", data)
        with self.assertRaisesRegex(ValueError, "does not match"):
            verify(None)
        sig.write_bytes(b"x" * 64)
        with self.assertRaisesRegex(ValueError, "verification failed"):
            verify(deb.name)

    def test_bad_key_digest_identity_and_tar(self):
        with patch.object(installer, "PUBLIC_KEYS", "11" * 32), self.assertRaisesRegex(ValueError, "verification failed"):
            self.install("--no-service")
        raw = self.archive.read_bytes()
        self.archive.write_bytes(raw[:-2] + b"ab")
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            self.install("--no-service")
        self.archive.write_bytes(raw)
        for field, value in (("publisher", "other/repo"), ("target", "wrong"), ("size", 128 * installer.MIB + 1)):
            with self.subTest(field=field):
                self.sign()
                data = json.loads(self.manifest.read_bytes())
                data[field] = value
                self.manifest.write_text(json.dumps(data))
                subprocess.run(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", self.root / "private.pem",
                                "-in", self.manifest, "-out", self.sig], check=True)
                with self.assertRaisesRegex(ValueError, "does not match"):
                    self.install("--no-service")
        for bad in ("link", "escape"):
            with self.subTest(bad=bad):
                self.make_archive(bad)
                self.sign()
                with self.assertRaisesRegex(ValueError, "invalid entry"):
                    self.install("--no-service")
        self.assertFalse(self.binary.exists())
        self.assertFalse(self.receipt.exists())

    def test_receipt_and_lock_prevent_wrong_install(self):
        self.install("--no-service")
        with self.assertRaisesRegex(ValueError, "matching receipt"):
            self.install("--prefix", str(self.root / "other"), "--uninstall")
        with installer.transaction_lock(self.binary.parent), self.assertRaisesRegex(ValueError, "update is in progress"):
            self.install("--uninstall")
        self.binary.write_bytes(b"foreign binary")
        with self.assertRaisesRegex(ValueError, "does not match"):
            self.install("--uninstall")
        self.assertEqual(self.binary.read_bytes(), b"foreign binary")

    def test_linux_service_fixtures(self):
        for arch in ("aarch64", "x86_64"):
            with self.subTest(arch=arch), patch.object(sys, "platform", "linux"), patch.object(platform, "machine", return_value=arch):
                self.target = "linux-" + arch
                self.name = f"iphone-control-v{VERSION}-{self.target}"
                self.archive = self.dist / (self.name + ".tar.gz")
                self.make_archive()
                self.sign()
                self.install()
                self.assertEqual(json.loads(self.receipt.read_bytes())["target"], self.target)
                self.assertEqual(json.loads(self.receipt.read_bytes())["service"], "systemd")
                self.install("--uninstall")

    def test_generated_and_unbound_bootstrap(self):
        bound = self.dist / "install.sh"
        cmd = [sys.executable, ROOT / "packaging/release.py", "installer", bound]
        subprocess.run(cmd, check=True)
        subprocess.run(["sh", bound, "--help"], stdout=subprocess.DEVNULL, check=True)
        self.assertIn(f"PUBLISHER = {REPO!r}", bound.read_text())
        self.assertNotIn("PRIVATE KEY", bound.read_text())
        # Exercise the generated shell entry point in a child process; substitute only
        # the HTTPS transport. All verification, staging and receipt code runs as shipped.
        module_dir = self.root / "fixture-transport"
        module_dir.mkdir()
        (module_dir / "sitecustomize.py").write_text(
            "from pathlib import Path\nimport urllib.request\n"
            "def fixture(self, url, **kwargs):\n"
            f"    assert url.startswith('https://github.com/{REPO}/releases/download/v{VERSION}/')\n"
            f"    return (Path({str(self.dist)!r}) / url.rsplit('/', 1)[-1]).open('rb')\n"
            "urllib.request.OpenerDirector.open = fixture\n")
        with patch.dict(os.environ, {"PYTHONPATH": str(module_dir)}):
            subprocess.run(["sh", bound, "--no-service", "--version", VERSION, "--prefix", self.prefix], check=True)
            self.assertEqual(json.loads(self.receipt.read_bytes())["sha256"], installer.digest(self.binary))
            subprocess.run(["sh", bound, "--uninstall", "--prefix", self.prefix], check=True)
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "other/repo"}):
            self.assertNotEqual(subprocess.run(cmd, capture_output=True).returncode, 0)
        unbound = subprocess.run(["sh", ROOT / "install.sh", "--no-service", "--prefix", self.prefix], capture_output=True)
        self.assertNotEqual(unbound.returncode, 0)
        self.assertFalse(self.binary.exists())


if __name__ == "__main__":
    unittest.main()
