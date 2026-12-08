<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

<!-- include: client-usage.md -->

## Choose a player {#player-choice}

When the client reaches the service at a loopback address such as
`127.0.0.1` or `::1`, open **Settings → Playback and cache** and use
**Default player** to choose the built-in player, TorrPlayer, or an
installed player. You can also use **Choose player** for a single video.
TorrPlayer opens in a separate window and needs X11 or XWayland.

<!-- include: torrplayer-buffer.md -->

## Open Help offline {#offline-guide}

Choose **TorrPlay Client Help** from the applications menu or click
**Help** in the client title bar. The applications menu opens the
viewer while the service is stopped. If the viewer cannot start, choose
**Open in browser** when offered. You can also open
`/usr/share/doc/torrplay-client/help/index.html` manually in a browser.

## Troubleshoot a local connection {#troubleshooting}

Check `/etc/torrplay/torrplay.env` for the service's address and port, or
the file selected by `TORRPLAY_SETTINGS_FILE`. Use
`systemctl show -p ExecStart --value torrplay` to check the service command
for a `--listen` override. The client accepts listeners
owned by the `torrplay` service account or the user running the client.
Check the service status and startup log if the client cannot connect:

    systemctl status torrplay
    journalctl -u torrplay -b

After correcting service settings, restart it:

    sudo systemctl restart torrplay

Check the client log in
`~/.local/share/org.torrplay.client/logs/client.log` (under
`$XDG_DATA_HOME` when set). The client starts the log afresh on every run.
See `man torrplay` and `man torrplay.env` for service administration and
`man torrplay-client` for the client reference in your terminal.
