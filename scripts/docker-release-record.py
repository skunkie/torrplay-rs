#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Bind a release to the successful native jobs and the OCI bytes they tested."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import tarfile
from pathlib import Path

ARCHES = {"amd64": "x86_64", "arm64": "arm64"}
INDEX_FILES = ("index.json", "index.digest", "platform-artifacts.json")
IMAGE_FILES = ("image.tar", "build.json", "ubuntu-sources.tsv")
SHA = r"sha256:[0-9a-f]{64}"
INDEX_TYPE = "application/vnd.oci.image.index.v1+json"
MANIFEST_TYPE = "application/vnd.oci.image.manifest.v1+json"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_json(path):
    return json.loads(path.read_bytes())


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def file_hash(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def output(**values):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as stream:
        for key, value in values.items():
            print(f"{key}={value}", file=stream)


def checksum_files(directory, names):
    return "".join(f"{file_hash(directory / name)}  {name}\n" for name in names)


def verify_checksums(directory, names):
    checksums = directory / "SHA256SUMS"
    require(checksums.read_text() == checksum_files(directory, names),
            f"checksums do not match in {directory}")
    return file_hash(checksums)


class Run:
    def __init__(self):
        self.repository = os.environ["GITHUB_REPOSITORY"]
        self.run = os.environ["GITHUB_RUN_ID"]
        self.attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
        self.revision = os.environ["GITHUB_SHA"]
        self.job_revision = self.revision
        if os.environ["GITHUB_EVENT_NAME"] == "pull_request":
            # The Jobs API reports the PR head, while the checkout builds the merge commit.
            event = read_json(Path(os.environ["GITHUB_EVENT_PATH"]))
            self.job_revision = event["pull_request"]["head"]["sha"]
        self.workflow = os.environ["GITHUB_WORKFLOW_REF"]
        self.api = f"repos/{self.repository}/actions/runs/{self.run}"
        self.artifacts = self.list_api("artifacts?per_page=100", "artifacts")
        # GitHub reports reused jobs with new IDs and attempts but keeps their
        # original execution times. Use the earliest entry for each execution.
        executions = {}
        for attempt in range(1, self.attempt + 1):
            for job in self.list_api(f"attempts/{attempt}/jobs?per_page=100", "jobs"):
                identity = tuple(job[field] for field in
                                 ("name", "head_sha", "started_at", "completed_at", "conclusion"))
                executions.setdefault(identity, job)
        self.jobs = list(executions.values())

    def list_api(self, path, field):
        pages = json.loads(subprocess.check_output([
            "gh", "api", "--paginate", "--slurp", f"{self.api}/{path}",
        ]))
        return [item for page in pages for item in page[field]]

    def job(self, attempt, name):
        attempt = int(attempt)
        require(0 < attempt <= self.attempt, f"invalid attempt for {name}")
        jobs = [job for job in self.jobs if job["name"] == f"CI / {name}"
                and job["run_attempt"] == attempt and job["head_sha"] == self.job_revision
                and job["conclusion"] == "success"]
        require(len(jobs) == 1, f"no unique successful {name} job on attempt {attempt}")

    def artifact(self, name, artifact_id=None):
        matches = [item for item in self.artifacts if item["name"] == name
                   and not item["expired"]
                   and (artifact_id is None or str(item["id"]) == artifact_id)]
        require(len(matches) == 1, f"no unique artifact {name} in this run")
        item = matches[0]
        require(re.fullmatch(SHA, item["digest"] or ""), f"missing archive digest for {name}")
        return {"id": str(item["id"]), "digest": item["digest"]}

    def select_indices(self):
        indices = {}
        for arch in ARCHES:
            name = f"Docker index ({arch})"
            attempts = [job["run_attempt"] for job in self.jobs if job["name"] == f"CI / {name}"]
            require(attempts, f"no {name} execution in this run")
            attempt = str(max(attempts))
            self.job(attempt, name)
            artifact = self.artifact(f"torrplay-docker-index-{arch}-attempt-{attempt}")
            indices[arch] = {**artifact, "attempt": attempt}
        return indices


def index_inputs(directory, run, indices):
    require(set(indices) == set(ARCHES), "unexpected native index artifact mapping")
    for arch, artifact in indices.items():
        attempt = artifact["attempt"]
        run.job(attempt, f"Docker index ({arch})")
        require(run.artifact(f"torrplay-docker-index-{arch}-attempt-{attempt}",
                             artifact["id"])["digest"] == artifact["digest"],
                f"index artifact digest changed for {arch}")
        verify_checksums(directory / arch, INDEX_FILES)
    for name in INDEX_FILES:
        require((directory / "amd64" / name).read_bytes() ==
                (directory / "arm64" / name).read_bytes(),
                f"native index jobs disagree on {name}")
    index = directory / "amd64"
    index_digest = digest((index / "index.json").read_bytes())
    require((index / "index.digest").read_text() == index_digest + "\n", "index digest mismatch")
    platforms = read_json(index / "platform-artifacts.json")
    require(set(platforms) == set(ARCHES), "unexpected platform artifact mapping")
    return index, index_digest, platforms


def platform_record(run, arch, artifact, directory, expected):
    attempt = artifact["attempt"]
    run.job(attempt, f"Docker image ({arch}) / Build and test the native OCI image")
    published = run.artifact(f"torrplay-docker-{arch}-attempt-{attempt}", artifact["id"])
    checksums = verify_checksums(directory, IMAGE_FILES)
    build = read_json(directory / "build.json")
    require(build["platform"] == f"linux/{arch}" and build["revision"] == run.revision
            and build["manifest_digest"] == expected["digest"], f"wrong tested image for {arch}")
    require(build["test"] == {
        "path": ".github/workflows/docker-image.yml", "caller_ref": run.workflow,
        "run_id": run.run, "attempt": attempt, "job": "image",
    }, f"wrong testing workflow for {arch}")
    producer = build["producer"]
    workflow = producer["workflow"]
    require(workflow == {
        "path": ".github/workflows/ubuntu-packages.yml", "caller_ref": run.workflow,
        "run_id": run.run, "attempt": workflow["attempt"], "job": "ubuntu-service-build",
    } and 0 < int(workflow["attempt"]) <= int(attempt)
        and producer["architecture"] == ARCHES[arch] and producer["revision"] == run.revision
        and producer["service_sha256"] == build["inputs"]["service_sha256"]
        and producer["web_bundle_sha256"] == build["inputs"]["web_bundle_sha256"],
        f"wrong service build for {arch}")
    run.job(workflow["attempt"], f"Ubuntu packages ({ARCHES[arch]}) / Build the service executable")
    require(build["inputs"]["ubuntu_sources_sha256"] == file_hash(directory / "ubuntu-sources.tsv"),
            f"wrong runtime package inventory for {arch}")
    with tarfile.open(directory / "image.tar", "r:") as archive:
        descriptors = json.load(archive.extractfile("index.json"))["manifests"]
        require(len(descriptors) == 1 and descriptors[0]["mediaType"] == MANIFEST_TYPE
                and descriptors[0]["digest"] == expected["digest"], f"wrong archive descriptor for {arch}")
        blob = archive.extractfile("blobs/sha256/" + expected["digest"].removeprefix("sha256:")).read()
        require(digest(blob) == expected["digest"] and len(blob) == expected["size"],
                f"wrong archive manifest bytes for {arch}")
        config = json.loads(blob)["config"]["digest"]
        require(re.fullmatch(SHA, config), f"invalid archive config digest for {arch}")
        config_bytes = archive.extractfile("blobs/sha256/" + config.removeprefix("sha256:")).read()
        require(digest(config_bytes) == config, f"wrong image configuration bytes for {arch}")
        config_json = json.loads(config_bytes)
        labels = config_json["config"]["Labels"]
        require(config_json["os"] == "linux" and config_json["architecture"] == arch
                and labels["org.opencontainers.image.source"] == f"https://github.com/{run.repository}"
                and labels["org.opencontainers.image.revision"] == run.revision
                and labels["org.opencontainers.image.version"] == build["version"]
                and labels["org.opencontainers.image.licenses"] == "MIT", f"wrong OCI metadata for {arch}")
    return {**artifact, **published, "checksums_sha256": checksums, "build": build}


def release_record(run, index, index_digest, platforms, images, indices):
    descriptor = read_json(index / "index.json")
    require(descriptor["schemaVersion"] == 2 and descriptor["mediaType"] == INDEX_TYPE
            and len(descriptor["manifests"]) == len(ARCHES), "expected a two-platform OCI index")
    records = {}
    for arch in ARCHES:
        matches = [item for item in descriptor["manifests"] if item["platform"] ==
                   {"os": "linux", "architecture": arch}]
        require(len(matches) == 1 and re.fullmatch(SHA, matches[0]["digest"])
                and matches[0]["mediaType"] == MANIFEST_TYPE, f"wrong index descriptor for {arch}")
        records[arch] = platform_record(run, arch, platforms[arch], images / arch, matches[0])
    versions = {item["build"]["version"] for item in records.values()}
    require(len(versions) == 1, "the tested images do not have the same version")
    version = versions.pop()
    require(re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", version),
            f"invalid stable image version {version}")
    if os.environ["GITHUB_EVENT_NAME"] == "push":
        require(os.environ["GITHUB_REF"] == f"refs/tags/v{version}", "tag does not match both tested images")
    return {"index_digest": index_digest, "revision": run.revision, "workflow": run.workflow,
            "run_id": run.run, "version": version, "indices": indices, "platforms": records}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=("select", "inputs", "prepare", "verify"))
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    root = args.directory
    require(git("rev-parse", "HEAD") == os.environ["GITHUB_SHA"], "wrong release checkout")
    run = Run()
    if args.operation == "select":
        root.mkdir(parents=True, exist_ok=True)
        indices = run.select_indices()
        write_json(root / "indices.json", indices)
        output(amd64=indices["amd64"]["id"], arm64=indices["arm64"]["id"])
    elif args.operation == "inputs":
        _, _, platforms = index_inputs(root / "index", run, read_json(root / "indices.json"))
        for arch, artifact in platforms.items():
            require(re.fullmatch(r"[1-9][0-9]*", artifact["id"]), f"invalid {arch} artifact ID")
        output(amd64=platforms["amd64"]["id"], arm64=platforms["arm64"]["id"])
    elif args.operation == "prepare":
        indices = read_json(root / "indices.json")
        index, index_digest, platforms = index_inputs(root / "index", run, indices)
        release = release_record(run, index, index_digest, platforms, root / "images", indices)
        destination = root / "release"
        destination.mkdir()
        (destination / "index.json").write_bytes((index / "index.json").read_bytes())
        write_json(destination / "release-record.json", release)
        output(version=release["version"], digest=index_digest)
    else:
        destination = root / "release"
        saved = read_json(destination / "release-record.json")
        indices = saved["indices"]
        index, index_digest, platforms = index_inputs(root / "index", run, indices)
        require((destination / "index.json").read_bytes() == (index / "index.json").read_bytes(),
                "saved index differs from the native CI index")
        require(saved == release_record(run, index, index_digest, platforms, root / "images", indices),
                "saved release record differs from the tested artifacts")
        output(version=saved["version"], digest=index_digest,
               amd64=saved["platforms"]["amd64"]["build"]["manifest_digest"],
               arm64=saved["platforms"]["arm64"]["build"]["manifest_digest"])


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"docker-release-record: {error}") from error
