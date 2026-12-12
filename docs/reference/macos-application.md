<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

## Connect to a remote server {#remote-server}

In TorrPlay, choose **File → Connect to Server…**. You can also open the
remote window from Terminal without starting the local engine.

    /Applications/TorrPlay.app/Contents/MacOS/torrplay-desktop \
      --server https://torrplay.example

Open TorrPlay from Finder or the Dock to open the local library. Use
**Help → TorrPlay Help** to open the offline guide even if the remote
server is unavailable.

Enter an HTTPS address such as `https://torrplay.example`. To connect over
HTTP, enter a private IP address and click **Connect**. Select **Allow
unencrypted connection**, then click **Connect** again. You can also pass
`--allow-lan-http` with a private HTTP address in `--server`. TorrPlay
remembers approval for that address and port. Use **Forget HTTP approval**
in the dialog to revoke it.

For a video on a remote server, pause the built-in player and let it save
your position. If TorrPlayer is installed, choose **File → Play in
TorrPlayer** and select a person profile. TorrPlayer resumes from that
profile's saved position and saves progress to the same server. It may
ask you to sign in separately from the browser view.

<!-- include: remote-server-safety.md -->

## Choose a player {#player-choice}

In **Settings → Playback and cache**, use **Default player** to choose
the built-in player, an installed player, or TorrPlayer when available.
When the play action offers **Choose player**, you can pick a player for
that video.

The universal package for macOS 15 or later includes TorrPlayer on Intel
and Apple Silicon. The separate packages for macOS 26 or later also
include it.
Select **TorrPlayer** in either player picker to open it in a separate
window with the same audio and subtitle controls as the built-in player.

<!-- include: torrplayer-buffer.md -->

## Startup settings {#startup-settings}

The application reads `torrplay.env` in
`~/Library/Application Support/org.torrplay.desktop`, its default data
directory. It attempts to create a commented template when the file is
absent.

<!-- include: desktop-startup-settings.md -->

## Open help when the app cannot start {#startup-recovery}

In Finder, Control-click **TorrPlay.app**, choose **Show Package Contents**,
and open `Contents/Helpers/TorrPlay Help.app`.

From Terminal, open just the Help viewer:

    /Applications/TorrPlay.app/Contents/MacOS/torrplay-desktop --offline-help

If the viewer cannot start, choose **Open in browser** when offered.
To open the guide manually, open `Contents/Resources/help/index.html` from
the same package contents. The HTML guide also works from the mounted disk
image.

## CLI example {#example}

In Terminal, use the app bundle's executable path. Adjust the path if
you copied the application to another directory.

    /Applications/TorrPlay.app/Contents/MacOS/torrplay --help

<!-- include: desktop-cli.md -->
