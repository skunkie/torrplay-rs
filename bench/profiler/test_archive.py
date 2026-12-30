# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise diagnostic archive boundaries with synthetic binaries."""

import hashlib
import os
from pathlib import Path
import signal
import subprocess
import time
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

from archive import archive


class ArchiveTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        notices = self.root / "THIRD-PARTY-NOTICES.txt"
        notices.touch()
        self.enterContext(patch("archive.NOTICES", notices))
        self.output = self.root / "diagnostic"
        (self.root / "token").write_text("never include me")

    @unittest.skipUnless(os.name == "posix", "requires Unix signals")
    def test_launcher_waits_for_termination_before_removing_token(self):
        binary = self.root / "torrplay"
        binary.write_text("""#!/bin/sh
trap 'test -f "$TORRPLAY_PROFILER_TOKEN_FILE" && exit 23; exit 1' TERM
echo "$TORRPLAY_PROFILER_TOKEN_FILE" > "$1"
while :; do sleep 0.1; done
""")
        binary.chmod(0o755)
        archive(binary, self.output, "auto", self.root)
        ready = self.root / "ready"
        process = subprocess.Popen([self.root / "start.sh", ready], start_new_session=True,
                                   env=dict(os.environ, TMPDIR=str(self.root)))
        try:
            deadline = time.monotonic() + 5
            while not ready.exists() or not ready.stat().st_size:
                if time.monotonic() > deadline:
                    self.fail("child did not start")
                time.sleep(0.01)
            token = Path(ready.read_text().strip())
            self.assertTrue(token.is_file())
            process.terminate()
            self.assertEqual(process.wait(timeout=5), 23)
            self.assertFalse(token.parent.exists())
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait(timeout=5)

    @unittest.skipUnless(os.name == "posix", "requires directory symlinks")
    @patch("archive.sys.platform", "darwin")
    def test_macos_archive_contains_symbols_behind_cargo_symlink(self):
        binary = self.root / "torrplay-desktop"
        binary.touch()
        bundle = self.root / "torrplay-desktop.dSYM"
        target = self.root / "deps/torrplay_desktop-abc123.dSYM"
        dwarf = Path("Contents/Resources/DWARF/torrplay_desktop-abc123")
        (target / dwarf).parent.mkdir(parents=True)
        (target / dwarf).write_bytes(b"symbols")
        (target / "Contents/Info.plist").write_bytes(b"metadata")
        bundle.symlink_to(target.relative_to(self.root), target_is_directory=True)
        with patch("subprocess.check_output", return_value="UUID: AABB (arm64) binary\n"):
            archive(binary, self.output, "manual", self.root)

        extracted = self.root / "extracted"
        with tarfile.open(self.output.with_suffix(".tar.gz")) as result:
            result.extractall(extracted, filter="data")
        symbols = extracted / bundle.name
        self.assertFalse(symbols.is_symlink())
        self.assertEqual((symbols / dwarf).read_bytes(), b"symbols")
        self.assertEqual((symbols / "Contents/Info.plist").read_bytes(), b"metadata")

    @patch("archive.sys.platform", "darwin")
    def test_macos_archive_requires_matching_arm64_symbols(self):
        binary = self.root / "torrplay-desktop"
        binary.touch()
        bundle = self.root / (binary.name + ".dSYM")
        dwarf = bundle / "Contents/Resources/DWARF/torrplay_desktop-abc123"
        dwarf.parent.mkdir(parents=True)
        dwarf.write_bytes(b"symbols")
        (bundle / "Contents/Info.plist").touch()
        ids = "UUID: AABB (arm64) binary\n"
        with patch("subprocess.check_output", return_value=ids):
            archive(binary, self.output, "manual", self.root)
        with tarfile.open(self.output.with_suffix(".tar.gz")) as result:
            self.assertEqual(result.extractfile(str(dwarf.relative_to(self.root))).read(), b"symbols")
            self.assertIn(bundle.name + "/Contents/Info.plist", result.getnames())
        for other in ("", ids * 2, ids.replace("arm64", "x86_64"), ids.replace("AABB", "AAFF")):
            with patch("subprocess.check_output", side_effect=[ids, other]):
                with self.assertRaises(ValueError):
                    archive(binary, self.output, "manual", self.root)

        dwarf.with_name("extra").touch()
        with self.assertRaisesRegex(ValueError, "invalid debug symbol bundle"):
            archive(binary, self.output, "manual", self.root)

    def test_windows_symbols_and_optional_launcher(self):
        binary = self.root / "torrplay-desktop.exe"
        binary.touch()
        with self.assertRaises(FileNotFoundError):
            archive(binary, self.output, "auto", self.root)
        (self.root / "torrplay_desktop.pdb").touch()
        for mode in ("auto", "manual"):
            archive(binary, self.output, mode, self.root)
            with zipfile.ZipFile(self.output.with_suffix(".zip")) as bundle:
                self.assertIn("torrplay_desktop.pdb", bundle.namelist())
                self.assertNotIn("token", bundle.namelist())
                self.assertEqual("start.ps1" in bundle.namelist(), mode == "auto")
                if mode == "auto":
                    self.assertIn(binary.name.encode(), bundle.read("start.ps1"))

    @unittest.skipUnless(os.name == "posix", "requires a Unix shell")
    def test_unix_launcher_rotates_and_removes_private_token(self):
        binary = self.root / "torrplay"
        binary.write_text("""#!/bin/sh
set -eu
test "$1" = 'argument with spaces'
test "$(ls -l "$TORRPLAY_PROFILER_TOKEN_FILE" | cut -c1-10)" = -rw-------
grep -Eq '^[a-f0-9]{64}$' "$TORRPLAY_PROFILER_TOKEN_FILE"
shasum -a 256 "$TORRPLAY_PROFILER_TOKEN_FILE"
exit 42
""")
        binary.chmod(0o755)
        archive(binary, self.output, "auto", self.root)
        path = self.output.with_suffix(".tar.gz")
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        self.assertEqual(self.output.with_suffix(".tar.gz.sha256").read_text(), f"{digest}  {path.name}\n")
        dest = self.root / "extracted"
        with tarfile.open(path) as bundle:
            self.assertNotIn("token", bundle.getnames())
            bundle.extractall(dest, filter="data")
        hashes = set()
        for _ in range(2):
            result = subprocess.run([dest / "start.sh", "argument with spaces"],
                                    capture_output=True, text=True, timeout=5)
            self.assertEqual(result.returncode, 42, result.stderr)
            digest, token = result.stdout.strip().split("  ", 1)
            self.assertFalse(Path(token).exists())
            hashes.add(digest)
        self.assertEqual(len(hashes), 2)


if __name__ == "__main__":
    unittest.main()
