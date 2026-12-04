<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: settings-allowed-hosts.md -->

<span id="download-directory">**TORRPLAY_DOWNLOAD_DIR**</span>
:   Папка для файлов торрентов, которые хранятся на диске. По умолчанию
    используется папка `downloads` внутри папки данных. У вашей учётной
    записи должно быть право записи в неё.

<!-- include: download-directory.md -->

<!-- include: settings-listen.md -->

<span id="log-format">**TORRPLAY_LOG_FORMAT**</span>
:   Формат сообщений в стандартном потоке ошибок: **text** или **json**.
    По умолчанию используется **text** при выводе в терминал и **json** в остальных случаях. Файлы
    журнала всегда записываются в формате JSON Lines.
