<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

## Choose a player {#player-choice}

In **Settings → Playback and cache**, use **Default player** to choose
the built-in player, TorrPlayer, or an installed player. When the play
action offers **Choose player**, you can pick a player for that video.
TorrPlayer opens in its own window and uses the same audio and subtitle
controls as the built-in player.

<!-- include: torrplayer-buffer.md -->

## Startup settings {#startup-settings}

The standalone application runs its server while the window is open.
Its data directory defaults to `~/.local/share/torrplay` or
`$XDG_DATA_HOME/torrplay` when set. The database, logs, and downloads
are kept there unless you select different directories.

Pass startup options on the command line or set the environment variables
documented below before starting the application. For example, use
`--listen 127.0.0.1:8642` to limit HTTP access to this computer.

<!-- include: desktop-environment.md -->

## Find this guide offline {#offline-guide}

Click **Help** in the title bar to open the Help viewer. To open the
viewer independently, run `./torrplay.AppImage --offline-help` or choose
**TorrPlay Help** from the Debian applications menu.

If the viewer cannot start, choose **Open in browser** when offered. To
open the guide manually, use `/usr/share/doc/torrplay/help/index.html`
on Debian. If the AppImage saved both languages, use the copy under
`~/TorrPlay Help`. You can also extract the guide from the AppImage:

    ./torrplay.AppImage --appimage-extract

Use the image's actual filename, then open
`squashfs-root/usr/share/doc/torrplay/help/index.html` in a browser.

## CLI example {#example}

Start the installed Debian application in a terminal to see its startup
messages:

    torrplay-desktop --listen 127.0.0.1:8642

To pass the same option to the AppImage, run
`./torrplay.AppImage --listen 127.0.0.1:8642` using the image's actual
filename. The Debian package also installs the `torrplay` CLI. The
AppImage includes it at `usr/bin/torrplay` inside the image.

<!-- include: desktop-cli.md -->
