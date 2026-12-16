<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 14. Offline help for desktop packages

- Status: accepted on 2026-11-27
- Date: 2026-11-26
- Viewer amendment: accepted on 2026-12-01

## Context

[ADR 13](0013-packaging.md#manual-pages) defines three Markdown reference
pages and their delivery as Linux man pages. Tests check their coverage
against CLI usage and the settings templates. Some sections describe Linux
paths, systemd, and distribution-specific permissions.

The macOS application ships as an app bundle in a disk image. Windows has a
per-user application installer and a system-wide service MSI with an optional
client. The Linux service client has its own Debian package and opens the
local service, using loopback for the default listen address. Users need a
reference for their installed version, including when the service is
unreachable or the Windows MSI was installed without its client.

## Accepted amendment: dedicated Help window

The original Help entry points handed the guide to the system's HTML handler.
On Windows, the `.html` association can bring up the app chooser even when
the user has a default browser for web links. A shared Help window gives the
desktop packages a consistent way to open the guide and use TorrPlay's styles.

Use a dedicated Tauri Help window on macOS, Windows, and Linux. Tauri uses
WKWebView, WebView2, and WebKitGTK on those platforms, respectively. The
window loads the selected language's bundled HTML locally. Use TorrPlay's
typography, colors, icons, and System, Light, and Dark themes. Keep the table
of contents, section links, and selectable commands. Add a **Find in Help**
field with **Command+F** on macOS and **Ctrl+F** on Windows and Linux.
Limit the viewer to bundled content and give it no access to the desktop
client's native commands or service connection.

Route the existing menu item, title-bar buttons, **F1** shortcuts, and
installed Help launchers to a separate viewer process. The viewer has its
own instance identity scoped to the installed package, guide version, and
invoking user's desktop session. Use the AppImage file path instead of its
transient mount path for that package's identity. Reopening the same guide
in the same session focuses the existing Help window. Help can launch
before the main app, and closing the main window still shuts down the
standalone server while Help stays open.

On macOS, embed a signed TorrPlay Help app with its own bundle identifier
and open-book Dock icon. Bundle both guides inside Help so it can launch
independently. Keep the outer TorrPlay app's HTML copies for direct recovery.
A pinned Help tile launches the viewer directly. Provide a Help launcher
in the Linux desktop packages and a Help-only launch option for
the AppImage. Document how to use each entry point when the main window
cannot start. Keep the bundled HTML and its direct-open recovery paths.
For Help opened from a running AppImage, first stage a complete English
and Russian pair from the running mount in a directory named by a checksum
of both files under `~/TorrPlay Help`. Publish the directory only after
both files are in place and preserve older pairs. Keep the package's
relative paths so the language links work after the AppImage processes exit.

Start the viewer from the running AppImage revision. With FUSE, launch the
desktop executable from the verified running mount and inherit AppRun's
environment and mount keepalive. The Help process retains the mount after
the main window closes. In extract-and-run mode, verify the supervising
runtime and re-enter through the verified outer file with a separate
extraction directory. Remove the running extraction's paths and
bundle-specific environment settings so AppRun configures the new copy.
The viewer checks the expected guide pair before displaying it and
reports readiness once it has opened or focused a usable window for that
pair. Wait for readiness with a bounded timeout. If re-entry is unavailable,
the viewer fails or exits before readiness, or the timeout expires, offer
to open the staged HTML in the selected language and show its path for
manual recovery. Cancel a timed-out launch so it cannot open a second
window after recovery begins. Use the pair from the running mount for
this fallback.

Install the Windows MSI viewer and its all-users Help shortcut with the
required Service feature. Use the Evergreen WebView2 runtime that ships
with Windows 11. The standard MSI ships the viewer and HTML without the
offline runtime installer. Help uses the runtime available to the current
user and never downloads or installs it. Keep the existing WebView2 setup
for the optional MSI Client feature and the NSIS desktop application.
Service-only setup can finish offline even when the runtime is missing or
unusable. If the viewer cannot start, show the installed HTML path in a
native dialog so the user can open the guide manually. Document Microsoft's
separate, architecture-matched Evergreen Standalone Installer for systems
that need offline runtime installation or repair.

On Windows, NSIS and MSI detect Help viewers for the installation being
upgraded or removed across signed-in sessions. Request orderly shutdown
where possible, wait for those processes to exit, and prevent a new viewer
for that installation from opening in any session while its files and
shortcuts are being changed. If a viewer cannot be closed, stop before
replacing or removing its files and tell the user to close Help in the
session where it is open and retry. In unattended mode, return an error
with the reason in the installer log. Other installations' viewers stay open.

### Languages and content

Ship every desktop Help guide and its viewer controls in American English
and Russian. Include the same topics and platform instructions in both
languages for each package version. Use the client terminology and follow
the [Russian translation guidelines](../../.agents/skills/russian-technical-translation/SKILL.md)
when writing the Russian Help.

On first launch, use Russian for a Russian system locale and English for
other locales. Provide a language switcher in the viewer and remember the
user's choice in per-user storage that the launcher can read before the
WebView starts. Keep the current section when switching languages by using
the same section anchors in both versions.

Generate self-contained English HTML at `help/index.html` and Russian HTML
at `help/ru/index.html`. Set each document's HTML language and give it a
local link to the other language so both versions are available from the
direct-open recovery path. Keep those links working in the staged AppImage
copy. On Windows, localize the native fallback dialog using the saved
choice or the same system-locale default, and point it to that language's
file. Extend the reference validator to allow the reciprocal language link
between the two packaged files alongside section anchors.

Add shared user-facing sections before the startup and CLI reference. Start
with adding and playing a torrent, saving it to the library, resuming playback,
choosing audio and subtitles, and choosing memory or disk storage. Follow with
watching on another device and troubleshooting common problems. Use screenshots
where readers need to locate a control or recognize a state. Capture shared
screens with demo fixtures, use platform-specific captures where the controls
differ, and embed them in the HTML with descriptive alt text. Include the
steps in text so the guide works without the images. Capture screenshots
with the corresponding UI language whenever they show interface text, and
write alt text in the guide's language.

Update `scripts/check-reference.py` to allow embedded raster screenshot
data URLs on `img` elements. Check that each generated guide contains the
screenshots expected for its edition and that their alt text is nonempty.
Continue rejecting external and relative image sources and `srcset`.

The first set of screenshots covers these steps.

- **Add a torrent.** Show the add form with **Play** and **Add to library**
  visible so readers can see the temporary and saved options.
- **Save a temporary torrent.** Show the torrent's **Download** panel with
  **Add to library** visible.
- **Choose audio or subtitles.** Use one screenshot of the built-in
  player's shared track menu, with **Audio** open and the **Subtitles**
  button visible. Explain both controls in the text. Add a TorrPlayer
  screenshot if its controls require different steps.
- **Connect Stremio.** Create a link in the demo with two or more sample
  addresses. Capture the newly created link in a clipboard-capable browser
  with **Address other devices use** and **Copy** visible. Use a mock link
  with no real access token.

### Viewer and package verification

Generate and check both languages for every package target. Verify matching
required sections and anchors, language metadata, reciprocal local language
links, and the expected screenshots for each edition and language. Fail
package preflight if either staged file is missing or has the wrong
language, target, or version. Verify that install includes both files,
upgrades replace both, and uninstall removes both wherever those operations
are supported, including the service-only MSI. Test Russian, English, and
unsupported system locales, switching languages offline, restoring the
user's selection, and finding text in both languages. Open both languages
through the HTML recovery path.

Exercise each packaged entry point on macOS, Windows, and Linux, including
both Linux standalone formats and both Linux service-client packages. Verify
that the correct guide opens offline and that the contents, screenshots,
themes, find shortcuts, and copying commands work. Exercise both launch
orders, main-window shutdown with Help still open, and co-installed packages
or versions. Verify that each entry point
opens its own guide and that reopening it focuses the correct window. Test
the Windows service-only MSI offline on x64 and ARM64. With the service
stopped and the optional client absent, verify that a standard user can
open Help with the installed Windows 11 runtime. Also verify that setup
finishes offline when the runtime is missing or unusable, including when
only the installer account has a runtime. On an English Windows system,
save Russian as the Help language, make WebView2 unavailable to a standard
user with that preference, and verify that the native dialog appears in
Russian and points to the readable Russian guide.
Verify that neither service-only setup nor the Help viewer attempts
runtime provisioning, and that desktop application and optional client
setup retain their existing runtime handling. Exercise NSIS and MSI
upgrade and uninstall with Help open and the main application closed.
Verify that a responsive viewer exits, upgrade launches the new guide,
and removal cleans up its files and shortcuts without a viewer-induced
reboot. Check the close-and-retry behavior when the viewer cannot exit,
and confirm that an open viewer from another installation stays open. With
two Windows users signed in, verify that opening Help focuses a window
only in the invoking session. Exercise MSI upgrade and removal while a
different standard user still has Help open, including a launch attempt
from that session while setup changes the viewer files.
Exercise independent launch with the main app unable to start. After
launching AppImage Help, exit the main app and verify that the viewer
retains its FUSE mount or separate extraction and can still open sections
and screenshots and search the guide. Move, remove, and replace the outer
file while its app is still running, then invoke Help. Exercise a matching
image whose viewer fails
before reporting readiness and one whose startup times out. Verify that
recovery uses the running revision's staged pair and that neither a
replacement guide nor a late viewer window appears. Stage guides from two
AppImage revisions, close their app and viewer processes, and verify
both language files and both directions of the language link in each saved
pair after the mounts close.

The viewer is the primary entry point across desktop packages. On macOS
and Linux, when the viewer cannot start and a readable guide is
available, offer **Open in browser** and display the file path. On
Windows, show the file path for manual recovery. Keep documented access
to the bundled HTML for use when the app or viewer cannot start.

The original decision below records the HTML-only design.

## Options

1. **Offline HTML from the reference Markdown.** A browser can display it on
   all three platforms with a table of contents, browser find, and copyable
   commands. The package provides the entry point and the applicable content.
2. **Native help formats.** macOS Help Books provide Help Viewer search.
   A separate Windows format would need its own delivery and validation.
   macOS also supports Terminal man pages, which would need a discoverable
   installation location outside the normal drag-and-drop flow.
3. **Online reference and CLI help.** Online docs need a connection and a way
   to pick the installed version. CLI help covers syntax and is too brief for
   service setup and recovery.

## Decision

Keep the Linux man pages and concise CLI help. Generate a standalone HTML
reference from the same Markdown sources for the macOS and Windows packages,
the standalone Linux Debian package and AppImage, and the Linux service
client's Debian and Fedora RPM packages.
Open the local file with the system's HTML handler, normally a browser.
Help works independently of the TorrPlay server and its WebView. Start
with a table of contents, section anchors, and browser find.

| Package | Reference | Entry point |
| --- | --- | --- |
| macOS application | **TorrPlay Help**, with macOS startup settings and CLI examples | **Help → TorrPlay Help** opens the app bundle resource |
| Windows NSIS application | **TorrPlay Help**, with Windows desktop startup settings and CLI examples | **F1** in the application and **TorrPlay Help** in the user's Start menu |
| Windows service MSI | **TorrPlay Service Help**, with service administration, startup settings, and optional client usage | **Help** on the optional client’s local and remote menu bars, **F1** in the local window, and an all-users **TorrPlay Service Help** shortcut in Start, including service-only installs |
| Standalone Linux Debian package and AppImage | **TorrPlay Help**, with application startup settings and CLI examples | **Help** in the application title bar opens the packaged guide. Open `/usr/share/doc/torrplay/help/index.html` directly from the installed package or the same path inside the extracted AppImage |
| Linux service client Debian and Fedora RPM packages | **TorrPlay Client Help**, with client commands, connection settings, and troubleshooting | **Help** in the client title bar and **TorrPlay Client Help** in the applications menu |

On Windows, the console executable `torrplay.exe --help` in both installers
prints the absolute reference path when the file exists. Resolve it relative
to that executable so custom install directories work and loose binaries
still print ordinary usage. Use the repository's localization rules for
menu text and error messages.

If the macOS app exits before its Help menu is usable, open the bundled
reference directly in Finder. Choose **Show Package Contents** on
`TorrPlay.app`, then open `Contents/Resources/help/index.html`. Document
this route for the app on the mounted disk image and for a copied app.
Include the reference path in startup diagnostics where the app can
report it. The menu and recovery route use the same bundled file.

### Content and source layout

- Keep the three man-page entry points in `docs/man/`. Give each man page
  and HTML reference an explicit, ordered list of Markdown fragments.
  Use one assembler for both output formats. Give Debian and Fedora
  distinct targets that share fragments. Split portable descriptions from
  platform-specific text so each option appears next to the applicable
  instructions for activation, removal, and retained settings. The
  assembled reference is the input to the coverage checks.
- Write platform sections for where to find `torrplay.env`, which settings
  are supported, how they combine, what takes precedence, and how to apply
  changes. Check those details against the startup code and settings
  templates. The desktop reference covers quit and reopen and the
  product-specific configuration directory. The Windows desktop reference
  distinguishes relative launch overrides from the absolute paths that
  setup can validate.
- Cover Windows service settings at `%ProgramData%\TorrPlay\torrplay.env`,
  how the file and process environment interact, `Restart-Service torrplay`,
  and download directory permissions for `NT SERVICE\torrplay`. Include log
  locations and the Event Viewer diagnostic for a failed setup download
  directory check. Explain how to connect the optional client to the service.
- For the Linux client, explain how it chooses the local service address
  and port and what to check if the connection fails. Cover browser access
  to a remote service. Include `--server` instructions for Linux and
  Windows service client builds and macOS application builds that ship the
  remote mode from [ADR 15](0015-remote-service-client.md). In the macOS
  reference, explain how to launch the installed `TorrPlay.app` in remote
  mode, open its local window, and access Help while the remote server is
  unavailable. Keep Linux service administration in the service man pages
  and keep `man torrplay-client` alongside the HTML reference.
- Show the package version and platform on the page. Use local section links
  to cross-reference commands and settings. Render UTF-8 with selectable
  examples and local styling. Opening the page requires no scripts, remote
  fonts, or network requests for rendering.

### Generation and packaging

1. Add a portable build command that assembles the selected Markdown and
   invokes the repository's pinned Pandoc. Take the platform, edition,
   Linux distribution where applicable, packaged client features,
   package version, and output directory as inputs. One Linux CI job
   uses the existing checksum-verified Pandoc installer and uploads the
   architecture-independent references for the package jobs. It renders
   the MSI upgrade fixture using the same next-version calculation as
   the MSI build. The standalone Linux build generates and checks its
   guide before bundling the Debian package and AppImage. Local package
   builds can generate the reference with the pinned Pandoc or use a
   staged reference that passes the target
   and version checks. Generate deterministic HTML without timestamps
   or checkout paths. Fail packaging when the required reference is
   missing or mismatched. Run the same target and version preflight
   before `cargo deb` for the Linux client in both the documented local
   build and CI, including builds using `--no-build`.
2. Generate `help/index.html` before invoking Tauri or WiX. Include it in
   the macOS app resources before signing. Resolve it relative to the
   running app bundle when the Help menu item is used. On Windows, install
   it under the selected program directory. Use a per-user NSIS Start
   shortcut and open the same file with **F1** in the application window.
   Add the WiX help file and its all-users Start shortcut under the
   required Service feature, using the installed file as the machine-wide
   key path. Let Windows Installer manage both. Open the same file with
   **F1** in the optional client. Package the standalone Linux guide at
   `/usr/share/doc/torrplay/help/index.html` in the Debian package and at
   the same path inside the AppImage. The standalone title bar opens help
   with the host's `xdg-open`. The AppImage copies its guide to
   `~/TorrPlay Help` so browsers can read it independently of the mount.
   Install the Linux client
   reference at `/usr/share/doc/torrplay-client/help/index.html` through
   the client's Debian and RPM packages. Add a freedesktop launcher that
   opens the installed file with `xdg-open`. Declare `xdg-utils` as a
   package dependency if it is not already declared.
3. Let updates replace the reference along with the binaries. Pass the
   effective package version to the generator, including when the MSI
   smoke test uses `-Version` to build an upgrade. Keep the reference in
   package resources, separate from editable settings.
4. Document the generation command, prerequisites, installed locations,
   and manual checks in the development guide.

The [Linux RPM packaging ADR](0016-rpm-packaging.md) covers support
targets, dependencies, and service installation and removal.

## Verification and rollout

1. **Content and generation.** Check each assembled reference against
   the commands and options exposed by the packaged CLI and the variables
   in the applicable settings templates, including the desktop templates.
   Render all targets in CI and verify each title, version, internal
   link, and required platform section. Check the Debian and Fedora
   service instructions separately and match the remote client sections
   against the packaged CLI. Check for Linux-only service instructions
   in the macOS and Windows references.
   Regenerate from the same inputs and compare bytes. Render the existing
   Linux pages and confirm the Debian packages still install them.
2. **Package smoke tests.** On macOS, check the mounted image for the
   reference in the app and keep the code signing check. On Windows,
   verify the installed HTML and shortcut target on x64 and ARM64. Run
   installed `torrplay.exe --help` from a different working directory
   after using a custom install directory, and verify it prints the actual
   help path. Check the MSI with and without the client. Press **F1** in the
   installed client and verify that Windows accepts the request to open the
   installed guide. Verify that a standard user who did not install the MSI
   can open the service-only shortcut, that an MSI upgrade replaces the
   reference version, and that each Windows uninstaller removes its help
   file and shortcut. Resolve Start shortcut targets directly in CI.
   On Linux, check that the Debian and Fedora client packages install
   their HTML, man page, and a valid desktop entry pointing to the
   installed reference. Verify that removing the client package removes
   the help file and launcher. Verify the standalone Linux guide in the
   installed Debian package and extracted AppImage. Exercise the AppImage
   Help button, check that the opener receives host settings, and verify
   the saved copy still matches the packaged guide after the app exits.
3. **Manual acceptance.** Open help from each entry point without internet
   access. Verify section navigation, browser search,
   and copying commands. Check that the theme icon follows the system by
   default and cycles through themes using both pointer and keyboard. On
   narrow screens, verify the contents appear above the article and long
   commands scroll within their code blocks. On macOS, exercise the Finder
   route from the mounted disk image and after moving the installed app.
   Verify help still opens after startup fails because of invalid settings
   or an occupied API port.
   On Windows, test a custom install directory with spaces and non-ASCII
   characters. Press **F1** in both the NSIS app and the MSI client and
   check that each opens its installed guide. On Linux, open help from the
   client window while connected to the service, then stop the service and
   open help from the applications menu. Click **Help** in the standalone
   app from both packages. Close the AppImage and reopen the saved copy
   in a browser. With the app closed, also open the installed Debian
   guide and the guide in an extracted AppImage directly.
4. **Implementation order.** Build the shared content and generator first.
   Add the macOS, NSIS, and Linux Debian client packaging and entry points,
   then add the MSI service help and exercise service-only install, upgrade,
   and removal. Bring the Debian client's help files and launcher into the
   RPM packaging work. Add the standalone Linux guide to the Debian
   application package and AppImage.

## Consequences

Help is available offline and matches the installed software. Updates to
shared descriptions flow to the man pages and HTML. Packaging jobs consume
the verified reference for their target and version. Platform-specific
operating instructions still need separate review. The dedicated viewer
provides Find in Help. The HTML recovery path supports the browser's find
command.

## References

- [Pandoc standalone HTML and embedded resources](https://pandoc.org/MANUAL.html#option--embed-resources)
- [Tauri webview runtimes](https://v2.tauri.app/reference/webview-versions/)
- [WebView2 Runtime distribution](https://learn.microsoft.com/microsoft-edge/webview2/concepts/distribution)
- [AppImage runtime and mount lifecycle](https://docs.appimage.org/introduction/software-overview.html)
- [Apple guidance on the macOS Help menu](https://developer.apple.com/design/human-interface-guidelines/the-menu-bar)
- [Freedesktop desktop entry specification](https://specifications.freedesktop.org/desktop-entry/latest-single/)
