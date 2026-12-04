#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Assemble and render the packaged TorrPlay references with pinned Pandoc."""

import argparse
import base64
import gzip
import io
import json
import os
import re
import subprocess
import sys
import tomllib
from html import escape
from pathlib import Path

from reference_versions import desktop_bundle_version, msi_product_version

ROOT = Path(__file__).resolve().parents[1]
REFERENCE = ROOT / "docs/reference"
HELP_ICON = ROOT / "desktop/icons/help.png"
PANDOC_VERSION = "3.12.1"
MAN_PAGES = ("torrplay.1", "torrplay.env.5", "torrplay-client.1")
DISTRIBUTIONS = ("debian", "fedora")
HTML_TARGETS = {
    ("macos", "application", None): ("macos-application", "TorrPlay Help", "macOS"),
    ("windows", "application", None): (
        "windows-application", "TorrPlay Help", "Windows (NSIS)"
    ),
    ("windows", "service", None): (
        "windows-service", "TorrPlay Service Help", "Windows (MSI)"
    ),
    ("linux", "application", None): ("linux-application", "TorrPlay Help", "Linux"),
    ("linux", "client", "debian"): (
        "linux-client", "TorrPlay Client Help", "Linux (Debian)"
    ),
    ("linux", "client", "fedora"): (
        "linux-client", "TorrPlay Client Help", "Linux (Fedora)"
    ),
}
RUSSIAN_TITLES = {
    "application": "Справка TorrPlay",
    "service": "Справка по службе TorrPlay",
    "client": "Справка по клиенту TorrPlay",
}
INCLUDE = re.compile(r"^<!-- include: ([a-z.{}-]+) -->$", re.MULTILINE)
LICENSE_HEADER = re.compile(r"\A<!--\nSPDX-FileCopyrightText:.*?\n-->\n\n", re.DOTALL)


def assemble(source, selections, *, fragments=REFERENCE / "fragments", parents=()):
    if source in parents:
        raise ValueError(f"reference fragment cycle at {source.name}")
    markdown = LICENSE_HEADER.sub("", source.read_text(encoding="utf-8"), count=1)

    def include(match):
        name = match[1]
        for key, value in selections.items():
            if value is not None:
                name = name.replace("{" + key + "}", value)
        if not re.fullmatch(r"[a-z-]+\.md", name):
            raise ValueError(f"invalid reference fragment name {name!r} in {source.name}")
        return assemble(fragments / name, selections, fragments=fragments,
                        parents=(*parents, source)).rstrip()

    assembled = INCLUDE.sub(include, markdown)
    if "<!-- include:" in assembled:
        raise ValueError(f"invalid reference fragment directive in {source.name}")
    return assembled


def package_version(platform, edition):
    if edition == "application" or platform == "windows":
        return desktop_bundle_version(ROOT)
    with (ROOT / "crates/torrplay/Cargo.toml").open("rb") as manifest:
        return tomllib.load(manifest)["package"]["version"]


def cli():
    parser = argparse.ArgumentParser(description=__doc__)
    formats = parser.add_subparsers(dest="format", required=True)
    man = formats.add_parser("man", help="generate the three gzip-compressed man pages")
    man.add_argument("--distribution", choices=DISTRIBUTIONS, default="debian")
    html = formats.add_parser("html", help="generate the English and Russian offline guides")
    html.add_argument("--platform", choices=("macos", "windows", "linux"), required=True)
    html.add_argument("--edition", choices=("application", "service", "client"), required=True)
    html.add_argument("--distribution", choices=DISTRIBUTIONS)
    html.add_argument("--client-mode", choices=("local",), default="local",
                      help="connection mode supported by the packaged client")
    for command in (man, html):
        command.add_argument("out_dir", type=Path)
        command.add_argument("--version", help="override the version from the package configuration")
        command.add_argument("--markdown", action="store_true",
                             help="write the assembled Markdown for review or checks")
    args = parser.parse_args()
    platform = None
    if args.format == "html":
        platform = args.platform
        target = (platform, args.edition, args.distribution)
        if target not in HTML_TARGETS:
            parser.error("unsupported platform, edition, and distribution combination")
    edition = args.edition if args.format == "html" else None
    version = args.version if args.version is not None else package_version(platform, edition)
    pattern = r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?"
    if args.format == "man" or platform == "linux":
        pattern = r"[0-9]+\.[0-9]+\.[0-9]+(?:[~+-][0-9A-Za-z.+~-]+)?"
    if not re.fullmatch(pattern, version):
        parser.error("version must be a package version such as 0.1.0")
    if platform == "windows" and args.edition == "service":
        version = msi_product_version(version)
    return args, version


def render(pandoc, markdown, *options):
    return subprocess.run(
        [pandoc, "--from=markdown", "--standalone", "--eol=lf", *options],
        input=markdown.encode("utf-8"),
        stdout=subprocess.PIPE,
        check=True,
    ).stdout


def main():
    args, version = cli()
    pandoc = os.getenv("PANDOC", "pandoc")
    if not args.markdown:
        banner = subprocess.check_output([pandoc, "--version"], encoding="utf-8")
        if banner.splitlines()[:1] != [f"pandoc {PANDOC_VERSION}"]:
            raise ValueError(f"expected Pandoc {PANDOC_VERSION} from {pandoc}")

    selections = {"distribution": args.distribution}
    if args.format == "man":
        for name in MAN_PAGES:
            markdown = assemble(ROOT / "docs/man" / f"{name}.md", selections)
            if args.markdown:
                content = markdown.encode("utf-8")
                path = args.out_dir / f"{name}.md"
            else:
                roff = render(pandoc, markdown, "--to=man", f"--metadata=footer:TorrPlay {version}")
                compressed = io.BytesIO()
                with gzip.GzipFile(filename="", fileobj=compressed, mode="wb", mtime=0) as stream:
                    stream.write(roff)
                content = compressed.getvalue()
                path = args.out_dir / f"{name}.gz"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            print(path)
    else:
        source, title, platform = HTML_TARGETS[(args.platform, args.edition, args.distribution)]
        selections["client-mode"] = args.client_mode
        # Embed the shared client icon paths in each standalone file.
        icon_path = ROOT / "client/src/components/shared-icon-paths.json"
        icons = json.loads(icon_path.read_text(encoding="utf-8")) if not args.markdown else {}
        favicon = base64.b64encode(HELP_ICON.read_bytes()).decode("ascii") if not args.markdown else ""
        font_license = (
            (ROOT / "LICENSES/OFL-1.1.txt").read_text(encoding="utf-8").rstrip()
            if not args.markdown else ""
        )
        for locale, sources, directory, localized_title in (
            ("en-US", REFERENCE, args.out_dir / "help", title),
            ("ru", REFERENCE / "ru", args.out_dir / "help/ru", RUSSIAN_TITLES[args.edition]),
        ):
            markdown = assemble(sources / f"{source}.md", selections, fragments=sources / "fragments")
            directory.mkdir(parents=True, exist_ok=True)
            if args.markdown:
                path = directory / "index.md"
                path.write_text(markdown, encoding="utf-8", newline="\n")
            else:
                content = render(
                    pandoc, markdown, "--to=html5", "--toc", "--embed-resources",
                    "--resource-path=" + os.pathsep.join(map(str, (
                        REFERENCE / "screenshots" / locale, REFERENCE / "fonts",
                    ))),
                    f"--template={REFERENCE / 'help.html'}",
                    f"--variable=title={localized_title}", f"--variable=lang={locale}",
                    f"--variable=platform={platform}", f"--variable=version={version}",
                    f"--variable=onest-license={font_license}",
                    f"--variable=help-favicon={favicon}",
                    *(f"--variable=icon-{name}={escape(value)}" for name, value in icons.items()),
                    *(["--variable=russian:true"] if locale == "ru" else []),
                )
                path = directory / "index.html"
                path.write_bytes(content)
            print(path)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"build-reference: {error}")
