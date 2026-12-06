<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

## Как выбрать плеер {#player-choice}

В Windows x64 выберите **TorrPlayer** в разделе **TorrPlay Client** на
странице выбора компонентов. Плеер работает со службой на этом
компьютере.

<!-- include: torrplayer-buffer.md -->

## Управление службой {#service-administration}

Установщик регистрирует службу `torrplay`. Чтобы проверить её состояние
или перезапустить после изменения настроек, откройте PowerShell от имени
администратора.

    Get-Service torrplay
    Restart-Service torrplay

Служба работает от имени `NT SERVICE\torrplay`. Папка данных по умолчанию
находится в `%ProgramData%\TorrPlay`. В подпапке `logs` хранятся журналы
в формате JSON Lines. Если установщик не смог проверить папку загрузок,
найдите событие TorrPlay с кодом 1001 в журнале «Приложение» Windows.
Там указаны путь и причина ошибки.

## Настройки запуска {#startup-settings}

Редактируйте `%ProgramData%\TorrPlay\torrplay.env` от имени администратора.
Записывайте по одной паре `NAME=value` на строку. Заключайте значения
с пробелами в кавычки. Строки с `#` в начале считаются комментариями.
Значения, которых нет в файле, служба берёт из переменных среды процесса.
Параметры запуска службы имеют приоритет над отдельными настройками.
Каждый параметр `--allowed-host` добавляет одно имя к выбранному списку.

<!-- include: settings-allowed-hosts.md -->

<span id="download-directory">**TORRPLAY_DOWNLOAD_DIR**</span>
:   Папка для файлов торрентов, которые хранятся на диске. По умолчанию
    используется папка `downloads` внутри папки данных службы. Для другой
    папки предоставьте учётной записи `NT SERVICE\torrplay` разрешение
    **Изменение** с наследованием для вложенных папок и файлов. Служба
    должна уметь создавать, переименовывать и удалять файлы.

<!-- include: download-directory.md -->

<!-- include: settings-listen.md -->

<span id="log-format">**TORRPLAY_LOG_FORMAT**</span>
:   Формат сообщений в стандартном потоке ошибок: **text** или **json**.
    Для службы по умолчанию используется **json**. Файлы в папке `logs/` всегда используют
    формат JSON Lines.

## Команды {#commands}

Запустите `.\torrplay.exe --help` из папки установки, чтобы увидеть
все команды и параметры. Перед изменением пароля, созданием или
восстановлением резервной копии остановите службу из PowerShell
от имени администратора. Указывайте в каждой команде `--data-dir`,
чтобы она работала с базой службы. Если служба запущена со своим
параметром `--data-dir`, запишите указанный там путь в `$data`.

    Stop-Service torrplay
    $data = Join-Path $env:ProgramData 'TorrPlay'

В PowerShell 7.2 и новее введите новый пароль, не показывая его на экране.

    Read-Host -MaskInput 'New TorrPlay password' |
      .\torrplay.exe password set --data-dir $data

Чтобы удалить пароль, выполните команду ниже.

    .\torrplay.exe password remove --data-dir $data

Чтобы создать резервную копию в домашней папке, выберите свободное имя
файла. TorrPlay не перезаписывает существующие архивы. Храните архив
в надёжном месте: в метаданных торрентов могут быть учётные данные
приватных трекеров.

    $backup = Join-Path $env:USERPROFILE 'torrplay-backup.zip'
    .\torrplay.exe backup create --output $backup --data-dir $data

При запуске после восстановления служба удалит загруженные файлы торрентов,
для которых восстановленная библиотека не использует хранение на диске.
Загруженные файлы не входят в резервную копию. Для восстановления
подставьте путь к архиву вместо `C:\Backups\torrplay.zip`.

    .\torrplay.exe backup restore 'C:\Backups\torrplay.zip' --data-dir $data

После выполнения команды запустите службу.

    Start-Service torrplay

**torrplay service**
:   Запускает службу Windows. Диспетчер служб запускает её с настройками
    **TORRPLAY_** из *%ProgramData%\\TorrPlay\\torrplay.env*. Данные
    хранятся в той же папке, если в **\--data-dir** не указана другая.
    Команда принимает параметры обычного запуска. При запуске вручную
    или вне диспетчера служб команда сообщает об этом и возвращает код 2.

<!-- include: cli-commands.md -->

## Параметры командной строки {#options}

<!-- include: cli-options-portable.md -->

<!-- include: client-usage.md -->

## Если клиент не подключается {#troubleshooting}

Если установили клиент TorrPlay, откройте его из меню «Пуск». Нажмите
**F1** в окне клиента, чтобы открыть эту справку. Клиент проверяет,
что выбранные адрес и порт принадлежат запущенной службе TorrPlay.
Если подключиться не удаётся, проверьте состояние службы и адрес
в `%ProgramData%\TorrPlay\torrplay.env` или в файле, указанном в
`TORRPLAY_SETTINGS_FILE`. Выполните `sc.exe qc torrplay` и проверьте,
задан ли `--listen` в строке `BINARY_PATH_NAME`. Перед повторным
запуском клиента проверьте журнал
`%LOCALAPPDATA%\org.torrplay.client\logs\client.log`. При каждом
запуске клиент начинает журнал заново.
