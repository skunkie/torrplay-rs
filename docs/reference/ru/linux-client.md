<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

<!-- include: client-usage.md -->

## Как открыть справку без интернета {#offline-guide}

Выберите **Справка по клиенту TorrPlay** в меню приложений или нажмите
**Справка** в заголовке окна клиента. Через меню справку можно открыть,
даже когда служба остановлена. Если в диалоге восстановления есть кнопка
**Открыть в браузере**, нажмите её. Можно также вручную
открыть файл `/usr/share/doc/torrplay-client/help/ru/index.html` в браузере.

## Если клиент не подключается к местной службе {#troubleshooting}

Проверьте адрес и порт в `/etc/torrplay/torrplay.env` или в файле,
указанном в `TORRPLAY_SETTINGS_FILE`. Команда
`systemctl show -p ExecStart --value torrplay` покажет, задан ли параметр
`--listen` в команде запуска. Клиент подключается только к процессу,
который запущен от имени службы `torrplay` или текущего пользователя.
Проверьте состояние службы и журнал запуска.

    systemctl status torrplay
    journalctl -u torrplay -b

Исправив настройки, перезапустите службу.

    sudo systemctl restart torrplay

Проверьте журнал клиента `~/.local/share/org.torrplay.client/logs/client.log`.
Если задана переменная `XDG_DATA_HOME`, журнал находится в этой папке
вместо `~/.local/share`. При каждом запуске клиент начинает журнал заново.
Команды `man torrplay` и `man torrplay.env` открывают справку по службе
в терминале. Для клиента используйте `man torrplay-client`.
