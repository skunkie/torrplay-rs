<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

## Choose a player {#player-choice}

Select **TorrPlayer** during Setup to make it available
under **Default player** in **Settings → Playback and cache**.

To use an installed player, select **Choose application** in the same
section and select the player's `.exe` file. The player must be able to open
M3U playlists. You can then select it under **Default player**.

<!-- include: torrplayer-buffer.md -->

## Startup settings {#startup-settings}

The application reads `%APPDATA%\org.torrplay.desktop\torrplay.env`. An
interactive installer can create this file with the download directory
and allowed hosts you choose. The default data directory is
`%APPDATA%\torrplay\data`.

<!-- include: desktop-startup-settings.md -->

The desktop application resolves a relative download directory override
from its working directory. During interactive setup, supply an absolute
path for `TORRPLAY_DOWNLOAD_DIR` or leave the variable unset so setup can
validate the directory it will use.

## Open Help offline {#offline-guide}

The **TorrPlay Help** shortcut in Start opens the English guide. On a Russian
desktop, the shortcut is labeled **Справка TorrPlay**. Select **Русский** at
the top of the page to switch to Russian.

## CLI example {#example}

In PowerShell, use the executable from the installed program directory.
Adjust the path if you chose a different directory.

    & "$env:LOCALAPPDATA\TorrPlay\torrplay.exe" --help

<!-- include: desktop-cli.md -->
