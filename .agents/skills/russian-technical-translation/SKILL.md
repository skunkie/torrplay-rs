---
name: russian-technical-translation
description: Write and review natural Russian for TorrPlay's client and packaged offline Help, including viewer controls and native recovery dialogs. Use for Russian text and its American English counterpart.
---

<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# Russian Technical Translation

The client and packaged offline Help ship in American English and Russian.
Use American English as the source for both, and keep messages and Help topics
available in both languages. Apply the guidelines to the Help prose, viewer
controls, screenshot alt text, and native recovery dialogs. Other project
documentation stays in English.

## Core Objective

Russian UI copy must read as if a Russian-speaking engineer and interface
writer had written it first. It must **never** feel like a word-for-word
translation (calque) from English. Users read it on phones, desktops, and
televisions from several meters away, so it must also be short.

---

## 1. Anti-Patterns of Mechanical Translation

### A. Copula Verbs and the Passive («является», «быть»)

- **Mechanical:** `TorrPlay является приложением для просмотра торрентов.`
- **Natural:** `TorrPlay — приложение для просмотра торрентов.`
- **Mechanical:** `Этот токен может быть использован внешними плеерами.`
- **Natural:** `Токен подходит для внешних плееров.`

### B. Chains of Genitives (нанизывание родительного падежа)

- **Mechanical:** `Ошибка процесса получения метаданных торрента пользователя`
- **Natural:** `Не удалось получить метаданные торрента`

### C. Bureaucratic and Wordy Calques (канцелярит и буквализм)

| Mechanical | Natural | Rationale |
| :--- | :--- | :--- |
| в целях обеспечения | чтобы / для | Bureaucratic filler |
| при осуществлении запуска | при запуске | Split verb with «осуществление» |
| данный / соответствующий | этот / нужный / omit | Needless demonstrative |
| в экземпляре включена | в TorrPlay включена | «Экземпляр» is a clunky calque of "instance" |
| позволяет вам выполнять | позволяет выполнять / можно | Literal "allows you to" |
| предоставляет возможность | умеет / поддерживает / позволяет | Pompous |
| под капотом | внутри / name the component | Idiom calque |
| бесшовно | плавно / без перерывов / сразу | Corporate buzzword |
| обогащение | добавление / загрузка / обновление | Calque of "enrich" |
| прямо из / прямо в | из / в / omit | Emphatic "directly" calque |
| конечная точка | эндпоинт / маршрут API | Literal "endpoint" |
| нативная поддержка | встроенная поддержка | "Native support" of a browser or platform |
| ридеры | потоки чтения / воспроизведение | Calque of stream "readers" |
| успешно сохранено | Сохранено | "Successfully" adds nothing |
| Пожалуйста, введите | Введите | Courtesy words lengthen UI copy |

### D. Clunky Prepositional Phrases

- **Mechanical:** `В случае если вы забыли пароль…`
- **Natural:** `Если вы забыли пароль…`

### E. Pronouns and Lowercase «вы»

- **Address the user as «вы», never «ты»**, in every message.
- **Never capitalize «Вы» / «Ваш»** mid-sentence; that capital belongs to
  personal letters and marketing. Write `вы`, `вас`, `вам`, `ваш`,
  capitalized only at the start of a sentence.
- **Omit pronouns that add nothing:** `Укажите ваше имя и ваш пароль` →
  `Укажите имя и пароль`.

### F. Developer Slang

Keep a professional tone: `бинарник` → `исполняемый файл`, `конфа` →
`настройки`, `фича` → `возможность`, `деплоить` → `развёртывать`,
`залить` → `загрузить`, `скачка` → `загрузка`.

---

## 2. Terminology

Each concept has one Russian name everywhere in the client, as each has one
English name in [the glossary](../../../docs/glossary.md). Add a term here
before using it in a message, and use the glossary's English term in the
English message.

### Library and Playback

| Glossary term | Russian | Notes |
| :--- | :--- | :--- |
| Grace period | Срок хранения после простоя | Server setting for temporary torrents |
| Idle (torrent) | В ожидании | Saved torrent that wakes on playback |
| Idle timeout | Время простоя | Shared label for library and temporary torrent settings |
| Torrents in the library | Торренты в библиотеке | Settings for saved torrents |
| Torrents outside the library | Торренты вне библиотеки | Settings for temporary torrents |
| In grace | Ждёт воспроизведения | A temporary torrent kept available for playback |
| Library | Библиотека | The page and the persisted torrents in it |
| Demo | Демо | Indeclinable: `Выйти из демо` |
| Avatar | Аватар | Not «изображение профиля» |
| Title | Фильм / Сериал when the kind is known; otherwise name the torrent | Never `тайтл` or `титул`, and not `фильм или сериал`, which is clumsy and wrong for other kinds: `Торрент не найден`, `Ничего не найдено`; «название» for a title's name |
| Kind: movie / series / other | Тип: Фильм / Сериал / Другое | Chips and filters |
| Episode | Серия | Not `эпизод`, which reads as a scene. Pages write `1 сезон, 2 серия`; cards and other short places write `С1 Е2` with Cyrillic letters, never `S1 E2` |
| Season | Сезон | Season 0 is `Спецвыпуски` |
| Category | Категория | |
| Genre | Жанр | |
| Poster | Постер | |
| Reader | Поток чтения | Never `ридер`. `Чтение` only in the piece map's legend, for a piece being read. States: `Активен`, `Простаивает`; counts: `активных: 1, простаивают: 0` |
| Idle (reader) | Простаивает | In the settings `простаивающий поток чтения`, so it is not taken for a stream. Not `ожидает`, which is too close to `ждут`, "waiting" |
| Up next | Продолжить просмотр | The row and its entries; resuming and next episodes both belong to it |
| Viewed | Просмотрено | Status of a file |
| Next episode | Следующая серия | |
| Previous episode | Предыдущая серия | |
| Back 10 seconds / Forward 10 seconds | На 10 секунд назад / На 10 секунд вперёд | Playback controls. Keep the number and unit together. |
| Progress saving stopped | Прогресс просмотра больше не сохраняется | Saving is suspended for the current watch |
| Playback warnings | Предупреждения | Compact player summary and the expanded list |
| Close | Закрыть | Close the list without dismissing warnings |
| Unsynced playback positions | Несинхронизированные позиции просмотра | A warning about resetting player-progress.json |
| Progress | Прогресс просмотра; often omitted | `Осталось 26 мин` says it without the noun |
| Dismissal | Убрать из раздела «Продолжить просмотр» | The action; the noun is rarely shown |
| Profile | Профиль | The chooser's heading is `Выберите профиль`; not `Кто смотрит?`, a calque, nor `Кто будет смотреть?` |
| Personal profile | Личный профиль | Includes the default profile and excludes the device profile when counting profiles. |
| Device profile | Устройства | The client's label for it; never offered as someone to watch as |
| Recently added | Недавно добавленные | |
| Home | Главная | The page, in navigation |
| Menu | Меню | The button holding profile, language, and sign-out |
| Settings file format version | Версия формата файла настроек | Keep file names and `format_version` unchanged. |
| Settings | Настройки | The page and the values managed there |
| Help | Справка | `Справка TorrPlay` for the macOS menu item and Windows application shortcut, `Справка по клиенту TorrPlay` for the Linux client launcher |
| Open in browser / Cancel | Открыть в браузере / Отмена | Help recovery dialog when a readable guide is available |
| WebView2 Runtime | Среда выполнения WebView2 | Windows component used by the Help viewer |
| Evergreen Standalone Installer | Evergreen Standalone Installer | Keep Microsoft's download label in English. Describe it as «автономный установщик» when needed. |
| Show Package Contents | Показать содержимое пакета | The Finder context menu item for opening the app bundle |
| Episodes (button) | Серии | Opens a series' title page |
| Details (button) | Подробнее | Opens the title page of anything else |
| Audio (button) | Звук | The player's menu button; the menu's items are audio tracks |
| Opens in 8 seconds | Откроется через 8 секунд | Next episode requires a separate tap to play |
| The transfer timed out | Время ожидания истекло | Backup transfer deadline |
| Transfer interrupted | Передача прервана | A network interruption stopped a local backup transfer. |
| ZIP signature | Начало ZIP-архива | In demo copy, describe the bytes checked without implying a full validation. |
| Play now / Stay here | Смотреть сейчас / Остаться | The end of an episode; `Начнётся через 8 секунд` counts down |
| Search | Поиск | `Найти` for the action |
| Player | Плеер | Inanimate: `выберите плеер` |
| Local IP addresses | IP-адреса этого компьютера | Local service address verification |
| Environment variable | Переменная среды | Preserve the variable name, such as `TORRPLAY_LISTEN`. |
| Default address | Адрес по умолчанию | Service listen address |
| Default player | Плеер по умолчанию | Local playback preference |
| Built-in player | Встроенный плеер | Playback in the TorrPlay window |
| TorrPlayer | TorrPlayer | Branded name of the companion player. Keep the Latin spelling. |
| Optional player | Дополнительный плеер | Heading description for the optional TorrPlayer component in Windows Setup |
| Advanced | Дополнительно | Disclosure for optional player settings |
| TorrPlayer buffer | Буфер TorrPlayer | Local setting for how much video TorrPlayer reads ahead |
| Standard / Larger / Largest | Стандартный / Увеличенный / Максимальный | TorrPlayer buffer presets |
| Installed player | Установленный плеер | An application chosen with the system picker |
| External player | Внешний плеер | Android playback in another app |
| Stopping transfers | Останавливаем передачу данных… | Pending service shutdown |
| Streaming (notification) | Воспроизведение | Distinct torrents with active or idle playback readers in the Android notification |
| Progress saving suspended | Прогресс просмотра пока не сохраняется | Playback without a checkpoint writer |
| Play in the built-in player | Открыть во встроенном плеере | One-time fallback after Android handoff |
| Partial ZIP file | Неполный архив | A document provider could not remove an unfinished backup. |
| Playlist | Плейлист | Keep the M3U format name in Latin letters |
| Audio track | Звуковая дорожка | `Дорожка` alone once the context is clear; not `аудиотрек`. Menus label a track by its language from `Intl.DisplayNames`, capitalized at the start: `Английский (AC-3, 5.1)` |
| Mono / Stereo / channels | Моно / Стерео / `6 каналов` | Surround layouts stay `5.1` and `7.1` |
| Unknown language | Язык не указан | A track whose container names no language |
| Subtitles / Subtitle track | Субтитры / дорожка субтитров | Plural, as the menu's name; `титры` are credits |
| Off (a menu choice) | Выкл. | Subtitles that are off |
| Forced / SDH / Commentary | форсированные / для слабослышащих / комментарии | Lowercase after the language in a label: `Русский, форсированные (SRT)` |
| Not supported | не поддерживается | After a dash in a menu: `Английский (PGS) — не поддерживается` |

### Torrents and Storage

| Glossary term | Russian | Notes |
| :--- | :--- | :--- |
| Torrent | Торрент | |
| Torrent file / metainfo | Торрент-файл | `metainfo` stays in code only |
| Magnet URI | Magnet-ссылка | |
| Add (a torrent) / add page | Добавить / страница добавления | |
| Drop (a file) | Перетащить | The verb for the whole gesture; `Отпустите` only while the file is held over the page |
| Info hash | Инфо-хеш | Dictionary spelling is `хеш`, not `хэш` |
| Metadata | Метаданные | |
| Metadata retrieval | Поиск файлов / получение метаданных | Users see `Поиск файлов…` |
| Persisted torrent | Торрент в библиотеке | |
| Temporary torrent | Временный торрент | |
| Storage mode: memory / disk | Оперативная память / Диск | Never bare `RAM` or `ОЗУ`, nor `память` alone for the mode: `Перенос в оперативную память` |
| Downloaded files | Загруженные файлы | `Скачать` only for a file saved to this device, such as a backup |
| Upload | Отдача / отдано | `Отдача 1 МиБ/с`, `Отдано 2 ГиБ` |
| Stream / streaming | Поток / потоковая передача | |
| Tracker | Трекер | |
| Additional trackers | Дополнительные трекеры | Network settings. Use «публичные торренты» and «метаданные» in the description. |
| Whitespace | Пробельные символы | Includes spaces and tabs within an address. |
| Host (in a tracker URL) | Хост | In copy with «порт», the hostname or IP address portion of a URL. |
| Remove (a poster, an avatar, a value) | Убрать | `Убрать` for what is attached to something else; `Удалить` for what stands alone: a torrent, a profile, a password |
| Applies at once | Действует сразу | Not `Применяется сразу` |
| Preload | Предзагрузка | |
| IMDb ID | ID в IMDb | Stays in Latin letters; an example ID stays as `tt0000000` |
| Pause / resume (a torrent) | Приостановить / продолжить | State label: `Приостановлено` |
| Edit (a torrent) | Изменить | Page heading: `Изменение` |
| Transfer rate | Скорость, `МиБ/с` | |
| Piece | Часть | `Кусок` is informal |
| Piece cache / cache | Кеш | Dictionary spelling, like `хеш`; never `кэш` |
| TorrPlay for Android | TorrPlay для Android | Device token name. |
| Metered network | Сеть с лимитом трафика | Android network consent. |
| Screen lock | Блокировка экрана | Android device authentication. |
| Peer / seed | Пир / сид | Standard BitTorrent usage |
| DLNA discovery | Обнаружение по DLNA | Announcing the media server to TVs. |
| Web interface | Веб-интерфейс | Browser access to the server. |
| Multicast | Многоадресная передача | Network traffic for discovery. |
| DHT, DLNA | DHT, DLNA | Stay in Latin letters, as does a command-line option such as `--no-dht` or `--log-level` |
| Background download | Фоновая загрузка | |
| Background operation | Работа в фоне | Android settings for the foreground service and idle downloads. |
| Allow access from other devices | Разрешить доступ с других устройств | Android LAN setting. |
| External access | Внешний доступ | Android network settings group. |
| Reset access | Сбросить доступ | Clear the saved LAN configuration after a storage error. |
| Private IPv4 address | Частный адрес IPv4 | DLNA prerequisite on Android. |
| Allowed hosts | Разрешённые хосты | Additional names for the LAN listener. |
| Listen address | Адрес для подключения | Address clients use on the approved network. |
| Android server | Сервер на Android | The device serving the web interface and API. |
| Saved address | Сохранённый адрес | Previous Android listener shown for local review. |
| Copy address | Скопировать адрес | The active server address, without credentials. |
| Playback and cache | Воспроизведение и кеш | Settings section with the Android foreground service switch. |
| Download to disk when idle | Загружать на диск во время простоя | Saved Android setting, separate from the current session. |
| Keep foreground service on | Оставлять службу TorrPlay включённой | Android foreground service with a notification. |
| Addon (Stremio) | Аддон | `Stremio` stays in Latin letters, as do `MCP`, `localhost`, and a local address |
| Log / log record | Журнал / запись | Never `лог` |
| Standard error (stderr) | Стандартный поток ошибок | Includes log messages written to stderr |
| Build (of the application) | Сборка | Never `билд` |
| Service (the service edition's system service) | Служба | Feminine: `Служба TorrPlay не отвечает`, `запустите её`; never `сервис`. Windows' list of them is `«Службы»` |
| Log level: error, warn, info, debug, trace | Уровень журнала: error, warn, info, debug, trace | The names stay in Latin letters, as the records show them |
| Pinned / eviction (cache) | Закреплено / вытеснение | |

### TorrPlay as a Subject

`TorrPlay` is masculine, as `сервер` is: `TorrPlay недоступен`,
`TorrPlay запущен`, never `недоступно`.

### Engine

Do not translate **engine** as `движок`. Name what the user experiences: while
the application starts, restores, or stops, the banner says
`TorrPlay запускается`, `TorrPlay восстанавливает торренты`, or
`TorrPlay останавливается`; for the BitTorrent part, say `торрент-клиент`.

### Security

| Glossary term | Russian | Notes |
| :--- | :--- | :--- |
| Authentication | Аутентификация | Proving who is calling: the password or a token |
| Authorization | Авторизация | What a token's scope allows; never use it for signing in |
| Password | Пароль | |
| Remove the password | Удалить пароль | Android recovery after stopping playback and the foreground service. |
| Access token | Токен доступа | |
| Playback token | Токен воспроизведения | |
| Key (of a Stremio link) | Ключ | The token as the link holds it |
| Sign in / sign out | Войти / Выйти | The page is `Вход` |
| Revoke (a token) | Отозвать | |
| Token scope | Доступ | `Полный доступ`, `Только воспроизведение`, `Только метрики` |
| Metrics | Метрики | |
| Backup | Резервная копия | The file itself may be `архив` |
| Torrent inspection | Проверка торрентов | Memory needed to validate torrent metadata. |
| Absolute ZIP limit | Максимальный размер ZIP-архива | The app-wide ceiling. A transfer can have a lower limit. |
| Storage reserve | Запас свободного места | Space needed for backup or restore, including temporary files. |
| ZIP directory | Каталог ZIP-архива | Index of files inside an archive. |
| Uncompressed size | Размер после распаковки | Total across all archive entries. |
| Current library | Текущая библиотека | Records already on this device before restore. |
| Free up storage | Освободить место на устройстве | Distinguish storage from available RAM. |
| Restored library | Восстановленная библиотека | Projected size after backup replacement. |
| Backup limit | Лимит для резервной копии | Use «не менее» for a partial measurement when reading stopped at the limit. |
| Restore capacity | Лимит памяти для восстановления | Explain when a backup exceeds the device budget. |
| Partial backup | Неполная резервная копия | A canceled export may leave a file. |
| File picker | Окно выбора файла | Android document selection. |
| Document provider | Приложение для работы с файлами | Android file access errors. |
| Restore (a backup) | Восстановить | |

### Animacy of Borrowed Nouns

Nouns that name software (`плеер`, `клиент`, `сервер`, `профиль`) are
inanimate: the accusative matches the nominative. Write `выберите плеер`,
not `выберите плеера`. Genitives are unaffected: `для внешних плееров`.

---

## 3. UI Copy

### A. Brevity

- **Buttons and menu items** use an infinitive or a short noun phrase:
  `Войти`, `Сохранить`, `Удалить`, `Показать ещё`, `Повторить`.
- **Labels and badges** fit one line, about 30 characters: `Поиск файлов`,
  `Приостановлен`, `Ошибка`.
- **Russian runs about 30% longer than English.** Layouts must let labels
  wrap; never shorten a Russian message into ambiguity to fit a width
  chosen for English. Check each changed page in Russian at 360 pixels wide.
- **Sentence case** in both languages: `Недавно добавленные`, never
  `Недавно Добавленные`.

### B. Mood

- Buttons and setting names: infinitive or noun phrase.
- Instructions in errors and empty states: imperative with `вы` implied
  (`Введите пароль`, `Попробуйте ещё раз`).
- Questions that confirm an action mirror the button:
  `Удалить «Night Ferry»?` with `Удалить` / `Отмена`.
- Leave without saving: `Уйти без сохранения`. Use it alongside `Отмена`
  when leaving a form would discard unsaved edits.

### C. Capitalization After a Colon or Arrow

Text that continues the sentence after a colon or `→` stays lowercase:
`Ошибка: торрент не найден`. A label or value inserted after a colon keeps
its own capital: `Тема: Светлая`, `Режим хранения: Оперативная память`.

### D. Setting Values Answer the Name

A value shown under or beside a setting must not repeat the setting's name:
`Тема` → `Как в системе` / `Светлая` / `Тёмная`, not `Светлая тема`.

### E. Templates and Placeholders

Messages are templates; `{name}`, `{count}`, and similar parameters are
filled at runtime, and the text around them must stay grammatical for every
value.

- **Check what fills a parameter** before choosing the grammar around it. A
  parameter filled with library data (a title, a genre, a profile name) or
  another translated label arrives in the nominative and cannot be inflected.
  - *Broken:* `Профиль переключён на {name}` → `…на Аня`.
  - *Fixed:* `Профиль: {name}`, or put the name where the nominative fits.
- **Quote library data** shown inside a sentence with «ёлочки»:
  `Убрать «{title}» из раздела «Продолжить просмотр»`.
- **Agree with the enclosing message**, not with the English: a fragment
  shown inside another string takes that string's gender and number.

### F. Plurals

Russian has three plural forms (`1 серия`, `2 серии`, `5 серий`, and
`21 серия`), which `Intl.PluralRules("ru")` names `one`, `few`, and `many`;
fractions use `other`.

- Every message with a count gives all forms Russian needs, through the
  message library's plural variants. Never build a plural by appending a
  suffix in code, and never reuse the English singular/plural split.
- A unit abbreviation needs no plural: `Осталось 26 мин`, `5 ч 10 мин`.
  Prefer it where space is short.

### G. Numbers, Dates, and Sizes

- Format numbers, dates, times, durations, and relative times with `Intl`
  for the current locale; never assemble them from strings. Russian uses a
  decimal comma and a space between thousands, which `Intl` provides.
- Put a non-breaking space between a number and its unit: `100 мс`,
  `256 МиБ`. A percent goes through `percentText`, which uses `Intl`: `40 %`
  in Russian, with that space, and `40%` in English.
- **Sizes are binary**, with IEC symbols, in both languages: `B`, `KiB`,
  `MiB`, `GiB`, `TiB` and `Б`, `КиБ`, `МиБ`, `ГиБ`, `ТиБ`, with
  1 MiB = 1,048,576 bytes. They match the settings' values (`256 МиБ`), the
  documentation, and what torrent clients such as qBittorrent show. Never
  show decimal units (`MB`, `МБ`), and never label a binary value `MB`.
- **Rates** are binary bytes per second, like sizes: `12,5 МиБ/с`,
  `12.5 MiB/s`, never bits (`Мбит/с`).
- `Intl` has no binary units, so sizes and rates go through the client's
  formatting helper: it formats the number with `Intl.NumberFormat` for the
  locale, chooses the unit, and joins the localized symbol with a
  non-breaking space. Do not use `Intl`'s byte or bit units; its Russian
  rates also end in a Latin `c` (`Мбит/c`).
- Grep for units and labels built in code (such as `` `${n} min left` ``)
  that bypass the messages, and move them into messages.

### H. Errors

- The server's Problem Details `detail` is English. Show the client's own
  message for each problem type it knows (`Неверный пароль.`,
  `Слишком много попыток. Подождите немного.`). For unknown types in Russian,
  show a localized fallback with the HTTP status. Keep server diagnostics
  in English only. Choose translations by structured fields, never by
  matching the text of a diagnostic.
- Say what happened and what to do, without blame or apology:
  `Не удалось подключиться к TorrPlay. Попробуйте ещё раз.`

### I. Library Data Stays as Stored

Titles, descriptions, genres, categories, file names, audio track names, and
the names people give profiles are data, shown exactly as stored. Do not
translate, transliterate, or re-capitalize them.

The two profiles the server creates are the exception: the device profile,
named `Devices`, and the first person profile, named `Default` until someone
renames it. The client shows its own label for them, `Устройства` for the
device profile (recognized by its kind) and `Основной` for a person profile
whose name is still exactly `Default`.

### J. Accessibility Text

- `aria-label`, `title`, image `alt`, and text shown only to screen readers
  are messages like any other, in both languages, and follow every rule
  here: `Убрать «{title}» из раздела «Продолжить просмотр»`.
- The page's `<html lang>` follows the chosen language, `en-US` or `ru`, so
  screen readers pronounce the text correctly.

### K. The Player's Own Labels

The player's controls, tooltips, announcements, and error dialogs come from
Video.js's Russian pack. `client/src/lib/player/labels.ts` replaces only the
labels that break this skill, such as a missing «ё» (`вперед`), a plain
space before a unit, or an error that addresses the user (`ваш браузер`);
other wording stays as the pack has it. When upgrading Video.js, check its
Russian pack for new or changed labels that break the skill, and replace
those too.

---

## 4. Typography

- **Letter «ё».** Write «ё» wherever it belongs, including short participles
  and adjectives (`включён`, `сохранён`, `тёмная`) and words like `ещё`,
  `её`, `объём`, `учётный`. Watch pairs it distinguishes, such as `все` /
  `всё`.
- **Quotation marks.** Angle quotes («ёлочки») in visible text, „лапки“
  inside them. Straight quotes only in code.
- **Dashes.** A spaced em dash (`—`) for definitions and asides; a hyphen
  without spaces in compounds (`веб-интерфейс`, `magnet-ссылка`,
  `торрент-файл`). Ranges use an en dash without spaces: `1–3`.
- **Ellipsis.** One character (`…`) for progress states: `Загрузка…`,
  `Поиск файлов…`.
- **Non-breaking spaces** between a number and its unit, and after short
  words that must not end a line (`в`, `и`, `с`, `к`, `о`) in longer
  messages. Write them as `\u00A0` in the messages file, never as the
  invisible character, so a reviewer can see them.

---

## 5. Accuracy Before Wording

A faithful translation of a wrong English message is still wrong.

- **Describe what the code does.** Check the behavior in the client and the
  server (`crates/`, `api/openapi.yaml`, `docs/lifecycle.md`) before writing
  either language.
- **Cover everything a setting controls**, not only its most visible effect.
- **Fit every place a message is shown.** Grep the message's key; when one
  key is shown in several places, its text must be true in all of them.
- **Fix the English first.** When the English message uses jargon or states
  something inaccurate, correct it, then translate the corrected text, in
  the same change.

---

## 6. What Is Never Translated

- Code, paths, query parameters, JSON members, and problem type names.
- Protocol and format names: BitTorrent, DLNA, UPnP, Stremio, MCP, HTTP,
  Matroska, WebVTT.
- `TorrPlay` and other product names.
- Codec and subtitle format names: AAC, AC-3, E-AC-3, DTS, FLAC, MP3, Opus,
  Vorbis, PCM, SRT, ASS, SSA, PGS, VobSub.
- Episode codes inside file names, such as `S01E02`; the client's own short form is `С1 Е2`.

---

## 7. Self-Review Checklist

When adding or changing a Russian message:

1. **Read aloud:** does it flow as Russian, or as English with Russian words?
2. **Wordiness:** no `является`, `данный`, `осуществление`, `в целях`,
   `успешно`, `пожалуйста`.
3. **Pronouns:** the user addressed as `вы`, lowercase; needless pronouns
   removed.
4. **Brevity:** buttons and labels short enough for a television; the page
   still works at 360 pixels in Russian.
5. **Terminology:** every term from the tables above, one term per concept,
   and borrowed software nouns inanimate.
6. **Templates:** each parameter's source checked; the text grammatical for
   every value; library data quoted and uninflected.
7. **Plurals:** every count has `one`, `few`, `many`, and `other` forms, or
   uses an abbreviated unit.
8. **Formatting:** numbers, dates, and durations come from `Intl`; units
   separated by a non-breaking space.
9. **Typography:** «ё» everywhere it belongs, «ёлочки», correct dashes,
   one-character ellipsis, `\u00A0` where a space must not break, and
   capitals after a colon only for inserted labels and values.
10. **Accessibility:** labels, titles, and screen-reader text translated
    like visible text.
11. **Accuracy:** the message matches what the client and server do, at every
    place its key is shown, and the English says the same thing.
12. **Parity:** the message exists in both languages, and the client's checks
    and tests pass.
