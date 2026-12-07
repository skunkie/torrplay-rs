<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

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

From Terminal, open just the Help viewer:

    /Applications/TorrPlay.app/Contents/MacOS/torrplay-desktop --offline-help

If the viewer cannot start, choose **Open in browser** when offered. To
open the guide manually, Control-click **TorrPlay.app** in Finder and
choose **Show Package Contents**. Open `Contents/Resources/help/index.html`.
This also works with the app on the mounted disk image.

## CLI example {#example}

In Terminal, use the app bundle's executable path. Adjust the path if
you copied the application to another directory.

    /Applications/TorrPlay.app/Contents/MacOS/torrplay --help

<!-- include: desktop-cli.md -->
