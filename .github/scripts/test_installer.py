"""Run the real installer against a temporary home and offline release."""
import hashlib
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
TAG = "v1.2.3"
DIST = f"onedrive-linux-{TAG}-x86_64"
ARCHIVE = f"{DIST}.tar.gz"
LATEST = "https://api.github.com/repos/generalchad/FerricDrive/releases/latest"
URL = f"https://github.com/generalchad/FerricDrive/releases/download/{TAG}/{ARCHIVE}"
SERVICE = "onedrive-linux.service"
BINARIES = ("onedrive-daemon", "odctl", "onedrive-flyout")


class InstallerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.dist = self.root / DIST
        self.dist.mkdir()
        for name in BINARIES:
            (self.dist / name).write_text(f"fixture {name}")
        shutil.copyfile(ROOT / "config/systemd" / SERVICE, self.dist / SERVICE)
        shutil.copytree(ROOT / "assets", self.dist / "assets")
        archive = self.root / ARCHIVE
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(self.dist, arcname=DIST)
        self.checksum = self.root / f"{ARCHIVE}.sha256"
        self.checksum.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {ARCHIVE}\n")
        self.bundle = self.root / f"{ARCHIVE}.sigstore.json"
        self.bundle.write_text("fixture signature bundle")
        self.requests = self.root / "requests"
        self.requests.touch()
        for name in ("fusermount3", "systemctl", "gtk-update-icon-cache", "update-desktop-database"):
            self.stub(name, "exit 0")
        self.stub("curl", """
printf '%s\\n' "$*" >> "$FIXTURE/curl_args"
url=${!#}
echo "$url" >> "$FIXTURE/requests"
if [[ "$url" == "$LATEST" ]]; then
    printf '{"tag_name":"%s"}' "$TAG"
    exit
fi
[[ "$url" == "$URL" || "$url" == "$URL.sha256" || "$url" == "$URL.sigstore.json" ]] || exit 1
while [[ "$1" != -o ]]; do shift; done
cp "$FIXTURE/${url##*/}" "$2"
""")
        self.stub("cosign", """
printf '%s\\n' "$@" >> "$FIXTURE/cosign_args"
[[ "${COSIGN_FAIL:-0}" != 1 ]]
""")

    def stub(self, name, body):
        tool = self.root / name
        tool.write_text("#!/bin/bash\nset -eu\n" + body + "\n")
        tool.chmod(0o755)

    def run_installer(self, *args, tag=TAG, cosign_fail=False, cosign_available=True):
        path = f"{self.root}:/usr/bin:/bin"
        if not cosign_available:
            path = str(self.root / "without-cosign")
            Path(path).mkdir()
        bash = shutil.which("bash")
        if bash is None:
            self.fail("bash is required to exercise the installer")
        return subprocess.run(
            [bash, ROOT / "install.sh", *args],
            cwd=self.dist if "--local" in args else self.home,
            env={"PATH": path, "HOME": str(self.home),
                 "FIXTURE": str(self.root), "URL": URL, "LATEST": LATEST, "TAG": tag,
                 "COSIGN_FAIL": "1" if cosign_fail else "0"},
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15,
        )

    def install(self, *args, success=True, tag=TAG):
        result = self.run_installer("--no-service", "--setup-azure", *args, tag=tag)
        self.assertEqual(result.returncode == 0, success, result.stderr)
        for name in BINARIES:
            installed = self.home / ".local/bin" / name
            if success:
                self.assertTrue(os.access(installed, os.X_OK))
                self.assertEqual(installed.read_bytes(), (self.dist / name).read_bytes())
            else:
                self.assertFalse(installed.exists())
        if success:
            self.assertIn("login startup left unchanged", result.stdout)
            self.assertNotIn("enabled at login", result.stdout)
            unit = self.home / ".config/systemd/user" / SERVICE
            self.assertEqual(unit.read_bytes(), (self.dist / SERVICE).read_bytes())
            icons = self.home / ".local/share/icons/hicolor/scalable/apps"
            for svg in (self.dist / "assets").rglob("*.svg"):
                self.assertEqual((icons / svg.name).read_bytes(), svg.read_bytes())
        return self.requests.read_text().splitlines()

    def test_latest(self):
        self.assertEqual(self.install(), [LATEST, URL, URL + ".sha256", URL + ".sigstore.json"])
        args = (self.root / "cosign_args").read_text().splitlines()
        self.assertEqual(args[0], "verify-blob")
        self.assertIn("--bundle", args)
        escaped_tag = TAG.replace(".", "\\.")
        expected_identity = (
            "^https://github\\.com/generalchad/FerricDrive/"
            "\\.github/workflows/release\\.yml@refs/(tags/"
            + escaped_tag
            + "|heads/main)$"
        )
        self.assertIn(expected_identity, args)
        self.assertIn("https://token.actions.githubusercontent.com", args)

    def test_pinned(self):
        self.assertEqual(self.install("--version", TAG), [URL, URL + ".sha256", URL + ".sigstore.json"])

    def test_remote_requests_restrict_redirects_to_https(self):
        self.install()
        requests = (self.root / "curl_args").read_text().splitlines()
        self.assertEqual(len(requests), 4)
        for request in requests:
            args = shlex.split(request)
            self.assertEqual(args[args.index("--proto") + 1], "=https")
            self.assertEqual(args[args.index("--proto-redir") + 1], "=https")

    def test_local_never_downloads(self):
        self.assertEqual(self.install("--local"), [])

    def test_missing_unit_stops_before_binaries(self):
        (self.dist / SERVICE).unlink()
        self.install("--local", success=False)

    def test_upgrade_and_uninstall_preserve_state(self):
        self.stub("systemctl", 'echo "$*" >> "$FIXTURE/service_calls"')
        # The checksummed fixture archive still contains the newer release.
        for name in BINARIES:
            (self.dist / name).write_text(f"previous {name}")
        (self.dist / SERVICE).write_text("previous unit")
        self.install("--local")
        self.assertFalse((self.root / "service_calls").exists())
        state = [self.home / path for path in (
            ".config/onedrive-linux/config.toml", ".config/onedrive-linux/tokens.json",
            ".local/share/onedrive-linux/sync.db", ".local/share/onedrive-linux/recovery/draft",
            ".cache/onedrive-linux/files/pending", "OneDrive/local",
        )]
        for path in state:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"fixture")
        upgraded = self.run_installer("--version", TAG)
        self.assertEqual(upgraded.returncode, 0, upgraded.stderr)
        self.assertIn("active and enabled at login", upgraded.stdout)
        self.assertEqual((self.root / "service_calls").read_text().splitlines(), [
            "--user daemon-reload", f"--user enable {SERVICE}", f"--user restart {SERVICE}",
            f"--user is-enabled --quiet {SERVICE}", f"--user is-active --quiet {SERVICE}",
        ])
        for name in BINARIES:
            self.assertEqual((self.home / ".local/bin" / name).read_text(), f"fixture {name}")
        unit = self.home / ".config/systemd/user" / SERVICE
        self.assertEqual(unit.read_bytes(), (ROOT / "config/systemd" / SERVICE).read_bytes())
        for path in state:
            self.assertEqual(path.read_bytes(), b"fixture")
        removed = self.run_installer("--uninstall")
        self.assertEqual(removed.returncode, 0, removed.stderr)
        for name in BINARIES:
            self.assertFalse((self.home / ".local/bin" / name).exists())
        self.assertFalse((self.home / ".config/systemd/user" / SERVICE).exists())
        for path in state:
            self.assertEqual(path.read_bytes(), b"fixture")

    def test_service_failures_never_report_success(self):
        config = self.home / ".config/onedrive-linux"
        config.mkdir(parents=True)
        (config / "config.toml").touch()
        (config / "tokens.json").touch()
        for step in ("daemon-reload", "enable", "restart", "is-enabled", "is-active"):
            with self.subTest(step=step):
                self.stub("systemctl", f'[[ "$2" != "{step}" ]]')
                result = self.run_installer("--local")
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn("active and enabled at login", result.stdout)

    def test_rejected_upgrade_keeps_previous_binaries_and_unit(self):
        self.install("--local")
        installed = [self.home / ".local/bin" / name for name in BINARIES]
        installed.append(self.home / ".config/systemd/user" / SERVICE)
        for path in installed:
            path.write_bytes(b"previous")
        self.checksum.write_text(f"{'0' * 64}  {ARCHIVE}\n")
        result = self.run_installer("--no-service", "--version", TAG)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Checksum mismatch", result.stderr)
        for path in installed:
            self.assertEqual(path.read_bytes(), b"previous")

    def test_invalid_tag(self):
        for args in [("--version", "../other"), ("--version", ""), ("--version",)]:
            self.assertEqual(self.install(*args, success=False), [])
        self.assertEqual(self.install(tag="bad", success=False), [LATEST])

    def test_wrong_checksum(self):
        self.checksum.write_text(f"{'0' * 64}  {ARCHIVE}\n")
        self.install(success=False)

    def test_bad_signature_stops_before_installing(self):
        result = self.run_installer("--no-service", "--version", TAG, cosign_fail=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Sigstore signature verification failed", result.stderr)
        for name in BINARIES:
            self.assertFalse((self.home / ".local/bin" / name).exists())

    def test_remote_install_requires_cosign(self):
        result = self.run_installer("--no-service", "--version", TAG, cosign_available=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cosign is required", result.stderr)
        self.assertEqual(self.requests.read_text(), "")

    def test_checksum_must_cover_the_download(self):
        self.checksum.write_text(f"{hashlib.sha256(b'').hexdigest()}  /dev/null\n")
        self.install(success=False)


if __name__ == "__main__":
    unittest.main()
