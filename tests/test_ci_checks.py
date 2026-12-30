# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise CI selection against real Git trees, including removed inputs."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "scripts/ci-checks.sh"


class CheckSelection(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.git("init", "--quiet")
        self.commit()

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def commit(self):
        self.git("add", ".")
        self.git("-c", "user.name=CI", "-c", "user.email=ci@example.invalid",
                 "commit", "--quiet", "--allow-empty", "--no-gpg-sign", "-m", "fixture")

    def selected(self, base="HEAD^", extended="false", event="pull_request"):
        result = subprocess.check_output(
            ["bash", SCRIPT], cwd=self.root, text=True,
            env=dict(os.environ, BASE=base, EXTENDED=extended, GITHUB_EVENT_NAME=event),
        )
        return dict(line.split("=", 1) for line in result.splitlines())

    def test_changes_select_only_the_affected_checks(self):
        for path, generated, apk, notices in (
            ("docs/guide.md", "false", "false", "false"),
            ("api/openapi.yaml", "true", "false", "false"),
            ("crates/torrplay-api/src/generated/model.rs", "true", "false", "false"),
            ("android/native/Service.kt", "false", "true", "false"),
            ("Cargo.lock", "false", "true", "true"),
            ("crates/torrplay/Cargo.toml", "false", "true", "true"),
            ("crates/torrplay/build.rs", "false", "true", "false"),
            ("crates/torrplay-server/Cargo.toml", "false", "true", "true"),
            ("desktop/icons/icon.png", "false", "true", "false"),
            ("desktop/icons/icon.icns", "false", "false", "false"),
            ("LICENSES/MIT.txt", "false", "true", "false"),
            ("scripts/build-notices.py", "false", "true", "true"),
            (".github/workflows/ci.yml", "true", "true", "true"),
        ):
            with self.subTest(path=path):
                file = self.root / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.touch()
                self.commit()
                self.assertEqual(self.selected(), dict(extended="false", generated=generated,
                                                       apk=apk, notices=notices))

    def test_notice_inputs_do_not_require_an_apk(self):
        for path in (
            "about.toml", "packaging/notices.toml", "LICENSES/Apache-2.0.txt",
            ".github/actions/setup-web-client/action.yml",
            "client/package.json", "client/pnpm-lock.yaml", "client/pnpm-workspace.yaml",
            "crates/torrplay-server/assets/scalar/THIRD-PARTY-NOTICES.txt",
            "crates/torrplay-server/assets/scalar/standalone.js.sha256",
            "crates/torrplay-engine/Cargo.toml", "desktop/Cargo.lock", "player/Cargo.toml",
        ):
            with self.subTest(path=path):
                file = self.root / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.touch()
                self.commit()
                self.assertEqual(self.selected(), dict(extended="false", generated="false",
                                                       apk="false", notices="true"))

    def test_renaming_an_input_out_of_the_tree_still_runs_the_check(self):
        (self.root / "Cargo.lock").touch()
        self.commit()
        (self.root / "Cargo.lock").rename(self.root / "old.lock")
        self.commit()
        checks = self.selected()
        self.assertEqual(checks["apk"], "true")
        self.assertEqual(checks["notices"], "true")

    def test_main_rechecks_inputs_even_if_the_previous_push_was_canceled(self):
        (self.root / "Cargo.lock").touch()
        self.commit()
        (self.root / "README.md").touch()
        self.commit()
        self.assertEqual(self.selected(event="push"),
                         dict(extended="false", generated="true", apk="true", notices="true"))

    def test_unknown_base_and_extended_validation(self):
        checks = dict(generated="true", apk="true", notices="true")
        for base in ("", "0" * 40):
            self.assertEqual(self.selected(base), dict(extended="false", **checks))
        self.assertEqual(self.selected("HEAD", "true"), dict(extended="true", **checks))


if __name__ == "__main__":
    unittest.main()
