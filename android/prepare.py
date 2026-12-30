# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Apply TorrPlay's Android sources to the pinned Tauri CLI template."""
from hashlib import sha256
from pathlib import Path
from urllib.request import urlopen
from shutil import copy2, copytree
from argparse import ArgumentParser
import tomllib

from kotlin_sources import PACKAGE, prepare_binding_directory, sync_kotlin


GRADLE_SHA256 = "9c0f7faeeb306cb14e4279a3e084ca6b596894089a0638e68a07c945a32c9e14"


def wrapper_properties(source: str) -> str:
    """Pin fresh projects and reject stale or ambiguous generated wrappers."""
    lines = [line.strip() for line in source.splitlines()]
    urls = [line for line in lines if line.startswith("distributionUrl")]
    if len(urls) != 1 or not urls[0].endswith("/gradle-9.6.1-bin.zip"):
        raise RuntimeError("Review the Gradle wrapper before changing the Tauri CLI")
    key = "distributionSha256Sum"
    expected = f"{key}={GRADLE_SHA256}"
    pins = [line for line in lines if line.startswith(key)]
    if not pins:
        return source.rstrip() + "\n" + expected + "\n"
    if pins != [expected]:
        raise RuntimeError("Unexpected Gradle distribution checksum")
    return source


def application_build(source: str, version: str, artifact: str) -> str:
    template = source.split("// TorrPlay Android")[0].rstrip()
    # The CLI generates the application block and compiler targets. Accept
    # both a fresh project and one already prepared for another ABI.
    for old, new, count in (
        ("\nandroid {", "\nextensions.configure<com.android.build.api.dsl.ApplicationExtension> {", 1),
        ("JavaVersion.VERSION_1_8", "JavaVersion.VERSION_17", 2),
        ("JvmTarget.JVM_1_8", "JvmTarget.JVM_17", 1),
    ):
        if template.count(old) == count and new not in template:
            template = template.replace(old, new)
        elif old in template or template.count(new) != count:
            raise ValueError(f"Review the Tauri Gradle template for {old.strip()}")
    return template + r"""
// TorrPlay Android
extensions.configure<com.android.build.api.dsl.ApplicationExtension> {
    ndkVersion = "27.3.13750724"
    defaultConfig.versionName = "%s"
    buildTypes.getByName("debug").applicationIdSuffix = ".test"
    lint {
        abortOnError = true
        fatal += setOf("DataExtractionRules", "MonochromeLauncherIcon")
    }
}
kotlin {
    compilerOptions {
        allWarningsAsErrors.set(true)
    }
}
dependencies {
    implementation(files("%s"))
}

""" % (version, artifact) + NOTICE_TASK


# Shared with the isolated Gradle regression in check_notice_inventory.py.
NOTICE_TASK = r"""tasks.register("runtimeNoticeInventory") {
    // Only the inventory invocation supplies noticeVariant. Capture project
    // state during configuration and resolve dependencies when the task runs.
    val ownerPath = project.path
    val inventory = layout.projectDirectory.file("runtime-notices.tsv").asFile
    val incoming = providers.gradleProperty("noticeVariant").orNull?.let { variant ->
        configurations.getByName(variant + "RuntimeClasspath").incoming
    }
    doLast {
        val runtime = requireNotNull(incoming) { "Supply -PnoticeVariant for runtimeNoticeInventory" }
        val rows = mutableSetOf<String>()
        for (component in runtime.resolutionResult.allComponents) {
            val id = component.id
            if (id is org.gradle.api.artifacts.component.ProjectComponentIdentifier && id.projectPath != ownerPath) {
                rows.add(id.displayName + "\t")
            }
        }
        val external = runtime.artifactView {
            componentFilter { it !is org.gradle.api.artifacts.component.ProjectComponentIdentifier }
        }
        for (artifact in external.artifacts.artifacts) {
            val id = artifact.id.componentIdentifier
            val label = if (id is org.gradle.api.artifacts.component.ModuleComponentIdentifier) {
                "${id.group}:${id.module}:${id.version}"
            } else artifact.file.name
            rows.add(label + "\t" + artifact.file.absolutePath)
        }
        inventory.writeText(rows.sorted().joinToString("\n"))
    }
}
"""


def gradle_properties(source: str) -> str:
    # Tauri ships consumer-rules.pro. Fail if a dependency omits its rules.
    # Keep the external Kotlin plugin and legacy DSL flags for tauri-android.
    return "".join(
        line for line in source.splitlines(keepends=True)
        if line.strip() != "android.proguard.failOnMissingFiles=false"
    )


def prepare(bindings: Path | None = None) -> None:
    root = Path(__file__).resolve().parent
    app = root / "gen/android/app"
    main = app / "src/main"
    native = root / "native"
    assets = main / "assets"
    assets.mkdir(exist_ok=True)
    copy2(root.parent / "LICENSES/MIT.txt", assets)
    copy2(root / "target/notices/THIRD-PARTY-NOTICES.txt", assets)
    sync_kotlin(native, PACKAGE)
    if bindings is not None:
        prepare_binding_directory(bindings, PACKAGE / "generated")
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
    version = tomllib.loads((root / "Cargo.toml").read_text())["package"]["version"]
    build.write_text(application_build(build.read_text(), version, artifact))
    settings = app.parent / "gradle.properties"
    settings.write_text(gradle_properties(settings.read_text()))
    copy2(native / "torrplay.pro", app)

    wrapper = app.parent / "gradle/wrapper/gradle-wrapper.properties"
    wrapper.write_text(wrapper_properties(wrapper.read_text()))


if __name__ == "__main__":
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("bindings", nargs="?", type=Path, help="Cargo output directory before a native build")
    prepare(parser.parse_args().bindings)
