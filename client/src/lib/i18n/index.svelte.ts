// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { ApiError } from "../api/http";
import type { Profile, Torrent } from "../backend";
import { readStored, writeStored } from "../storage";
import { en, type Messages } from "./en";
import { ru } from "./ru";

/** The client's languages, each named in itself. */
export const locales = {
  "en-US": { name: "English", messages: en },
  ru: { name: "Русский", messages: ru },
} as const;

export type Locale = keyof typeof locales;

/** Where this device keeps the language chosen on it. */
const KEY = "torrplay.locale";

/** Whether `value` names one of the client's languages. */
export function isLocale(value: string | null): value is Locale {
  return value !== null && Object.hasOwn(locales, value);
}

function stored(): Locale | undefined {
  const value = readStored(KEY) ?? null;
  return isLocale(value) ? value : undefined;
}

/** The language for the browser's preferences, `languages` in order:
 * the first one the client has, and English otherwise. */
export function detect(languages: readonly string[]): Locale {
  for (const language of languages) {
    const base = language.toLowerCase().split("-")[0];
    if (base === "ru") return "ru";
    if (base === "en") return "en-US";
  }
  return "en-US";
}

/** The language the client shows: the one chosen on this device, or the
 * browser's. */
export const i18n = $state<{ locale: Locale }>({
  locale: stored() ?? detect(globalThis.navigator?.languages ?? []),
});

/** The messages of the current language. Reading them in a component
 * shows them again when the language changes. */
export function t(): Messages {
  return locales[i18n.locale].messages;
}

/** Shows `locale` on this device from now on. */
export function chooseLocale(locale: Locale): void {
  i18n.locale = locale;
  writeStored(KEY, locale);
}

/** Server details are free-form English. Only use structured fields to select translations. */
export function localizedDetail(detail: string | undefined, fallback: string): string {
  return i18n.locale === "en-US" && detail ? detail : fallback;
}

export function torrentFailure(
  torrent: Pick<Torrent, "failure" | "storage_failure">,
): string | undefined {
  if (torrent.failure) return localizedDetail(torrent.failure.detail, t().torrentFailure);
  if (torrent.storage_failure)
    return localizedDetail(torrent.storage_failure.detail, t().storageFailure);
  return undefined;
}

/** Keep the cause in state and read the locale only while rendering.
 * Switching languages must not reissue the failed operation. */
export function deferredFailure(failure: unknown): () => string {
  return () => failureMessage(failure);
}

export function failureMessage(failure: unknown): string {
  const messages = t();
  if (!(failure instanceof ApiError)) return messages.common.unreachable;
  const type = failure.type;
  const known =
    type && Object.hasOwn(messages.problems, type)
      ? messages.problems[type as keyof Messages["problems"]]
      : undefined;
  // The server can include the token limit, a specific unsupported feature
  // or the exact byte shortfall. Keep these diagnostics in English.
  if (
    type === "too-many-access-tokens" ||
    type === "unsupported-torrent" ||
    type === "insufficient-storage"
  ) {
    return localizedDetail(failure.problem?.detail, messages.problems[type]);
  }
  return known ?? localizedDetail(failure.problem?.detail, messages.common.failed(failure.status));
}

/** The name a profile is shown under: the client's label for the two
 * profiles the server creates, while they keep the names it gave them, and
 * otherwise the name someone chose. */
export function profileName(profile: Profile): string {
  if (profile.kind === "device") return t().profiles.device;
  if (profile.name === "Default") return t().profiles.default;
  return profile.name;
}
