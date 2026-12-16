"""Run the real installer against a temporary home and offline release."""
import hashlib
import os
from pathlib import Path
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
        shutil.copytree(ROOT / "assets", self.dist / "assets")
        archive = self.root / ARCHIVE
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(self.dist, arcname=DIST)
        self.checksum = self.root / f"{ARCHIVE}.sha256"
        self.checksum.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {ARCHIVE}\n")
        self.requests = self.root / "requests"
        self.requests.touch()
        for name in ("fusermount3", "systemctl", "gtk-update-icon-cache", "update-desktop-database"):
            self.stub(name, "exit 0")
        self.stub("curl", """
url=${!#}
echo "$url" >> "$FIXTURE/requests"
if [[ "$url" == "$LATEST" ]]; then
    printf '{"tag_name":"%s"}' "$TAG"
    exit
fi
[[ "$url" == "$URL" || "$url" == "$URL.sha256" ]] || exit 1
while [[ "$1" != -o ]]; do shift; done
cp "$FIXTURE/${url##*/}" "$2"
""")

    def stub(self, name, body):
        tool = self.root / name
        tool.write_text("#!/bin/bash\nset -eu\n" + body + "\n")
        tool.chmod(0o755)

    def install(self, *args, success=True, tag=TAG):
        result = subprocess.run(
            ["bash", ROOT / "install.sh", "--no-service", "--setup-azure", *args],
            cwd=self.dist if "--local" in args else self.home,
            env={"PATH": f"{self.root}:/usr/bin:/bin", "HOME": str(self.home),
                 "FIXTURE": str(self.root), "URL": URL, "LATEST": LATEST, "TAG": tag},
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        for name in BINARIES:
            installed = self.home / ".local/bin" / name
            if success:
                self.assertTrue(os.access(installed, os.X_OK))
                self.assertEqual(installed.read_bytes(), (self.dist / name).read_bytes())
            else:
                self.assertFalse(installed.exists())
        if success:
            icons = self.home / ".local/share/icons/hicolor/scalable/apps"
            for svg in (self.dist / "assets").rglob("*.svg"):
                self.assertEqual((icons / svg.name).read_bytes(), svg.read_bytes())
        return self.requests.read_text().splitlines()

    def test_latest(self):
        self.assertEqual(self.install(), [LATEST, URL, URL + ".sha256"])

    def test_pinned(self):
        self.assertEqual(self.install("--version", TAG), [URL, URL + ".sha256"])

    def test_local_never_downloads(self):
        self.assertEqual(self.install("--local"), [])

    def test_invalid_tag(self):
        for args in [("--version", "../other"), ("--version", ""), ("--version",)]:
            self.assertEqual(self.install(*args, success=False), [])
        self.assertEqual(self.install(tag="bad", success=False), [LATEST])

    def test_wrong_checksum(self):
        self.checksum.write_text(f"{'0' * 64}  {ARCHIVE}\n")
        self.install(success=False)

    def test_checksum_must_cover_the_download(self):
        self.checksum.write_text(f"{hashlib.sha256(b'').hexdigest()}  /dev/null\n")
        self.install(success=False)


if __name__ == "__main__":
    unittest.main()
