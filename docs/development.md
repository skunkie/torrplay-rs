<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# Development

Start with the [implementation plan](implementation-plan.md). The repository
holds the milestone 1 contract and design documents, development
infrastructure, and the Cargo workspace with the engine, contract tooling, and
server crates. Update the contract and lifecycle semantics before implementing
public HTTP behavior.

## Development-build compatibility

Backward compatibility with earlier TorrPlay builds is out of scope until
the project tags release `1.0.0`. Use disposable data when testing changes to
stored formats.

A feature branch represents one cohesive change. Any migration it
provides starts from a format on the base branch. Intermediate revisions
of the feature branch have no migration support for any stored format.

Edit the [version 1 baseline](../crates/torrplay-store/src/schema.sql)
directly until the first public release. The store refuses incompatible
development databases, even if their version number matches. Keep the old
data directory intact and use a fresh directory for the new build.
[ADR 8](adr/0008-database.md#migrations) describes upgrades after release.

## Checks available now

Run from the repository root:

```sh
reuse lint
actionlint -color
for script in scripts/*.sh android/*.sh; do
  bash -n "$script"
done
sh -n packaging/docker/torrplay-ready
shellcheck scripts/*.sh android/*.sh packaging/linux/preinst packaging/docker/torrplay-ready
python3 tests/test_ci_checks.py
python3 scripts/macos_icons.py check
python3 -m unittest discover -s tests -p test_macos_icons.py
scripts/check-vacuum-rules.sh vacuum
scripts/check-linux-service.sh
git diff --check
git diff --cached --check
```

Install ShellCheck before running actionlint; otherwise actionlint silently
skips embedded shell analysis. The workflow pins actionlint and ShellCheck
versions and verifies downloaded archives against their checksums. Use those
versions when reproducing CI findings. Configuration under `.github/` covers
runner labels newer than actionlint's built-in list.

Review new files as well as tracked changes: Git's diff commands do not inspect
untracked files. Add SPDX headers to handwritten files and keep license texts
in `LICENSES/`. Add explicit REUSE annotations when introducing generated or
binary files that cannot carry headers.

### Choosing a CI run

Pull requests and pushes to `main` run the repository, dependency, API,
web, Rust, Kotlin and Android host checks. Linux and Windows exercise both
desktop editions and their services. Linux also tests TorrPlayer on x86_64.
The browser job reuses its release build to test the Linux service.
Routine CI checks the macOS icon catalogs and shell scripts on Linux.
It uses no Mac runners and uploads no installable packages.

Every push to `main` also checks Rust wire generation, generates all
notice variants and builds the ARM64 debug APK. This covers changes from
earlier pushes whose runs were canceled. Pull requests select these checks
from the full diff against the base branch.

Repository checks verify licenses, workflows, shell scripts, Linux service
files and the API contract. The Cargo check requires a committed lockfile
and toolchain when the root manifest exists. Rust sources or nested
manifests without a root manifest fail the check.

For packaging or macOS changes, run **Actions → CI → Run workflow** on
the branch. Extended CI also runs on `main` every Monday at 03:23 UTC.
It builds and uploads both Android debug APKs, Debian packages, AppImages,
Fedora RPMs, Windows installers, Docker images and the Apple Silicon DMG.
It also runs the Fedora VM tests. One Apple Silicon runner handles native
tests, builds the DMG and tests playback from both the mounted image and
the copied app.

Select **Test the copied app on a fresh Mac for release validation** to
run the copied-app checks on a second runner. Reusable CI calls default
to this full run. Release validation must use the exact tagged commit.
For just the Mac checks and downloads, run
[macOS DMG validation](#macos-dmg-validation).

Only successful CI jobs on `main` can save Rust caches. Pull requests and
feature branches can restore matching entries. Routine Linux and Windows
checks, including Android host tests, cache compiled dependencies. The
Linux x86_64 TorrPlayer job uses the same cache in routine and package runs.
Scheduled and default manual package runs on `main` can update the Apple
Silicon Rust cache for the workspace, desktop and TorrPlayer after a
successful Mac job. Other branches only restore it. Full release checks
and standalone DMG validation are restore-only even on `main`. Other Ubuntu
packaging jobs, Fedora, Windows installers and profiler builds run without
Rust caches.

Android APK builds share Cargo downloads only. The ARM64 job in CI on
`main` saves them. The x86_64 job and the standalone Android APK workflow
only restore them.

## API contract checks

[vacuum](https://quobix.com/vacuum/) lints `api/openapi.yaml` against the
ruleset in `.vacuum.yml`, skipping the findings `.vacuum-ignore.yml` lists
with their reasons, and validates its examples against their schemas;
the [contract tooling decision](adr/0001-contract-tooling.md) records why.
Write examples with `value`: vacuum does not read the `dataValue` and
`serializedValue` fields of OpenAPI 3.2, so the ruleset rejects them.

```sh
vacuum lint -r .vacuum.yml --ignore-file .vacuum-ignore.yml --min-score 100 -d -b api/openapi.yaml
```

Install vacuum at the release CI pins: the tag in `VACUUM_IMAGE` in
`.github/workflows/ci.yml`. Download it from the project's GitHub releases and
verify the archive against the release's `checksums.txt`. Any warning or info
finding costs a point, so a minimum score of 100 fails on every finding.

`scripts/check-vacuum-rules.sh` holds the ruleset to the fixtures in
`api/testdata`. The clean document must pass every rule; the violations
document must break each project rule in `.vacuum.yml`, so a new rule needs a
planted violation there; and documents with a single warning or info finding
must fail the minimum score. It needs jq. Run it after changing the ruleset,
the fixtures, or the vacuum version.

Keep HTTP behavior tests separate from engine tests so lifecycle and protocol
semantics can be verified with a fake engine and controlled payloads.

## Logo

`scripts/render-logo.py` draws the logo from one geometry in a dark and a
light palette: `brand/logo-dark.svg`, `brand/logo-light.svg`, the adaptive
`brand/logo.svg` that follows the viewer's color scheme, and the DLNA media
server's PNG and JPEG icons in `crates/torrplay-server/assets/dlna/`, and
the adaptive logo again as the web client's `client/public/favicon.svg`.
It also renders the NSIS and WiX setup wizard bitmaps in `desktop/icons/` and
the standard and Retina Finder backgrounds in `packaging/macos/`.
For macOS it draws `desktop/icons/icon.icns`, the light tile inside the
margin and shadow of Apple's icon grid, which the Dock shows at the size of
other applications' icons, and `desktop/icons/icon.icon`, an Icon Composer
icon that explicitly selects system backgrounds and matching foreground
artwork for the default and dark variants on macOS 26 and later.
TorrPlayer has its own `torrplayer.icns` and `torrplayer.icon`.
The same generator draws the open-book Help icon. The standalone HTML favicon
and Linux Help launchers use `desktop/icons/help.png`. Windows Help shortcuts
use `desktop/icons/help.ico`. The macOS Help bundle uses `desktop/icons/help.icns`.
Never edit those files by hand. After changing the script, run it from the
repository root with Pillow 11.3.0 and commit what it writes. It writes the
same bytes on every run.

A virtual environment under the ignored `target/` keeps Pillow out of the
system Python:

```sh
python3 -m venv target/logo-venv
target/logo-venv/bin/pip install pillow==11.3.0
target/logo-venv/bin/python scripts/render-logo.py
```

### Update the macOS Dock icons

When either `.icon` directory changes, run the following on macOS 26
with Xcode 26 selected. Commit both generated catalogs and
`desktop/icons/macos-catalogs.sha256` with the artwork.

```sh
python3 scripts/macos_icons.py update
python3 scripts/macos_icons.py check
```

The update command compiles the two icons with `actool` and checks their
light and dark layers with `assetutil`. The repository check compares the
source files and compiled catalogs against the recorded hashes on Linux.
The macOS packaging scripts copy `desktop/icons/icon.car` and
`desktop/icons/torrplayer.car` into the respective apps as
`Contents/Resources/Assets.car` before signing. Each app declares
`CFBundleIconName` as `Icon` and keeps its own `.icns` fallback.
Only the adaptive catalogs target macOS 26. Both apps still target
macOS 15. The DMG check verifies both sets of icons on the mounted image.

### Verify the macOS Dock icons

On Apple Silicon, quit any running copy of TorrPlay. Mount the disk image,
copy `TorrPlay.app` to an empty test folder and open the copy in Finder.
Check that the Dock shows the TorrPlay icon. Launch TorrPlayer from the
chooser and check its icon too.
On macOS 26, switch between the default and dark icon styles in System
Settings → Appearance and check that both icons change their background
and foreground colors. On macOS 15, verify both fallback icons.

## Third-party notices

Every package installs TorrPlay's license, `LICENSES/MIT.txt`, and
`THIRD-PARTY-NOTICES.txt`, which
`scripts/build-notices.py` writes while the package is built. It lists the
licenses, and where to find the source, of the Rust crates built into
`torrplay` and the desktop application and client, with cargo-about 0.9.2 and
`about.toml`, which accepts the licenses `deny.toml` does, and of the web
client's packages, from `client/node_modules`, with `packaging/notices.toml`.
That file names the licenses the web client's packages may have, the
development dependencies whose code the build includes, packages whose
license file is their repository's, and the exact FFmpeg source and rebuild
instructions for the AC-3 and DTS decoders. The notice generator checks the
decoder modules' SHA-256 digests and includes the LGPL text from their
packages. It includes the notices for the embedded Scalar API reference,
which `scripts/update-scalar.sh` collects from the pinned bundle's source
map. A dependency with an unapproved license or unavailable license text
fails the build. The generator requires Python 3.11 or later. From the
repository root, once `pnpm install` has run in `client`:

```bash
cargo install cargo-about --version 0.9.2 --locked --features cli
python3 scripts/build-notices.py target/notices/THIRD-PARTY-NOTICES.txt
```

CI generates the Apple Silicon package notices for every DMG.
Pull requests check all notice variants when shared inputs change, including
the notice generator, license policies, Rust and web dependency manifests
and lockfiles, the web client setup action and vendored Scalar files.
On pull requests, changes to web dependencies, client setup or notice
policies alone do not trigger an APK build. Android-only changes generate
just the Android notices. If neither check is selected, CI skips the
notices job.

Pushes to `main` and package runs generate all notice variants. Packaging
jobs download the matching file and verify its installation. The lockfiles
and vendored bundle pin the common notices. For AppImage builds,
linuxdeploy's output hook also writes `NATIVE-NOTICES.txt` from ELF files
in the assembled image directory. It checks
their build IDs against the installed originals and copies the matching Debian
or Ubuntu copyright and common license files. The image also includes license
notices for AppRun and the AppImage runtime.

## Generated wire types

`crates/torrplay-api/src/generated/` holds the API's wire types, which
[openapi-to-rust](https://openapi-to-rust.dev/) generates from
`api/openapi.yaml`; the
[contract validation decision](adr/0006-contract-validation.md) records why.
Never edit them by hand. After changing the document, regenerate them and
commit the result with the change:

```sh
cargo install --locked --version 0.20.0 openapi-to-rust
cd crates/torrplay-api
openapi-to-rust generate
```

On pull requests, changes to `api/`, `crates/torrplay-api/`, the Rust
toolchain, workflows or check selection trigger Rust wire generation.
Pushes to `main` and package runs always include this check. CI runs
`openapi-to-rust generate --check` in
`crates/torrplay-api`, which fails when the committed files differ from what
the document produces, even for a changed description. Upgrading the tool is
a deliberate change: update the version here and in `.github/workflows/ci.yml`,
regenerate, and run the crate's tests, which round-trip every example in the
document through its generated type.

## API reference bundle

`/api/v1/reference` serves the contract through the standalone browser bundle
of Scalar's API reference, which `crates/torrplay-server/assets/scalar/`
holds gzipped with its SHA-256 digest, so the server needs no CDN.
`scripts/update-scalar.sh` vendors the version it pins: it downloads the
bundle from jsDelivr, verifies it against the digest jsDelivr publishes, and
compresses it reproducibly. The server's tests check that the embedded bundle
decompresses to the committed digest. To upgrade, change the script's version
to a release at least two weeks old, run it, and check the page in a browser
for blocked requests, since its Content-Security-Policy allows only the
page's own origin. The bundle compiles in Scalar's dependencies, whose
licenses `REUSE.toml` lists; review them when upgrading.

## Web client

`client/` holds the web client, a Svelte single-page application that
[ADR 11](adr/0011-web-client.md) describes. It needs the Node version in
`client/.node-version` and pnpm, which Corepack provides at the version and
SHA-512 that `package.json` pins:

```sh
corepack enable pnpm
cd client
pnpm install --frozen-lockfile
pnpm check
pnpm lint
pnpm test
pnpm build
```

`pnpm generate` writes the API's TypeScript types to
`client/src/lib/api/schema.d.ts` from `api/openapi.yaml` with
openapi-typescript; rerun it after changing the contract, since CI fails when
the committed file differs from its output. `pnpm check` type-checks with
svelte-check, and `pnpm lint` runs ESLint, checks Prettier's formatting
(`pnpm format` applies it), and runs knip, which reports unused files,
exports, and dependencies. Besides the recommended TypeScript and Svelte
rules, ESLint sorts imports and exports, keeps one TypeScript style, and
checks Tailwind classes: their order, that each exists, and that colors
come from the theme's tokens in `src/app.css`, which removes Tailwind's
palette; `pnpm exec eslint . --fix` sorts and rewrites what it can.
`pnpm test` runs Vitest, and `pnpm build` writes the production bundle to
`client/dist`. CI runs the same commands.

The client aims to be fully responsive across screen and window sizes.
When changing layouts, check narrow phone screens, short landscape viewports,
and wide desktop windows. Verify that content wraps and controls stay reachable
with long translations and enlarged text.

Use in-app dialogs and inline validation for client interactions. Browser
popups from `alert()`, `confirm()`, `prompt()`, `beforeunload`, and native
form validation are prohibited because desktop webviews handle them
inconsistently. For confirmations, reuse
[`ConfirmDialog.svelte`](../client/src/components/ConfirmDialog.svelte).
Use `novalidate` on forms with input constraints and
handle validation in the client. In-app navigation can ask before discarding
unsaved edits. Closing or reloading the page proceeds without a prompt.

The browser smoke test needs Google Chrome and `aria2c` installed, and runs the
real application with the client it was just given:

```sh
pnpm build
cargo build -p torrplay -p torrplay-bench
pnpm test:browser
```

Playwright starts the application, `torrplay-bench tracker`, and `aria2c` seeding
`client/e2e/fixtures/test-pattern.webm`, with a temporary data directory. It
uses the ports 17910 to 17913 and stops at once if something holds one. The
application and tracker's own ports listen on loopback, while the peer port and
the seeder's listen on every interface for as long as the test runs.

`TORRPLAY_BIN_DIR` overrides the default directory for the two binaries,
`target/debug`. CI tests a release build with the web client embedded.
After a failed run,
`client/test-results` holds a trace, which `pnpm exec playwright show-trace`
opens, and `client/test-logs` each process's log; CI keeps both as an artifact.

Reuse the shared UI icons in
[`Icon.svelte`](../client/src/components/Icon.svelte). New icons use a
`24 × 24` view box and inherit `currentColor`. Match the stroke weight of
related icons. Outlined icons generally use a `1.4`-unit stroke with rounded
caps and joins. The monitor, sun, moon, and search paths live in
[`shared-icon-paths.json`](../client/src/components/shared-icon-paths.json),
which both the Svelte component and the offline help generator read.

Use the shared [Tooltip](../client/src/components/Tooltip.svelte) for
button hints. Mount one `<Tooltip />` in the active view, inside the controls
if they auto-hide. Set `data-tooltip` on each button and keep its localized
accessible name. A tap activates the button. A long press shows the hint
without activating the button.

Keep the path from button to hint hoverable, including the gap. A keyboard
or D-pad focus hint stays visible when the pointer visits another button.
Keep log targets readable without hover by wrapping them on every platform.
Do not add a tab stop just to expose the full text.

Do not use the HTML `title` attribute for tooltips. The
[piece map](../client/src/components/PieceMap.svelte) is the exception
because its native hint tracks individual pieces within one canvas.
Keep poster badge labels on a single focus stop with the poster. They share
the `tooltip-label` style, [viewport helpers](../client/src/lib/viewport.ts),
and [Back handling](../client/src/lib/label-dismissal.ts) with control hints.
One Escape or remote Back dismisses all visible labels together after any
open menu or dialog has closed.

The client's messages live in `client/src/lib/i18n`: `en.ts` in American
English is the source, and its type requires `ru.ts` to have every message
with the same parameters. Write Russian messages with the [Russian
translation skill](../.agents/skills/russian-technical-translation/SKILL.md);
a test rejects Russian messages with Latin text, straight quotes, three-dot
ellipses, or a breaking space between a number and its unit, and ESLint
requires non-breaking spaces to be written as `\u00A0`. Pin new dependencies to exact versions at least two
weeks old.

`torrplay` serves the bundle at `/` through its default `client` feature.
Ordinary debug builds read `client/dist` at runtime. Reload the page after
rebuilding the client. Before the first `pnpm build`, client paths return
`not-found`. Release builds require the bundle at compile time and embed it
in the binary. Android also embeds the bundle in debug builds, as does
`torrplay` with `--features embed-client-in-debug` or `--all-features`.
Rebuild those binaries after changing `client/dist`. To build the server
without the client, use `--no-default-features`.

During development, `pnpm dev` serves the client with hot reloading and
passes `/api`, `/livez`, and `/readyz` to a running TorrPlay at
`TORRPLAY_URL`, by default `http://127.0.0.1:8642`.

### Deploy the demo to Vercel

Import the repository into Vercel, set the project's Root Directory to
`client`, and set `ENABLE_EXPERIMENTAL_COREPACK=1` in the project's Preview
and Production environments. Vercel uses the Node.js 24.x engine and pnpm
version specified in `client/package.json`. The project reads its Vite build
and routing settings from `client/vercel.json`. The demo uses its simulated
backend and bundled media, so it needs no running TorrPlay server.

Open the preview in a browser and authenticate if Deployment Protection
prompts you. Visit `/` and confirm it redirects to `/demo`. Open
`/demo/library` directly, reload it, and play a sample video.
Then open `/demo/add` and choose a torrent file whose embedded name differs
from its filename. Confirm the preview shows the embedded name and the sample
video starts after the first Play click.

For HTTP smoke checks, sign in to the Vercel CLI with `vercel login` and use
[`vercel curl`](https://vercel.com/docs/cli/curl) with the full preview URL.
The CLI can authenticate requests to protected deployments. If it cannot
retrieve a bypass token, ask a project administrator to configure Protection
Bypass for Automation and supply the secret in the local
`VERCEL_AUTOMATION_BYPASS_SECRET` environment variable.

```sh
preview_url=https://your-preview.vercel.app
vercel curl "$preview_url/demo-media/sample.webm" -- --range 0-15 --dump-header - --output /dev/null
vercel curl "$preview_url/demo-media/missing.webm" -- --dump-header - --output /dev/null
vercel curl "$preview_url/api/v1/torrents" -- --dump-header - --output /dev/null
```

The first request should return `206 Partial Content` with a `Content-Range`
header for bytes 0 through 15. The other two requests should return `404`.

## Kotlin checks

Use JDK 21 and Kotlin 2.2.10. From the repository root, the same checks as
the **Kotlin quality and lifecycle tests** CI job run without an Android
SDK, Rust build or APK.

```sh
bash android/check-kotlin.sh
bash android/test-lifecycle.sh
python3 -m unittest discover -s android
```

The first script verifies pinned ktlint 2.0.0 and Detekt 1.23.8 downloads
under `target/kotlin-tools`. Run `bash android/check-kotlin.sh format` to
apply ktlint fixes, then repeat the checks. Keep bulk formatting in a
separate commit. Use `android/.editorconfig` for IDE formatting. Detekt
extends its default rules with `android/detekt.yml` and analyzes the
handwritten sources in `android/native` and `android/tests` without a
Gradle classpath. The JVM script verifies the JSON library from Maven
Central and compiles the platform-independent tests with `-Werror`.

The packaging script adds the selected debug variant’s runtime dependencies
and embedded JAR and AAR notices to the Rust and client notices. It verifies
the packaged asset against that inventory. The Python tests exercise this
check with synthetic archives, verify the launcher artwork, and check that
repeated preparation removes obsolete Kotlin sources while keeping generated
bindings. Cargo writes the original Tauri and Wry sources under
`android/target/bindings/<target-triple>`. Preparation applies deprecation
annotations only to copies in the generated Gradle project.

Before packaging, the build script also runs the notice inventory task in
an isolated Gradle project with local dependencies and warnings treated
as errors. To repeat this check without assembling an APK, use the prepared
Gradle 9.6.1 wrapper from the repository root.

```sh
python3 android/check_notice_inventory.py android/gen/android/gradlew
```

Android CI also runs Android Lint for each generated debug variant and
treats Kotlin compiler warnings as errors. After Cargo generates the bindings,
`android/kotlin_sources.py` exempts only Wry’s deprecated `databaseEnabled`
assignment and `onBackPressed()` call. Review these exceptions when updating
Wry. Handwritten Kotlin retains the full warning policy. The same preparation
step routes Wry’s two fullscreen callbacks to the activity in the Gradle
copy. If those callbacks change upstream, preparation stops for review.

Gradle runs on JDK 21. The app targets JVM 17 for both Java and Kotlin.
The pinned [Tauri Android template](https://github.com/tauri-apps/tauri/pull/15828)
still needs the external Kotlin plugin and legacy DSL for its library.
When updating Tauri, check whether both compatibility flags can be removed
together using the [built-in Kotlin migration guide](https://developer.android.com/build/migrate-to-built-in-kotlin).
The build prints individual Gradle warnings, including those from dependencies.

The ARM64-only workflow runs the same Gradle checks. To repeat Android Lint
without assembling an APK,
use the following commands in an already prepared project with current
generated bindings.

```sh
(cd android && python3 prepare.py && python3 kotlin_sources.py \
  target/bindings/aarch64-linux-android)
(cd android/gen/android && ./gradlew --warning-mode all --no-daemon --no-configuration-cache \
  :app:lintArm64Debug -x :app:rustBuildArm64Debug)
```

For the emulator use `x86_64-linux-android` and `X86_64Debug`. The Gradle
reports are in
`android/gen/android/app/build/reports`. A fresh checkout needs the SDK,
Tauri project, notices and native bindings described below. Change the
generator in `android/prepare.py` when adjusting Gradle configuration.

## Android test APK

Routine CI runs the host tests once. Every push to `main` builds and verifies
the ARM64 debug APK. Pull requests trigger that build for changes to
`android/`, the root Cargo manifest or lockfile, `crates/torrplay/Cargo.toml`,
`crates/torrplay/build.rs`, `crates/torrplay-server/Cargo.toml`,
`desktop/icons/icon.png` or `LICENSES/MIT.txt`. Changes to the Rust toolchain,
notice generator, Tauri CLI installer, workflows or check selection also
trigger the build.

If the PR base revision is unavailable, CI runs the ARM64 build,
all notice checks and Rust wire generation. Routine runs verify the APK
without uploading it. Extended CI adds the x86_64 build and uploads
`android-test-arm64` and `android-test-x86_64`.

For an ARM64 build only, open **Actions → Android APK → Run workflow**
on GitHub and select the branch. This manual workflow uploads
`TorrPlay-arm64-debug`. All Android test APK artifacts expire after seven days.

Sign in to GitHub in a browser and download the ZIP artifact from the
run summary. Extract the APK before installing it. Each runner uses its
own debug key.

[ADR 20](adr/0020-android-delivery.md) describes the standalone Android
app. The Android workspace has its own lockfile. Keep its librqbit and
shared path dependencies synchronized with the root workspace. Run the
adapter tests on a host with loopback networking available. Build the web
client first (`cd client && pnpm build` in a subshell). Android embeds
the LAN web client even in debug builds and host adapter tests. From the
repository root, check the Android dependency graph separately using the
same Tauri policy as the desktop app.

```sh
cargo fmt --manifest-path android/Cargo.toml --check
cargo test --manifest-path android/Cargo.toml --locked --lib
cargo-deny --manifest-path android/Cargo.toml --config desktop/deny.toml --locked check
```

For a debug APK use Linux x86-64, JDK 21, Python 3.11 or later,
the repository Rust toolchain, Tauri CLI 2.12.4, cargo-about 0.9.2,
and the Android SDK
with `ANDROID_HOME` set. Use the SDK Manager to install Android platform
37.0, Build Tools 36.0.0 and NDK 27.3.13750724. Both workflows run
`bash android/check-sdk.sh --install` to install only missing packages.
Local builds check the same requirements without installing anything.
Start in the repository
root after installing the client dependencies.

```sh
rustup target add aarch64-linux-android x86_64-linux-android
(cd client && pnpm build)
python3 scripts/build-notices.py --android android/target/notices/THIRD-PARTY-NOTICES.txt
bash android/build-test.sh arm64
bash android/build-test.sh x86_64
```

The APK build script checks the launcher against the shared logo and
copies the handwritten Android sources into the Tauri CLI project in
`android/gen/android`. Keep changes in `android/native`, not the generated
project. The script reads Cargo's effective target directory and checks
each packaged native library’s ELF header against the requested ABI.
It checks every loadable segment for 16 KB page alignment separately
from the APK entry alignment checked by `zipalign`.
Gradle 9.6.1 signs the test build using its debug key. The script requires
exactly one APK for the requested variant and copies the verified file to
`android/target/TorrPlay-<arch>-debug.apk`.
The same ARM64 APK targets phones, tablets and Android TV. The x86_64
APK is for emulators. Both require Android 11 or later and a current System WebView.

Under **Settings → Playback and cache → Default player**, choose **Built-in player**
(the default) or **External player**. The choice is saved on the device.
For the built-in player, enter fullscreen and rotate the device. Check
that the system bars stay hidden. With a camera cutout on either side,
check that the video stays centered on the full display without cropping.
The controls and subtitles should stay clear of the cutout. Check subtitles
with the controls both visible and hidden. On short screens, open the
warning count, scroll through the messages and close the list. Check that
warnings leave playback controls and the Up Next title visible. With the
warning dialog open, use a remote to scroll to the last warning and
back to the first, both before and after selecting Dismiss. Press Up at
the top to reach Close. Rotate to portrait with the dialog still open,
then close it. If warnings now fit inline, focus should move to Dismiss
or, when unavailable, the play/pause button. During playback, tap Close
and let the controls hide. On the remote, press Up and then Left. Focus
should move from Play to the backward seek button without seeking.
Repeat the rotation with the warning count focused and the dialog closed. Check that Left and
Right navigate without seeking while Dismiss has focus. When the episode
ends, check that the focused warning remains accessible on Up Next.
Verify that playback shortcuts are inactive and the Up Next countdown
pauses until the dialog closes.
Press Back once to restore the bars and return to the same playing video.
Repeat using the player's exit button and check that the controls remain
clear of the restored bars. In a desktop window, check that the caption
bar leaves the player controls accessible. If the native **Turn off
foreground mode** button appears, playback should leave fullscreen.
Check that fullscreen is available again once the button disappears.

During built-in playback, switch to another app and back. Check that
the paused frame fits the screen with a centered Play button. Rotate and
switch apps again. Playback should stay paused until you press Play.
If no frame was decoded or Android recreated the page, check that the
regular playback prompt still requires a tap.

External playback uses Android's default video app when available. If
launch fails, try the built-in player once without changing the default.
External playback requires **Keep foreground service on**. If it is off,
TorrPlay asks before enabling it. A successful launch hands the player
a temporary URL for that file. The URL expires after 24 hours, including
time spent in deep sleep. Expiration also stops reads already in progress.
TorrPlay does not track playback or save external progress. Returning to
TorrPlay leaves the switch unchanged.
Only the built-in player uses the private checkpoint journal.

The test APK disables disk seeding for the whole registration because the
engine sets upload policy when it opens a torrent. Android 13 and later
prompt for notification permission on foreground service opt-in. If you
deny permission, you can still turn off foreground mode in the app.
Android serves the bundled web client, API and backups on the approved
LAN listener. Stremio is excluded. Optional DLNA requires an approved
private IPv4 address. The system resource reports discovery status.

Under **Playback and cache**, **Keep foreground service on** defaults
to off. Enabling it saves a device preference and keeps the engine
running with a notification, even if no torrents are downloading. It
takes effect again when you open TorrPlay and authorize access. Rebooting
alone never launches TorrPlay. Turning it off in the notification also
clears the preference and revokes all external playback URLs.

**Allow access from other devices** is a separate, off-by-default switch
under **Network and DLNA**. It offers to start the foreground service
if necessary. Confirm the proposed HTTP address and optional allowed host
names only on a trusted network. Android 17 and later may ask for local
network permission. A password is optional. HTTP does not encrypt traffic.
Without a password, any local client can set one, download backups,
replace the library or enable DLNA. DLNA bypasses sign-in and shares the
device profile’s viewing history. Block the entire `/dlna` subtree at
reverse proxies.
With a password, any reachable client can attempt to sign in.
Check inbound firewall rules, especially on IPv6. A device without a
secure screen lock may have no way to recover a forgotten password.

The listener uses one address on the approved default Wi-Fi or Ethernet
interface. Choose an address when several are available. IPv4 is the
default. If the kernel refuses interface binding, the listener stays
closed. The active origin appears in Settings. A temporary system block
can resume on the same approved network and foreground session. After a
failed replacement, confirm the desired address again. Turning off access
keeps the foreground service.
Stopping the foreground service clears both preferences.

Follow the [ADR 24 device checks](adr/0024-android-lan-server-mode.md#validation-before-release)
before releasing TV or LAN support. Check both launcher entries, remote
navigation, permission withdrawal, a competing interface with the same
destination address, and the first remote stream after a long idle period.
Linux loopback tests cannot establish device reachability or isolation.

With LAN access off, to test [ADR 23](adr/0023-android-background-engine.md), enable the
service with an empty library and lock the screen. Check that it stays
idle without peer traffic. Enable **Download to disk when idle**, save
and start an incomplete disk torrent. Verify progress with the screen
locked and check that the notification remains after completion. Verify
that **Streaming** stays at zero during disk downloads alone. Play a torrent
and seek. The count should stay at one across overlapping requests and
return to zero after the last idle playback reader expires.
External playback suspends unrelated transfers until the last reader
expires.

Metered approval lasts for the current network connection, including
when the service exits. Reconnecting or rebooting requires fresh approval.
The service binds process DNS and new sockets to the approved network
before starting Rust. The engine also binds its sockets to the selected
interface and disables the incoming TCP peer listener on Android. If the
device cannot enforce the binding, startup can fail. Verify interface
isolation on device before release. A network replacement drains and
reopens the backend with registrations suspended until the service
reconciles eligible work. Network loss, unapproved metered access, and
Android's foreground service timeout end the session. Follow the ADR's
device test matrix, including denial of notification permission and
Android 17 local network restrictions.

For local backup and restore, turn off foreground mode and stop playback
before using the system document picker. Test remote backup and restore
separately with foreground mode and external access on. Use the browser
or API on another device. Both paths share the same capacity limits.

Use the [ADR 20 table](adr/0020-android-delivery.md#manual-backup-and-restore)
for the shared Android backup limits. Rust selects a tier at admission
using storage and available memory above Android's low-memory threshold.
Offline inspection charges eight times the encoded metadata size plus
file, path and validation costs. Recheck memory after staging. A drop
below the selected tier stops the operation. A rise cannot promote it.

To measure peak RSS on a Linux host, run each synthetic case in a fresh
process with the isolated engine. Match Android's suspended startup and
128 MiB registration inspection budget. The shared offline archive budget
still depends on the selected tier. The attachment case uses seven 256 KiB
padded torrent files with 800 KiB posters per scale unit. The record case
fills the torrent count. The file case uses five torrents of 1,000 files
each per unit. These three cases export the current library and restore
it. The mixed case exports the attachment library and restores a different
archive prepared in a child process. The restore-only case uses that
same replacement workload without exporting in the measured process.
Per unit the incoming library has five 1,000-file torrents with 1 MiB
posters, 350 file progress records, 60 title progress records and 50
dismissals. In the tier-drop case, the attachment library fits the next
lower tier. Start with exactly the storage reserve for the upper tier.
Saving the ZIP triggers a second verification for the lower tier.
Simulate the saved ZIP occupying storage for the restore. The test waits
for engine recovery and verifies installed counts.

Allow space in `/dev/shm` for temporary databases and ZIPs. Record the
base commit, a fingerprint including untracked crate sources, toolchain
and test binary. Run this Bash recipe from the repository root.

```bash
set -eo pipefail
export CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0
out=target/backup-memory-expanded
mkdir -p "$out"
git ls-files -co --exclude-standard -z -- Cargo.toml Cargo.lock rust-toolchain.toml crates | \
  LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum > "$out/source.sha256"
cargo test --locked -p torrplay-engine -p torrplay-store -p torrplay-server \
  --lib --no-run --message-format=json > "$out/build.jsonl"
binary=$(jq -r 'select(.target.name == "torrplay_server" and .executable != null) | .executable' "$out/build.jsonl")
sha256sum "$binary" > "$out/executable.sha256"
{ git rev-parse HEAD; rustc -Vv; uname -sm; echo 'CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 TMPDIR=/dev/shm'; } > "$out/environment.txt"
for workload in attachments records files mixed restore-only tier-drop; do
  for scale in 1 2 4 8; do
    if [[ $workload == tier-drop && $scale == 1 ]]; then continue; fi
    for trial in 1 2 3; do
      TMPDIR=/dev/shm BACKUP_SCALE=$scale BACKUP_WORKLOAD=$workload \
        "$binary" --ignored --exact backup::benchmark::peak_memory --nocapture \
        > "$out/$workload-$scale-$trial.log" 2>&1
    done
  done
done
```

Each `MEMORY` line gives scale, workload, initial torrent count, initial
live database and incoming ZIP bytes, then four values in KiB. These are
resident memory before the operation and process high-water marks before
export, before restore and after recovery. `RESTORED` gives installed
torrent count, live bytes and related rows. High-water marks include
setup in the measured process. Free storage and Android memory readings
are simulated. Linux measurements exclude the Android UI, document
provider, active playback and system memory pressure.

Verify peak process memory during export and replacement on the
lowest-memory supported device before release. Test cancellation, low
storage and provider failures. A committed or uncertain picker restore
restarts the backend. After a remote restore, the approved listener
remains available for readiness checks during engine recovery. If the
reply is lost, check the library before retrying. Readiness alone cannot
confirm the outcome.

Use a disposable device profile for development. The package ID
`org.torrplay.android.test` separates test data from a future release.
Uninstalling removes the database and downloaded files. A different
debug key cannot update an existing installation. Use an isolated local
seeder for playback tests. Exercise metered network changes, password
recovery, rotation, process death and seeking. With notifications denied,
verify that **Turn off foreground mode** works when Settings is unavailable.
Check the [release criteria](adr/0020-android-delivery.md#validation-before-release)
before distributing a build. The build script does not publish or use
release credentials.

## Desktop application

`desktop/` is a Tauri application around the server. It has its own Cargo workspace
and lockfile, so the main workspace builds without WebKitGTK. On Debian or Ubuntu,
install what it needs:

```sh
sudo apt install libwebkit2gtk-4.1-dev libxdo-dev librsvg2-dev
```

Build the client first, then run or check it from `desktop/`. It takes the server's
command line:

```sh
cargo run -- --data-dir /tmp/torrplay-desktop \
  --download-dir /tmp/torrplay-desktop/downloads
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo-deny --manifest-path desktop/Cargo.toml --locked check
```

The local page sends its selected language to the desktop shell on page
load and on changes. The shell updates its notices and the Linux and macOS
Help controls. It caches `en-US` or `ru` in `client-language` under the
application's local data directory for notices before the next page load.
The system locale is the fallback. The offline Help viewer keeps its own
language preference.

The smoke test drives a built application through WebKitWebDriver on a virtual
display, in a private temporary home, so nothing appears on your desktop. It needs
`webkit2gtk-driver` (`webkitgtk-webdriver` on Ubuntu), `xvfb`, `dbus-daemon`,
`xprop` (from `x11-utils` on Debian and Ubuntu),
`python3-gi` with `gir1.2-gtk-3.0`, AT-SPI (`at-spi2-core` and
`gir1.2-atspi-2.0`), and GStreamer's plugins. It stops only what it started.
From `desktop/`:

```sh
dbus-run-session -- python3 tests/smoke.py ../target/debug/torrplay-desktop
```

A torrent file or magnet URI among the application's arguments opens on its add page,
in the running application if there is one, as `cargo run -- invented.torrent` does.

On macOS, the desktop app creates a commented
`~/Library/Application Support/org.torrplay.desktop/torrplay.env` if the
file is absent. This directory also holds the database, logs, and downloads
by default. The app reads `TORRPLAY_ALLOWED_HOSTS`, `TORRPLAY_LISTEN`,
`TORRPLAY_DOWNLOAD_DIR`, and `TORRPLAY_LOG_FORMAT` from the file at startup.
Allowed hosts from the file, the environment, and `--allowed-host` are
combined. For the listen address, download directory, and log format,
command-line options take precedence, then environment variables, then the
file. Quit and reopen the app after editing the file.

Run the `cargo-deny` command from the repository root. Setting
`CARGO_TARGET_DIR=../target` shares the main workspace's build directory.

With its `client` feature in place of the default `engine`, the same crate builds the
service edition's client of [ADR 12](adr/0012-editions.md): the window with no server,
opening the page of the TorrPlay service on this computer, at the listen address in
the service's settings file, `/etc/torrplay/torrplay.env`, by default port 8642;
where the file gives none, `TORRPLAY_LISTEN` in its own environment does, as the
Windows service's does, so a system-wide variable cannot send the two to different
ports. `TORRPLAY_SETTINGS_FILE` names another settings file, as the smoke test's
does, so a service installed on the computer does not take its place. It takes
only torrent files and magnet URIs, says how to start the service when nothing
answers, and opens the page only when the service's own account, or on Linux the user
running it, listens there.

On Linux the service client takes an exclusive lock on `client.lock` in
its local data directory before registering on the session bus. A second
launch on the same bus checks that the running window accepted its
request before reporting success. A client on another
session bus waits up to five seconds for a departing instance, then exits
with an error if that directory is still in use. Closing the process
releases the lock. The lock file can remain on disk.

The client is TorrPlay Client, with the identifier `org.torrplay.client`, as ADR 13
decides, so its data, log, and single-instance lock are its own. Those come from
`desktop/tauri.client.conf.json`, which `build.rs` merges over `tauri.conf.json` when
the `client` feature is on, with any `TAURI_CONFIG` the Tauri CLI passes merged over
it in turn. A plain Cargo build writes the application's name into the client's
Windows file properties, which only a build through the Tauri CLI corrects. Each run
starts its log afresh:
`~/.local/share/org.torrplay.client/logs/client.log` on Linux, and
`%LOCALAPPDATA%\org.torrplay.client\logs\client.log` on Windows. Check it as the
application, using `service-player` for the Linux client with native
playback. Its smoke test uses a small HTTP server in place of the service.

```sh
cargo run --no-default-features --features service-player -- invented.torrent
cargo clippy --locked --all-targets --no-default-features --features service-player -- -D warnings
cargo test --locked --no-default-features --features service-player
TORRPLAY_SMOKE_SERVICE_PLAYER=1 dbus-run-session -- python3 tests/client_smoke.py target/debug/torrplay-desktop
```

TorrPlayer defaults to a five-second forward cache target with a 64 MiB byte
limit for loopback stream URLs. The desktop application and local Linux
and Windows service clients store the preset alongside the default player
in their local `player.json`. This file requires `format_version` 1.
If the version is absent or unsupported, TorrPlay leaves the file in
place and explains how to reset it. At startup, native player choices
remain unavailable until you quit, rename or delete the incompatible
file, and restart. A failed update leaves the active preferences intact.

TorrPlayer reads the preset when it starts and
uses it for subsequent episodes in the same window. TorrPlay's torrent
readahead follows the player's HTTP reader. For other stream URLs,
TorrPlayer uses mpv's cache defaults.

### Linux application packages

The application's Linux packages, the `.deb` `torrplay` and an AppImage, come
from one run of the Tauri bundler, as [ADR 13](adr/0013-packaging.md) decides.
`desktop/tauri.bundle.conf.json`, which only packaging merges in, adds `torrplay`
beside the application, since Tauri's build would otherwise require that file for
every build, `packaging/linux/torrplay-desktop.desktop`, whose `%U` passes files
and magnet links on, and, for the `.deb`, its manual page, the conflict with
`torrplay-service`, and GStreamer's plugins, which WebKitGTK plays video with, as
recommendations. The AppImage brings the GStreamer plugins installed where it is
built instead, so the build needs those three sets, but for the ones
`packaging/linux/appimage-gstreamer-excluded` names: plugins no format TorrPlay
serves plays through, which with the libraries only they use would add a third
to what GStreamer brings. With the rest and WebKitGTK the AppImage is about
195 MB, where the `.deb` is about 23 MB. That file lists no decoder, demuxer,
or parser, so a plugin wrongly on it costs only size, never playback. The bundler names the `.deb`
after the product, `torr-play`, with no setting for it, so
`scripts/build-application-linux.sh` renames it.

Both packages include the standalone **TorrPlay Help** guide with the
application version. The app's 32-pixel title bar follows the web
interface's theme. Its **Help** button opens the dedicated viewer. The
AppImage stages both languages under `~/TorrPlay Help`. If the viewer
cannot open, choose **Open in browser** to read the staged guide after
the AppImage closes. The Debian package supplies `xdg-utils` for recovery.
The Debian package installs the guide at
`/usr/share/doc/torrplay/help/index.html`. To read it without launching the
AppImage, run `./torrplay.AppImage --appimage-extract` and open
`squashfs-root/usr/share/doc/torrplay/help/index.html` in a browser.

The standalone Linux application also packages TorrPlayer as specified
in [ADR 17](adr/0017-player-choice.md#linux-packages). Install the
distribution's mpv 0.37 or newer and its matching `libmpv-dev` package. Enable the APT
source index before building. The Debian package installs the companion
and surface helper and depends on mpv and libmpv2. The AppImage includes
the companion, helper, and both playback runtimes. Distribute the
generated `torrplay.mpv-source.tar` beside the AppImage.

The Debian and AppImage checks decode three synthetic videos with the
packaged surface helper. They verify non-widescreen geometry, horizontal
subtitles after 90-degree rotation, and display geometry after 45-degree
rotation of anamorphic video. The rotation fixtures use FFmpeg. The tests
also verify that the helper exits on request and that the AppImage helper
loads libmpv from the image.

The packaged desktop smoke test also launches TorrPlayer from the chooser
with authentication enabled and seeds a synthetic video over loopback.
It checks the player's X11 window class and icon artwork, saved playback
progress, and the renderer's loaded libmpv.
After switching to the built-in player, it checks process cleanup and
that video resumes within one second of the saved position and advances.
It uses FFmpeg for the fixture, `aria2` for local seeding,
`mesa-vulkan-drivers` for software Vulkan, and `xprop` (from `x11-utils`
on Debian and Ubuntu) to inspect the player window.
When testing an AppImage from another distribution, use a WebKitWebDriver
version that matches the WebKitGTK bundled in the image.

For a local development run, build the companion with
`cargo build --locked --manifest-path player/Cargo.toml` and set
`TORRPLAY_GPUI_PLAYER` to the absolute path of the resulting executable
before starting the standalone app. The companion uses X11 or XWayland and
requires the Vulkan loader and the X11 keyboard libraries. On Debian and
Ubuntu, install `libfontconfig1-dev`, `libfreetype-dev`, `libxcb1-dev`, and
`libxkbcommon-x11-dev` to build it. To develop the overlays, compile
`player/mpv-surface.c` with the compiler and linker flags from
`pkg-config --cflags --libs mpv` and `-lm`, then place the executable
`torrplay-mpv-surface` beside the companion. An unbundled companion without
the helper uses the X11 child window.

To check the seek track at a timestamp rollover, run the companion with its
renderer in an isolated X11 session with a window manager. On Debian, install
`libxdo3` for playback controls, `x11-utils` for `xwininfo`, `x11-apps` for
`xwd`, and `ffmpeg` to read the captured frames. The layout test runs the
player at 1× scale for consistent screenshot measurements.

```sh
python3 scripts/check-torrplayer-seek-layout.py /path/to/torrplayer \
  client/e2e/fixtures/test-pattern.webm
```

The bundler downloads the AppImage's tools, AppRun, linuxdeploy, and its AppImage
plugin, without checking them, the plugin from a release that changes, and the
plugin's `appimagetool` downloads the AppImage runtime the same way. So the
script gives the bundler a fresh cache with copies of pinned releases, and the
runtime through `LDAI_RUNTIME_FILE`, each checked against the SHA-256 GitHub
publishes, except the plugin's tagged release, which has none: its SHA-256 was
recorded when it was pinned. Pinning a newer one means recording its digest the
same way, from a download checked against the release's asset size. After the
build, the script checks that the AppImage starts with the pinned runtime.

The build needs the Tauri CLI 2.12.4, Python 3.11 or later,
[Pandoc 3.12.1](#installing-the-pinned-pandoc-on-linux), and patchelf.
The AppImage tests also need PyGObject, GStreamer's introspection data,
and AT-SPI (`at-spi2-core` and `gir1.2-atspi-2.0`). From the repository
root, once the web client is built:

```bash
cargo install tauri-cli --version 2.12.4 --locked
scripts/build-application-linux.sh target/debian/torrplay.deb target/appimage/torrplay.AppImage
scripts/test-application-deb.sh --keep target/debian/torrplay.deb
(cd desktop && TORRPLAY_SMOKE_PACKAGED_PLAYER=1 \
  dbus-run-session -- python3 tests/smoke.py /usr/bin/torrplay-desktop \
    LifecycleTests.test_closing_the_window_stops_cleanly \
    WindowTests.test_plays_a_video PackagedPlayerTests)
scripts/test-application-deb.sh --remove
scripts/test-application-appimage.sh target/appimage/torrplay.AppImage target/appimage/unpacked
(cd desktop && TORRPLAY_SMOKE_PACKAGED_PLAYER=1 \
  TORRPLAY_SMOKE_APPDIR="$PWD/../target/appimage/unpacked/squashfs-root" \
  TORRPLAY_SMOKE_APPIMAGE="$PWD/../target/appimage/torrplay.AppImage" \
  dbus-run-session -- python3 tests/smoke.py ../target/appimage/unpacked/run \
    LifecycleTests.test_closing_the_window_stops_cleanly \
    PlayerTests.test_a_one_launch_choice_uses_an_app_picked_after_startup \
    WindowTests.test_plays_a_video PackagedPlayerTests AppImageHelpTests)
```

`scripts/test-application-deb.sh` installs the package and checks its name,
conflict, files, versions, offline guide, desktop entry, and the companion's
access to the distribution's mpv and libmpv. The `--keep` flag leaves the
package installed for the desktop smoke test. Use `--remove` to purge it
afterward. Running the script with just the package path does both in one
pass. Extended CI uses disposable x86_64 and arm64 Ubuntu 24.04 runners.
`scripts/test-application-appimage.sh` checks that the AppImage's runtime starts
this version. It unpacks the image and checks its files, versions, offline
guide, desktop entry, bundled mpv and libmpv, and matching source archive.
Its GStreamer check verifies that the bundled demuxers and decoders load. WMV requires
GStreamer's ugly plugin set, which the packages exclude. The script writes
a `run` wrapper beside the unpacked image so CI can run the desktop smoke
tests without FUSE. The AppImage Help smoke test checks the opener's
environment and compares the saved guide with the bundled file after exit.
Routine CI runs the complete common desktop suite once on Ubuntu 26.04.
On each packaged build, check startup, clean shutdown, built-in video
playback and authenticated playback through TorrPlayer. The AppImage test
also launches an installed player and checks that it receives the media
URI without inheriting the bundle's private paths. The Help tests exercise
the mounted runtime when FUSE is available.

On Windows, the same overlay makes the application's NSIS installer, which
installs for the current user without administrator rights. It defaults to
`%LOCALAPPDATA%\TorrPlay`, with `torrplay.exe` beside `torrplay-desktop.exe`.
The desktop app runs its own server. The separate executable provides CLI
commands such as `torrplay mcp` and `torrplay backup`.
Both Windows installers ask the user to accept the MIT license. NSIS reads
`packaging/windows/license.txt`, with each paragraph on one line for the dialog
to wrap. The service MSI build converts `LICENSES/MIT.txt` to RTF so the
wizard wraps each paragraph and leaves space between them.
The NSIS hooks in `packaging/windows/application.nsh` refuse while the service
edition is installed for the computer, which they find by the upgrade code in
`desktop/tauri.client.conf.json` that its MSI registers; the hooks hold that
code in Windows Installer's packed form, so a change to one is a change to
both. On a fresh interactive install, the TorrPlay settings page follows
the installation folder page. It checks that your account can write to the
chosen download directory, rejects folders containing existing TorrPlay data,
and accepts a comma-separated list of extra allowed hostnames. Setup also
checks the folder named by `TORRPLAY_DOWNLOAD_DIR` if the variable is set
and points to a different path. During fresh interactive setup, set that
variable to an absolute path or unset it. The Windows desktop app resolves
relative values from its working directory at startup. If neither source supplies
a path, setup checks the default folder and accepts existing torrents that
belong to the retained library. The installer saves supplied values in
`%APPDATA%\org.torrplay.desktop\torrplay.env`, which the application reads at
startup. The command line and process environment take precedence for the
download directory. Allowed hostnames from all three sources are combined.
Upgrades, silent installs, and installs that find an existing settings file
preserve it. The wizard saves settings before copying the application
files so a failed write can be retried as a fresh install. If a later
installation step fails, setup removes the unchanged settings it created.
The bundler downloads NSIS itself. From the repository root in PowerShell
7, once the web client is built and `python` on PATH is Python 3.11 or later:

```powershell
cargo install tauri-cli --version 2.12.4 --locked
cargo install cargo-about --version 0.9.2 --locked --features cli
python scripts\build-reference.py html --platform windows --edition application target\reference\nsis
scripts\build-application-nsis.ps1 target\nsis\torrplay-setup.exe
scripts\test-application-nsis.ps1 target\nsis\torrplay-setup.exe
```

The generation command uses Pandoc 3.12.1. To reuse the guide from CI,
extract `package-references` into `target`. The build checks the target
and installer version in `target/reference/nsis` before bundling the page.

After installation, open **TorrPlay Help** from Start (**Справка TorrPlay**
on a Russian Windows desktop), or press **F1** while TorrPlay is focused.
Both open the dedicated viewer offline. If the viewer cannot start, open
the HTML guide at the path shown in the recovery dialog. The installed
`torrplay.exe --help` also prints the English guide's absolute path.
Setup preserves user-owned Help shortcuts in Start and updates its own shortcut
when the installation directory changes. It uses the other Help shortcut name
when a user-owned shortcut occupies the preferred name and the alternate is
available.
A silent install with `/S /NS` includes the HTML and CLI entry point and skips
Start and desktop shortcut creation. **F1** remains available in the app.

`scripts\test-application-nsis.ps1` stands in for the service edition in the
machine's registry and checks that the installer refuses, then installs the
application, checks its files, versions, and shortcuts, verifies that a
silent install leaves the startup settings alone, and starts the application
with a configured download directory and hostname before uninstalling it.
It also checks the HTML, shortcut target and arguments, CLI help path, and
removal in a custom directory containing spaces and non-ASCII characters.
It exercises silent installs without shortcuts, Start menu name collisions,
and Help shortcut cleanup after relocation or a locked shortcut. It
verifies that setup and uninstall preserve a shortcut repurposed in place.
It changes the system and needs an elevated PowerShell, so CI runs it on
disposable `windows-latest` and `windows-11-arm` runners, in the application
installer jobs.

## Running TorrPlay

```bash
cargo run -p torrplay -- --help
```

`torrplay` serves the API on `[::]:8642` by default, every interface,
dual-stack; `--listen`, or `TORRPLAY_LISTEN` without it, names another
address, such as `127.0.0.1:8642`. Without a password, TorrPlay determines
local access from the socket peer address. See the guidance for
[Docker forwarding and reverse proxies](#running-the-docker-image).
`/api/v1/reference` shows the API in a browser.
Use `--allowed-host torrplay --allowed-host '*.home.arpa'` to allow a bare
name and names below a DNS suffix. Each option adds to the comma-separated
`TORRPLAY_ALLOWED_HOSTS` list. Use wildcards for DNS zones you control.
`--peer-port` sets the BitTorrent peer port, 4240 by default. Use
`--peer-port 0` to let the operating system assign it for this run.
Use `--additional-tracker URL` to replace the saved additional tracker list
for one run. Repeat the option for up to eight distinct HTTP, HTTPS, or UDP
URLs. The list is empty by default. TorrPlay contacts these trackers after
it verifies public metadata, including for torrents whose metadata came
from a magnet URI. The Network settings page edits the saved list and
applies it to running public torrents when the command-line option is
absent. Settings and backups contain the full saved URLs, so leave out
URLs containing passwords or access tokens. UDP announces use only the
host and port. Include a nonzero port for a UDP tracker.
`--download-dir` or `TORRPLAY_DOWNLOAD_DIR` sets the download directory of
torrents in disk storage, `downloads` in the data directory by default.
The command-line option takes precedence. Other options override
settings for one run, as [the lifecycle](lifecycle.md#settings) describes.
`--no-dht` turns the DHT off. `--log-level` sets the level of TorrPlay's own
logs. Other crates log warnings and errors by default. Use `--log-filter`
to set levels by target, for example `--log-filter librqbit=trace` to trace
the torrent engine. `--log-format text|json` chooses the standard error
format. It defaults to JSON when standard error is not a terminal
([observability](observability.md#log-records)). The DLNA media server, its
name, and the DHT are settings ([the DLNA contract](dlna.md)).

Authentication is off until a password is set through the API or on the
command line of the stopped application:

```bash
printf '%s\n' 'a long passphrase' | cargo run -p torrplay -- password set
```

`torrplay password remove` turns it off again and revokes every token.
`torrplay backup create [--output <FILE>]` and `torrplay backup restore
<FILE>` back up and restore the stopped application's records, as
[the lifecycle](lifecycle.md#backup-and-restore) describes. The
engine uses ADR 2's network configuration, so a running instance reaches the
public swarm through DHT and trackers.

Torrents persist in `torrplay.db`, a SQLite database in the data directory,
which `--data-dir` sets. It defaults to the platform's data directory for
applications: `~/.local/share/torrplay` on Linux, or `$XDG_DATA_HOME/torrplay`
when that is set, `~/Library/Application Support/org.torrplay.desktop` on
macOS, and `%APPDATA%\torrplay\data` on Windows. It must be on a local
filesystem, as ADR 8 requires. Tests and benchmark runs pass a temporary
directory so that they never share a database.

The listener serves HTTP/1.1 and cleartext HTTP/2 to clients with prior
knowledge, and it opens before the engine is ready, so `/readyz` answers
`503` until the engine has started. SIGTERM, SIGINT, or Ctrl+C starts the
lifecycle's shutdown: `/readyz` answers `503` and state changes are refused
while reads continue, streams in progress get a 10-second drain period and
are then canceled with the idle readers, the listener closes, connections get
2 seconds to finish, longer for a running handler, and are then closed, and the
engine stops. A second signal skips the drain and gives running handlers only
those 2 seconds. The process exits with an error if that takes longer than
30 seconds.

`scripts/play.sh` plays a torrent through a running instance with curl and jq:
it adds a magnet URI or torrent file, reusing a torrent TorrPlay already has,
waits for metadata, picks the largest video file or the first whose path
contains `--file`'s text, and opens its content URL in mpv or VLC, starting a
new VLC instance on macOS, where VLC otherwise hands a second stream's URL to
the window playing the first. `--list` lists the files instead, `--player
none` only prints the URL, and `--api` names another address. While a magnet
URI's metadata is retrieved, it reports progress every 5 seconds and gives up
after `--timeout` seconds, 180 by default, while TorrPlay keeps trying; a
magnet URI without trackers finds peers through DHT alone, which can take
minutes. With TorrPlay running in another terminal:

```bash
scripts/play.sh 'magnet:?xt=urn:btih:...'
```

## Running the service on Linux

`packaging/linux` holds what the service edition's `.deb`, `torrplay-service`,
installs, so that `torrplay` runs as a system service that starts at boot, and the
client's desktop entry, which `torrplay-client` installs. The unit needs
systemd 254 or later, as in Debian 13 and Ubuntu 24.04; older versions ignore
its restart backoff and restart it every 5 seconds:

- `torrplay.service`, the systemd unit, as `/usr/lib/systemd/system/torrplay.service`.
  It runs `/usr/bin/torrplay` as the `torrplay` account with its data in
  `/var/lib/torrplay`, and confines it to that directory and the network.
  SIGTERM begins the shutdown sequence, which the unit gives 45 seconds.
- `torrplay.sysusers`, as `/usr/lib/sysusers.d/torrplay.conf`, which creates the
  `torrplay` account. The client trusts a listener owned by it, so the unit uses
  this static account rather than `DynamicUser=`.
- `torrplay.env`, the settings file, as `/etc/torrplay/torrplay.env`, with
  examples for `TORRPLAY_LISTEN`, `TORRPLAY_ALLOWED_HOSTS`,
  `TORRPLAY_DOWNLOAD_DIR`, and `TORRPLAY_LOG_FORMAT` commented out.
  The unit reads it as its environment, and the client reads the listen
  address there. Options without a variable, such as `--peer-port`,
  go in a drop-in from `systemctl edit torrplay` that clears
  `ExecStart=` and sets it again.

The unit restarts torrplay after a failure, such as its port being taken,
5 seconds later at first and then about twice as long each time, up to every
5 minutes, with no start limit. While it waits, `systemctl start` waits too,
so `systemctl restart torrplay`, which the client advises, is the way to start
it at once, stopped or waiting. It does not restart after a usage error, exit status 2, such as an
invalid `TORRPLAY_LISTEN`; `systemctl status torrplay` and the journal say
why it stopped.

Set `TORRPLAY_DOWNLOAD_DIR=/home/media/torrents` in `torrplay.env`, for
example. A directory outside `/var/lib/torrplay` must be writable by the
`torrplay` account. Use `ReadWritePaths=` in a systemd drop-in to grant
write access. For a directory under `/home`, which the unit hides, use
`ProtectHome=tmpfs` with `BindPaths=` in the drop-in:

```ini
[Service]
ProtectHome=tmpfs
BindPaths=/home/media/torrents
```

`scripts/check-linux-service.sh` verifies the unit with `systemd-analyze`,
fails when its exposure score rises above 2.0 (it is 1.4), and creates the
account from the sysusers entry in an empty scratch root, checking that its
home is the state directory.

`scripts/linux-service.sh` installs a build by hand and removes it. It puts
the unit and the sysusers entry under `/etc`, which is the administrator's,
rather than in `/usr/lib`, which the package will own, and the build in
`/usr/local/bin`, so a drop-in's `ExecStart=` names
`/usr/local/bin/torrplay`. It installs the settings file only when there is
none, so installing again keeps its settings, and restarts the service, so
installing again runs the new build:

```bash
cargo build --release -p torrplay
sudo scripts/linux-service.sh install target/release/torrplay
journalctl -u torrplay -f
```

`sudo scripts/linux-service.sh remove` removes the service, the build, the
settings file, and drop-ins from `systemctl edit`, keeping the account and the
data in `/var/lib/torrplay`. `sudo rm -r /var/lib/torrplay` then permanently
deletes the library and any downloads stored under that directory. Downloads
in a custom location outside it remain. `sudo rm -r /var/backups/torrplay`
deletes the backups, and `sudo userdel torrplay` removes the account.

`scripts/test-linux-service.sh target/release/torrplay` installs a release
build with that script and tests the service as systemd runs it: its account
and sandbox, including the DLNA media server and a download directory under
`/home` given as above, a second install keeping the settings and restarting,
a clean stop, a usage error that does not restart, the backoff while its port
is taken, and removal. The **Browser and Linux service** job runs this test
on the same disposable runner and release build as the browser smoke test.

cargo-deb 3.8.0 builds the packages, as [ADR 13](adr/0013-packaging.md)
decides: `torrplay-service` from `[package.metadata.deb]` in
`crates/torrplay/Cargo.toml`, which holds `torrplay`, the files above, and a
firewalld service and a ufw profile for the default ports, which the
administrator enables, and `torrplay-client` from the one in `desktop/Cargo.toml`,
which holds the client, its desktop entries, offline help, and TorrPlayer.
The client uses the distribution's mpv and libmpv. Install the same Linux
player build dependencies as for the standalone application.
The client manifest pins the service dependency to the same package version,
and the smoke test checks the pin. The service package suggests the client so
a server can install without desktop libraries. cargo-deb writes the maintainer scripts: they
create the account, enable and start the unit on install, restart it on upgrade,
and stop it on removal. `/etc/torrplay/torrplay.env` is a conffile, which a
removal keeps and a purge deletes; neither deletes `/var/lib/torrplay` or the
account. The client is built into `desktop/target/client`, where its package
takes it from, since the application's build writes the same file in
`desktop/target`. A hand installation's unit in `/etc/systemd/system` would
override the package's, so the package refuses to install until
`scripts/linux-service.sh remove` removes it. Build the web client, the service,
and the client first, then package and test them:

```bash
(cd client && pnpm build)
cargo build --release --locked -p torrplay
(cd desktop && cargo build --release --locked --no-default-features --features service-player --target-dir target/client)
bash scripts/build-torrplayer-linux.sh target/linux-service-companion
scripts/build-man-pages.sh target/man
python3 scripts/build-debian-client.py stage-help
python3 scripts/build-notices.py target/notices/THIRD-PARTY-NOTICES.txt
python3 scripts/build-notices.py target/notices/torrplay-client/THIRD-PARTY-NOTICES.txt \
  --torrplayer-target "$(uname -m)-unknown-linux-gnu"
cargo deb --no-build --locked -p torrplay --output target/debian/torrplay-service.deb
python3 scripts/build-debian-client.py package target/debian/torrplay-client.deb
scripts/test-linux-service.sh --package target/debian/torrplay-service.deb target/debian/torrplay-client.deb
```

The packages also install the service's `torrplay(1)` and `torrplay.env(5)`
and the client's `torrplay-client(1)`. The entry points in `docs/man/`
include shared Markdown fragments from `docs/reference/fragments/`.
`scripts/build-man-pages.sh` renders the Debian references with the pinned
Pandoc 3.12.1 and Python 3.11 or later. Set `PANDOC` to a path if that version
is outside `PATH`. Preview a page with `man -l <(zcat target/man/torrplay.1.gz)`.

The client package command verifies the staged HTML at
`target/reference/debian/help/index.html` before running `cargo deb --no-build`.
Extract `package-references` from CI into `target` to get the Debian man
pages and client Help, or generate the Help locally with `stage-help`.
The page must match the Debian client target and the full package version,
including the Debian revision. The Linux client has a separate 32-pixel title
bar that follows the web interface's theme. Use **Help** in that bar or
**TorrPlay Client Help** in the applications menu to open the viewer
offline. The applications menu also works while the service is stopped.
For manual recovery, open `/usr/share/doc/torrplay-client/help/index.html`.

The package smoke test requires `desktop-file-utils`. It checks the installed
HTML and its links, the launcher target, the settings conffile, and what
removing and purging keep. CI renders the Debian references once, then builds
and tests both architectures on Ubuntu 24.04 using those files.

The password and backup commands need the service stopped, and they run as its
account on its data directory. A backup goes where that account can write,
outside the data directory, under a new name each time, since `backup create`
never replaces a file:

```bash
sudo systemctl stop torrplay
printf '%s\n' 'a long passphrase' |
  sudo -u torrplay torrplay password set --data-dir /var/lib/torrplay
sudo install -d -o torrplay -g torrplay -m 0750 /var/backups/torrplay
sudo -u torrplay torrplay backup create --data-dir /var/lib/torrplay \
  --output "/var/backups/torrplay/torrplay-backup-$(date -u +%Y%m%dT%H%M%SZ).zip"
sudo systemctl start torrplay
```

## Building the Fedora service and client RPMs

[ADR 16](adr/0016-rpm-packaging.md) uses Fedora 45 build environments on
x86_64 and aarch64. The `torrplay-service` RPM runs without a desktop.
`torrplay-client` requires the matching service RPM, WebKitGTK 4.1, and
`xdg-utils`. Its bundled TorrPlayer uses Fedora's `mpv`, `mpv-libs`, and
`vulkan-loader`. The client recommends `gstreamer1-plugins-good`,
`gstreamer1-plugins-bad-free`, and `gstreamer1-plugin-libav` for playback.

On Fedora 45, use the repository's pinned Rust and Node.js toolchains,
pnpm, cargo-about 0.9.2, and Pandoc 3.12.1. Install the build dependencies
and run the following from the checkout root:

```sh
sudo dnf install gcc make pkgconf-pkg-config python3 desktop-file-utils groff-base \
    libxdo-devel librsvg2-devel webkit2gtk4.1-devel rpm-build \
    redhat-rpm-config systemd-rpm-macros fontconfig-devel freetype-devel \
    libxcb-devel libxkbcommon-x11-devel mpv-devel
(cd client && corepack enable pnpm && pnpm install --frozen-lockfile && pnpm build)
cargo build --release --locked -p torrplay
(cd desktop && cargo build --release --locked --no-default-features --features service-player --target-dir target/client)
bash scripts/build-torrplayer-linux.sh target/linux-service-companion
cargo install cargo-about --version 0.9.2 --locked --features cli
python3 scripts/build-notices.py target/notices/THIRD-PARTY-NOTICES.txt
python3 scripts/build-notices.py target/notices/torrplay-client/THIRD-PARTY-NOTICES.txt \
  --torrplayer-target "$(uname -m)-unknown-linux-gnu"
python3 scripts/build-fedora-rpms.py stage-references
python3 scripts/build-fedora-rpms.py package target/fedora
```

The package command verifies both binaries and the staged references before
invoking rpmbuild. To skip `stage-references`, extract `package-references`
from CI into `target`. This populates `target/reference/fedora`. CI checks the
RPM metadata and uploads the unsigned test packages and their SHA-256 checksums.

The service RPM initializes `/etc/torrplay/torrplay.env` from its template
when absent and applies the systemd preset. Run
`sudo systemctl enable --now torrplay` to start the service now and at boot.
The service RPM includes a firewalld profile for the default ports. Use the
`torrplay(1)` man page to enable it in the appropriate zone.
The client includes its man page. Open the viewer with the title-bar
**Help** button or the **TorrPlay Client Help** applications-menu entry.
For manual recovery, open `/usr/share/doc/torrplay-client/help/index.html`.

### Migrating a hand installation to the Fedora RPM

Before switching from a hand installation to the RPM, stop and disable the
service with `sudo systemctl disable --now torrplay`. Move
`/etc/systemd/system/torrplay.service` to a backup location outside systemd's
unit search paths, then run `sudo systemctl daemon-reload`. Leave
`/etc/torrplay`, the `torrplay.service.d` drop-ins, and the data directory
in place. If you used `scripts/linux-service.sh install`, also move
`/usr/local/bin/torrplay` and `/etc/sysusers.d/torrplay.conf` to the backup
location. After installing the RPM, review retained drop-ins before starting
the service. Any `ExecStart=` override should point to the packaged
`/usr/bin/torrplay`.

### Testing the Fedora service lifecycle

The lifecycle CI jobs boot the checksum-pinned Fedora 45 Server guest image
on x86_64 and aarch64 with its stock SELinux policy enforcing. Each run
downloads the official disk, uses a disposable overlay, and verifies that
the backing disk is unchanged. The aarch64 guest runs under QEMU on an
x86_64 runner using RPMs built on aarch64.
Each job installs two service RPM releases with different settings templates.
It checks the systemd preset, active and stopped upgrades, disabled and
masked units, refusal of a hand-installed unit, and retained settings,
service account, and data after erase and reinstall.

All Fedora VM tests use the guest architecture's QEMU emulator, qemu-img,
genisoimage, and firmware (OVMF for x86_64 and AAVMF for aarch64). Set
`FEDORA_VM_ARCH` to the architecture of the RPMs. It defaults to the host
architecture. QEMU uses KVM on matching hosts with access to `/dev/kvm`
and uses software emulation if KVM is unavailable or fails to initialize.
In CI, each architecture's VM checks start after its own RPM job completes.

To reproduce a lifecycle job, download its `lifecycle-fedora-<arch>`
artifact into `target/fedora-lifecycle/fixtures`. Install libguestfs-tools
in addition to the shared VM tools. The guest setup uses
`sudo virt-customize` to configure the overlay.

```sh
fixtures=target/fedora-lifecycle/fixtures
(cd "$fixtures" && sha256sum --check SHA256SUMS) &&
    FEDORA_VM_ARCH=aarch64 bash scripts/run-fedora-service-vm.sh \
        "$fixtures/base.rpm" "$fixtures/upgrade.rpm" \
        target/fedora-lifecycle/serial.log
```

The guest disconnects its external network before the lifecycle checks.
The fixture uses a nondefault loopback API port and adds a synthetic disk
torrent to make the packaged service create a file under `/srv`. For a
custom local download path, give the `torrplay` account write access, add
the directory to `ReadWritePaths=` in a systemd drop-in, and use
`restorecon` to apply the policy's expected labels. The test checks the
labels and queries the SELinux audit log for service denials.

### Testing signed Fedora DNF transactions

CI signs copies of the service and client RPMs with an ephemeral test key.
It signs a second copy of the service upgrade RPM with a different key.
Only the trusted public key goes into the test artifact. The RPM build
artifacts contain the original unsigned packages.

The Fedora VM checks a local service install and upgrade with
`localpkg_gpgcheck=1`, including rejection of the untrusted upgrade without
changing the installed packages, package-owned files, or edited settings.
It also checks that the service installs without the client's desktop
dependencies, that installing the client from the test repository
resolves the matching service version and installs the playback dependencies,
and that DNF upgrades the pair together from signed local RPMs.

The signed DNF test boots Fedora Cloud using the shared VM tools.
Download `signed-dnf-fedora-aarch64` into `target/fedora-dnf/fixtures`.
For x86_64, use the corresponding artifact and set `FEDORA_VM_ARCH=x86_64`.

```sh
fixtures=target/fedora-dnf/fixtures
(cd "$fixtures" && sha256sum --check SHA256SUMS) &&
    FEDORA_VM_ARCH=aarch64 bash scripts/run-fedora-service-vm.sh --dnf \
        "$fixtures" target/fedora-dnf/serial.log
```

### Testing Fedora desktop playback and offline Help

The x86_64 desktop job boots the Fedora 45 Cloud image with a disposable
writable overlay.
It installs the current signed service and client RPMs and verifies their
playback dependencies before installing the tools for the isolated desktop
session, including the OpenH264 plugin that Workstation provides for H.264
playback. Each stage logs the time elapsed since the guest test script
started.
The tests run as an ordinary user on an isolated X11 display after the guest
disconnects its external network. The installed client plays VP9/Opus
WebM and H.264/AAC MP4 served by the installed service from a synthetic
loopback swarm. The test verifies decoded video and records audio through
the session's PipeWire monitor. It also launches a synthetic installed
player and verifies the bytes returned by a Range request through the
packaged client's relay. The test checks that the title-bar
**Help** button and the installed applications-menu entry both open the
dedicated viewer and load the bundled guide.

The job validates the installed references and restarts the client after
an upgrade and after a removal and reinstall. Each launch must discover
the service's retained nondefault listen address from the installed settings
file.

Download `signed-dnf-fedora-x86_64` into `target/fedora-desktop/fixtures`
and install the shared VM tools and FFmpeg with its `libx264` encoder
on the host.

```sh
fixtures=target/fedora-desktop/fixtures
(cd "$fixtures" && sha256sum --check SHA256SUMS) &&
    FEDORA_VM_ARCH=x86_64 bash scripts/run-fedora-service-vm.sh --desktop \
        "$fixtures" target/fedora-desktop/serial.log
```

### Testing signed RPM installation on Fedora ARM64 Workstation

CI downloads and verifies the official Fedora 45 ARM64 Workstation disk
for each run. The test installs both signed TorrPlay RPMs from scratch,
checks the installed settings, service account, service preset, and Help
file, and queries the packaged TorrPlayer renderer's version. It starts
the service with SELinux enforcing and polls over loopback
after disconnecting the guest's external network. Package lifecycle and
signed DNF transaction checks also run on ARM64. Playback and graphical
Help launch are covered by the x86_64 desktop job.

The test applies the image's SELinux file contexts to the paths changed on
the disposable overlay and verifies the labels in the guest before installing
the RPMs. It checks that the backing disk stays unchanged. The extracted
disk and overlay are removed on exit. CI uploads the serial console log
only if the Fedora VM job fails.

Download `signed-dnf-fedora-aarch64` into
`target/fedora-workstation/fixtures`. On the host, install the shared
ARM64 VM tools, libguestfs-tools, `matchpathcon` (`selinux-utils` on Ubuntu),
and `xz-utils`.
The guest setup uses `sudo virt-customize` to configure the overlay.

```sh
FEDORA_VM_ARCH=aarch64 bash scripts/run-fedora-service-vm.sh --workstation-smoke \
    target/fedora-workstation/fixtures target/fedora-workstation/serial.log
```

## Generating offline help

[ADR 14](adr/0014-offline-help.md) uses the same Markdown assembler for
the man pages and standalone HTML. With Python 3.11 or later and
[Pandoc 3.12.1](#installing-the-pinned-pandoc-on-linux), run from the
repository root:

```sh
python3 scripts/build-reference.py html --platform macos --edition application target/reference/macos
python3 scripts/build-reference.py html --platform windows --edition application target/reference/nsis
python3 scripts/build-reference.py html --platform windows --edition service target/reference/msi
python3 scripts/build-reference.py html --platform linux --edition application target/reference/linux-application
python3 scripts/build-debian-client.py stage-help
python3 scripts/build-fedora-rpms.py stage-references
```

Each HTML command writes the English guide to `help/index.html` and the
Russian guide to `help/ru/index.html` under its output directory. Keep both
paths when copying a guide so the language links work. The Debian and Fedora
commands use `target/reference/debian` and `target/reference/fedora` and
include the package release. Open both guides in a browser to check section
navigation, language links, browser find, and copying examples offline.
The theme icon follows the system by default. Click it to cycle through
**System**, **Light**, and **Dark**, or use the arrow keys when the control
has keyboard focus. Check that the contents are accessible from the sidebar
on wide screens and above the article on narrow screens.

The standalone guides embed the Latin and Cyrillic Onest WOFF2 files from
`@fontsource-variable/onest` (5.3.1) and retain its OFL notice. Keep the two
checked-in subsets in sync when updating the client's Onest dependency.

To exercise the standalone Help viewer during development, run the packaged
desktop executable with `--offline-help`. It loads the bundled guides without
launching the main window or starting its server. Test the language switcher
and use **Ctrl+F** or **Command+F** to find text in Help.

On Linux, open Help under both light and dark system themes. Check that the
title bar uses the system theme from its first visible frame. Cycle through
**System**, **Light**, and **Dark** in the viewer and check that the title
bar follows each choice. Choose the opposite of the system theme, switch
languages, then navigate back and forward. Check that the title bar matches
each restored guide. The Linux packaging workflow runs the first-frame
check against the extracted AppImage, selecting each GTK theme through
`APPIMAGE_GTK_THEME`.

On Wayland, the desktop shell looks up the Help icon using the package's
Help desktop entry. Debian and Fedora install the matching entry and icon.
TorrPlayer has a separate hidden desktop entry per edition so that opening
a pinned player starts the corresponding library. The AppImage includes
the application edition's Help and TorrPlayer entries and icons for
desktop integration. An unintegrated AppImage may show the shell's
generic icon on Wayland.

Use the installed Help menu, shortcut, or title-bar button to verify
that it opens the viewer. Launch the AppImage normally to test FUSE and with
`APPIMAGE_EXTRACT_AND_RUN=1` from a writable directory to test independent
extraction. Set `TMPDIR` to an empty, writable directory for that run. Open
Help, close the main window, and verify that Help remains usable. Close
Help and verify that its extraction directory disappears from `TMPDIR`.
Keep the app open while moving or replacing its outer AppImage, then open
Help to check the staged HTML fallback. To run the FUSE smoke test, pass
the packaged image path as `TORRPLAY_SMOKE_APPIMAGE` on a host with FUSE.

### Testing the Windows Help viewer

On a clean Windows 11 VM with a signed-in desktop, follow the
[Windows MSI build and upgrade steps](#running-the-service-on-windows).
Run the smoke test with `-TestHelpWindow` to exercise the viewer in that session.

```powershell
scripts/test-windows-service.ps1 -Package target/msi/torrplay-service.msi -Upgrade $upgrade -TestHelpWindow
```

The smoke test omits the optional Client feature and checks that
**Ctrl+F** focuses the Help search field. It also checks that setup
refuses to proceed when a viewer cannot close, and that an upgrade closes
a responsive viewer without requiring a restart.

Open Help from the installed TorrPlay application or TorrPlay Client.
Verify that the taskbar shows a separate Help button with the open-book
icon. Pin that button, close Help, and verify that the pinned button
reopens Help. Repeat with the **TorrPlay Service Help** shortcut in a
service-only installation.

Unpin the Help button and close Help. If Windows offers **Pin to taskbar**
for the Start shortcut, pin **TorrPlay Help** on the NSIS installation or
**TorrPlay Service Help** on the MSI installation while Help is closed.
Launch Help from the pin and verify that its window groups under that button
with the open-book icon. Check that no second Help button appears.

The Windows CI regression test checks that Shell properties are cleared
when a native test window is destroyed and when the cleanup helper is called
directly before destruction. Check the installer's exit path on a signed-in
desktop. For both NSIS and MSI, leave Help open with its taskbar button pinned,
close the main app or client if it is open, and run the matching installer
upgrade. Verify that setup closes the Help window, that its pinned button
becomes inactive, and that setup finishes without requesting a restart.
After the upgrade, click the pin and verify that the updated guide opens
under the same taskbar button.

Help uses the WebView2 runtime already available to the signed-in user,
including when the TorrPlay service is stopped. If the viewer cannot
start, open the installed HTML path shown in the recovery dialog.
To install or repair the runtime offline, download the **Evergreen
Standalone Installer** for the device's architecture (**x64** or
**ARM64**) on a connected computer and copy it to the offline machine.
Run it as an administrator to make the runtime available to all users.
[Microsoft WebView2 Runtime downloads](https://developer.microsoft.com/en-us/microsoft-edge/webview2/)

In a Windows VM with two signed-in users, repeat the test with Help open
in the other session. Try to reopen Help during both file-in-use
validation and the deferred file changes. Cancel setup before it changes
files and verify that Help can open again. MSI records a refusal in its
installer log. NSIS writes `TorrPlay-help-setup-<process-id>.log` in the
user's temporary directory on failure.

### Reference versions

With `scripts/build-reference.py`, `--version` overrides the default
version. Standalone application guides and Windows service help use
`desktop/tauri.conf.json`. Linux service client guides and man pages
default to `crates/torrplay/Cargo.toml`. The Debian client and Fedora
service staging commands pass the package release. The MSI guide displays
a numeric prerelease or build suffix as a fourth version field, like the installer.
`--markdown` writes the assembled Markdown without Pandoc.
The client references use `--client-mode local`. For a custom Debian preview,
use a separate output directory to keep the staged package help intact:

```sh
python3 scripts/build-reference.py html --platform linux --edition client \
  --distribution debian --version 0.1.0-2 target/reference/debian-preview
```

Add `--markdown` to this command to preview `help/index.md` and
`help/ru/index.md` instead.

The Debian service package job checks deterministic generation, titles,
versions, language links, embedded screenshots, and applicable platform
sections. It checks the reference entries in HTML and man pages against the built
executables and settings templates. To run the same checks locally, install
`groff` (from `groff-base` on Debian and Ubuntu) and use the binaries from
the package build above:

```sh
python3 scripts/check-reference.py --torrplay target/release/torrplay \
  --client desktop/target/client/release/torrplay-desktop
```

Run the check without the two executable paths to verify rendering and
settings-template coverage before building the binaries.

### Installing the pinned Pandoc on Linux

From the repository root, run this in Bash. It uses the checksum for your
architecture from [CI](../.github/workflows/ci.yml) and sets `PANDOC` for
the build and reference commands you run in the same shell.

```bash
if pandoc_bin=$(
  case "$(uname -m)" in
    x86_64) pandoc_sha256=d0c90410e90204c9ca83b8539fac5c7aed01fd537207e4585849f8abc5df20b8 ;;
    aarch64) pandoc_sha256=445d96fd08801fe636cab1158b4f017ee320ac3b7446328b4fe2f902117b19b9 ;;
    *) echo 'The pinned Linux installer supports x86_64 and aarch64.' >&2; exit 1 ;;
  esac
  mkdir -p target/tools &&
    scripts/install-pandoc.sh 3.12.1 "$pandoc_sha256" "$PWD/target/tools"
); then
  export PANDOC="$pandoc_bin/pandoc"
  "$PANDOC" --version
fi
```

## Running the service on Windows

`torrplay service` runs the application as the service edition's Windows
service, which the service manager starts; anywhere else, or started by
hand, it says so and exits with status 2. The service reads its startup
settings from `%ProgramData%\TorrPlay\torrplay.env`, whose template is
`packaging/windows/torrplay.env`. For keys absent from the file, it falls
back to the process environment. The service keeps its data and its
`logs` subdirectory there unless `--data-dir` names another directory.
`TORRPLAY_DOWNLOAD_DIR` in the settings file can select a separate
download directory. Grant the service account Modify permission on the
directory, inherited by its files and subdirectories. The service
reports itself running once the API listens. Its stop control and the system's
shutdown begin the shutdown sequence; the service manager refuses controls
while a service stops, so a second stop cannot hurry it as a second signal
does. A usage error, such as an invalid `TORRPLAY_LISTEN`, stops it with
the service-specific exit code 2. An application failure, such as a port
already in use during startup, uses exit code 1. The service logs both.

For manual development installs and removal, use
`scripts/windows-service.ps1` in elevated PowerShell 7:

```powershell
cargo build --release -p torrplay
scripts\windows-service.ps1 install target\release\torrplay.exe
```

It copies the build to `%ProgramFiles%\TorrPlay` and registers the
`torrplay` service, starting at boot as its virtual account,
`NT SERVICE\torrplay`. Only that account, SYSTEM, and administrators may
change `%ProgramData%\TorrPlay`; users may read the settings file, as the
client does. The settings file is installed only when there is none, and
the service is restarted, so installing again keeps its settings and runs
the new build. The service manager restarts the service after a crash,
after 5 seconds, then 30, then 5 minutes, but not after a failure the
service reports, which a restart would repeat, and the system waits up to
45 seconds for it at shutdown, a preshutdown timeout the script sets with the
service manager's `ChangeServiceConfig2`, through
`scripts/windows-service-config.ps1`, which the test also reads it back with.
`scripts\windows-service.ps1
remove` stops and deletes the service and the build, keeping
`%ProgramData%\TorrPlay` with the settings and the data. The settings file is
in that data directory, so removal keeps it on Windows, while on Linux it is
in `/etc/torrplay`, which removal deletes with the service.

`scripts/test-windows-service.ps1 target\release\torrplay.exe` installs a build
with that script and tests the service as the service manager runs it: its
virtual account, the listener's process, the data directory's permissions,
a second install keeping the settings and restarting, a restart after a
crash, a clean stop, a usage error and a taken port that stop it without a
restart, and removal. It changes the system, so CI runs it on a disposable
Windows runner, in the Windows service job, with an optimized build without
the embedded web client, which the test does not open.

The service edition's MSI, as [ADR 13](adr/0013-packaging.md) decides, comes
from the Tauri bundler: the client, built with its `client` feature and
`desktop/tauri.client.conf.json`, with `desktop/tauri.service.conf.json`,
which adds `packaging/windows/service.wxs`. That WiX fragment installs
`torrplay.exe` and does what `scripts/windows-service.ps1` does, through
Windows Installer, which rolls an install back when it fails, and also adds
inbound firewall rules for the service on private and domain networks. The
wizard and installed product entry use the name **TorrPlay Service**.
The client and service go in `%ProgramFiles%\TorrPlay Client`. The client is
a feature the installer's Custom Setup page can leave out, as `ADDLOCAL=Service`
does from the command line, which `packaging/windows/main.wxs`, a copy of the
bundler's template, adds; compare it with the bundler's own on a Tauri CLI
upgrade. The MSI
refuses while the application is installed for the user running it. Its
ACLs name the service's account by SID, which follows from the service's
name; the fragment says how, should the name change.
`packaging/windows/startup-settings.wxs` adds a service settings page after
Custom Setup on a fresh interactive install. The page offers the download
directory and extra allowed hostnames. It saves supplied values in
`%ProgramData%\TorrPlay\torrplay.env` before starting the service. The service
account must be able to write to the chosen folder on a local drive. Setup
validates the path syntax and hostnames on the settings page. Before starting,
the service checks that its account can create, rename, and remove files and
clean up a temporary subdirectory in the download folder.
If the download field is blank, the service checks the folder named by
`TORRPLAY_DOWNLOAD_DIR` in its environment, or the built-in default if the
variable is unset. A custom folder must be free of TorrPlay data. In the
built-in default folder, the service accepts data owned by the retained
library. A failed check reports service-specific exit code 3. In Event Viewer,
open **Windows Logs → Application** and check the details of event 1001 from
TorrPlay for the folder and reason. Silent installs, upgrades, and installs
that find an existing settings file or a data directory from a completed
installation preserve existing settings. The bundler downloads WiX itself.
From the repository root in elevated PowerShell 7, once the web client is
built and `python` on PATH is Python 3.11 or later:

```powershell
cargo install tauri-cli --version 2.12.4 --locked
cargo install cargo-about --version 0.9.2 --locked --features cli
python scripts/build-reference.py html --platform windows --edition service target/reference/msi
scripts\build-service-msi.ps1 target\msi\torrplay-service.msi

$bundleVersion = (Get-Content -Raw desktop/tauri.conf.json | ConvertFrom-Json).version
$version = [version](($bundleVersion -split '[-+]', 2)[0])
$next = "$($version.Major).$($version.Minor).$($version.Build + 1)"
python scripts/build-reference.py html --platform windows --edition service target/reference/msi/upgrade --version $next
$originalNotices = 'target/msi/torrplay-service.msi.notices.txt'
$fixture = 'target/msi/upgrade-notice-fixture.txt'
Copy-Item -LiteralPath $originalNotices -Destination $fixture
Add-Content -LiteralPath $fixture -Value "MSI upgrade test fixture." -Encoding utf8NoBOM
$upgrade = 'target/msi/torrplay-service-next.msi'
scripts/build-service-msi.ps1 $upgrade -Version $next -Notices $fixture -HelpFile target/reference/msi/upgrade/help/index.html
if ((Get-FileHash "$upgrade.notices.txt").Hash -eq (Get-FileHash $originalNotices).Hash) {
    throw 'The upgrade test requires different notices in the two packages'
}
```

The generation commands use Pandoc 3.12.1. To reuse the guides from CI,
extract `package-references` into `target` and read the upgrade version
from `target/reference/msi/upgrade/version.txt`. The build checks that
the reference is the Windows service guide and matches the selected version.

Open **TorrPlay Service Help** from Start. The shortcut is available to all
users, including when the service is installed without the client. The
shortcut and **F1** in TorrPlay Client open the dedicated viewer. If it
cannot start, open `help\index.html` from the selected program directory.
From the program directory, `.\torrplay.exe --help` prints the absolute path.

With `-Package`, the service test installs the MSI and uses `-Upgrade`
for the upgrade.
It also checks the client, the firewall rules and the upgrade code the
application's installer looks for, which removal must delete, that the MSI
refuses beside a stand-in for the application, that its license dialog shows
`LICENSES/MIT.txt`, and that the service installed alone stays alone through
an upgrade. It compares the installed license with `LICENSES/MIT.txt` and
the installed notices with the `.notices.txt` file saved alongside each MSI
before and after both kinds of upgrade. It verifies the shared Help shortcut,
checks that a standard user can read the shortcut and guide with the service
installed alone in a custom directory, and checks that upgrades replace the
guide and removal deletes it and its shortcut. With `-Wizard`, the test also
uses Node.js 24 to send **F1** through the installed client's WebView2 and
verifies that a new Help viewer shows the guide's language link and search
field. CI builds the upgrade MSI with the next patch version, matching
help, and a distinct notice fixture.
The service installer jobs test both packages on disposable `windows-latest`
and `windows-11-arm` runners.

The Windows packaging jobs run the smoke tests with `-Wizard`. To run them
locally, use elevated PowerShell 7 on a clean Windows VM with a logged-in
English-language desktop. Choose the wizard mode before running the MSI
test. The MSI test retains service data, so restore a clean snapshot before
running another wizard test on the same VM.

```powershell
scripts\test-application-nsis.ps1 target\nsis\torrplay-setup.exe -Wizard
scripts\test-windows-service.ps1 -Package target\msi\torrplay-service.msi -Upgrade target\msi\torrplay-service-next.msi -Wizard
```

Omit `-Wizard` to use the silent smoke checks.
To match CI's player checks, follow the
[TorrPlayer build and smoke instructions](#developing-torrplayer-on-windows).

Each wizard test opens the folder picker, configures extra allowed hostnames
and a download directory with spaces and non-ASCII characters in its name,
and checks the startup log and HTTP responses. The MSI smoke test supplies
the values through public MSI properties and checks that the wizard shows
them. The NSIS test leaves both fields
blank, checks that setup rejects untracked data in the default download
folder, then removes the fixture and completes setup without saving settings.
It also checks that setup validates an absolute environment override, the
installed app accepts a relative override from another working directory,
and setup can retry after a failed application copy. It tests a failed
settings write when the settings directory is absent at the start. The MSI
test checks that a fresh install rolls back if the
default download folder contains existing TorrPlay data, if direct file
writes are denied, or if the API port is busy. It retries successfully with a
writable folder and a free port, then checks that an upgrade and a silent
reinstall preserve the settings file.

### Downloading CI packages

CI builds the production web bundle once per run. Browser and packaging jobs
download that bundle. CI builds the Debian packages and AppImage on Ubuntu
24.04. They share the release service executable, TorrPlayer, and its renderer
for their architecture. On Windows, the NSIS and MSI installers share the
TorrPlayer runtime built for their architecture. Each package goes through
its own install and runtime checks.

GitHub Actions keeps packages, Docker images and index records, and
diagnostic outputs for seven days. CI uploads the macOS runtime sources
before the DMG and keeps them for eight days so they outlast the image.

Intermediate artifacts expire after two days. These include the web
bundle, notices, Help and man pages, shared binaries, and test fixtures.
If a job's inputs have expired, rerun the entire workflow to regenerate
them.

Use an [extended CI run](#choosing-a-ci-run) for package downloads.
For individual builds, use the manual [Android APK](#android-test-apk)
or [macOS DMG validation](#macos-dmg-validation) workflow.
Check that the copied-app test passed before using the image.

| Artifact | Packages |
| --- | --- |
| `application-debian-x86_64`, `application-debian-arm64` | Application `.deb`, AppImage and mpv sources |
| `service-debian-x86_64`, `service-debian-arm64` | Service and standalone client `.deb` files |
| `service-fedora-x86_64`, `service-fedora-aarch64` | Service and standalone client RPMs and checksums |
| `application-windows-x64`, `application-windows-arm64` | Application NSIS installer |
| `service-windows-x64`, `service-windows-arm64` | Service MSI |
| `android-test-arm64`, `android-test-x86_64` | Android debug APKs |
| `application-macos-arm64-attempt-N` | `TorrPlay-arm64.dmg` with TorrPlayer for Apple Silicon on macOS 15+ |
| `torrplayer-macos-arm64-runtime-source-attempt-N` | Sources and notices for the runtime in `TorrPlay-arm64.dmg` |

Download an artifact from the run's page or use the run ID from `gh run list`:

```bash
gh run download RUN_ID -n application-debian-x86_64
chmod +x appimage/torrplay.AppImage
```

### Checking a macOS package

Use the links in the successful copied-app test summary to download the
image and its matching runtime sources. Both artifacts must come from the
same run and build attempt (`N`), even if only the test was rerun.
You can also [build the Apple Silicon package](#apple-silicon-package-with-torrplayer).

Open the resulting image in Finder with the path bar and status bar visible.
Check that both icons and labels fit without scrolling, then drag TorrPlay
onto Applications. Confirm that Finder copies the app.

Use **Help → TorrPlay Help** to open the dedicated viewer. The viewer is a
signed app at `Contents/Helpers/TorrPlay Help.app` inside `TorrPlay.app`.
It contains both guides and can open from Finder or Terminal even if the
main app cannot start.
From Terminal, run the main bundle executable with `--offline-help` or
open the nested Help app. For HTML recovery, select **Show Package Contents**
on `TorrPlay.app` in Finder and open `Contents/Resources/help/index.html`.
The path is also printed in startup diagnostics for the bundled application.

In the packaged app, verify that the Help tile shows the open-book icon
from launch. Keep it in the Dock, quit Help and TorrPlay, and click the
pinned Help tile. Verify that it opens Help under the same tile and leaves
TorrPlay closed. Repeat after moving the outer app bundle.

For manual acceptance, disconnect the network and open help from the menu
after copying the app. On a clean Mac, open the nested Help app from Finder
on a newly downloaded, mounted disk image and follow the standard macOS
approval prompts if offered. Verify both languages open. Repeat after
moving the installed copy. Verify in a disposable setup that the page
still opens when invalid settings or an occupied listen port prevent startup.

### Windows 11 manual install

Use a clean Windows 11 machine or VM for each target architecture. Download
the NSIS installer and MSI in a browser to exercise the prompts users see.
Record the OS build, architecture, Smart App Control state, and any prompts or
blocks. If Windows blocks an installer or executable, record where it
stopped.

1. Run the NSIS installer as a standard user. Verify the MIT license page
   and choose an installation folder with spaces and non-ASCII characters.
   Verify that the TorrPlay settings page follows the folder page.
   Check that the help text fits, choose a writable download directory with
   no existing TorrPlay data, and enter an extra hostname. Finish without
   elevation and verify both values
   in `%APPDATA%\org.torrplay.desktop\torrplay.env`. Launch TorrPlay from
   Start, check that it opens the library, and record any firewall prompt.
   Verify both notice files beside the application in the selected folder.
   Disconnect the network and open **TorrPlay Help** from Start
   (**Справка TorrPlay** on a Russian Windows desktop). Switch back to TorrPlay
   and press **F1**. Verify that the same page opens and TorrPlay stays on the
   current screen. In PowerShell in the selected folder, run
   `.\torrplay.exe --help` and check that it prints the absolute path to
   `help\index.html` in that folder. Reconnect to the network, uninstall from
   Settings, and confirm that the Help shortcut is gone before testing the
   service edition.
2. Before running the MSI, create a new local folder and grant the TorrPlay
   service account Modify access. In elevated PowerShell, use the account's
   SID so the grant works before the service is registered, as the
   [MSI smoke test](../scripts/test-windows-service.ps1) does.

   ```powershell
   $downloads = Join-Path $env:ProgramData 'TorrPlay Test Downloads'
   New-Item -ItemType Directory -Path $downloads
   $serviceSid = 'S-1-5-80-2828507108-2845588903-360128926-4130653692-64400780'
   icacls.exe $downloads /grant "*${serviceSid}:(OI)(CI)M"
   ```

   Run the MSI interactively. Verify the MIT license page, elevation, and
   the service settings page after Custom Setup. Check that the help text
   fits, choose the folder you prepared, and enter an extra hostname.
   Install with the client selected and verify both
   settings in `%ProgramData%\TorrPlay\torrplay.env`. Open the client from
   Start and confirm that it connects to the service. Verify both notice
   files in the selected program directory. Disconnect from the network
   and open **TorrPlay Service Help** from Start. Switch back to the client
   and press **F1**. Verify that the same guide opens and the client stays on
   the current screen. Reconnect after the check.
3. In **Settings → Apps**, uninstall **TorrPlay Service**. Verify that the
   client, service, program files, Help shortcut, and firewall rules are
   removed, and that `%ProgramData%\TorrPlay` remains.
   Repeat from a clean snapshot with the client deselected. Verify the
   service starts and both notice files are present in the service-only install.
   Sign in as a standard user who did not run the installer and open
   **TorrPlay Service Help** from Start. Verify that the reference opens offline.

### Developing TorrPlayer on Windows

The Windows x64 and ARM64 application installers offer TorrPlayer as an
unchecked option. Each packaging job runs the component tests before upload.
The Service MSI on both architectures offers TorrPlayer under **TorrPlay
Client** in Custom Setup with the feature off by default. For an unattended
install, use `ADDLOCAL=Service,Client,TorrPlayer`.

The MSI smoke test opens a local torrent from Watch in the installed client,
launches TorrPlayer, and verifies progress saved to the service. It also
attempts a quiet upgrade during a separate playback check. It expects Windows
Installer error 1603 and a message in the setup log asking the user to close
TorrPlayer. It retries the upgrade after playback closes.
The test also verifies that an upgrade keeps the client installed with
TorrPlayer omitted. On ARM64 it repeats that check with an earlier-version
fixture built without the optional player feature.

Use PowerShell 7 and a native MSVC Rust toolchain. Install the Windows SDK and
the Visual Studio C++ build tools for the host architecture (x64 or ARM64).
Run the compile check in a matching Visual Studio developer shell:

```powershell
$target = (rustc -vV | Select-String -Pattern '^host: (.+)$').Matches[0].Groups[1].Value
cargo check --locked --all-targets --manifest-path player/Cargo.toml --target $target --target-dir target/torrplayer
```

After preparing the web bundle, Help, and package tools for NSIS, build
and check the installer from PowerShell on a disposable Windows VM:

```powershell
scripts/build-torrplayer-windows.ps1
scripts/build-application-nsis.ps1 target/nsis/torrplay-setup.exe -TorrPlayer target/torrplayer-windows
scripts/test-application-nsis.ps1 target/nsis/torrplay-setup.exe -Wizard -WithTorrPlayer
scripts/test-application-nsis.ps1 target/nsis/torrplay-setup.exe -TorrPlayerOnly
```

The installer build includes the player in its generated notices. When
supplying prebuilt notices with `-Notices`, pass the matching Rust target
to `--torrplayer-target` in `scripts/build-notices.py`.
The component test uses an English-language desktop to check clean
installs with and without TorrPlayer, quiet updates in both states,
interactive removal, and uninstall cleanup. It verifies that a locked
component leaves the application installed. It plays a local video through
the installed companion and checks for a video frame, playback progress, and
clean shutdown.

To check the installed-player handoff, use a Windows player that opens M3U
playlists. In both the standalone app and the local Service Client, open
**Settings → Playback and cache → Choose application**, select the player's
`.exe`, then start a local fixture from Watch. Verify playback, close the
player, and switch back to the built-in player. Repeat with TorrPlayer
omitted at setup. A Service Client window opened with `--server` uses the
browser player controls.

For the Service MSI, build the companion, prepare both Help versions, and set
`$next` as described in [Running the service on Windows](#running-the-service-on-windows).
Build both installers with the staged player and use distinct notices for the
upgrade fixture.

```powershell
$package = 'target/msi/torrplay-service.msi'
$upgrade = 'target/msi/torrplay-service-next.msi'
$player = 'target/torrplayer-windows'
scripts/build-service-msi.ps1 $package -TorrPlayer $player
$notices = 'target/msi/upgrade-notice-fixture.txt'
Copy-Item -LiteralPath "$package.notices.txt" -Destination $notices
Add-Content -LiteralPath $notices -Value 'MSI upgrade test fixture.' -Encoding utf8NoBOM
scripts/build-service-msi.ps1 $upgrade -Version $next -Notices $notices `
  -HelpFile target/reference/msi/upgrade/help/index.html -TorrPlayer $player
$testOptions = @{ Package = $package; Upgrade = $upgrade; Wizard = $true; WithTorrPlayer = $true }
```

On ARM64, also build a base-version fixture with the player feature absent and
pass it to the same smoke test.

```powershell
$withoutPlayer = 'target/msi/torrplay-service-without-player.msi'
scripts/build-service-msi.ps1 $withoutPlayer
$testOptions.PackageWithoutTorrPlayer = $withoutPlayer
```

Run the smoke test from elevated PowerShell 7 on a clean VM with a signed-in
English-language desktop.

```powershell
scripts/test-windows-service.ps1 @testOptions
```

### Developing TorrPlayer on Apple Silicon

Build on an Apple Silicon Mac running macOS 15 or later. Install Xcode 26
or later and its Metal toolchain, the Rust Apple Silicon target, Python
3.11 or later, and Homebrew's libmpv. The build creates an ad hoc signed
`TorrPlayer.app` with the renderer helper and its private libmpv libraries.
CI installs mpv and FFmpeg from the Homebrew core revision pinned in the
Apple Silicon packaging job.

```sh
rustup target add aarch64-apple-darwin
brew install mpv ffmpeg
bash scripts/build-torrplayer-macos.sh
player=target/torrplayer-macos/TorrPlayer.app/Contents
renderer="$player/Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface"
env -i PATH=/usr/bin:/bin "$player/MacOS/torrplayer" --surface-version
python3 scripts/check-mpv-surface.py "$renderer"
```

The fixture checks use FFmpeg. For the interactive check, serve the
tracked synthetic video over loopback with byte-range support.
[Caddy's file server](https://caddyserver.com/docs/command-line#caddy-file-server)
can serve the fixture directory.

```sh
brew install caddy
fixtures=target/torrplayer-macos/fixtures
mkdir -p "$fixtures"
cp client/e2e/fixtures/test-pattern.webm "$fixtures/"
printf '1\n00:00:08,000 --> 00:00:18,000\nTorrPlayer subtitle check\n' > "$fixtures/caption.srt"
ffmpeg -y -i "$fixtures/test-pattern.webm" -i "$fixtures/caption.srt" \
  -map 0:v:0 -map 0:a:0 -map 0:a:0 -map 1:s:0 -c copy \
  -metadata:s:a:0 title=Main -metadata:s:a:1 title=Alternate \
  -metadata:s:s:0 title=Captions "$fixtures/tracks.mkv"
caddy file-server --listen 127.0.0.1:8765 --root "$fixtures"
```

In another terminal, launch the bundled player with the stream URL on
standard input.

```sh
printf '%s\n' 'http://127.0.0.1:8765/test-pattern.webm' |
  target/torrplayer-macos/TorrPlayer.app/Contents/MacOS/torrplayer
```

Verify video playback, seeking, fullscreen, overlay visibility, and window
close. For a supplied start position and track selection, launch the
named-track fixture in desktop session mode. Keep the control pipe open
until the window closes for the first run.

```sh
python3 - <<'PY'
import json
import os
import subprocess
import sys

player = "target/torrplayer-macos/TorrPlayer.app/Contents/MacOS/torrplayer"
with subprocess.Popen(
    [player, "--desktop-session", "8"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    text=True,
) as player:
    print(f"TorrPlayer PID: {player.pid}", file=sys.stderr, flush=True)
    url = os.environ.get("TORRPLAYER_TEST_URL", "http://127.0.0.1:8765/tracks.mkv")
    player.stdin.write(url + "\n")
    player.stdin.flush()
    first_position = True
    for line in player.stdout:
        print(line, end="", flush=True)
        if first_position and json.loads(line)["event"] == "position":
            first_position = False
            print("Renderer PID:", flush=True)
            subprocess.run(["pgrep", "-P", str(player.pid), "-f", "torrplay-mpv-surface"], check=True)
            if os.environ.get("TORRPLAYER_TEST_CLOSE_STDIN") == "1":
                player.stdin.close()
    raise SystemExit(player.wait())
PY
```

Verify that video starts near eight seconds and the first `position`
event confirms it. Check that timecodes and the **Main**, **Alternate**,
and **Captions** track names are readable. Close the window and check
for exactly one final `closed` event, exit status zero, and no remaining
renderer with the reported PID. Repeat using the TorrPlayer Dock icon's
**Quit** action. Then repeat with `TORRPLAYER_TEST_CLOSE_STDIN=1` to
exercise the desktop owner closing its control pipe during playback.

For startup failure, run the same Python command with
`TORRPLAYER_TEST_URL=http://127.0.0.1:8765/missing.webm`. Close the window
when it shows the playback error. Verify a nonzero exit status, no
`closed` event, and no new `torrplay-mpv-surface` process left over.

Use an Apple Silicon test Mac running macOS 15 or later without Homebrew.
Move the bundle to another directory on that Mac and repeat playback.
Use the integrated DMG below to check desktop player selection,
authenticated handoff, and profile-based resume.

### Apple Silicon package with TorrPlayer

The Apple Silicon package targets macOS 15 and later. The signed app
contains TorrPlayer and its private libmpv runtime. Use the
[player prerequisites](#developing-torrplayer-on-apple-silicon) and
Pandoc 3.12.1. For distribution, follow the pinned Homebrew instructions
below before installing mpv or FFmpeg. Before creating the DMG, the packaging
script rejects executables or bundled libraries that require a newer macOS
version than the app declares.

```sh
(cd client && pnpm install --frozen-lockfile && pnpm build)
rustup target add aarch64-apple-darwin
cargo install tauri-cli --version 2.12.4 --locked
cargo install cargo-about --version 0.9.2 --locked --features cli
python3 scripts/build-reference.py html --platform macos --edition application target/reference/macos
python3 -m venv target/dmgbuild
target/dmgbuild/bin/python -m pip install --require-hashes --only-binary=:all: \
  -r packaging/macos/dmg-requirements.txt
export PATH="$PWD/target/dmgbuild/bin:$PATH"
```

For local testing with an existing mpv and FFmpeg installation, run
`bash scripts/build-torrplayer-macos.sh` and skip to the DMG command.

For distribution, use the [paired CI artifacts](#downloading-ci-packages)
or build both on a disposable Apple Silicon Mac running macOS 15. Start
with a clean `homebrew/core` checkout at the revision pinned by the
[Mac workflow](../.github/workflows/macos-torrplayer-package.yml) and
no existing mpv or FFmpeg installation. Run this block in Bash. It can
reinstall Homebrew dependencies that use patches from the tap.

```bash
(
  set -euo pipefail
  export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_FROM_API=1
  HOMEBREW_CORE_REVISION=$(awk '$1 == "HOMEBREW_CORE_REVISION:" { print $2 }' \
    .github/workflows/macos-torrplayer-package.yml)
  export HOMEBREW_CORE_REVISION
  core=$(brew --repository homebrew/core)
  [[ $(git -C "$core" rev-parse HEAD) == "$HOMEBREW_CORE_REVISION" ]]
  [[ -z $(git -C "$core" status --porcelain) ]]
  brew install --formula --force-bottle homebrew/core/mpv homebrew/core/ffmpeg
  out=target/torrplayer-macos
  for attempt in 1 2 3; do
    bash scripts/build-torrplayer-macos.sh
    required=$(bash scripts/archive-macos-player-sources.sh "$out" --list-source-builds)
    [[ -n "$required" ]] || break
    if [[ $attempt == 3 ]]; then
      printf 'Missing pinned source builds for %s\n' "$required" >&2
      exit 1
    fi
    while IFS= read -r formula; do
      brew reinstall --build-from-source "$formula"
    done <<< "$required"
  done
  bash scripts/archive-macos-player-sources.sh "$out"
)
```

Only after the selected build succeeds, create the DMG from that same
`TorrPlayer.app`. If any bundled library changes, repeat the player build,
source checks, archiving and DMG build together.

```sh
scripts/build-application-macos.sh target/dmg/TorrPlay-arm64.dmg \
  target/torrplayer-macos/TorrPlayer.app
```

Run the packaged application on an Apple Silicon Mac with authentication
enabled and a test torrent whose seeder you can pause and restart.

1. On the title page, select **TorrPlayer** and press **Play** or **Resume**
   with the required pieces absent from cache and the seeder stopped.
   Verify that preload progress appears and TorrPlayer stays closed.
   Start the seeder and verify that TorrPlayer opens when the preload is
   ready and shows the expected title and controls. Close TorrPlayer,
   stop the seeder, and repeat with another file whose pieces are
   uncached. Choose **Play now** and verify that TorrPlayer opens before
   the preload is ready and starts playing once you start the seeder.
   Check that the Dock shows one TorrPlayer icon and that the grid and
   play mark are visible. Double-click the video background to enter and
   exit fullscreen. Bring TorrPlay
   forward, select TorrPlayer again, and play the same file. Verify that
   the existing TorrPlayer window comes forward with keyboard focus.
2. Seek to a recognizable position and close TorrPlayer. Set TorrPlayer
   as the default under **Settings → Playback and cache**, return to the
   title and verify that **Resume** opens it at the saved position.
3. Quit TorrPlay with Command-Q while TorrPlayer is active, reopen it,
   and verify the final position was saved to the same profile. Repeat
   from the Dock's Quit action. Repeat with a profile
   change and verify the outgoing player closes without writing to the
   incoming profile.
4. In **Settings → Playback and cache**, choose VLC in the application
   picker. Open a title with saved progress, choose VLC in the player
   dropdown, then press **Play**. Repeat the readiness and **Play now**
   checks from step 1 for VLC. Verify VLC receives the stream without
   advancing TorrPlay's saved position. Repeat with IINA and with each
   app already open but idle. Before repeating, stop playback from the
   previous handoff and confirm it has stopped if TorrPlay prompts.
   Stop the installed player, select **Built-in player** in the title
   dropdown, and press **Resume**. Verify that
   TorrPlay asks for stop confirmation and resumes at the saved position
   even if you leave the confirmation open for several seconds.
   Cancel the application picker, then try selecting an app without M3U
   support. Check that the previous player stays selected in both cases.
   Set the installed player as the default, then choose **Remove from
   settings**. Check that the application disappears from the playback
   chooser and the default returns to **Built-in player**.
5. Confirm that a browser session shows no native player chooser.

### macOS DMG validation

Run **Actions → macOS DMG validation → Run workflow** to run the Apple
Silicon checks separately on macOS 15. The job tests the Rust workspace
with default and all features, both desktop configurations and TorrPlayer.
Packaging checks the minimum macOS versions of the executables and
libraries. CI checks the mounted image's Finder layout, volume icon,
signatures, license, notices, app icons and declared system requirements.
It verifies both Help guides against the packaged app's version. It tests
startup with a relocated copy of TorrPlay and runs TorrPlayer playback
directly from the mounted DMG.

Extended CI and standalone validation copy the app from the DMG on the
build runner. Full release validation downloads the exact uploaded DMG
on a fresh Apple Silicon runner for this step. In both cases, CI verifies
the copied app's signature, hides Homebrew and the linker's `/usr/local/lib`
fallback, repeats the startup check, verifies Help and the player chooser,
and tests playback again from the copied app.

The [artifacts](#downloading-ci-packages) include a separate
runtime source archive. A physical Mac is still useful for Finder and
Gatekeeper prompts.

### macOS unnotarized updates

This test requires the built-in updater and two consecutive ad hoc signed,
unnotarized builds of the same app. The earlier build needs a test update
endpoint and public key that match the manifest and updater signature for
the later build. The current disk-image build has no enabled updater.

1. Download the earlier DMG in a browser on a clean Mac with Gatekeeper
   enabled. Drag the app to Applications, open it from Finder, and record
   any prompt. If needed, approve this build with **Open Anyway** in
   Privacy & Security. Confirm it starts and note its version.
2. Install the later build through the app's update flow. Record whether it
   relaunches and reports the new version, and whether macOS asks for
   **Open Anyway** again. Quit the app and open it again from Finder to
   check that launch separately. Keep Gatekeeper enabled throughout.
3. Record the macOS version, architecture, both build versions, and any
   prompts. Report results separately for the initial launch, the updater
   relaunch, and the next Finder launch.

## Benchmarks

`crates/torrplay-bench` is the milestone 5 harness for the benchmark
protocol in `docs/acceptance.md`, and `bench/traces` holds its access traces.
Peers reach the seeders only through a local tracker named in the
benchmark's torrent files and magnet URIs. On one machine with unshaped
loopback, build the server from a clean checkout without the embedded web
client. Save the source revision alongside the binary for the local harness.

```bash
build_revision=$(git rev-parse HEAD) &&
  cargo build --locked --release -p torrplay -p torrplay-bench --no-default-features &&
  printf '%s\n' "$build_revision" > target/release/torrplay.revision
```

```bash
target/release/torrplay-bench fixtures --dir target/bench --tracker http://127.0.0.1:6969/announce
```

```bash
target/release/torrplay-bench seed --dir target/bench --listen 127.0.0.1:7001
```

```bash
target/release/torrplay-bench tracker --listen 127.0.0.1:6969 --peer 127.0.0.1:7001
```

```bash
build_revision=$(cat target/release/torrplay.revision) &&
  test -n "$build_revision" &&
  target/release/torrplay-bench run --trace bench/traces/cold-start.jsonl \
    --dir target/bench --torrplay target/release/torrplay --out cold-start-1.json \
    --label "revision=$build_revision"
```

`fixtures` writes about 4 GiB of generated content once; `seed` and `tracker`
run until interrupted. Each `run` starts a fresh server without DHT, sets its
`cache_capacity_bytes` setting to the trace's cache capacity, replays the
trace once, stops the server with SIGTERM, and writes the run's requests,
torrents, process and cache samples, and summary as JSON. Sampling reads
`/proc`, so runs need Linux. Each run also records its environment as the
protocol lists it, detected rather than given: the OS, kernel, CPU, memory,
frequency governor, and virtualization; the workspace's Rust toolchain and
librqbit revision; the seeder count, asked of the tracker that `fixtures`
recorded; and the namespace's queueing disciplines, which show the shaping.

Build the Rust base and candidate with matching profiles and features. Use
the same fixtures, tracker, verified seeders, and network profile for both
binaries, and alternate their runs when collecting a sample. Keep raw files
for both revisions. Set `before_commit` and `after_commit` to the full
commits used to build the binaries. Label each run with its commit and
network profile so the summaries group each build.

```bash
target/release/torrplay-bench run --trace bench/traces/far-seeks.jsonl \
  --dir target/bench --torrplay /path/to/torrplay-before \
  --out far-seeks-before-1.json --label "revision=$before_commit" --label profile=loopback
target/release/torrplay-bench run --trace bench/traces/far-seeks.jsonl \
  --dir target/bench --torrplay /path/to/torrplay-after \
  --out far-seeks-after-1.json --label "revision=$after_commit" --label profile=loopback
```

`summarize` groups runs by trace, implementation, and labels, and reports
each measurement's median, 90th percentile, minimum, and maximum, as JSON
and as Markdown:

```bash
target/release/torrplay-bench summarize --out summary.json far-seeks-*.json
```

Record the two commits and compare each trace's latency, stalls, CPU, RSS,
cache usage, transferred bytes, and throughput. The harness's Go adapter
and `compare` command can reproduce the
[milestone 5 feasibility results](adr/0007-feasibility-decision.md).

### Temporary torrent grace

With the same fixtures, tracker, and seeders running, use a TorrPlay server
build that supports temporary torrent grace:

```bash
target/release/torrplay-bench run --scenario grace --dir target/bench \
  --torrplay target/release/torrplay --out grace-1.json \
  --label "revision=$(cat target/release/torrplay.revision)" --label profile=loopback
```

The harness streams and verifies 4 MiB, waits for the 60-second idle timeout
and the next retention sweep, then verifies that grace has no readers or
cached pieces. It requests the original URL and checks that it downloads the
same bytes again. The run records the idle wait separately from the resumed
request's time to first byte and time to read the full range. Use
`torrplay-bench summarize --out summary-grace.json grace-[0-9]*.json` to compare
those measurements across runs.

### Shaped networks

The protocol's shaped network needs root. `scripts/bench-netns.sh up fast`
or `up slow` creates a client namespace and three seeder namespaces, seeder
N at `10.77.N.2`, with each link shaped both ways; `down` removes them, and
`DRY_RUN=1` prints the commands instead. Write the fixtures with
`--tracker http://127.0.0.1:6969/announce`, then run each seeder, the
tracker, and the runs inside the namespaces as a normal user:

```bash
sudo ip netns exec tpb-seed1 runuser -u "$USER" -- target/release/torrplay-bench seed --dir target/bench --listen 10.77.1.2:7001
```

```bash
sudo ip netns exec tpb-client runuser -u "$USER" -- target/release/torrplay-bench tracker --listen 127.0.0.1:6969 --peer 10.77.1.2:7001 --peer 10.77.2.2:7001 --peer 10.77.3.2:7001
```

```bash
build_revision=$(cat target/release/torrplay.revision) &&
  test -n "$build_revision" &&
  sudo ip netns exec tpb-client runuser -u "$USER" -- \
    target/release/torrplay-bench run --trace bench/traces/cold-start.jsonl \
    --dir target/bench --torrplay target/release/torrplay --out cold-start-1.json \
    --label "revision=$build_revision" --label profile=fast
```

`scripts/bench-matrix.sh` runs a whole matrix this way: for each profile it
builds the network, starts the three seeders and the tracker, runs the
profile's part of the protocol's matrix round-robin, labels each run with the
commit and profile, tears the network down, and summarizes the profile's runs.
It writes `target/bench-results/<profile>/`, skips runs whose files exist so
an interrupted matrix resumes, and keeps a failed run's log without its
result. Benchmark commands run as the user who invoked sudo, or under `su` as
the checkout's owner. `PROFILES`, `RUNS`, `TRACES`, `DIR`, `OUT`, `BENCH`,
and `BENCH_USER` override its defaults. `DRY_RUN=1` prints its commands
without root. Rust matrices require `COMMIT` to identify the source
revision of the supplied binary. Use a separate output path for each
revision and resume a matrix with the same binary. Set `before_commit`
and `after_commit` to the revisions used to build the binaries. Use a new
output path when switching from the old `commit` label to `revision`.

```bash
sudo env OUT=target/bench-results/before COMMIT="$before_commit" scripts/bench-matrix.sh torrplay /path/to/torrplay-before
sudo env OUT=target/bench-results/after COMMIT="$after_commit" scripts/bench-matrix.sh torrplay /path/to/torrplay-after
```

To pause a matrix, run `sudo scripts/bench-matrix.sh stop`: it stops the
run in progress, which is redone on resume, and waits while the matrix
tears down its seeders, tracker, and namespaces. Signal neither sudo nor su
instead, since su kills its command two seconds after a SIGTERM, cutting the
teardown short. Running the same matrix command again resumes it.

To diagnose a stall, `SERVER_LOG_FILTER` passes TorrPlay's `--log-filter` to
every run, and each run's log then holds the server's logs: the engine's
plans and long reads at debug level, and at trace level librqbit's requests,
chunk claims, and received chunks per peer. Tracing slows the server, so
such runs diagnose rather than measure; keep them in their own `OUT`:

```bash
sudo env COMMIT="$after_commit" SERVER_LOG_FILTER=torrplay_engine=debug,librqbit::torrent_state::live=trace OUT=target/bench-debug PROFILES=slow RUNS=1 TRACES=concurrent scripts/bench-matrix.sh torrplay /path/to/torrplay-after
```

## Rust checks

The root `Cargo.toml` defines the workspace and its shared lint policy;
`Cargo.lock` and `rust-toolchain.toml` are committed. The toolchain file pins
Rust 1.99.1 with rustfmt and Clippy, and rustup installs it on first use, so
local and CI builds use the same version. `clippy.toml` lets tests use
`unwrap` and `expect`, which the workspace lints flag in production code.

The Cargo workspace includes the following crates.

- `crates/torrplay` is the application: the `torrplay` executable, which
  serves `torrplay-server` over `LibrqbitEngine`, and the library that holds
  its configuration, startup, and shutdown sequence, so tests drive them
  without signals. Its tests run milestone 4's scenarios end to end over
  HTTP/1.1 and HTTP/2 against local seeders, from the engine's
  `test-support` feature, and check the milestone's exit criterion.
- `crates/torrplay-api` holds the generated wire types described above.
- `crates/torrplay-bench` is the benchmark harness described under
  [Benchmarks](#benchmarks).
- `crates/torrplay-contract` is test support that checks HTTP requests and
  responses against `api/openapi.yaml`, as ADR 6 decides, and records which
  documented responses tests produce. Crates use it only as a
  dev-dependency.
- `crates/torrplay-core` holds the engine-independent domain: torrent and
  file IDs, the registry, lifecycle state, pagination cursors, and the
  `Engine` trait the server talks to. Its `fake` feature adds `FakeEngine`, a
  scripted engine over the fixtures for tests that run without librqbit.
- `crates/torrplay-dlna` holds the DLNA media server's protocols, as
  [the DLNA contract](dlna.md) specifies them: SSDP, the descriptions, SOAP
  actions, object IDs, and the content tree over a catalog the server
  builds. It knows nothing of torrents or axum; its SSDP tests announce
  over loopback to a test socket instead of the multicast group.
- `crates/torrplay-help-install` coordinates offline Help with Windows
  setup for each installation.
- `crates/torrplay-mcp` is the MCP server `torrplay mcp` runs, as
  [the MCP contract](mcp.md) specifies it, over the official Rust SDK,
  `rmcp`. It is a client of the native API and knows nothing of engines or
  the store; its tests drive it over an in-memory pipe against the server
  on a loopback port with `FakeEngine`.
- `crates/torrplay-media` reads the seek indexes of MP4 and Matroska files,
  as [ADR 10](adr/0010-media-seek-index.md) decides, mapping byte offsets to
  playback times and back. It knows nothing of torrents or engines; its
  tests build synthetic files in code.
- `crates/torrplay-msi` validates and applies settings for the Windows
  service installer.
- `crates/torrplay-profiler` samples live Rust heap allocations and serves
  pprof reports through a dedicated loopback listener in builds with
  [heap profiling](observability.md#heap-profiling) enabled.
- `crates/torrplay-stremio` answers the Stremio addon's resources, as
  [its contract](stremio.md) specifies them, from a library the server
  builds. It knows nothing of engines or HTTP frameworks.
- `crates/torrplay-engine` holds `LibrqbitEngine`, which implements the
  `Engine` trait over librqbit, and beneath it the piece cache, its evictor
  task, memory and disk storage, and the scheduler that turns readers into
  piece priorities. Its tests run the engine against local seeders on
  isolated loopback sessions. Milestone 2's librqbit experiments remain one
  file per experiment, as ADR 2's capability report records. The memory
  storage failure integration test requires the `faults` feature. The
  resume bitfield failure and disk cleanup regressions run as engine unit
  tests.
- `crates/torrplay-server` is the HTTP server: an axum router serving every
  operation of `api/openapi.yaml` over the `Engine` trait. Its tests start it
  on a loopback port with `FakeEngine`, check every exchange against the
  contract with `torrplay-contract`, and require every documented response
  to be produced, apart from the few no engine state can cause. The server
  logs each response with `tracing` by route template and status, at
  `info`, except DLNA's responses, which are `debug` unless they are
  server errors, and logs engine errors with URLs and magnet URIs
  redacted.
- `crates/torrplay-fixtures` generates the deterministic payloads and the
  v1, v2-only, and hybrid metainfo that `docs/acceptance.md` defines.
- `crates/torrplay-store` is the SQLite store ADR 8 decides: the torrents,
  settings, profiles, and credentials, written through one worker thread.
- `crates/torrplay-settings-file` reads the service edition's settings file,
  for the Windows service and the desktop client alike.

### Updating the librqbit fork

TorrPlay pins a commit of the [skunkie/rqbit](https://github.com/skunkie/rqbit)
fork. [ADR 2](adr/0002-engine-selection.md#patch-set) describes the patches.
With `rust-tls`, librqbit builds aws-lc-sys, which needs CMake and a C compiler.

Work on `torrplay/patches` in a checkout of the fork and follow TorrPlay's
development rules there. Keep one commit per patch. Once TorrPlay's
development is complete, submit the patches to upstream `ikatson/rqbit`
under its contribution rules. As the pull requests merge, replace the fork
patches with their upstream implementations.

Run librqbit's own checks in the fork checkout:

```sh
cargo fmt --all -- --check
cargo check --locked -p rqbit --bin rqbit --no-default-features --features rust-tls
cargo clippy -p librqbit --no-default-features --features rust-tls --all-targets -- -D warnings
cargo test -p librqbit --lib --no-default-features --features rust-tls
cargo test --locked -p librqbit --lib --no-default-features --features rust-tls,postgres gated_postgres
```

While iterating, point this workspace at the checkout with a
`[patch."https://github.com/skunkie/rqbit"]` section in `Cargo.toml`. Add
path overrides for `librqbit`, `librqbit-core`, and `librqbit-bencode`, using
the package names from the fork. Keep these overrides local. When publishing
the patch, push the branch and set each librqbit `rev` in the root
`Cargo.toml` to the new full commit hash, including the `bencode` alias.
Refresh all three lockfiles. Desktop and Android use `torrplay-engine` as a
path dependency and resolve the fork in separate workspaces.

```sh
cargo update --workspace
cargo update --workspace --manifest-path desktop/Cargo.toml
cargo update --workspace --manifest-path android/Cargo.toml
```

Before committing, resolve all three workspace graphs with `--locked` and
inspect the lockfile diffs. For a pin-only update, the diffs should consist of
librqbit source hashes.

```sh
cargo metadata --locked --format-version 1 > /dev/null
cargo metadata --locked --format-version 1 --manifest-path desktop/Cargo.toml --all-features > /dev/null
cargo metadata --locked --format-version 1 --manifest-path android/Cargo.toml > /dev/null
git diff -- Cargo.lock desktop/Cargo.lock android/Cargo.lock
```

Rebasing onto a newer upstream revision rewrites the branch: keep each
patch's `GIT_COMMITTER_DATE` equal to its `GIT_AUTHOR_DATE`, push the
rebased branch under a new name rather than force-pushing, so pinned
commits stay reachable, and record the new base revision in ADR 2.

These are the CI checks:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo test --locked --workspace --all-features
RUSTDOCFLAGS='-D warnings' cargo doc --locked --workspace --all-features --no-deps
cargo-deny --locked check
```

The **Rust quality and dependency policy** job runs the workspace, desktop
and Android dependency checks even if formatting, Clippy or rustdoc fails.
Each check reports its own result. All must pass for the job to succeed.

[cargo-deny](https://github.com/EmbarkStudios/cargo-deny) checks licenses,
advisories, duplicate versions, and dependency sources against `deny.toml`.
Install the release CI pins, `CARGO_DENY_VERSION` in
`.github/workflows/ci.yml`, from its GitHub releases, and verify the archive
against the release's `.sha256` file. Extend the allowed licenses only for
licenses compatible with distributing the project under MIT.

Apply formatting with `cargo fmt --all` before checking it. Run the other
checks without modifying the lockfile; update dependencies explicitly when
needed. Add feature-specific configurations when feature behavior is
introduced, including separate configurations if features are mutually
exclusive. Pull requests and pushes to `main` run the workspace tests on
Linux and Windows. [Extended CI](#choosing-a-ci-run) also runs them on
Apple Silicon.

Use local seeders and HTTP servers for integration tests. Keep public swarms
and external services out of automated correctness tests. Bound execution
time, shut down listeners, and await worker tasks before a test finishes.

## Delivery and release milestones

Add release automation when the server produces a runnable artifact and its
supported platforms and packaging are defined. Release delivery should:

1. Validate a version tag and derive the packaged version from it.
2. Run the reusable CI workflow against the exact tagged commit.
3. Build and exercise each supported target before packaging it.
4. Produce versioned archives and checksums.
5. Publish through a dedicated job with narrowly scoped write permissions.
6. Support a manual build-only dry run that does not publish.

[ADR 18](adr/0018-docker-delivery.md) defines Docker delivery, including
runtime dependencies, exposed ports, health checks, data ownership,
persistent volumes, and release checks. Add platform packaging as supported
targets become testable. Deployment requires a concrete hosting target;
this prototype does not yet define one.

### Docker image builds

The Docker jobs in **CI** package the Ubuntu 24.04 service executable
already built on each native runner. Run **CI** manually to request a
build-only run. The Docker index jobs select the tested
`torrplay-docker-{amd64,arm64}-attempt-*` artifacts by upload ID. Choose an
index artifact and use the `amd64.id` and `arm64.id` fields in its
`platform-artifacts.json` to identify the exact platform uploads. The
corresponding `attempt` fields match the platform artifact name suffixes
and can differ from the index job's attempt after a partial rerun. After
extracting each downloaded artifact, run `sha256sum --check SHA256SUMS`
from its directory.

- Each platform artifact contains the OCI image archive (`image.tar`),
  the build and test records (`build.json`), the Ubuntu package source
  inventory (`ubuntu-sources.tsv`), and `SHA256SUMS`.
- Each `torrplay-docker-index-{amd64,arm64}-attempt-*` artifact contains
  `index.json`, `index.digest`, `platform-artifacts.json`, and `SHA256SUMS`.

Each index job pulls the assembled image through a disposable registry on
its native architecture. These jobs use no publishing credentials.

The build-only workflow ends with the verified OCI artifacts. The
publication rehearsals will be added alongside the GHCR workflow as
described in [ADR 18](adr/0018-docker-delivery.md#ci-and-publication).

`ubuntu-sources.tsv` lists the installed binary packages, architectures,
versions, and exact corresponding Ubuntu source packages and versions.
The image includes the same inventory under `/usr/share/doc/torrplay/`.
Before distributing a release, use each tested image's inventory to obtain
the exact source versions, using the Ubuntu source archive or a matching
snapshot. Make the corresponding source bundles available with the image
or provide durable, version-matched download instructions. Verify source
availability before assigning a public release tag.

Build locally on Ubuntu 24.04 with the pinned Rust and Node toolchains,
Corepack, `cargo-about`, and Docker Buildx. Use the same Dockerfile and
inputs as CI:

```bash
(
  cd client
  corepack enable pnpm
  pnpm install --frozen-lockfile
  pnpm build
)
cargo build --release --locked -p torrplay
cargo build --release --locked -p torrplay-bench
python3 scripts/build-notices.py target/package-notices --package-variants
bash scripts/stage-docker-image.sh target/release/torrplay \
  target/package-notices/THIRD-PARTY-NOTICES.txt target/docker-context
docker buildx build --load --tag torrplay-rs:local \
  --build-arg "REVISION=$(git rev-parse HEAD)" \
  --build-arg "VERSION=$(target/release/torrplay --version | cut -d ' ' -f 2)" \
  target/docker-context
```

```bash
(cd client && pnpm exec playwright install --with-deps --only-shell chromium)
bash scripts/test-docker-image.sh torrplay-rs:local target/release/torrplay-bench
```

The test checks the embedded client, readiness on the default and custom
ports, optional password setup through the browser and CLI, range playback
from a local seeder, clean shutdown during playback, and a restart with the
same disk data.
It needs rootful Linux Docker Engine, curl, jq, and Python. CI also runs
the bridge isolation test on a disposable runner and verifies the OCI
index through a local registry on both native architectures.

### Running the Docker image

Start the local image with the [Compose example](../packaging/docker/compose.yml):

```bash
export TORRPLAY_IMAGE=torrplay-rs:local
docker compose -f packaging/docker/compose.yml up -d
```

Keep `TORRPLAY_IMAGE` set for later Compose commands, including `stop`.
The example uses the project name `torrplay`. For each additional instance,
pick a distinct name such as `torrplay-lab` and pass the same
`-p torrplay-lab` to every Compose command for that instance. Compose uses
the project name to give each instance its own network and data volume.
For an additional instance on the same host, make a copy of the Compose
file and change its published host port, for example to
`127.0.0.1:8643:8642/tcp`. Use the same `-f` file and `-p` name for all
commands for that instance.

For a single container without Compose:

```bash
docker network create torrplay
docker run -d --name torrplay --network torrplay --stop-timeout 45 --log-driver local \
  --publish 127.0.0.1:8642:8642/tcp \
  --mount type=volume,src=torrplay-data,dst=/data torrplay-rs:local
```

Open `http://127.0.0.1:8642/`. The examples publish HTTP only on host
loopback. For loopback isolation, use Docker Engine 28 or later, keep
Docker's firewall management enabled, and disable direct routing at both
levels.

- At the daemon level, leave `allow-direct-routing` unset in
  `/etc/docker/daemon.json` and omit `--allow-direct-routing` from the daemon
  startup flags. Restart Docker after changing its daemon configuration.
- At the bridge level, use a dedicated bridge with the default `nat`
  gateway mode for IPv4 and for IPv6 if enabled. Leave
  `com.docker.network.bridge.trusted_host_interfaces` unset and keep
  unrelated containers off the bridge.

See [Docker port publishing](https://docs.docker.com/engine/network/port-publishing/#direct-routing).

For a custom HTTP hostname such as `torrplay.home.arpa`, set
`TORRPLAY_ALLOWED_HOSTS` in the container. In Compose, put
`TORRPLAY_ALLOWED_HOSTS: torrplay.home.arpa` under `environment` for the
`torrplay` service. With `docker run`, put
`--env TORRPLAY_ALLOWED_HOSTS=torrplay.home.arpa` before the image name.
For multiple names, pass a comma-separated list of hostnames without
schemes or ports. See [Running TorrPlay](#running-torrplay).

For inbound BitTorrent peer connections, optionally publish `4240/tcp`
on the intended host address. A password is optional.
If a proxy or Docker forwarding makes external requests appear local,
limit passwordless access to the intended network with host or proxy
access controls. See [ADR 18](adr/0018-docker-delivery.md#networking).

The service runs as UID and GID `10001`. For a bind mount, make its
directory writable by that identity before starting the service, using
the host-mapped IDs when Docker remaps user namespaces. Use a local
filesystem for `/data`. Each instance needs its own data volume and
download directory. To use a separate download mount, set
`TORRPLAY_DOWNLOAD_DIR` to its container path and make it writable by the
service user.

The entry point is `torrplay`. If you supply custom service arguments,
include `--data-dir /data`. An optional password can be set in the web
client or offline while the service container is stopped. Use the named
volume mounted at `/data` for that instance. The Docker CLI example uses
`torrplay-data`. The default Compose project uses `torrplay_data`, and a
project started with `-p torrplay-lab` uses `torrplay-lab_data`.

Use the stopped service's exact image so the password command uses the
same database schema. Read the image ID from the stopped container instead of
resolving a tag again. The command below uses the Docker CLI example's
container and volume names. For Compose, use the ID returned by
`docker compose -f packaging/docker/compose.yml ps -a -q torrplay` as
`service_container`, with the same `-f` and `-p` options used to start the
service. Set `data_volume` to that instance's volume name.

Supply the password on standard input from your secret store. Inspecting
the volume first ensures it already exists.

```bash
data_volume=torrplay-data
service_container=torrplay
service_image=$(docker inspect --type container --format '{{.Image}}' "$service_container") &&
  docker volume inspect "$data_volume" >/dev/null &&
  docker run --rm -i --network none --pull never \
    --mount "type=volume,src=$data_volume,dst=/data" \
    "$service_image" password set --data-dir /data
```

The offline command makes existing disk torrents recheck their data on
the next startup.

The default health check targets `127.0.0.1` at the port in
`TORRPLAY_LISTEN` or port `8642` when the variable is unset. Override the
check if the listener does not accept connections at that address and
port. This includes an IPv6-only loopback listener or a port set with
`--listen` that differs from the probe port. In Compose, use
`["CMD", "/usr/local/bin/torrplay-ready", "<address>:<port>"]` as
`healthcheck.test`. With `docker run`, pass
`--health-cmd '/usr/local/bin/torrplay-ready <address>:<port>'`.
Use brackets around IPv6 literals, as in `[::1]:8642`.

To upgrade, stop the container, retain the prior image digest and
configuration, and back up both the data volume and any separate download
volume. Recreate the container with the new image and the same volumes.
For rollback, restore both volumes from the pre-upgrade copy before
starting the old image. TorrPlay's
[portable backup](lifecycle.md#backup-and-restore) exports library records
and settings.

### Validating Docker DLNA on a LAN

Docker DLNA still needs validation from a second LAN device. For that check,
use rootful Docker Engine on Linux with daemon-level user namespace
remapping disabled. In host networking mode the container shares the host's
network, so the service listens directly on the host and port mappings
have no effect. [Docker host networking](https://docs.docker.com/engine/network/drivers/host/) ·
[ADR 18](adr/0018-docker-delivery.md#networking)

On the Docker host, replace the example IP with the private IPv4 address of
the interface the second device can reach. Use a fresh named volume and
allow SSDP multicast on UDP 1900 and HTTP on TCP 8642 within the test LAN.
Keep DLNA routes off public proxies. Even when TorrPlay has a password,
local DLNA clients can browse and play media without signing in. They can
see the device profile’s recently viewed files and resume positions.
Playback can update that history and those positions.

```bash
lan_ipv4=192.168.1.10
docker run -d --name torrplay-dlna --network host --stop-timeout 45 \
  --log-driver local --env "TORRPLAY_LISTEN=$lan_ipv4:8642" \
  --health-cmd "/usr/local/bin/torrplay-ready $lan_ipv4:8642" \
  --mount type=volume,src=torrplay-dlna-validation,dst=/data torrplay-rs:local
```

1. Open TorrPlay on the configured LAN address. Enable DLNA in Settings
   and add a persisted torrent with a playable test clip from a local seeder.
2. On a second LAN device, discover the server with a DLNA client. Read the
   SSDP `LOCATION` from that device and make sure the advertised
   `/dlna/description.xml` URL uses the selected LAN address and port.
   Fetch the advertised URL from the same device and check the server name.
3. Browse the library, play the clip, and seek from the second device. Use
   the media URL returned by DLNA browsing to send an HTTP range request
   from that device and confirm `206 Partial Content` with the requested
   bytes. See [DLNA discovery and media behavior](dlna.md#discovery).
