# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Keep the profiler workflow's triggers and native checks aligned."""

from fnmatch import fnmatchcase
from pathlib import Path
import re
import unittest

WORKFLOW = Path(__file__).resolve().parents[2] / ".github/workflows/profiler-validation.yml"


def workflow_jobs():
    job_lines = WORKFLOW.read_text().split("\njobs:\n", 1)[1]
    parts = re.split(r"(?m)^  ([\w-]+):\n", job_lines)
    return dict(zip(parts[1::2], parts[2::2], strict=True))


class ProfilerWorkflowTest(unittest.TestCase):
    def test_validation_push_covers_integrations(self):
        workflow = WORKFLOW.read_text()
        trigger = workflow.split("  push:\n", 1)[1].split("  workflow_dispatch:", 1)[0]
        patterns = [
            line.strip().removeprefix("- ")
            for line in trigger.split("    paths:\n", 1)[1].splitlines()
            if line.strip().startswith("- ")
        ]
        for path in (
            ".github/actions/setup-web-client/action.yml",
            "bench/profiler/playback.py",
            "bench/profiler/check_listener.py",
            "crates/torrplay-profiler/src/listener.rs",
            "crates/torrplay/src/lib.rs",
            "crates/torrplay/src/service.rs",
            "crates/torrplay-bench/src/target.rs",
            "crates/torrplay-core/src/engine.rs",
            "crates/torrplay-engine/src/cache.rs",
            "crates/torrplay-fixtures/src/catalog.rs",
            "crates/torrplay-server/src/system.rs",
            "crates/torrplay-settings-file/src/lib.rs",
            "desktop/src/application.rs",
            "desktop/src/main.rs",
            "desktop/tauri.conf.json",
            "client/pnpm-lock.yaml",
            "scripts/test-windows-service.ps1",
            "scripts/windows-service-config.ps1",
            "scripts/windows-service.ps1",
            "scripts/windows-service-edition.ps1",
            "scripts/windows-offline-help.ps1",
            "packaging/windows/torrplay.env",
            "rust-toolchain.toml",
        ):
            with self.subTest(path=path):
                self.assertTrue(any(fnmatchcase(path, pattern) for pattern in patterns))
        macos_config = "packaging/macos/torrplay.env"
        self.assertFalse(any(fnmatchcase(macos_config, pattern) for pattern in patterns))

    def test_macos_and_debian_package_checks_require_manual_dispatch(self):
        jobs = workflow_jobs()
        for job in ("macos", "deb"):
            with self.subTest(job=job):
                self.assertIn("\n    if: github.event_name == 'workflow_dispatch'\n", jobs[job])

    def test_listener_checks_run_natively(self):
        jobs = workflow_jobs()
        for job, runner, target, arch in (
            ("macos", "macos-15", "aarch64-apple-darwin", "arm64"),
            ("linux-x64", "ubuntu-24.04", "x86_64-unknown-linux-gnu", "x86_64"),
        ):
            with self.subTest(job=job):
                self.assertIn(f"\n    runs-on: {runner}\n", jobs[job])
                self.assertIn(f'test "$(uname -m)" = {arch}', jobs[job])
                self.assertIn(f"check_listener.py --target {target} ", jobs[job])
        self.assertIn("name: profiler-macos-arm64-attempt-${{ github.run_attempt }}", jobs["macos"])

    def test_native_desktop_matrix_includes_both_linux_and_windows_architectures(self):
        desktop = workflow_jobs()["desktop"]
        for runner, target in (("ubuntu-24.04", "x86_64-unknown-linux-gnu"),
                               ("ubuntu-24.04-arm", "aarch64-unknown-linux-gnu"),
                               ("windows-latest", "x86_64-pc-windows-msvc"),
                               ("windows-11-arm", "aarch64-pc-windows-msvc")):
            self.assertIn(f"runner: {runner}\n            target: {target}\n", desktop)
        self.assertIn("desktop/Cargo.toml --features heap-profiling", desktop)
        self.assertIn('launch "desktop/target/$TARGET/release/torrplay-desktop"', desktop)
        self.assertIn('launch "desktop/target/$env:TARGET/release/torrplay-desktop.exe"', desktop)

    def test_macos_jobs_provision_go_before_building_pprof(self):
        jobs = workflow_jobs()
        install_command = 'go install "github.com/google/pprof@$PPROF_VERSION"'
        setup, install, _ = jobs["macos"].partition(install_command)
        self.assertTrue(install, "missing pinned pprof install command")
        self.assertIn("uses: actions/setup-go@", setup)
        self.assertIn("go-version: ${{ env.GO_VERSION }}", setup)

    def test_android_capture_binaries_request_a_linker_build_id(self):
        build = workflow_jobs()["android"].split("      - name: Build the Android backend and probes\n", 1)[1]
        build = build.split("      - name:", 1)[0]
        self.assertIn("RUSTFLAGS: '-C link-arg=-Wl,--build-id=sha1'", build)
        self.assertIn("--manifest-path bench/profiler/Cargo.toml", build)
        self.assertIn("-p torrplay --no-default-features --features heap-profiling", build)

    def test_windows_archive_uses_listener_verification_before_upload(self):
        job = workflow_jobs()["windows"]
        archive = job.split("Expand-Archive service.zip", 1)[1].split("uses: actions/upload-artifact@", 1)[0]
        self.assertIn("check_listener.py", archive)
        self.assertIn("windows-archive extracted", archive)
        self.assertNotIn("--help", archive)

    def test_macos_listener_runs_from_the_archive_before_upload(self):
        job = workflow_jobs()["macos"].split("uses: actions/upload-artifact@", 1)[0]
        after_archive = job.split("python3 bench/profiler/archive.py", 1)[1]
        clean, extract, check = after_archive.partition("tar -xzf")
        self.assertIn("cargo clean", clean)
        self.assertTrue(extract)
        self.assertIn("check_listener.py", check)
        self.assertIn('launch "$extracted/torrplay-desktop"', check)

    def test_artifact_upload_retention_and_attempt_names(self):
        steps = re.split(r"(?m)^      - ", WORKFLOW.read_text())
        uploads = [
            step for step in steps
            if re.search(r"(?m)^(?: {8})?uses: actions/upload-artifact@", step)
        ]
        self.assertTrue(uploads)
        for step in uploads:
            name = re.search(r"(?m)^          name: (.+)$", step)
            self.assertIsNotNone(name, step)
            with self.subTest(artifact=name[1]):
                days = 2 if name[1].startswith("profiler-inputs-") else 7
                self.assertRegex(step, rf"(?m)^          retention-days: {days}$")
                self.assertTrue(name[1].endswith("-attempt-${{ github.run_attempt }}"))


if __name__ == "__main__":
    unittest.main()
