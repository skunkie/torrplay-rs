# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Synchronize handwritten Kotlin in the disposable Tauri project."""

from pathlib import Path
from shutil import copy2


def sync_kotlin(native: Path, package: Path) -> None:
    # TorrPlay owns the package's top-level Kotlin sources. Wry writes its
    # bindings in generated/, which must survive incremental preparation.
    sources = {source.name: source for source in native.glob("*.kt")}
    if "MainActivity.kt" not in sources:
        raise ValueError("Missing TorrPlay MainActivity.kt")
    for name, source in sources.items():
        copy2(source, package / name)
    for existing in package.glob("*.kt"):
        if existing.name not in sources:
            existing.unlink()
