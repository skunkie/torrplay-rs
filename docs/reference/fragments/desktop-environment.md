<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: settings-allowed-hosts.md -->

<span id="download-directory">**TORRPLAY_DOWNLOAD_DIR**</span>
:   The directory for torrents in disk storage. The default is
    `downloads` under the data directory. Your account needs write access
    to the directory.

<!-- include: download-directory.md -->

<!-- include: settings-listen.md -->

<span id="log-format">**TORRPLAY_LOG_FORMAT**</span>
:   The format for standard error, **text** or **json**. The default is
    **text** when standard error is a terminal and **json** otherwise.
    Log files always use JSON Lines.
