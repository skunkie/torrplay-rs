// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, it } from "vitest";

import { profile } from "../../testing";
import { ApiError } from "../api/http";
import { en } from "./en";
import { detect, failureMessage, i18n, profileName, torrentFailure } from "./index.svelte";
import { ru } from "./ru";

it.each([
  [["ru-RU", "en-US"], "ru"],
  [["en-GB", "ru"], "en-US"],
  [["de-DE", "ru"], "ru"],
  [["de-DE"], "en-US"],
  [[], "en-US"],
])("picks the language for the browser's %j", (languages, expected) => {
  expect(detect(languages)).toBe(expected);
});

function problem(type: string, detail?: string, status = 403): ApiError {
  return new ApiError(status, {
    type: `tag:skunkie.github.io,2026:torrplay/problems/${type}`,
    title: "",
    status,
    ...(detail ? { detail } : {}),
  });
}

it("uses translated problems and does not mix raw English details into Russian errors", () => {
  i18n.locale = "ru";
  expect(failureMessage(problem("invalid-credentials", "Wrong."))).toBe("Неверный пароль.");
  expect(failureMessage(problem("duplicate-torrent", "Already added."))).toBe(
    "Этот торрент уже добавлен.",
  );
  expect(failureMessage(problem("unexpected", "Unknown."))).toBe(
    "Запрос не выполнен, код ответа 403.",
  );
  expect(failureMessage(new ApiError(502, undefined))).toBe("Запрос не выполнен, код ответа 502.");
  expect(failureMessage(new TypeError("fetch failed"))).toBe("Не удалось подключиться к TorrPlay.");
});

it("labels the profiles the server creates while they keep its names", () => {
  i18n.locale = "ru";
  expect(profileName(profile(1, "Devices", "device"))).toBe("Устройства");
  expect(profileName(profile(2, "Default"))).toBe("Основной");
  expect(profileName(profile(3, "Ana"))).toBe("Ana");
});

/** Every message of `messages` as text, functions called with sample
 * arguments: a count, or a name that is clearly not Russian. */
function texts(messages: object, path = ""): [string, string][] {
  return Object.entries(messages).flatMap(([key, value]): [string, string][] => {
    const at = `${path}${key}`;
    if (typeof value === "string") return [[at, value]];
    if (typeof value === "function") {
      const args = Array.from({ length: value.length }, () => 7);
      return [[at, String(value(...args))]];
    }
    return texts(value as object, `${at}.`);
  });
}

it("has every message in Russian, in Russian typography", () => {
  for (const [at, text] of texts(ru)) {
    // The translation skill keeps these names, and the IMDb ID's form, in Latin letters.
    const message =
      at.startsWith("backup.limits.") || at === "backup.demoRestore"
        ? text.replaceAll(/\bZIP(?:64)?\b|\.torrent\b|\bbackup\.json\b/g, "")
        : text;
    const words = message.replaceAll(
      /TorrPlay(?:er)?|\bAndroid\b|\bplayer\.json\b|Wi-Fi|Ethernet|IPv4|magnet|\bID\b|IMDb|tt0000000|DLNA|DHT|\bHTTPS?\b|\bUDP\b|--no-dht|--log-level|--log-filter|--listen|127\.0\.0\.1|Stremio|MCP|localhost|\b(?:error|warn|info|debug|trace)\b/gi,
      "",
    );
    expect(words, at).not.toMatch(/[A-Za-z]/);
    expect(text, at).not.toMatch(/["']/);
    expect(text, at).not.toContain("...");
    expect(text, at).not.toMatch(/\d [а-я]/);
    expect(text, at).not.toMatch(/\d%/);
  }
});

it("explains the Android label budget without matching server prose", () => {
  const failure = problem("library-label-limit-exceeded", "Server detail.", 422);
  i18n.locale = "ru";
  expect(failureMessage(failure)).toContain("1\u00A0МиБ");
  i18n.locale = "en-US";
  expect(failureMessage(failure)).toContain("1 MiB");
});

it("gives each English message a Russian one", () => {
  expect(texts(ru).map(([at]) => at)).toEqual(texts(en).map(([at]) => at));
});

it("distinguishes runtime and storage errors without parsing server text", () => {
  const failure = { detail: "Server diagnostic." };
  const storage_failure = { target_storage_mode: "disk" as const, ...failure };
  i18n.locale = "ru";
  expect(torrentFailure({ failure, storage_failure })).toBe(ru.torrentFailure);
  expect(torrentFailure({ failure: null, storage_failure })).toBe(ru.storageFailure);
  expect(torrentFailure({ failure: null, storage_failure: null })).toBeUndefined();
  i18n.locale = "en-US";
  expect(torrentFailure({ failure: null, storage_failure })).toBe(failure.detail);
  expect(failureMessage(problem("unexpected", "Unknown."))).toBe("Unknown.");
});

it.each([
  ["too-many-access-tokens", 409, "Достигнут лимит токенов доступа. Сначала отзовите один из них."],
  ["unsupported-torrent", 422, "TorrPlay не поддерживает этот торрент."],
  ["insufficient-storage", 507, "Недостаточно свободного места на диске."],
] as const)(
  "localizes %s by type and preserves diagnostics in English",
  (type, status, message) => {
    const failure = problem(type, "Specific server detail.", status);
    i18n.locale = "ru";
    expect(failureMessage(failure)).toBe(message);
    expect(failureMessage(problem(type, undefined, status))).toBe(message);
    i18n.locale = "en-US";
    expect(failureMessage(failure)).toBe("Specific server detail.");
    expect(failureMessage(problem(type, undefined, status))).toBe(en.problems[type]);
  },
);

it("groups counts while selecting plurals from the original number", () => {
  expect(en.add.files(12345)).toBe("12,345\u00A0files");
  expect(en.add.moreFiles(12345)).toBe("And 12,345\u00A0more files");
  expect(ru.add.files(12341)).toBe("12\u00A0341\u00A0файл");
  expect(ru.add.files(12342)).toBe("12\u00A0342\u00A0файла");
  expect(ru.add.moreFiles(12345)).toBe("И ещё 12\u00A0345\u00A0файлов");
  expect(ru.download.readerCounts(12345, 23456)).toBe(
    "активных:\u00A012\u00A0345, простаивают:\u00A023\u00A0456",
  );
});

it("groups both bounds and remaining minutes in each locale", () => {
  expect(en.settings.range(1024, 65536)).toBe("Enter a whole number from 1,024 to 65,536.");
  expect(ru.settings.range(1024, 65536)).toBe(
    "Введите целое число от 1\u00A0024\u00A0до 65\u00A0536.",
  );
  expect(en.progress.minutesLeft(12345)).toBe("12,345\u00A0min left");
  expect(ru.progress.minutesLeft(12345)).toBe("Осталось 12\u00A0345\u00A0мин");
});

it("explains the limited demo restore check in Russian", () => {
  expect(ru.backup.demoRestore).toContain("В\u00A0демо TorrPlay проверит только начало ZIP-архива");
});
