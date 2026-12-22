#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Verify the rendered references and their coverage of the packaged CLI."""

import argparse
import base64
import gzip
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from dataclasses import dataclass, field
from html.parser import HTMLParser
from pathlib import Path

from reference_versions import desktop_bundle_version, msi_product_version

ROOT = Path(__file__).resolve().parents[1]
GENERATOR = ROOT / "scripts/build-reference.py"
SETTING_NAME = r"TORRPLAY_[A-Z0-9_]+"
CLIENT_TITLE = "TorrPlay Client Help"
CLIENT_SECTIONS = {"client-usage", "client-options", "client-connection", "troubleshooting"}
LINUX_CLIENT_SECTIONS = CLIENT_SECTIONS | {"player-choice"}
APPLICATION_SECTIONS = {"startup-settings", "options", "commands", "example"}
LINUX_APPLICATION_SECTIONS = APPLICATION_SECTIONS | {"offline-guide", "player-choice"}
MACOS_SECTIONS = APPLICATION_SECTIONS | {"startup-recovery", "player-choice"}
MSI_TITLE = "TorrPlay Service Help"
MSI_SECTIONS = CLIENT_SECTIONS | {"service-administration", "startup-settings", "options", "commands"}
GUIDE_SECTIONS = {"getting-started", "playback", "storage", "other-devices", "common-problems"}
SCREENSHOTS = {"help-shot-add", "help-shot-save", "help-shot-audio", "help-shot-stremio"}
EMBEDDED_FONT = re.compile(r"url\(data:font/woff2;base64,([A-Za-z0-9+/]+={0,2})\)")
RUSSIAN_TITLES = {
    "TorrPlay Help": "Справка TorrPlay",
    MSI_TITLE: "Справка по службе TorrPlay",
    CLIENT_TITLE: "Справка по клиенту TorrPlay",
}


@dataclass
class DefinitionList:
    terms: list[str] = field(default_factory=list)
    tag: str = ""
    text: list[str] | None = None


class ReferenceHTML(HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids = set()
        self.links = set()
        self.toc_links = set()
        self.body_links = set()
        self.terms = []
        self.definition_lists = []
        self.title = []
        self.header = []
        self.metadata = None
        self.language = None
        self.language_links = []
        self.favicons = []
        self.figure = None
        self.screenshots = set()
        self.in_toc = False
        self.in_main = False

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "link":
            prefix = "data:image/png;base64,"
            href = attrs.get("href") or ""
            if (set(attrs) != {"rel", "type", "href"} or attrs["rel"] != "icon"
                    or attrs["type"] != "image/png" or not href.startswith(prefix)):
                raise ValueError("the favicon must be an embedded PNG")
            self.favicons.append(base64.b64decode(href[len(prefix):], validate=True))
            return
        assert tag not in {"script", "iframe", "object", "embed", "template"}, tag
        assert not any(name == "srcset" or name.startswith("on") for name in attrs), tag
        assert "src" not in attrs or tag == "img", tag
        if tag == "nav":
            self.in_toc = True
        if tag == "html":
            self.language = attrs.get("lang")
        if tag == "title":
            self.metadata = self.title
        if tag == "header" and not self.in_main:
            self.metadata = self.header
        if tag == "main":
            self.in_main = True
        if self.in_main:
            assert "hidden" not in attrs, f"hidden reference content: {tag}"
            if tag == "figure":
                self.figure = attrs.get("id")
            if "style" in attrs:
                # Pandoc represents Markdown table alignment as inline CSS.
                style = (attrs["style"] or "").strip()
                assert tag in {"th", "td"} and re.fullmatch(
                    r"text-align:\s*(?:left|center|right)\s*;?", style
                ), f"unexpected inline style on {tag}: {style}"
            if tag == "dl":
                self.definition_lists.append(DefinitionList())
            if tag in {"dt", "dd"} and self.definition_lists:
                definition = self.definition_lists[-1]
                if tag == "dt" and definition.tag == "dd":
                    definition.terms.clear()
                definition.tag = tag
                definition.text = []
        if tag == "img":
            prefix = "data:image/webp;base64,"
            source = attrs.get("src") or ""
            if not source.startswith(prefix) or not (attrs.get("alt") or "").strip():
                raise ValueError("screenshots require embedded WebP data and alt text")
            data = base64.b64decode(source[len(prefix):], validate=True)
            if len(data) < 16 or data[:4] != b"RIFF" or data[8:12] != b"WEBP":
                raise ValueError("invalid WebP screenshot")
            if self.figure not in SCREENSHOTS or self.figure in self.screenshots:
                raise ValueError(f"unexpected or repeated screenshot {self.figure!r}")
            self.screenshots.add(self.figure)
        if "id" in attrs:
            anchor = attrs["id"]
            assert anchor not in self.ids, f"duplicate id {anchor}"
            self.ids.add(anchor)
        if "href" in attrs:
            link = attrs["href"]
            if tag == "a" and (link, attrs.get("lang"), attrs.get("hreflang")) in {
                ("ru/index.html", "ru", "ru"), ("../index.html", "en-US", "en-US"),
            }:
                self.language_links.append(link)
                return
            assert link.startswith("#"), f"nonlocal link {link}"
            self.links.add(link[1:])
            if self.in_toc:
                self.toc_links.add(link[1:])
            if self.in_main:
                self.body_links.add(link[1:])

    def handle_data(self, data):
        if self.metadata is not None:
            self.metadata.append(data)
        for definition in self.definition_lists:
            if definition.text is not None:
                definition.text.append(data)

    def handle_endtag(self, tag):
        if tag == "nav":
            self.in_toc = False
        if tag == "title" or (tag == "header" and not self.in_main):
            self.metadata = None
        if self.definition_lists:
            definition = self.definition_lists[-1]
            if tag == definition.tag and definition.text is not None:
                text = "".join(definition.text).strip()
                if tag == "dt":
                    definition.terms.append(text)
                elif text:
                    self.terms.extend(definition.terms)
                    definition.terms.clear()
                definition.text = None
            if tag == "dl":
                self.definition_lists.pop()
        if tag == "main":
            self.in_main = False
        if tag == "figure":
            self.figure = None


def generate(directory, *args):
    subprocess.run([sys.executable, GENERATOR, *args, directory], check=True, stdout=subprocess.DEVNULL)


def usage_names(usage):
    options = set(re.findall(r"(?<![\w-])(?:--[a-z0-9][a-z0-9-]*|-[a-zA-Z0-9])(?![\w-])", usage))
    variables = set(re.findall(rf"\b{SETTING_NAME}\b", usage))
    commands = set(re.findall(
        r"^(?:Usage:)?[ \t]+(torrplay(?: [a-z][a-z0-9-]*)+)(?![\w-])", usage, re.MULTILINE
    ))
    assert options, "no options found in CLI help"
    return options | variables | commands


def binary_usage_names(binary):
    return usage_names(subprocess.check_output([binary, "--help"], encoding="utf-8", timeout=15))


def setting_names(template):
    return set(re.findall(rf"^#?({SETTING_NAME})=", template, re.MULTILINE))


def template_settings(platform):
    template = (ROOT / f"packaging/{platform}/torrplay.env").read_text(encoding="utf-8")
    names = setting_names(template)
    assert names, f"{platform}: no template settings found"
    return names


def missing_names(terms, names):
    text = "\n".join(" ".join(term.split()) for term in terms)
    return {name for name in names if not re.search(rf"(?<![\w-]){re.escape(name)}(?![\w-])", text)}


def check_names(terms, names, label):
    missing = missing_names(terms, names)
    assert not missing, f"{label}: missing reference entries for {', '.join(sorted(missing))}"


def man_text(roff):
    return subprocess.run(
        ["groff", "-man", "-Tutf8", "-P-c", "-P-b", "-P-u", "-rLL=120n"],
        input=roff,
        encoding="utf-8",
        stdout=subprocess.PIPE,
        check=True,
    ).stdout


def man_terms(roff):
    # In Pandoc's man output, .TP starts a definition with the term on the
    # next line. Render the blocks together and ignore terms with no text below.
    parts = re.split(r"^\.(TP|TH|SH|SS|P|PP|LP)(?: [^\n]*)?\n", roff, flags=re.MULTILINE)
    blocks = [body for macro, body in zip(parts[1::2], parts[2::2]) if macro == "TP"]
    marker = "TORRPLAY-REFERENCE-DEFINITION"
    separator = f"\n.br\n.nf\n{marker}\n"
    rendered = man_text(".nf\n" + separator.join(blocks))
    entries = re.split(rf"^[ \t]*{marker}[ \t]*$", rendered, flags=re.MULTILINE)
    lines = [[line.strip() for line in entry.splitlines() if line.strip()] for entry in entries]
    return [entry[0] for entry in lines if len(entry) > 1]


def check_definition_coverage():
    parsed = ReferenceHTML()
    parsed.feed(
        "<main><!-- <dt>--hidden</dt> -->"
        "<dl><dt>--empty</dt><dd><!-- TODO --></dd>"
        "<dt><strong>--visible</strong></dt><dd>See --mentioned.</dd></dl></main>"
    )
    parsed.close()
    missing = {"--empty", "--hidden", "--mentioned"}
    names = missing | {"--visible"}
    assert missing_names(parsed.terms, names) == missing
    roff = ('.\\" .TP \\-\\-hidden\n.TP\n\\-\\-empty\n.\\" TODO\n'
            '.TP\n\\fB\\-\\-visible\\fR\nSee \\-\\-mentioned.\n')
    assert missing_names(man_terms(roff), names) == missing


def check_table_alignment():
    parsed = ReferenceHTML()
    parsed.feed(
        '<main><table><tr><th style="text-align: left;">Setting</th>'
        '<th style="text-align: right;">Default</th></tr>'
        '<tr><td style="text-align: left;">Cache</td>'
        '<td style="text-align: right;">128</td></tr></table></main>'
    )
    parsed.close()


def check_names_with_digits():
    usage = "Usage: torrplay backup-v2 [--ipv6-only]\n  -6  Use TORRPLAY_IPV6_ONLY\n"
    assert usage_names(usage) == {"torrplay backup-v2", "--ipv6-only", "-6", "TORRPLAY_IPV6_ONLY"}
    assert setting_names("#TORRPLAY_IPV6_ONLY=1\nTORRPLAY_V2=0\n") == {
        "TORRPLAY_IPV6_ONLY", "TORRPLAY_V2",
    }


def check_man_header(roff, name, version):
    command, section = name.rsplit(".", 1)
    title = command.upper().replace("-", r"\-")
    version = version.replace("-", r"\-").replace("~", r"\(ti")
    header = f'.TH "{title}" "{section}" "" "TorrPlay {version}" "TorrPlay Manual"'
    if header not in roff.splitlines():
        raise ValueError(f"{name}: expected man header {header}")


def check_fedora_man_content(service, settings):
    if ("sudo systemctl enable --now torrplay" not in service
            or "--add-service=torrplay" not in service
            or "reinstall reads the same file." not in settings
            or "ufw" in service or "purged" in settings):
        raise ValueError("the man pages must describe Fedora service settings and firewall behavior")


def check_man(directory, distribution, version, cli, client):
    first, second = directory / "first", directory / "second"
    args = ("man", "--distribution", distribution)
    for output in (first, second):
        generate(output, *args)
    pages = {}
    page_names = {
        "torrplay.1": cli,
        "torrplay.env.5": template_settings("linux"),
        "torrplay-client.1": client,
    }
    for name, names in page_names.items():
        page = (first / f"{name}.gz").read_bytes()
        assert page == (second / f"{name}.gz").read_bytes(), f"{name}: nondeterministic gzip"
        roff = gzip.decompress(page).decode("utf-8")
        check_man_header(roff, name, version)
        check_names(man_terms(roff), names, f"{distribution} {name}")
        pages[name] = " ".join(man_text(roff).split())
    check_connection_menu(pages["torrplay-client.1"], "en")
    service = pages["torrplay.1"]
    settings = pages["torrplay.env.5"]
    if distribution == "debian":
        assert "sudo ufw allow torrplay" in service and "file when it is purged" in settings
    else:
        check_fedora_man_content(service, settings)


def check_connection_menu(text, language):
    window, action = (("локального окна", "Подключиться к серверу") if language == "ru"
                      else ("local window", "Connect to Server"))
    if not re.search(rf"{window}[^.]*{action}", text):
        raise ValueError(f"{language}: explain where to connect from the local window")


def check_html_file(path, title, label, version, sections, language):
    page = path.read_text(encoding="utf-8")
    if re.search(r"@import|url\s*\(", EMBEDDED_FONT.sub("", page), re.IGNORECASE):
        raise ValueError(f"{path}: CSS resource references must be embedded fonts in offline Help")
    fonts = [base64.b64decode(data, validate=True) for data in EMBEDDED_FONT.findall(page)]
    expected_fonts = [
        (ROOT / "docs/reference/fonts" / f"onest-{subset}-wght-normal.woff2").read_bytes()
        for subset in ("cyrillic", "latin")
    ]
    if fonts != expected_fonts:
        raise ValueError(f"{path}: expected the two bundled Onest font subsets")
    font_license = (ROOT / "LICENSES/OFL-1.1.txt").read_text(encoding="utf-8").rstrip()
    if font_license not in page:
        raise ValueError(f"{path}: missing the bundled Onest license notice")
    parsed = ReferenceHTML()
    parsed.feed(page)
    parsed.close()
    if parsed.favicons != [(ROOT / "desktop/icons/help.png").read_bytes()]:
        raise ValueError(f"{path}: expected one embedded TorrPlay Help favicon")
    if "".join(parsed.title).strip() != title:
        raise ValueError(f"{path}: expected title {title!r}")
    header = " ".join("".join(parsed.header).split())
    version_label = "Версия" if language == "ru" else "Version"
    expected_header = f"{title} {version_label} {version} · {label}"
    if header != expected_header:
        raise ValueError(f"{path}: expected {expected_header!r}, found {header!r}")
    if missing_links := parsed.links - parsed.ids:
        raise ValueError(f"{path}: unresolved links {sorted(missing_links)}")
    if missing_sections := (sections | GUIDE_SECTIONS) - parsed.toc_links:
        raise ValueError(f"{path}: missing sections {sorted(missing_sections)}")
    if missing_screenshots := SCREENSHOTS - parsed.screenshots:
        raise ValueError(f"{path}: missing screenshots {sorted(missing_screenshots)}")
    if parsed.language != language:
        raise ValueError(f"{path}: expected document language {language}")
    language_link = "../index.html" if language == "ru" else "ru/index.html"
    if parsed.language_links != [language_link]:
        raise ValueError(f"{path}: expected one language link to {language_link}")
    return page, parsed


def check_html_pair(path, title, label, version, sections):
    english = check_html_file(path, title, label, version, sections, "en-US")
    russian = check_html_file(path.parent / "ru/index.html", RUSSIAN_TITLES[title], label,
                              version, sections, "ru")
    if english[1].toc_links != russian[1].toc_links:
        raise ValueError(f"{path}: English and Russian section anchors differ")
    return english, russian


def check_html(directory, target, title, label, sections, names, version, *, override=None):
    platform, edition, distribution = target
    args = ["html", "--platform", platform, "--edition", edition]
    if distribution:
        args += ["--distribution", distribution]
    if override is not None:
        args += ["--version", override]
    first, second = directory / "first", directory / "second"
    for output in (first, second):
        generate(output, *args)
    for path in ("help/index.html", "help/ru/index.html"):
        assert (first / path).read_bytes() == (second / path).read_bytes(), (target, path)
    for page, parsed in check_html_pair(first / "help/index.html", title, label, version, sections):
        if edition in {"client", "service"}:
            check_connection_menu(" ".join(page.split()), parsed.language)
        if edition == "application" or platform != "linux":
            settings_links = {"allowed-hosts", "download-directory", "listen-address", "log-format"}
            assert settings_links <= parsed.body_links, f"{target}: missing setting cross-links"
        if platform != "linux":
            for linux_detail in ("systemctl", "/etc/torrplay", "journalctl", "/var/lib/torrplay"):
                assert linux_detail not in page, f"{target}: unexpected {linux_detail}"
        assert str(ROOT) not in page, target
        check_names(parsed.terms, names, (target, parsed.language))


def check_debian_client_preflight(directory, version):
    original = directory / "first/help/index.html"
    command = [sys.executable, __file__, "--version", version, "--debian-client-help"]
    subprocess.run([*command, original], check=True, stdout=subprocess.DEVNULL)
    page = original.read_text(encoding="utf-8")
    fixture = directory / "network-css.html"
    for css in ('@import "https://example.invalid/help.css";',
                'body { background-image: url("https://example.invalid/help.png"); }'):
        fixture.write_text(page.replace("</head>", f"<style>{css}</style></head>", 1), encoding="utf-8")
        result = subprocess.run([*command, fixture], capture_output=True, encoding="utf-8", check=False)
        assert result.returncode == 1 and "CSS resource references" in result.stderr, css
    fixture = directory / "missing-language/index.html"
    fixture.parent.mkdir()
    fixture.write_text(page, encoding="utf-8")
    result = subprocess.run([*command, fixture], capture_output=True, encoding="utf-8", check=False)
    assert result.returncode == 1 and str(fixture.parent / "ru/index.html") in result.stderr
    russian = fixture.parent / "ru/index.html"
    russian.parent.mkdir()
    translation = (original.parent / "ru/index.html").read_text(encoding="utf-8")
    russian.write_text(translation.replace(f"Версия {version} ·", "Версия 0.0.0 ·", 1), encoding="utf-8")
    result = subprocess.run([*command, fixture], capture_output=True, encoding="utf-8", check=False)
    assert result.returncode == 1 and str(russian) in result.stderr and "0.0.0" in result.stderr
    for source in ('relative.webp', 'https://example.invalid/network.webp'):
        fixture.write_text(re.sub(r'<img src="[^"]+"', f'<img src="{source}"', page, count=1),
                           encoding="utf-8")
        result = subprocess.run([*command, fixture], capture_output=True, encoding="utf-8", check=False)
        assert result.returncode == 1 and "embedded WebP data" in result.stderr, source


def check_fedora_references(directory, version):
    check_html_pair(directory / "help/index.html", CLIENT_TITLE, "Linux (Fedora)", version, LINUX_CLIENT_SECTIONS)
    pages = {}
    for name in ("torrplay.1", "torrplay.env.5", "torrplay-client.1"):
        with gzip.open(directory / "man" / f"{name}.gz", "rt", encoding="utf-8") as page:
            roff = page.read()
        check_man_header(roff, name, version)
        pages[name] = " ".join(man_text(roff).split())
    check_fedora_man_content(pages["torrplay.1"], pages["torrplay.env.5"])
    print(f"Verified Linux (Fedora) references {version} at {directory}.")


def check_windows_unicode_path(directory, installer, version):
    generated = directory / "first/help/index.html"
    installed = directory / "TorrPlay Média 雪/index.html"
    installed.parent.mkdir()
    installed.write_bytes(generated.read_bytes())
    (installed.parent / "ru").mkdir()
    (installed.parent / "ru/index.html").write_bytes((generated.parent / "ru/index.html").read_bytes())
    output = subprocess.check_output(
        [sys.executable, __file__, f"--{installer}-help", installed, "--version", version],
        env={**os.environ, "PYTHONIOENCODING": "cp1252:strict"},
    )
    assert f"Verified Windows ({installer.upper()}) help".encode() in output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--torrplay", type=Path, help="built torrplay executable")
    parser.add_argument("--client", type=Path, help="built torrplay-client executable")
    packaged_help = parser.add_mutually_exclusive_group()
    packaged_help.add_argument("--debian-client-help", type=Path, help="check staged or installed Debian client HTML")
    packaged_help.add_argument("--linux-application-help", type=Path, help="check staged or packaged standalone Linux HTML")
    packaged_help.add_argument("--fedora-references", type=Path, help="check staged Fedora man pages and HTML")
    packaged_help.add_argument("--macos-help", type=Path, help="check staged or bundled macOS application HTML")
    packaged_help.add_argument("--nsis-help", type=Path, help="check staged or installed NSIS application HTML")
    packaged_help.add_argument("--msi-help", type=Path, help="check staged or installed MSI service HTML")
    parser.add_argument(
        "--version", help="expected reference version, including the package release for Linux service packages"
    )
    args = parser.parse_args()
    if path := (args.debian_client_help or args.linux_application_help or args.fedora_references
                or args.macos_help or args.nsis_help or args.msi_help):
        if args.torrplay or args.client:
            parser.error("packaged help checks do not take executable paths")
        if args.fedora_references:
            if not args.version:
                parser.error("--fedora-references requires --version")
            check_fedora_references(path, args.version)
            return
        if args.debian_client_help:
            if not args.version:
                parser.error("--debian-client-help requires --version")
            title, label, sections = CLIENT_TITLE, "Linux (Debian)", LINUX_CLIENT_SECTIONS
            version = args.version
        elif args.msi_help:
            title, label, sections = MSI_TITLE, "Windows (MSI)", MSI_SECTIONS
            version = msi_product_version(args.version or desktop_bundle_version(ROOT))
        elif args.linux_application_help:
            title, label, sections = "TorrPlay Help", "Linux", LINUX_APPLICATION_SECTIONS
            version = args.version or desktop_bundle_version(ROOT)
        else:
            title = "TorrPlay Help"
            label, sections = ("macOS", MACOS_SECTIONS) if args.macos_help else (
                "Windows (NSIS)", APPLICATION_SECTIONS)
            version = args.version or desktop_bundle_version(ROOT)
        check_html_pair(path, title, label, version, sections)
        sys.stdout.reconfigure(errors="backslashreplace")
        print(f"Verified {label} help {version} at {path}.")
        return
    if args.version:
        parser.error("--version requires a packaged reference to check")
    if bool(args.torrplay) != bool(args.client):
        parser.error("supply both executables to check CLI coverage")
    check_names_with_digits()
    check_definition_coverage()
    check_table_alignment()
    cli = binary_usage_names(args.torrplay.resolve()) if args.torrplay else set()
    client = binary_usage_names(args.client.resolve()) if args.client else set()
    if args.torrplay:
        assert len(cli) > 20 and len(client) >= 5, "too few names in the CLI usage"
    desktop = cli - {"torrplay service"}
    with (ROOT / "crates/torrplay/Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["package"]["version"]
    with tempfile.TemporaryDirectory(prefix="torrplay-reference-") as scratch:
        directory = Path(scratch)
        for distribution in ("debian", "fedora"):
            check_man(directory / f"man-{distribution}", distribution, version, cli, client)
        msi = (("windows", "service", None), MSI_TITLE, "Windows (MSI)", MSI_SECTIONS,
               cli | client | template_settings("windows"))
        targets = [
            (("macos", "application", None), "TorrPlay Help", "macOS",
             MACOS_SECTIONS, desktop | template_settings("macos")),
            (("windows", "application", None), "TorrPlay Help", "Windows (NSIS)",
             APPLICATION_SECTIONS, desktop | template_settings("windows")),
            (("linux", "application", None), "TorrPlay Help", "Linux",
             LINUX_APPLICATION_SECTIONS, desktop),
            msi,
        ]
        for distribution in ("debian", "fedora"):
            targets.append((("linux", "client", distribution), CLIENT_TITLE,
                            f"Linux ({distribution.title()})", LINUX_CLIENT_SECTIONS, client))
        bundle_version = desktop_bundle_version(ROOT)
        msi_version = msi_product_version(bundle_version)
        for target, title, label, sections, names in targets:
            target_version = version if target[1] == "client" else bundle_version
            if target == msi[0]:
                target_version = msi_version
            check_html(directory / "-".join(part for part in target if part),
                       target, title, label, sections, names, target_version)
        check_debian_client_preflight(directory / "linux-client-debian", version)
        check_windows_unicode_path(directory / "windows-application", "nsis", bundle_version)
        check_windows_unicode_path(directory / "windows-service", "msi", msi_version)
        fixture_release = "2.3.5" if msi_version.startswith("2.3.4") else "2.3.4"
        fixture_version = f"{fixture_release}.7"
        check_html(directory / "msi-version-override", *msi, fixture_version, override=f"{fixture_release}-7")
        check_windows_unicode_path(directory / "msi-version-override", "msi", f"{fixture_release}-7")
        override_page = directory / "msi-version-override/first/help/index.html"
        result = subprocess.run(
            [sys.executable, __file__, "--msi-help", override_page],
            capture_output=True, encoding="utf-8", check=False,
        )
        assert result.returncode == 1 and f"expected '{MSI_TITLE} Version {msi_version}" in result.stderr
    print("Verified deterministic man pages and offline HTML for every target.")
    if args.torrplay:
        print("Verified reference coverage against both packaged executables.")
    else:
        print("CLI coverage skipped because no executables were supplied.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as error:
        sys.exit(f"check-reference: {error}")
