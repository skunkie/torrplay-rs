// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen } from "@testing-library/svelte";
import { expect, it, vi } from "vitest";

import type * as Android from "../lib/android";
import { androidBackup } from "../lib/android";
import { backendContext } from "../lib/context";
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
  [409, "TorrPlay is busy. Try again in a moment."],
  [507, "There is too little free space for the backup."],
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

it.each([502, 499, 507])(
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
