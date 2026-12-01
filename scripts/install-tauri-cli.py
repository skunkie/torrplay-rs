#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Install the checksum-pinned upstream cargo-tauri binary on a CI runner."""

import hashlib
from http.client import IncompleteRead
import os
from pathlib import Path
import shutil
from ssl import SSLCertVerificationError
import subprocess
import sys
import tarfile
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import urlopen
from zipfile import ZipFile

# Use a release at least two weeks old on the tauri crate's minor version.
# Pin the published SHA-256 digests for its release archives.
VERSION = "2.12.4"
RELEASES = {
    ("Linux", "X64"): (
        "x86_64-unknown-linux-gnu.tgz",
        "820ae3c7580ca637cad15f65638960ee2a96e5a491e224691c86d6f25e6c9e8a",
    ),
    ("Linux", "ARM64"): (
        "aarch64-unknown-linux-gnu.tgz",
        "4f601b9f462c3d3d10ce67b6ae963f099f6a5a3253920dae95a253abd558d723",
    ),
    ("Windows", "X64"): (
        "x86_64-pc-windows-msvc.zip",
        "3e8687fb184bd7f10ebd8642f7715f79f4a605c0694c142a21507e8a24dc0f8b",
    ),
    ("Windows", "ARM64"): (
        "aarch64-pc-windows-msvc.zip",
        "92aa6a90be3126ed7b6ede964ca12124535359b47d8363dc29189b4f776303e7",
    ),
    ("macOS", "ARM64"): (
        "aarch64-apple-darwin.zip",
        "f71a34ada728ca2d1a51c28d6d21639e1e080898ec69ec8d49c5da3b7e8bc1be",
    ),
    ("macOS", "X64"): (
        "x86_64-apple-darwin.zip",
        "164d184c0e50800dcae7bb31f0815066ebd27efc3e3bb73117974bcd2e982192",
    ),
}


def download_archive(url, archive):
    max_attempts = 3
    for attempt in range(1, max_attempts + 1):
        try:
            with urlopen(url, timeout=60) as response, archive.open("wb") as output:
                shutil.copyfileobj(response, output)
                length = response.headers.get("Content-Length")
                if length is not None and length.isdecimal() and output.tell() < int(length):
                    raise IncompleteRead(b"", int(length) - output.tell())
            return
        except (URLError, ConnectionError, TimeoutError, IncompleteRead) as error:
            if isinstance(error, HTTPError):
                error.close()
                if error.code not in {408, 429, 500, 502, 503, 504}:
                    raise
            elif isinstance(error, URLError) and isinstance(error.reason, SSLCertVerificationError):
                raise
            if attempt == max_attempts:
                raise
            print(f"Tauri CLI download attempt {attempt} failed, retrying: {error}", file=sys.stderr)
            time.sleep(attempt)


def main():
    runner = (os.environ.get("RUNNER_OS"), os.environ.get("RUNNER_ARCH"))
    if runner not in RELEASES:
        raise SystemExit(f"Unsupported Tauri CLI runner: {runner}")
    target, checksum = RELEASES[runner]
    archive_name = f"cargo-tauri-{target}"
    url = f"https://github.com/tauri-apps/tauri/releases/download/tauri-cli-v{VERSION}/{archive_name}"
    binary_name = "cargo-tauri.exe" if runner[0] == "Windows" else "cargo-tauri"
    cargo_bin = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo") / "bin"
    cargo_bin.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(dir=cargo_bin) as directory:
        archive = Path(directory) / archive_name
        download_archive(url, archive)
        with archive.open("rb") as stream:
            actual = hashlib.file_digest(stream, "sha256").hexdigest()
        if actual != checksum:
            raise SystemExit(f"SHA-256 mismatch for {archive_name}: expected {checksum}, got {actual}")

        binary = Path(directory) / binary_name
        if archive.suffix == ".zip":
            with ZipFile(archive) as bundle, bundle.open(binary_name) as stream, binary.open("wb") as output:
                shutil.copyfileobj(stream, output)
        else:
            with tarfile.open(archive) as bundle, binary.open("wb") as output:
                member = bundle.getmember(binary_name)
                if not member.isfile():
                    raise SystemExit(f"{binary_name} is not a regular file in {archive_name}")
                with bundle.extractfile(member) as stream:
                    shutil.copyfileobj(stream, output)
        binary.chmod(0o755)
        binary.replace(cargo_bin / binary_name)
    version = subprocess.check_output(["cargo", "tauri", "--version"], text=True).strip()
    if version != f"tauri-cli {VERSION}":
        raise SystemExit(f"Expected tauri-cli {VERSION}, got {version}")
    print(f"Installed {version} from {archive_name}")


if __name__ == "__main__":
    main()
