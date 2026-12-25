# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Apply TorrPlay's Android sources to the pinned Tauri CLI template."""
from hashlib import sha256
from pathlib import Path
from urllib.request import urlopen
from shutil import copy2, copytree
import tomllib

from kotlin_sources import sync_kotlin

root = Path(__file__).resolve().parent
app = root / "gen/android/app"
main = app / "src/main"
native = root / "native"
assets = main / "assets"
assets.mkdir(exist_ok=True)
copy2(root.parent / "LICENSES/MIT.txt", assets)
copy2(root / "target/notices/THIRD-PARTY-NOTICES.txt", assets)
sync_kotlin(native, main / "java/org/torrplay/android")
copy2(native / "AndroidManifest.xml", main)
# The API 30 minimum allows one adaptive icon. A versioned copy left
# behind by an older project would take precedence over the current one.
for qualifier in ("mipmap-anydpi-v26", "mipmap-anydpi-v33"):
    (main / "res" / qualifier / "ic_launcher.xml").unlink(missing_ok=True)
copytree(native / "res", main / "res", dirs_exist_ok=True)
lock = tomllib.loads((root / "Cargo.lock").read_text())
version, = [p["version"] for p in lock["package"]
            if p["name"] == "rustls-platform-verifier-android"]
# This crate publishes its matching Java classes outside Maven Central.
# Pin the AAR as well as the Rust shim. The AAR has no Maven dependencies.
if version != "0.2.0":
    raise RuntimeError("Update the Android verifier checksum for the new Rust shim")
artifact = f"rustls-platform-verifier-{version}.aar"
verifier = app / artifact
if not verifier.exists():
    url = ("https://raw.githubusercontent.com/rustls/rustls-platform-verifier/"
           "maven-archive/android-release-support/maven/org/rustls/"
           f"rustls-platform-verifier/{version}/{artifact}")
    with urlopen(url, timeout=30) as response:
        data = response.read(1024 * 1024)
else:
    data = verifier.read_bytes()
if sha256(data).hexdigest() != "aa021794230fbc2f0be355999e2cf67398dd563de066a2e17001ffbd0b69101b":
    raise RuntimeError("Unexpected Android verifier checksum")
if not verifier.exists():
    verifier.write_bytes(data)
build = app / "build.gradle.kts"
template = build.read_text().split("// TorrPlay Android")[0].rstrip()
build.write_text(template + r"""
// TorrPlay Android
android {
    ndkVersion = "27.3.13750724"
    defaultConfig.versionName = "%s"
    buildTypes.getByName("debug").applicationIdSuffix = ".test"
}
dependencies {
    implementation(files("%s"))
}
""" % (tomllib.loads((root / "Cargo.toml").read_text())["package"]["version"], artifact))
copy2(native / "torrplay.pro", app)

wrapper = app.parent / "gradle/wrapper/gradle-wrapper.properties"
properties = wrapper.read_text()
if "gradle-9.6.1-bin.zip" not in properties:
    raise RuntimeError("Review the Gradle wrapper before changing the Tauri CLI")
if "distributionSha256Sum" not in properties:
    wrapper.write_text(properties + "\ndistributionSha256Sum="
                       "9c0f7faeeb306cb14e4279a3e084ca6b596894089a0638e68a07c945a32c9e14\n")
