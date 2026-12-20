"""scripts/verify_nightly_assets.py accepts only a complete, matching nightly asset set."""
import hashlib
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "verify_nightly_assets.py"

ARCHIVES = (
    "tilth-x86_64-unknown-linux-musl.tar.gz",
    "tilth-aarch64-unknown-linux-musl.tar.gz",
    "tilth-x86_64-apple-darwin.tar.gz",
    "tilth-aarch64-apple-darwin.tar.gz",
    "tilth-x86_64-pc-windows-msvc.zip",
)


def write_complete_set(directory: Path) -> None:
    for archive in ARCHIVES:
        content = f"binary for {archive}".encode()
        (directory / archive).write_bytes(content)
        # Same layout as `sha256sum file > file.sha256`.
        (directory / f"{archive}.sha256").write_text(f"{hashlib.sha256(content).hexdigest()}  {archive}\n")


class VerifyNightlyAssetsTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.directory = Path(self.temporary.name)
        write_complete_set(self.directory)

    def tearDown(self):
        self.temporary.cleanup()

    def run_script(self):
        return subprocess.run([sys.executable, str(SCRIPT), str(self.directory)], capture_output=True, text=True)

    def assert_rejected(self, message):
        result = self.run_script()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(message, result.stderr)

    def test_complete_set_passes(self):
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("5 archives and sidecars verified", result.stdout)

    def test_shasum_binary_marker_passes(self):
        archive = self.directory / ARCHIVES[2]
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (self.directory / f"{ARCHIVES[2]}.sha256").write_text(f"{digest} *{ARCHIVES[2]}\n")
        self.assertEqual(self.run_script().returncode, 0)

    def test_missing_macos_archive_fails(self):
        (self.directory / "tilth-aarch64-apple-darwin.tar.gz").unlink()
        self.assert_rejected("missing tilth-aarch64-apple-darwin.tar.gz")

    def test_missing_sidecar_fails(self):
        (self.directory / "tilth-x86_64-pc-windows-msvc.zip.sha256").unlink()
        self.assert_rejected("missing tilth-x86_64-pc-windows-msvc.zip.sha256")

    def test_bad_checksum_fails(self):
        (self.directory / "tilth-x86_64-apple-darwin.tar.gz").write_bytes(b"tampered")
        self.assert_rejected("checksum mismatch for tilth-x86_64-apple-darwin.tar.gz")

    def test_sidecar_naming_another_archive_fails(self):
        sidecar = self.directory / f"{ARCHIVES[0]}.sha256"
        sidecar.write_text(sidecar.read_text().replace(ARCHIVES[0], ARCHIVES[1]))
        self.assert_rejected(f"names {ARCHIVES[1]}")

    def test_malformed_sidecar_fails(self):
        (self.directory / f"{ARCHIVES[1]}.sha256").write_text("not a checksum\n")
        self.assert_rejected(f"malformed {ARCHIVES[1]}.sha256")

    def test_empty_archive_fails(self):
        empty = self.directory / ARCHIVES[0]
        empty.write_bytes(b"")
        (self.directory / f"{ARCHIVES[0]}.sha256").write_text(f"{hashlib.sha256(b'').hexdigest()}  {ARCHIVES[0]}\n")
        self.assert_rejected(f"empty {ARCHIVES[0]}")

    def test_unexpected_file_fails(self):
        (self.directory / "tilth-riscv64-unknown-linux-musl.tar.gz").write_bytes(b"extra")
        self.assert_rejected("unexpected tilth-riscv64-unknown-linux-musl.tar.gz")

    def test_archive_list_matches_workflow_and_installer(self):
        workflow = (REPO_ROOT / ".github" / "workflows" / "nightly.yml").read_text()
        installer = (REPO_ROOT / "npm-nightly" / "install.js").read_text()
        platform_map = re.search(r"PLATFORM_MAP = \{(.*?)\};", installer, re.S).group(1)
        for targets in (re.findall(r"- target: (\S+)", workflow), re.findall(r'": "(\S+)"', platform_map)):
            names = {f"tilth-{t}.{'zip' if 'windows' in t else 'tar.gz'}" for t in targets}
            self.assertEqual(names, set(ARCHIVES))
        script_source = SCRIPT.read_text()
        for archive in ARCHIVES:
            self.assertIn(f'"{archive}"', script_source)

    def test_missing_directory_is_usage_error(self):
        result = subprocess.run([sys.executable, str(SCRIPT), str(self.directory / "absent")], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)


if __name__ == "__main__":
    unittest.main()
