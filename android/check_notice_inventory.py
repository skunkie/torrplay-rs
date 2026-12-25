# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Exercise the production notice task without Android plugin warnings."""

from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from zipfile import ZipFile

from prepare import NOTICE_TASK


def check_inventory(gradle: Path) -> None:
    with TemporaryDirectory() as directory:
        root = Path(directory).resolve()
        (root / "settings.gradle.kts").write_text(
            'rootProject.name = "notice-test"\ninclude(":app", ":library")\n'
        )
        library = root / "library"
        library.mkdir()
        (library / "build.gradle.kts").write_text('configurations.create("default")\n')
        app = root / "app"
        app.mkdir()
        module = root / "repo/example/widget/1"
        module.mkdir(parents=True)
        (module / "widget-1.pom").write_text(
            "<project><modelVersion>4.0.0</modelVersion><groupId>example</groupId>"
            "<artifactId>widget</artifactId><version>1</version></project>"
        )
        jar = module / "widget-1.jar"
        aar = app / "local.aar"
        for path in (jar, aar):
            with ZipFile(path, "w") as archive:
                archive.writestr("NOTICE", "Fixture attribution")

        (app / "build.gradle.kts").write_text("""
repositories { maven { url = uri("../repo") } }
configurations.create("testDebugRuntimeClasspath")
dependencies {
    add("testDebugRuntimeClasspath", project(":library"))
    add("testDebugRuntimeClasspath", "example:widget:1")
    add("testDebugRuntimeClasspath", files("local.aar"))
}
""" + NOTICE_TASK)
        subprocess.run(
            [gradle.resolve(), "--offline", "--no-daemon", "--no-configuration-cache",
             "--warning-mode", "fail", "-PnoticeVariant=testDebug", ":app:runtimeNoticeInventory"],
            cwd=root, check=True, timeout=300,
        )
        rows = (app / "runtime-notices.tsv").read_text().splitlines()
        expected = sorted([f"example:widget:1\t{jar}", f"local.aar\t{aar}", "project ':library'\t"])
        if rows != expected:
            raise AssertionError(f"Expected {expected!r}, got {rows!r}")


if __name__ == "__main__":
    check_inventory(Path(sys.argv[1]))
