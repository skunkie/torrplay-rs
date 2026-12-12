# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

import runpy
import unittest
from pathlib import Path
from unittest.mock import patch


Run = runpy.run_path(str(Path(__file__).resolve().parents[1] / "docker-release-record.py"))["Run"]
REVISION = "a" * 40
DIGEST = "sha256:" + "b" * 64


def index_job(arch, attempt, conclusion="success"):
    return {"name": f"CI / Docker index ({arch})", "run_attempt": attempt,
            "head_sha": REVISION, "conclusion": conclusion,
            "started_at": f"2026-12-10T00:0{attempt}:00Z",
            "completed_at": f"2026-12-10T00:0{attempt}:30Z"}


class DockerIndexSelectionTest(unittest.TestCase):
    def run_with_history(self, history):
        artifacts = [
            {"name": "torrplay-docker-index-amd64-attempt-1", "id": 10, "digest": DIGEST, "expired": False},
            {"name": "torrplay-docker-index-arm64-attempt-2", "id": 20, "digest": DIGEST, "expired": False},
        ]
        responses = {
            "artifacts": artifacts,
            "artifacts?per_page=100": artifacts,
            "jobs?filter=latest": [index_job("amd64", 3), index_job("arm64", 3)],
            "attempts/3/jobs": [index_job("amd64", 3), index_job("arm64", 3)],
            **{f"attempts/{attempt}/jobs?per_page=100": [
                job for job in history if job["run_attempt"] == attempt
            ] for attempt in (1, 2, 3)},
        }
        environment = {
            "GITHUB_REPOSITORY": "skunkie/torrplay-rs",
            "GITHUB_RUN_ID": "123",
            "GITHUB_RUN_ATTEMPT": "3",
            "GITHUB_SHA": REVISION,
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_WORKFLOW_REF": "skunkie/torrplay-rs/.github/workflows/docker-release.yml@refs/tags/v0.1.0",
        }
        with patch.dict("os.environ", environment), patch.object(Run, "list_api") as api:
            api.side_effect = lambda path, field: responses[path]
            return Run().select_indices()

    def test_uses_each_native_execution_attempt_on_a_later_rerun(self):
        amd64 = index_job("amd64", 1)
        arm64 = index_job("arm64", 2)
        selected = self.run_with_history([
            {**amd64, "run_attempt": 3}, amd64, arm64, {**arm64, "run_attempt": 3},
        ])
        self.assertEqual(selected, {
            "amd64": {"id": "10", "digest": DIGEST, "attempt": "1"},
            "arm64": {"id": "20", "digest": DIGEST, "attempt": "2"},
        })

    def test_rejects_an_older_success_when_the_latest_execution_failed(self):
        history = [index_job("amd64", 1), index_job("arm64", 2), index_job("amd64", 3, "failure")]
        with self.assertRaisesRegex(ValueError, "Docker index .* attempt 3"):
            self.run_with_history(history)
