<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

## Как выбрать плеер {#player-choice}

В разделе **Настройки → Воспроизведение и кеш** откройте настройку
**Плеер по умолчанию**. Выберите встроенный или установленный плеер
либо TorrPlayer, если он доступен. Если рядом с кнопкой просмотра есть
действие **Выбрать плеер**, можно выбрать плеер для этого видео.

TorrPlayer входит в универсальный пакет для macOS 15 и новее. Пакет
подходит для Mac с Intel и для Mac с Apple Silicon. Отдельные пакеты для
macOS 26 и новее тоже включают TorrPlayer. Чтобы открыть плеер в
отдельном окне, выберите **TorrPlayer** в настройках или в меню выбора
плеера. Звук и субтитры переключаются так же, как во встроенном плеере.

<!-- include: torrplayer-buffer.md -->

## Настройки запуска {#startup-settings}

Приложение читает `torrplay.env` из папки данных по умолчанию
`~/Library/Application Support/org.torrplay.desktop`. Если файла нет,
TorrPlay пытается создать шаблон с комментариями.

<!-- include: desktop-startup-settings.md -->

## Как открыть справку, если приложение не запускается {#startup-recovery}

В Finder нажмите на **TorrPlay.app**, удерживая клавишу Control, и выберите
**Показать содержимое пакета**. Откройте `Contents/Helpers/TorrPlay Help.app`.

Чтобы открыть справку из Терминала, выполните команду:

    /Applications/TorrPlay.app/Contents/MacOS/torrplay-desktop --offline-help

Если в диалоге восстановления есть кнопка **Открыть в браузере**,
нажмите её. Чтобы открыть справку вручную, в содержимом пакета
откройте `Contents/Resources/help/ru/index.html`. Этот HTML-файл можно открыть
и на подключённом образе диска.

## Пример команды {#example}

В Терминале укажите путь к исполняемому файлу внутри пакета. Если
приложение скопировано в другую папку, подставьте её путь.

    /Applications/TorrPlay.app/Contents/MacOS/torrplay --help

<!-- include: desktop-cli.md -->
