// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { describe, expect, it } from "vitest";

import { system } from "../testing";
import {
  buildParts,
  formatBytes,
  formatDuration,
  formatFromNow,
  formatLogTime,
  formatShortBuild,
} from "./format";
import { i18n } from "./i18n/index.svelte";

it.each([
  [0, "0\u00A0B"],
  [0.34, "0.3\u00A0B"],
  [1023, "1,023\u00A0B"],
  [1024, "1\u00A0KiB"],
  [13.5 * 1024 ** 2, "13.5\u00A0MiB"],
  [32 * 1024 ** 2, "32\u00A0MiB"],
  [1024 ** 5, "1,024\u00A0TiB"],
])("writes %d bytes in binary units", (bytes, written) => {
  expect(formatBytes(bytes)).toBe(written);
});

it("never rounds a measured minimum upward", () => {
  const measured = 12 * 1024 ** 2 + 65536;
  expect(formatBytes(measured, "down")).toBe("12\u00A0MiB");
  expect(formatBytes(measured)).toBe("12.1\u00A0MiB");
});

it("follows the page's language", () => {
  i18n.locale = "ru";
  expect(formatBytes(13.5 * 1024 ** 2)).toBe("13,5\u00A0МиБ");
});

const NOW = Date.parse("2026-11-06T12:00:00Z");

it.each([
  ["2026-11-06T11:50:00Z", "this hour"],
  ["2026-11-06T09:00:00Z", "3\u00A0hours ago"],
  ["2026-11-04T12:00:00Z", "2\u00A0days ago"],
  ["2026-11-09T12:00:00Z", "in 3\u00A0days"],
  ["2026-08-08T12:00:00Z", "3\u00A0months ago"],
  ["2029-11-06T12:00:00Z", "in 3\u00A0years"],
])("tells %s as %s", (at, told) => {
  expect(formatFromNow(at, NOW)).toBe(told);
});

describe("formatDuration", () => {
  it.each([
    [0, "0\u00A0s"],
    [59, "59\u00A0s"],
    [60, "1\u00A0min"],
    [3661, "1\u00A0h 1\u00A0min"],
    [86_400, "1\u00A0d"],
    [187_200, "2\u00A0d 4\u00A0h"],
  ])("tells %d seconds in two units at most", (seconds, words) => {
    expect(formatDuration(seconds)).toBe(words);
  });
});

describe("formatLogTime", () => {
  const NOW = new Date(2026, 10, 6, 15, 0, 0).getTime();

  it("gives only the time for today", () => {
    expect(formatLogTime(new Date(2026, 10, 6, 9, 5, 7).toISOString(), NOW)).toBe("09:05:07");
  });

  it("adds the date for another day", () => {
    const words = formatLogTime(new Date(2026, 10, 5, 23, 59, 1).toISOString(), NOW);
    expect(words).toContain("23:59:01");
    expect(words).toContain("5");
  });
});

describe("the build's line", () => {
  it("names the application, version, commit, date, and platform", () => {
    expect(buildParts(system())).toEqual([
      "TorrPlay\u00A00.1.0",
      "5c5f18f",
      "Nov\u00A07,\u00A02026",
      "linux\u00A0aarch64",
    ]);
  });

  it("does not move the commit's date by the viewer's time zone", () => {
    expect(buildParts(system({ commit_date: "2026-01-01" }))).toContain("Jan\u00A01,\u00A02026");
  });

  it("leaves out what a build from outside a checkout does not know", () => {
    const unknown = system({ commit: null, commit_date: null });
    expect(buildParts(unknown)).toEqual(["TorrPlay\u00A00.1.0", "linux\u00A0aarch64"]);
  });

  it("is only the name, version, and commit in its short form", () => {
    expect(formatShortBuild(system())).toBe("TorrPlay 0.1.0 · 5c5f18f");
    expect(formatShortBuild(system({ commit: null, commit_date: null }))).toBe("TorrPlay 0.1.0");
  });
});
