# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Relocate the macOS player's linked libraries into its app bundle."""

from os import environ
from os.path import relpath
from pathlib import Path
import re
import shutil
import subprocess
import sys


DYLIB_COMMANDS = {
    "LC_LOAD_DYLIB", "LC_LOAD_WEAK_DYLIB", "LC_REEXPORT_DYLIB",
    "LC_LOAD_UPWARD_DYLIB", "LC_LAZY_LOAD_DYLIB",
}
PATH_COMMANDS = DYLIB_COMMANDS | {"LC_ID_DYLIB", "LC_RPATH"}


def xcrun(*args):
    return subprocess.check_output(["xcrun", *args], text=True)


def mach_o(path, arch):
    output = xcrun("otool", "-arch", arch, "-l", path)
    if "Load command 0" not in output:
        raise ValueError(f"Cannot read {arch} load commands in {path}")
    commands = []
    for block in re.split(r"^Load command \d+\s*$", output, flags=re.MULTILINE):
        command = re.search(r"^\s*cmd (\w+)$", block, re.MULTILINE)
        if not command:
            continue
        if command[1] == "LC_CODE_SIGNATURE":
            commands.append((command[1], ""))
            continue
        if command[1] not in PATH_COMMANDS:
            continue
        value = re.search(r"^\s*(?:name|path) (.+) \(offset \d+\)$", block, re.MULTILINE)
        if not value:
            raise ValueError(f"Cannot read {command[1]} in {path}")
        commands.append((command[1], value[1]))
    return commands


def system_library(name):
    return name.startswith(("/usr/lib/", "/System/Library/"))


def expand(path, loader, executable):
    prefix, _, relative = path.partition("/")
    if prefix == "@loader_path":
        return loader.parent / relative
    if prefix == "@executable_path":
        return executable.parent / relative
    if path.startswith("/"):
        return Path(path)
    raise ValueError(f"Unsupported load path {path!r} in {loader}")


def resolve(name, loader, executable, search):
    if name.startswith("@rpath/"):
        candidates = [directory / name.removeprefix("@rpath/") for directory in search]
    else:
        candidates = [expand(name, loader, executable)]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    raise ValueError(f"Cannot resolve {name!r} in {loader}")


def bundle(contents, arch):
    executables = contents / "MacOS"
    frameworks = contents / "Frameworks"
    frameworks.mkdir()
    copies = {}
    visited = set()
    private = "@loader_path/"

    def visit(source, destination, executable, inherited=()):
        if destination in visited:
            return
        visited.add(destination)
        xcrun("lipo", source, "-verify_arch", arch)
        commands = mach_o(source, arch)
        rpaths = [value for command, value in commands if command == "LC_RPATH"]
        search = [expand(path, source, executable) for path in rpaths] + list(inherited)
        changes = []
        for command, name in commands:
            if command == "LC_ID_DYLIB":
                changes.extend(("-id", private + destination.name))
            elif command in DYLIB_COMMANDS and not system_library(name):
                dependency = resolve(name, source, executable, search)
                if dependency.suffix != ".dylib":
                    raise ValueError(f"Expected a private dylib for {name!r} in {source}")
                library = frameworks / dependency.name
                original = dependency.resolve(strict=True)
                if library in copies and copies[library] != original:
                    raise ValueError(f"Two different libraries would bundle as {library.name}")
                if library not in copies:
                    copies[library] = original
                    shutil.copyfile(original, library)
                changes.extend(("-change", name, private + relpath(library, destination.parent)))
                visit(dependency, library, executable, search)
        for path in dict.fromkeys(rpaths):
            changes.extend(("-delete_rpath", path))
        if changes:
            # Sequoia's codesign can leave a __LINKEDIT layout rejected by
            # install_name_tool. The final bundle is signed after rewriting.
            if environ.get("TORRPLAY_MACOS_MINIMUM") == "15.0":
                rewrite = subprocess.run(
                    ["xcrun", "install_name_tool", *changes, destination],
                    stderr=subprocess.PIPE,
                    text=True,
                )
                diagnostic = rewrite.stderr
                if rewrite.returncode == 0:
                    diagnostic = diagnostic.replace(
                        "warning: changes being made to the file will invalidate the code signature in:",
                        "staging signature will be replaced after relocation:",
                    )
                sys.stderr.write(diagnostic)
                rewrite.check_returncode()
                return
            if ("LC_CODE_SIGNATURE", "") in commands:
                subprocess.run(["codesign", "--remove-signature", destination], check=True)
            xcrun("install_name_tool", *changes, destination)

    binaries = [
        executables / "torrplayer",
        contents / "Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface",
    ]
    for executable in binaries:
        visit(executable, executable, executable)
    if not any(library.name.startswith("libmpv.") for library in copies):
        raise ValueError("The bundle does not contain libmpv")
    for image in [*binaries, *copies]:
        for command, name in mach_o(image, arch):
            if command == "LC_RPATH":
                raise ValueError(f"Unexpected run path {name!r} in {image}")
            if command in DYLIB_COMMANDS and not system_library(name):
                target = (image.parent / name.removeprefix(private)).resolve()
                if not name.startswith(private) or target not in copies:
                    raise ValueError(f"Unbundled library {name!r} in {image}")
    return copies.values()


if __name__ == "__main__":
    try:
        arch, contents, cellar, kegs_path = sys.argv[1:]
        if arch not in {"arm64", "x86_64"}:
            raise ValueError(f"Unsupported macOS architecture: {arch}")
        libraries = bundle(Path(contents).resolve(strict=True), arch)
        cellar = Path(cellar).resolve(strict=True)
        kegs = {"/".join(library.relative_to(cellar).parts[:2]) for library in libraries}
        Path(kegs_path).write_text("".join(f"{keg}\n" for keg in sorted(kegs)))
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
