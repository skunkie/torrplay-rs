<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 18. Deliver TorrPlay as a Docker image

- Status: accepted
- Date: 2026-12-08

## Context

[ADR 13](0013-packaging.md) defines the TorrPlay service edition and places
release automation in the successor repository. CI already builds the service
on Ubuntu 24.04 runners for x86_64 and arm64 with the production web client
embedded. A Docker image lets users run the same service on a Linux server or
NAS and open the web client in a browser.

## Decision

Deliver one OCI image for Docker Engine on Linux, with `linux/amd64` and
`linux/arm64` variants. Include the TorrPlay service executable with its
embedded web client. The container runs the service in the foreground as its
main process. Desktop packages, TorrPlayer, and the systemd unit remain part
of their existing distributions.

### Build and runtime

Use a packaging Dockerfile with a digest-pinned Ubuntu 24.04 runtime base to
match the build environment. Reuse the service binaries, production web
bundle embedded by those builds, and package notices from the same CI run
and commit. Package the service binary and notices as Dockerfile inputs.
Document how to prepare the same inputs locally with the repository's pinned
Node, pnpm, and Rust toolchains, the frozen pnpm lockfile, and
`cargo build --release --locked -p torrplay`. Check the executable's
architecture and shared libraries inside the final image. Include CA
certificates, the health probe, the MIT license, and the service's
third-party notices, including the embedded browser components. Preserve
distribution package license files and satisfy the source-distribution
requirements of any components included in the image. Check the runtime
base for updates and rebuild and test image changes through the same workflow.

Run `torrplay` directly as a fixed non-root UID and GID. Use
`--data-dir /data` with one writable local volume per instance. This volume
holds the SQLite database, service logs, and `/data/downloads` by default.
Create `/data` in the image at build time with write access for the service's
UID and GID. Use Docker's default initialization of an empty named volume
so the service can open SQLite on first start without a root helper.
Document the image's numeric UID and GID and how to prepare existing bind
mounts without changing their ownership at startup. Document
`TORRPLAY_DOWNLOAD_DIR` for a separately mounted download
directory. Give each instance a dedicated download root paired with its
database, including on a shared NAS volume. The
[startup sweep](0009-disk-storage.md#restarts-and-recovery) attempts to
remove torrent-ID directories and resume bitfields with no owning disk
torrent or pending storage transition. Keep SQLite on a
[local filesystem](0008-database.md) and give only one running instance
access to the database and its download root.

Use Docker's rotating `local` logging driver in the Compose example and
`docker run --log-driver local` in the CLI example. Docker captures
TorrPlay's standard-error output separately from the service's rotating
files under `/data/logs`. Docker and TorrPlay rotate their own copies
independently. See [Docker logging drivers](https://docs.docker.com/engine/logging/configure/).

Probe `/readyz` with a bounded HTTP request on container loopback at the
configured port when the service binds to all interfaces. Document a
health check override for specific listen addresses that exclude loopback.
Test the default and a custom `TORRPLAY_LISTEN` port. Readiness tracks
engine startup, restoration, and shutdown. Keep restart policy independent
of the readiness probe. Give both examples 45 seconds after SIGTERM using
`stop_grace_period: 45s` in Compose and `docker run --stop-timeout 45` in
the CLI. This lets the
[service lifecycle](../development.md#running-torrplay) drain and close.

Recreating the container with the same volumes preserves its state.
Document updates by version or digest. For rollback, stop the service and
snapshot or copy the data volume and any separate downloads before upgrading.
Retain the Compose configuration and previous image digest. Restore the
pre-upgrade volume state before restarting the previous image. Describe
the [portable backup](../lifecycle.md#backup-and-restore) for exporting the
library and settings. It omits downloads, TorrPlay credentials, and the
DLNA identity. Saved tracker URLs and torrent sources can contain
tracker credentials.

### Networking

Use bridge networking in the Compose example and publish HTTP port
`8642/tcp` on host loopback by default. Loopback isolation requires Docker
Engine 28 or later and a dedicated bridge with default NAT gateway mode,
Docker-managed firewall rules, and direct routing disabled at both daemon
and bridge level. Keep untrusted containers off that bridge. Document
`TORRPLAY_ALLOWED_HOSTS` for custom HTTP hostnames.
See [Docker port publishing](https://docs.docker.com/engine/network/port-publishing/#direct-routing).

The password is optional and unset on a fresh volume, as in other
TorrPlay builds. This applies to first startup, LAN access, reverse
proxies, and host networking. Without a password, TorrPlay decides
whether a request is local from the socket peer address. Docker
forwarding or a reverse proxy can make an external request appear
local. For passwordless access in those configurations, use host or
proxy access controls to keep the service within the intended network.
Check those controls before removing a password from an exposed service.

Operators who choose a password can set it in the browser or run
`torrplay password set --data-dir /data` in a one-shot container with
networking disabled and the service's volume mounted while the service
is stopped. Supply the password on standard input and use the service's
UID and GID. On an existing data volume, the command clears the
clean-shutdown marker. At the next start, TorrPlay fully rechecks any
existing disk torrents as in
[unclean shutdown recovery](0009-disk-storage.md#restarts-and-recovery).

Document publishing `4240/tcp` as an option for inbound BitTorrent peers.
Keep outbound access available for trackers and DHT when they are enabled.
For Stremio, open the web client from the address and port the Stremio
device can reach. From loopback, the web client can suggest the container's
bridge addresses, which other devices typically cannot reach. A reverse
proxy must preserve the external `Host`, including its port. TorrPlay
currently generates `http://` playback URLs from that header, so a
TLS-terminating proxy with only an HTTPS endpoint does not support this
playback path. Verify addon installation, the returned stream URL, and
range playback from a client outside the bridge before documenting a
Stremio configuration as supported.

Authenticated [Stremio requests](../stremio.md#access) can carry playback
tokens in the path or query string. Require reverse proxies to omit or
redact credential-bearing request targets and referrers in access and
error logs. For each documented Stremio proxy configuration, verify
addon installation and playback with test-only tokens in both URL forms.
Include a token-bearing referrer and exercise a controlled upstream
failure on a token-bearing request. Verify that the expected access and
error entries are written and that neither log contains any test token.

Verify and document the first DLNA configuration with host networking on
rootful Docker Engine on Linux with user namespace remapping disabled at
the daemon level. Docker rejects host networking when
[user namespace remapping](https://docs.docker.com/engine/security/userns-remap/#user-namespace-known-limitations)
applies to the container. With a per-container opt-out on a remapped
daemon, image layers remain remapped. Verify fresh named-volume ownership
and access by offline commands using the same user namespace settings
before documenting that configuration. With host networking, TorrPlay
listens directly on the host and Docker ignores port mappings. Before
Docker Engine 29.5, rootless host networking stays inside RootlessKit's
network namespace.
Consider rootless Docker Engine 29.5 or later only after a separate
LAN discovery and playback check. See
[Docker rootless networking](https://docs.docker.com/engine/security/rootless/troubleshoot/#--nethost-doesnt-listen-ports-on-the-host-network-namespace).
[DLNA](../dlna.md) is off by default and needs SSDP multicast on UDP port
1900 plus an advertised HTTP address the TV can reach. Verify discovery,
the advertised description URL, and playback from another LAN device.
If TorrPlay advertises the wrong interface, set
`TORRPLAY_LISTEN=<private LAN IPv4>:8642` to bind to the address the TV
can reach. Override the readiness probe to use `/readyz` on that same
address and port.
Enabling DLNA allows local clients to read the library even with a TorrPlay
password. Keep DLNA routes out of public reverse proxy configurations. See
[Docker host networking](https://docs.docker.com/engine/network/drivers/host/).

### CI and publication

1. Add read-only CI jobs that package and exercise each image on its native
   architecture. Start as the image's non-root user with a fresh, empty
   named volume and verify readiness, with no setup helper or preexisting
   state. With no password set, verify that the embedded web app and API
   respond on host loopback. Give a simulated LAN client outside the
   TorrPlay bridge an explicit route to the bridge subnet via the Docker
   host. In an isolated test-only configuration that permits access, use
   that client to confirm reachability to both the host's LAN address on
   the published port and the container address on the service port.
   Then apply the documented isolation and verify that the same client,
   using the same destinations and address families, cannot connect to
   either endpoint. Test optional password setup through the browser and
   verify that protected API calls fail without credentials and succeed
   with valid credentials. In a separate fresh
   named volume, test optional offline password setup with networking
   disabled as the service user. Start the service on that volume and
   verify that the configured password protects API access.
   Use a local seeder to test HTTP range playback. Recreate
   the container and verify that the library, settings, and disk downloads
   persist. During active playback, use the documented stop command with
   the configured 45-second grace period and verify exit status zero.
   Before restarting, verify in a read-only transaction that the database
   marks the shutdown as clean. Then restart with the same volume and
   verify that it reopens with the persisted data.
2. Use the same read-only jobs for the manual build-only run in this
   repository and the reusable CI invoked for a release tag. Export OCI
   layouts and SHA-256 checksums without publishing credentials. Copy
   each exported platform manifest to a disposable local registry and fail
   if the copy changes its digest. Pull and run that manifest by digest on
   its native runner for the checks above. After they pass, emit a record
   for each tested platform that binds its manifest digest to the service
   binary, embedded web bundle, notices, and runtime base by SHA-256.
   Include the source commit and the producing and testing workflow
   identities, run ID and attempt, and job names. Assemble the release
   index from the tested manifests. Test it through the disposable
   registry on both native runners. Pull the index by digest with no
   platform override and verify that Docker selects the recorded
   manifest for the runner's architecture. The build-only workflow ends
   with the verified OCI artifacts. Add publication rehearsals alongside
   the GHCR workflow.
3. In `skunkie/torrplay-rs`, accept stable release tags of the form
   `vX.Y.Z` and check the version against `torrplay --version` from both
   images. Run the reusable CI workflow at the exact tagged commit.
   A dedicated publish job consumes only artifacts from that run, verifies
   the artifact checksums and per-platform records against the run and the
   actual inputs and manifests, and promotes the platform manifests
   without rebuilding or rewriting them. Pin the publishing tools and
   keep application execution in the read-only jobs.
   Use the workflow's `GITHUB_TOKEN` with package write access confined
   to publication. Save each tested Ubuntu source inventory with the
   release record. Require approval in the `docker-release` environment
   after confirming source availability and before uploading any blobs
   to the public registry. Set the OCI source, revision, license, and version
   metadata during the build. Use `ghcr.io/skunkie/torrplay-rs`
   as the current image name.
   See [GitHub Container Registry](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry).
4. Upload the tested OCI image index by digest before assigning the release
   tag. Verify that it has exactly one runnable descriptor for each of
   `linux/amd64` and `linux/arm64`, each pointing to its corresponding
   tested manifest digest, and no other runnable platforms. Attach an SBOM
   to each platform digest and signed provenance to the index digest.
   Include runtime packages and the bundled Rust and web dependencies in
   the SBOM. Sign a provenance predicate containing the verified records of
   both platform builds and tests. Scope `id-token: write` and
   `attestations: write` to the signing job, with `packages: write` for
   registry uploads. Before assigning the tag, fetch the provenance
   bundle from GHCR by index digest and fetch each SBOM from GHCR by its
   platform manifest digest. Verify the retrieved provenance's signature,
   subject, signing workflow identity, and input digests. Verify that
   each retrieved SBOM names its tested platform digest. For provenance
   verification with GitHub CLI, use `gh attestation verify --bundle-from-oci`
   so the check reads the registry attachment. When adding the GHCR
   workflow, rehearse digest-preserving promotion, provenance record
   validation, and attachment publication and retrieval. Exercise the OCI
   referrers tag fallback in a disposable registry with the referrers API
   disabled.
   See [GitHub artifact attestations](https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/use-artifact-attestations).
5. Serialize publishing per version. Before assigning the version tag,
   save a release record with the index digest and the exact CI artifact
   IDs, checksums, producing attempts, workflow run ID, and tagged commit
   used for publication. On a publish-only retry, reuse that record and
   those artifacts from the same run. Verify the recorded successful
   producing attempts independently of the retry's attempt number.
   Fail if the record or its artifacts are unavailable. If the version
   tag already points to the recorded index digest, resume the remaining
   publication steps. If it points to a different digest, fail
   publication. When adding the GHCR workflow, rehearse a retry by
   failing after assigning the tag in a disposable registry and resuming
   a pending publication step from the saved record.
   See [GitHub workflow reruns](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs).
6. Start with exact version tags only. Record the index SHA-256 digest
   and verification instructions in the release notes. For the first
   public release, set the linked GHCR package visibility explicitly
   and verify an anonymous pull on both architectures before announcing
   the release.

## Consequences

The image adds a Linux delivery format and reuses the existing service
compilation. CI must test the container lifecycle and the files it ships,
including when the runtime base changes. Compose setup, volume ownership,
backup and restore, and verified networking configurations belong in the
installation documentation. Actual arm64 execution, DLNA LAN playback, and
registry promotion must be demonstrated before documenting them as verified.
