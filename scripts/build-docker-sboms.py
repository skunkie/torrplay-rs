#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Build SPDX documents from the tested Docker runtime inventory and bundled dependencies."""

import csv
import json
import os
import re
import runpy
import subprocess
import sys
import tomllib
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import quote

TARGETS = {"amd64": "x86_64-unknown-linux-gnu", "arm64": "aarch64-unknown-linux-gnu"}


def command(*args):
    return subprocess.check_output(args, text=True).strip()


def web_packages():
    notices = runpy.run_path(str(Path(__file__).with_name("build-notices.py")))
    config = tomllib.loads(Path("packaging/notices.toml").read_text())
    versions = {}
    packages = set()
    for name, path in notices["npm_packages"](config["npm"]):
        version = json.loads((path / "package.json").read_text())["version"]
        versions[name] = version
        packages.add(("npm", name, version, "", "NOASSERTION"))
    if not packages:
        raise ValueError("empty web dependency inventory")
    notices["ffmpeg_notices"](config["ffmpeg"], versions)
    return packages | bundled_web_packages(config["ffmpeg"], notices["scalar_bundle_notice"]())


def bundled_web_packages(ffmpeg, scalar_notice):
    scalar = re.match(r"Scalar standalone bundle (\S+), SHA-256 [0-9a-f]{64}$", scalar_notice, re.MULTILINE)
    source = re.search(r"^Source: (https://github\.com/scalar/scalar/tree/[0-9a-f]{40})$",
                       scalar_notice, re.MULTILINE)
    if scalar is None or source is None:
        raise ValueError("the Scalar notice must record the bundle version and source revision")
    revision = ffmpeg["source_revision"]
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("the FFmpeg notice must record the full source revision")
    return {
        ("npm", "@scalar/api-reference", scalar[1], "", source[1]),
        ("github", "ffmpeg/ffmpeg", revision, "", f"https://github.com/FFmpeg/FFmpeg/archive/{revision}.tar.gz"),
    }


def rust_packages(target):
    tree = command("cargo", "tree", "--locked", "-p", "torrplay", "--target", target,
                   "--edges", "normal", "--prefix", "none")
    packages = set()
    for line in tree.splitlines():
        match = re.match(r"^(\S+) v(\S+)", line)
        if not match:
            raise ValueError(f"unexpected Cargo tree output: {line}")
        packages.add(("cargo", *match.groups(), "", "NOASSERTION"))
    return packages


def runtime_packages(path):
    with path.open() as source:
        packages = {("deb", row["package"], row["version"], row["architecture"], "NOASSERTION")
                    for row in csv.DictReader(source, dialect="excel-tab")}
    if not packages:
        raise ValueError(f"empty runtime package inventory: {path}")
    return packages


def spdx_package(identifier, name, version):
    return {"SPDXID": identifier, "name": name, "versionInfo": version,
            "downloadLocation": "NOASSERTION", "filesAnalyzed": False,
            "licenseConcluded": "NOASSERTION", "licenseDeclared": "NOASSERTION",
            "copyrightText": "NOASSERTION"}


def sbom(release, arch, components, created):
    repository = os.environ["GITHUB_REPOSITORY"]
    image = f"ghcr.io/{repository.lower()}"
    manifest = release["platforms"][arch]["build"]["manifest_digest"]
    root = spdx_package("SPDXRef-Image", image, release["version"])
    root["checksums"] = [{"algorithm": "SHA256", "checksumValue": manifest.removeprefix("sha256:")}]
    root["primaryPackagePurpose"] = "CONTAINER"
    packages = [root]
    relationships = []
    for number, (kind, name, version, architecture, source) in enumerate(sorted(components), 1):
        identifier = f"SPDXRef-Package-{number}"
        package = spdx_package(identifier, name, version)
        package["downloadLocation"] = source
        namespace = "ubuntu/" if kind == "deb" else ""
        qualifiers = f"?arch={quote(architecture)}&distro=ubuntu-24.04" if architecture else ""
        purl = f"pkg:{kind}/{namespace}{quote(name, safe='/')}@{quote(version, safe='')}{qualifiers}"
        package["externalRefs"] = [{"referenceCategory": "PACKAGE-MANAGER",
                                    "referenceType": "purl", "referenceLocator": purl}]
        packages.append(package)
        relationships.append({"spdxElementId": root["SPDXID"], "relationshipType": "CONTAINS",
                              "relatedSpdxElement": identifier})
    return {"spdxVersion": "SPDX-2.3", "SPDXID": "SPDXRef-DOCUMENT", "dataLicense": "CC0-1.0",
            "name": f"TorrPlay {release['version']} linux/{arch}",
            "documentNamespace": f"https://github.com/{repository}/sbom/{manifest}",
            "creationInfo": {"created": created, "creators": ["Tool: TorrPlay Docker SBOM generator"]},
            "documentDescribes": [root["SPDXID"]], "packages": packages, "relationships": relationships}


def main(root):
    release = json.loads((root / "release" / "release-record.json").read_text())
    created = datetime.fromtimestamp(int(command("git", "show", "-s", "--format=%ct", "HEAD")),
                                     tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    web = web_packages()
    for arch, target in TARGETS.items():
        components = web | rust_packages(target) | runtime_packages(root / "images" / arch / "ubuntu-sources.tsv")
        document = sbom(release, arch, components, created)
        (root / "release" / f"{arch}.spdx.json").write_text(
            json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )


if __name__ == "__main__":
    main(Path(sys.argv[1]))
