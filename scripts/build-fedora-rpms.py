#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Stage Fedora references or build the service and client binary RPMs."""

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REFERENCES = ROOT / "target/reference/fedora"
LINUX = ROOT / "packaging/linux"
FEDORA_VERSION = "45"
PACKAGES = ("torrplay-service", "torrplay-client")


def package_versions():
    manifests = (ROOT / "crates/torrplay/Cargo.toml", ROOT / "desktop/Cargo.toml")
    service, client = (tomllib.loads(path.read_text(encoding="utf-8"))["package"]["version"]
                       for path in manifests)
    if service != client:
        raise ValueError("the service and client Cargo versions must match")
    version = service.split("+", 1)[0]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?", version):
        raise ValueError(f"unsupported Cargo version {service!r}")
    stable, separator, prerelease = version.partition("-")
    # RPM sorts '~' before the corresponding stable release.
    return service, stable + ("~" + prerelease.replace("-", ".") if separator else "")


def run(*args):
    subprocess.run(args, cwd=ROOT, check=True)


def query(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def stage_references(directory, version):
    generator = (sys.executable, ROOT / "scripts/build-reference.py")
    run(*generator, "man", "--distribution", "fedora", "--version", version, directory / "man")
    run(*generator, "html", "--platform", "linux", "--edition", "client",
        "--distribution", "fedora", "--version", version, directory)


def check_packages(service, client, arch, version):
    for package, path in zip(PACKAGES, (service, client), strict=True):
        identity = query("rpm", "-qp", "--qf", "%{NAME} %{ARCH} %{EVR}", path)
        if identity != f"{package} {arch} {version}":
            raise ValueError(f"{path.name}: unexpected RPM identity {identity!r}")
    requires = query("rpm", "-qpR", client).splitlines()
    isa = query("rpm", "--eval", "%{_isa}")
    if f"torrplay-service{isa} = {version}" not in requires:
        raise ValueError("the client RPM must require the matching service RPM")
    if not {"webkit2gtk4.1", "xdg-utils", "mpv >= 0.37.0", "mpv-libs", "vulkan-loader"}.issubset(requires):
        raise ValueError("the client RPM lacks required desktop or playback packages")
    service_requires = query("rpm", "-qpR", service).splitlines()
    if "firewalld-filesystem" not in service_requires or "firewalld" in service_requires:
        raise ValueError("the service RPM must require the firewall directory package")
    if any("webkit" in dep.lower() or "gstreamer" in dep.lower() or "torrplay-client" in dep
           or "mpv" in dep.lower() or "vulkan" in dep.lower()
           for dep in service_requires):
        raise ValueError("the service RPM has a desktop or playback dependency")
    if not any(provided.startswith("user(torrplay) = ")
               for provided in query("rpm", "-qp", "--provides", service).splitlines()):
        raise ValueError("the service RPM must provide its system account through sysusers.d")
    flags = query("rpm", "-qp", "--qf", "[%{FILENAMES}\t%{FILEFLAGS}\\n]", client)
    help_dir = "/usr/share/doc/torrplay-client/help"
    if not {f"{help_dir}/index.html\t0", f"{help_dir}/ru/index.html\t0"}.issubset(flags.splitlines()):
        raise ValueError("the client help must be installed even with RPM documentation excluded")
    player_dir = query("rpm", "--eval", "%{_libexecdir}") + "/torrplay-client"
    if not {f"{player_dir}/torrplayer\t0", f"{player_dir}/torrplay-mpv-surface\t0"}.issubset(flags.splitlines()):
        raise ValueError("the client RPM must include TorrPlayer and its renderer")


def package(output, cargo_version, version, release, references, settings_template):
    run(sys.executable, ROOT / "scripts/check-reference.py",
        "--fedora-references", references, "--version", f"{version}-{release}")
    if query("rpm", "--eval", "%{?fedora}") != FEDORA_VERSION:
        raise ValueError(f"build the RPMs in a Fedora {FEDORA_VERSION} environment")
    arch = query("rpm", "--eval", "%{_arch}")
    sources = {
        "torrplay": ROOT / "target/release/torrplay",
        "torrplay-client": ROOT / "desktop/target/client/release/torrplay-desktop",
        "torrplayer": ROOT / "target/linux-service-companion/torrplayer",
        "torrplay-mpv-surface": ROOT / "target/linux-service-companion/torrplay-mpv-surface",
        "icon.png": ROOT / "desktop/icons/icon.png",
        "help.png": ROOT / "desktop/icons/help.png",
        "torrplayer.png": ROOT / "desktop/icons/torrplayer.png",
        "index.html": references / "help/index.html",
        "help-ru.html": references / "help/ru/index.html",
        "MIT.txt": ROOT / "LICENSES/MIT.txt",
        "THIRD-PARTY-NOTICES.txt": ROOT / "target/notices/THIRD-PARTY-NOTICES.txt",
        "torrplay-client-THIRD-PARTY-NOTICES.txt": ROOT / "target/notices/torrplay-client/THIRD-PARTY-NOTICES.txt",
        "torrplay.env": settings_template,
    }
    sources.update((name, LINUX / name) for name in (
        "torrplay.service", "torrplay.sysusers", "torrplay.firewalld.xml",
        "org.torrplay.client.desktop", "org.torrplay.client.help.desktop",
        "org.torrplay.client.player.desktop",
    ))
    sources.update((name, references / "man" / name) for name in (
        "torrplay.1.gz", "torrplay.env.5.gz", "torrplay-client.1.gz",
    ))
    for name in ("torrplay", "torrplay-client"):
        if query(sources[name], "--version") != f"{name} {cargo_version}":
            raise ValueError(f"{sources[name]}: expected {name} {cargo_version}")
    # Keep the build off the host's /tmp and prevent stale inputs in the RPM tree.
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as directory:
        topdir = Path(directory)
        (topdir / "SOURCES").mkdir()
        for name, path in sources.items():
            shutil.copy2(path, topdir / "SOURCES" / name)
        run("rpmbuild", "-bb", "--define", f"_topdir {topdir}",
            "--define", f"_tmppath {topdir}", "--define", f"torrplay_version {version}",
            "--define", f"torrplay_release {release}", LINUX / "torrplay.spec")
        rpms = [topdir / "RPMS" / arch / f"{name}-{version}-{release}.{arch}.rpm"
                for name in PACKAGES]
        check_packages(*rpms, arch, f"{version}-{release}")
        for path in rpms:
            destination = output / path.name
            path.replace(destination)
            print(destination)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    stage = commands.add_parser("stage-references", help="generate the Fedora man pages and offline help")
    build = commands.add_parser("package", help="package the prebuilt binaries and references")
    build.add_argument("output", type=Path)
    build.add_argument("--settings-template", type=Path, default=LINUX / "torrplay.env",
                       help="source for the installed service settings template")
    for command in (stage, build):
        command.add_argument("--revision", type=int, default=1, help="positive RPM release revision")
    args = parser.parse_args()
    if args.revision < 1:
        parser.error("--revision must be positive")
    release = f"{args.revision}.fc{FEDORA_VERSION}"
    references = REFERENCES if args.revision == 1 else REFERENCES / f"revision-{args.revision}"
    cargo_version, version = package_versions()
    if args.command == "stage-references":
        stage_references(references, f"{version}-{release}")
    else:
        package(args.output.resolve(), cargo_version, version, release, references,
                args.settings_template.resolve())


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"build-fedora-rpms: {error}")
