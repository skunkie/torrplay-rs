#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Writes the third-party notices every package installs beside TorrPlay's
license: the licenses of the Rust crates built into torrplay and the desktop
application and client, and of the web client's packages, which torrplay
embeds, with FFmpeg's LGPL for the audio decoders in two of them.

It reads the crates with cargo-about 0.9.2, from about.toml, once cargo has
fetched them, and the web client's
packages from client/node_modules, as pnpm install leaves them, with
packaging/notices.toml for what it cannot find out. It fails on a license
neither accepts and on a package without a license file. The same lockfiles
give the same file. Run it from the repository root:

    python3 scripts/build-notices.py target/notices/THIRD-PARTY-NOTICES.txt
"""

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import tomllib
from copy import deepcopy
from pathlib import Path

# The crates whose executables the packages ship. Collect both desktop editions
# in one dependency graph because they share the same notices file.
MANIFESTS = [
    ("crates/torrplay/Cargo.toml", ()),
    ("desktop/Cargo.toml", ("--all-features",)),
]
PLAYER_MANIFEST = "player/Cargo.toml"
PLAYER_TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
)
NOTICE_FILENAME = "THIRD-PARTY-NOTICES.txt"
LICENSE_FILES = ("LICENSE", "LICENCE", "COPYING")
RULE = "=" * 78


def fail(message):
    sys.exit(f"build-notices: {message}")


def command(name):
    """A command's path, which on Windows finds pnpm's .cmd shim, which a bare
    name would not."""
    path = shutil.which(name)
    if path is None:
        fail(f"{name} is not installed")
    return path


def crate_source(crate):
    """Where a crate's source is: crates.io for the registry's, and the
    repository for one from Git, as cargo's package ID says."""
    package_id = crate["id"]
    if package_id.startswith("git+"):
        return package_id.removeprefix("git+").split("?")[0].split("#")[0]
    return f"https://crates.io/crates/{crate['name']}/{crate['version']}"


def normalized(text):
    """A license text with its whitespace collapsed, to find copies of it."""
    return " ".join(text.split())


def collect_crates(manifests, groups):
    """Group the crates by license text, excluding TorrPlay's own crates."""
    with tempfile.TemporaryDirectory() as directory:
        for manifest, options in manifests:
            output = Path(directory) / "about.json"
            subprocess.run(
                [command("cargo"), "about", "generate", "--format", "json", "--locked",
                 "--offline", "--fail", "-c", "about.toml", "-m", manifest,
                 "-o", str(output), *options],
                check=True,
            )
            for license in json.loads(output.read_text(encoding="utf-8"))["licenses"]:
                group = groups.setdefault(
                    normalized(license["text"]),
                    {"ids": set(), "text": license["text"].strip("\n"), "users": set()},
                )
                group["ids"].add(license["id"])
                for user in license["used_by"]:
                    crate = user["crate"]
                    if not crate["id"].startswith("path+"):
                        group["users"].add(f"{crate['name']} {crate['version']}, source: {crate_source(crate)}")


def npm_packages(config):
    """The web client's packages that its build includes, with their paths:
    the production dependencies, as pnpm lists them, and the development ones
    the build puts in it."""
    # Corepack selects pnpm before pnpm handles its own command-line options.
    result = subprocess.run(
        [command("pnpm"), "licenses", "list", "--prod", "--json"],
        cwd="client", stdout=subprocess.PIPE, encoding="utf-8",
    )
    if result.returncode:
        fail(f"pnpm licenses list exited with status {result.returncode}\n{result.stdout.strip()}".rstrip())
    listing = json.loads(result.stdout)
    paths = {}
    for packages in listing.values():
        for package in packages:
            for path in package["paths"]:
                paths[(package["name"], Path(path))] = None
    for name in config["bundled-development"]:
        path = Path("client/node_modules", name)
        if not path.is_dir():
            fail(f"{name}, which the web client's build includes, is not installed")
        paths[(name, path.resolve())] = None
    return list(paths)


def license_text(path):
    """A package's license files, each of a dual license's among them, with
    its NOTICE file after them, which the Apache license asks to keep, or
    None."""
    files = sorted(f for f in path.iterdir() if f.is_file() and f.name.upper().startswith(LICENSE_FILES))
    if not files:
        return None
    files += sorted(f for f in path.iterdir() if f.is_file() and f.name.upper().startswith("NOTICE"))
    return "\n\n".join(f.read_text(encoding="utf-8").strip("\n") for f in files)


def web_client(config):
    """Each license text of the web client's packages, with the packages under
    it, and the versions of the packages FFmpeg's notice names."""
    packages = npm_packages(config)
    by_name = {name: path for name, path in packages}
    groups = {}
    versions = {}
    for name, path in packages:
        manifest = json.loads((path / "package.json").read_text(encoding="utf-8"))
        version = manifest["version"]
        versions[name] = version
        declared = manifest.get("license")
        if declared not in config["accepted"]:
            fail(f"{name} {version} has the license {declared}, which packaging/notices.toml does not accept")
        text = license_text(path)
        if text is None:
            sibling = config["license-from"].get(name)
            if sibling is None or sibling not in by_name:
                fail(f"{name} {version} has no license file, and packaging/notices.toml names none for it")
            text = license_text(by_name[sibling])
        repository = manifest.get("repository")
        if isinstance(repository, dict):
            repository = repository.get("url")
        source = (repository or f"https://www.npmjs.com/package/{name}").removeprefix("git+")
        group = groups.setdefault(normalized(text), {"ids": set(), "text": text, "users": set()})
        group["ids"].add(declared)
        group["users"].add(f"{name} {version}, source: {source}")
    return list(groups.values()), versions


def ffmpeg_notices(config, versions):
    """Use the license files shipped with the documented decoder builds."""
    licenses = set()
    version = config["version"]
    for codec, digest in config["modules"].items():
        name = f"@mediabunny/{codec}"
        if versions.get(name) != version:
            fail(f"{name} is not the documented version {version}; update its FFmpeg provenance")
        package = Path("client/node_modules", name)
        module = package / "dist/modules/build" / f"{codec}.js"
        if hashlib.sha256(module.read_bytes()).hexdigest() != digest:
            fail(f"{module} is not the documented decoder build")
        directory = package / "licenses/ffmpeg"
        licenses.add(tuple((directory / file).read_text(encoding="utf-8").strip()
                           for file in ("LICENSE.md", "COPYING.LGPLv2.1")))
    if len(licenses) != 1:
        fail("the documented FFmpeg builds do not ship identical license files")
    license_summary, lgpl = licenses.pop()
    return [
        RULE, "FFmpeg", RULE, "", config["notice"].format(version=version), "",
        license_summary, "",
        RULE, "GNU Lesser General Public License, version 2.1", RULE, "", lgpl, "",
    ]


def section(title, groups):
    lines = [RULE, title, RULE, ""]
    for group in sorted(groups, key=lambda g: (sorted(g["ids"]), sorted(g["users"]))):
        lines.append(" OR ".join(sorted(group["ids"])) + ", for:")
        lines.extend(f"  {user}" for user in sorted(group["users"]))
        lines += ["", group["text"], "", "-" * 78, ""]
    return lines


def scalar_notice():
    directory = Path("crates/torrplay-server/assets/scalar")
    digest = (directory / "standalone.js.sha256").read_text(encoding="utf-8").split()[0]
    notice = (directory / "THIRD-PARTY-NOTICES.txt").read_text(encoding="utf-8").strip()
    if not notice.splitlines()[0].endswith(f", SHA-256 {digest}"):
        fail("the Scalar notices do not match the vendored bundle; run scripts/update-scalar.sh")
    return [RULE, "Scalar API reference", RULE, "", notice, ""]


def write_notices(out, header, groups, footer):
    rust = section("Rust crates", (group for group in groups.values() if group["users"]))
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text("\n".join(header + rust + footer), encoding="utf-8", newline="\n")
    print(out)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    options = parser.add_mutually_exclusive_group()
    options.add_argument("--android", action="store_true",
                         help="include the standalone Android app and its client")
    options.add_argument("--gpui-target", help="include the GPUI player for this Rust target")
    options.add_argument("--package-variants", action="store_true",
                         help="write the common and player notices into the output directory")
    args = parser.parse_args()
    config = tomllib.loads(Path("packaging/notices.toml").read_text(encoding="utf-8"))
    web_groups, versions = web_client(config["npm"])
    header = [
        "TorrPlay's third-party notices",
        "",
        "TorrPlay is distributed under the MIT License, in its license file beside",
        "this one. It includes the software below, under the licenses that follow.",
        "",
    ]
    header += ffmpeg_notices(config["ffmpeg"], versions)
    header += section("The web client's packages", web_groups)
    footer = scalar_notice()
    # Some packages' license files are the license's short notice alone, as
    # Video.js's, which refers to the whole text the license asks to give.
    apache = Path("LICENSES/Apache-2.0.txt").read_text(encoding="utf-8").strip("\n")
    footer += [RULE, "Apache License, version 2.0", RULE, "", apache, ""]

    # cargo-about reads the crates offline, from where Cargo puts them.
    if args.android:
        android = "android/Cargo.toml"
        groups = {}
        # cargo-about reads metadata for every target before filtering licenses.
        subprocess.run([command("cargo"), "fetch", "--locked", "--manifest-path", android],
                       check=True)
        for target in ("aarch64-linux-android", "x86_64-linux-android"):
            collect_crates([(android, ("--target", target, "--all-features"))], groups)
        write_notices(args.out, header, groups, footer)
        return

    manifests = [manifest for manifest, _ in MANIFESTS]
    if args.gpui_target or args.package_variants:
        manifests.append(PLAYER_MANIFEST)
    for manifest in manifests:
        subprocess.run([command("cargo"), "fetch", "--locked", "--manifest-path", manifest],
                       check=True)

    common = {}
    collect_crates(MANIFESTS, common)
    if args.package_variants:
        write_notices(args.out / NOTICE_FILENAME, header, common, footer)
        for target in PLAYER_TARGETS:
            groups = deepcopy(common)
            collect_crates([(PLAYER_MANIFEST, ("--target", target))], groups)
            write_notices(args.out / target / NOTICE_FILENAME, header, groups, footer)
        macos_targets = ("aarch64-apple-darwin", "x86_64-apple-darwin")
        collect_crates([(PLAYER_MANIFEST, ("--target", target)) for target in macos_targets], common)
        write_notices(args.out / "universal-apple-darwin" / NOTICE_FILENAME, header, common, footer)
    else:
        if args.gpui_target:
            collect_crates([(PLAYER_MANIFEST, ("--target", args.gpui_target))], common)
        write_notices(args.out, header, common, footer)


if __name__ == "__main__":
    main()
