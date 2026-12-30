// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen } from "@testing-library/svelte";
import { expect, it, vi } from "vitest";

import type * as Android from "../lib/android";
import { androidBackup } from "../lib/android";
import { backendContext } from "../lib/context";
import { i18n } from "../lib/i18n/index.svelte";
import { fakeBackend } from "../testing";
import BackupPage from "./BackupPage.svelte";

vi.mock("../lib/android", async (original) => ({
  ...(await original<typeof Android>()),
  android: true,
  androidBackup: vi.fn(),
}));

it.each(["Download a backup", "Restore from a backup"])(
  "explains why foreground mode blocks %s",
  async (button) => {
    vi.mocked(androidBackup).mockResolvedValueOnce({
      status: 409,
      conflict: "foreground",
      capacity: undefined,
    });
    render(BackupPage, { context: backendContext(fakeBackend()) });
    await fireEvent.click(screen.getByRole("button", { name: button }));
    expect(
      await screen.findByText("Turn off the foreground service before using backups."),
    ).toBeVisible();
  },
);

it.each([
  [503, "TorrPlay is busy. Try again in a moment."],
  [409, "TorrPlay is busy. Try again in a moment."],
  [507, "Check that the device has enough free space for the backup."],
  [408, "The transfer timed out. Try again."],
  [424, "A partial backup may remain. Delete it before trying again."],
  [502, "The transfer failed. Check access to the file and try again."],
] as const)("distinguishes Android backup status %i", async (status, message) => {
  vi.mocked(androidBackup).mockResolvedValueOnce({
    status,
    capacity: undefined,
    conflict: undefined,
  });
  render(BackupPage, { context: backendContext(fakeBackend()) });
  await fireEvent.click(screen.getByRole("button", { name: "Download a backup" }));
  expect(await screen.findByText(message)).toBeVisible();
});

it.each([
  [503, "TorrPlay is busy. Try again in a moment."],
  [408, "The transfer timed out. Try again."],
] as const)(
  "shows a confirmed restore refusal (%i) without a restart warning",
  async (status, message) => {
    vi.mocked(androidBackup).mockResolvedValueOnce({
      status,
      capacity: undefined,
      conflict: undefined,
    });
    render(BackupPage, { context: backendContext(fakeBackend()) });
    await fireEvent.click(screen.getByRole("button", { name: "Restore from a backup" }));
    expect(await screen.findByText(message)).toBeVisible();
  },
);

it.each([502, 499, 408, 507, 503])(
  "checks the library instead of retrying an uncertain restore (%i)",
  async (status) => {
    vi.mocked(androidBackup).mockResolvedValueOnce({
      status,
      uncertain: true,
      capacity: undefined,
      conflict: undefined,
    });
    render(BackupPage, { context: backendContext(fakeBackend()) });
    await fireEvent.click(screen.getByRole("button", { name: "Restore from a backup" }));
    expect(
      await screen.findByText(
        "The restore may have completed. Check your library after TorrPlay restarts.",
      ),
    ).toBeVisible();
  },
);

it.each([
  ["pickerZip:100663296:100728832", /app’s maximum size.*device may allow less.*96\sMiB/],
  ["zip:50331648:55574528", /The limit is 48\sMiB. At least 53\sMiB detected/],
  ["replacementRows:8192:9000", /The limit is 8,192. At least 9,000 detected/],
  ["currentTorrents:256:257", /current library has too many torrents.*limit is 256.*257 detected/],
  ["torrents:256:257", /backup contains too many torrents/],
  ["inspection16", /Close other apps or free up storage/],
  ["inspection32", /Close other apps or free up storage/],
  ["inspection64", /Close other apps or free up storage/],
  ["zip:12582912:13893632", /At least 13\.2\sMiB detected/],
  ["labels", /category and genre lists.*1 MiB/],
  ["torrentPath", /torrent name or file path exceeds/],
  ["replacementDatabase", /restored library database/],
  ["replacementRows", /restored library would have/],
  ["database", /current library database/],
  ["rows", /current library has/],
] as const)("identifies restore limit %s", async (capacity, message) => {
  vi.mocked(androidBackup).mockResolvedValueOnce({ status: 413, capacity, conflict: undefined });
  render(BackupPage, { context: backendContext(fakeBackend()) });
  await fireEvent.click(screen.getByRole("button", { name: "Restore from a backup" }));
  expect(await screen.findByText(message)).toBeVisible();
});

it("retranslates the completed native response and byte limit without reopening the picker", async () => {
  vi.mocked(androidBackup)
    .mockClear()
    .mockResolvedValueOnce({ status: 413, capacity: "zip:25165824:26214400", conflict: undefined });
  render(BackupPage, { context: backendContext(fakeBackend()) });
  await fireEvent.click(screen.getByRole("button", { name: "Restore from a backup" }));
  await screen.findByText(/24\sMiB/);
  try {
    i18n.locale = "ru";
    await screen.findByText(/24\sМиБ/);
    expect(androidBackup).toHaveBeenCalledOnce();
  } finally {
    i18n.locale = "en-US";
  }
});

it.each([false, true])(
  "explains network loss and preserves an uncertain restore (%s)",
  async (uncertain) => {
    vi.mocked(androidBackup).mockResolvedValueOnce({
      status: 503,
      capacity: undefined,
      conflict: undefined,
      interruption: "network",
      uncertain,
    });
    render(BackupPage, { context: backendContext(fakeBackend()) });
    await fireEvent.click(screen.getByRole("button", { name: "Restore from a backup" }));
    expect(
      await screen.findByText(uncertain ? /restore may have completed/ : /Transfer interrupted/),
    ).toBeVisible();
  },
);

it("explains a background interruption without blaming the network", async () => {
  vi.mocked(androidBackup).mockResolvedValueOnce({
    status: 503,
    capacity: undefined,
    conflict: undefined,
    interruption: "background",
  });
  render(BackupPage, { context: backendContext(fakeBackend()) });
  await fireEvent.click(screen.getByRole("button", { name: "Download a backup" }));
  expect(await screen.findByText(/keep TorrPlay open/)).toBeVisible();
  try {
    i18n.locale = "ru";
    await screen.findByText(/не сворачивайте TorrPlay/);
  } finally {
    i18n.locale = "en-US";
  }
});
