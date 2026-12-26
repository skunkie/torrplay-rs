// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { ApiError } from "../lib/api/http";
import type { Backend } from "../lib/backend";
import { backendContext } from "../lib/context";
import { i18n } from "../lib/i18n/index.svelte";
import { loadProfiles, profiles, resetProfiles } from "../lib/profile.svelte";
import { fakeBackend, profile } from "../testing";
import BackupPage from "./BackupPage.svelte";

const platform = vi.hoisted(() => ({ androidServer: false }));
vi.mock("../lib/server-platform", () => platform);

const ARCHIVE = new File(["PK"], "library.zip", { type: "application/zip" });

function show(backend: Backend) {
  render(BackupPage, { context: backendContext(backend) });
}

function refused(status: number, name: string, detail: string, members: object = {}): ApiError {
  return new ApiError(status, {
    type: `tag:skunkie.github.io,2026:torrplay/problems/${name}`,
    title: detail,
    detail,
    status,
    ...members,
  });
}

async function choose(): Promise<void> {
  await fireEvent.change(screen.getByLabelText("Choose a file"), {
    target: { files: [ARCHIVE] },
  });
}

beforeEach(() => {
  resetProfiles();
  URL.createObjectURL = vi.fn(() => "blob:backup");
  URL.revokeObjectURL = vi.fn();
});

afterEach(() => {
  platform.androidServer = false;
  i18n.locale = "en-US";
  vi.restoreAllMocks();
  vi.useRealTimers();
});

it("downloads the backup under the name the server gave it", async () => {
  const archive = new Blob(["PK"]);
  const names: string[] = [];
  vi.useFakeTimers({ toFake: ["setTimeout"], shouldAdvanceTime: true });
  vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (
    this: HTMLAnchorElement,
  ) {
    names.push(this.download);
  });
  show(fakeBackend({ getBackup: vi.fn(async () => ({ archive, name: "from-server.zip" })) }));

  await fireEvent.click(screen.getByRole("button", { name: "Download" }));

  await waitFor(() => expect(names).toEqual(["from-server.zip"]));
  expect(URL.createObjectURL).toHaveBeenCalledWith(archive);
  // Some browsers read the URL after the click, so it outlasts it.
  expect(URL.revokeObjectURL).not.toHaveBeenCalled();
  vi.advanceTimersByTime(60_000);
  expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:backup");
});

it("says why a download failed", async () => {
  show(
    fakeBackend({
      getBackup: vi.fn(async () => {
        throw refused(507, "insufficient-storage", "The backup needs more.");
      }),
    }),
  );
  await fireEvent.click(screen.getByRole("button", { name: "Download" }));

  expect((await screen.findByRole("alert")).textContent).toBe(
    "Check that the data folder has enough free space for the backup.",
  );
  expect(screen.getByRole("button", { name: "Download" })).toHaveProperty("disabled", false);
});

it.each(["download", "restore"])("explains Android backup capacity on %s", async (operation) => {
  platform.androidServer = true;
  const failure = refused(500, "backup-capacity-exceeded", "Device limit.");
  show(
    fakeBackend({
      getBackup: vi.fn().mockRejectedValue(failure),
      restoreBackup: vi.fn().mockRejectedValue(failure),
    }),
  );
  if (operation === "download") {
    await fireEvent.click(screen.getByRole("button", { name: "Download" }));
  } else {
    await choose();
    await fireEvent.click(
      within(screen.getByRole("dialog")).getByRole("button", { name: "Restore" }),
    );
  }
  expect(await screen.findByRole("alert")).toHaveTextContent(
    "The library exceeds the Android server’s backup capacity.",
  );
});

it("restores only after asking, and reads the profiles again", async () => {
  await loadProfiles(fakeBackend({ listProfiles: vi.fn(async () => [profile(1, "Anna")]) }));
  const backend = fakeBackend();
  show(backend);

  await choose();
  const dialog = screen.getByRole("dialog");
  expect(dialog.textContent).toContain("library.zip");
  expect(dialog).toHaveTextContent("replace the server’s library, profiles, and settings");
  expect(dialog).toHaveTextContent("remove torrents missing from the backup");
  expect(dialog).toHaveTextContent(
    "may delete downloaded files for those torrents and for torrents restored in memory",
  );
  expect(backend.restoreBackup).not.toHaveBeenCalled();
  await fireEvent.click(within(dialog).getByRole("button", { name: "Restore" }));

  expect((await screen.findByRole("status")).textContent).toContain("Restored");
  expect(backend.restoreBackup).toHaveBeenCalledWith(ARCHIVE);
  expect(profiles.people).toBeUndefined();
});

it("warns in Russian before a LAN restore can remove disk data and disable DLNA", async () => {
  platform.androidServer = true;
  i18n.locale = "ru";
  const backend = fakeBackend();
  show(backend);
  await fireEvent.change(screen.getByLabelText("Выбрать файл"), { target: { files: [ARCHIVE] } });
  const dialog = screen.getByRole("dialog");
  expect(dialog).toHaveTextContent("заменит библиотеку, профили и настройки на сервере");
  expect(dialog).toHaveTextContent("торренты, которых нет в резервной копии");
  expect(dialog).toHaveTextContent(
    "в оперативной памяти, его файлы на диске тоже могут быть удалены",
  );
  expect(dialog).toHaveTextContent("отключит DLNA на Android");
  expect(backend.restoreBackup).not.toHaveBeenCalled();
});

it("changes nothing when the question is declined", async () => {
  const backend = fakeBackend();
  show(backend);
  await choose();
  await fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Cancel" }));

  expect(backend.restoreBackup).not.toHaveBeenCalled();
  expect(screen.queryByRole("status")).toBeNull();
});

it.each([
  ["without a member at fault", {}, "This file is not a backup TorrPlay can restore."],
  [
    "naming the member at fault",
    { errors: [{ pointer: "/torrents/0", detail: "The torrent file is missing." }] },
    "This file is not a backup TorrPlay can restore. The torrent file is missing.",
  ],
])("says a file is not a backup, %s", async (_case, members, message) => {
  show(
    fakeBackend({
      restoreBackup: vi.fn(async () => {
        throw refused(422, "validation-failed", "The body is not a zip archive.", members);
      }),
    }),
  );
  await choose();
  await fireEvent.click(
    within(screen.getByRole("dialog")).getByRole("button", { name: "Restore" }),
  );

  expect((await screen.findByRole("alert")).textContent).toBe(message);
  expect(screen.queryByRole("status")).toBeNull();
});

it.each([
  ["connection loss", new TypeError("Connection closed")],
  ["a 502 from a proxy", new ApiError(502, undefined)],
  ["a bare 503", new ApiError(503, undefined)],
  ["an unknown 500", refused(500, "unknown", "Unexpected error")],
  [
    "a proxy problem",
    refused(503, "engine-unavailable", "Busy", {
      type: "https://proxy.example/engine-unavailable",
    }),
  ],
  ["a 504 from a proxy", new ApiError(504, undefined)],
])("warns about a possible restore without retrying after %s", async (_, error) => {
  const restoreBackup = vi.fn().mockRejectedValue(error);
  show(fakeBackend({ restoreBackup }));
  await choose();
  await fireEvent.click(
    within(screen.getByRole("dialog")).getByRole("button", { name: "Restore" }),
  );
  expect(await screen.findByRole("alert")).toHaveTextContent(
    "The restore may have completed. Check your library before trying again.",
  );
  expect(restoreBackup).toHaveBeenCalledOnce();
  expect(screen.queryByRole("status")).toBeNull();
});

it("reports a confirmed engine refusal separately from a lost reply", async () => {
  show(
    fakeBackend({
      restoreBackup: vi.fn().mockRejectedValue(refused(503, "engine-unavailable", "Busy")),
    }),
  );
  await choose();
  await fireEvent.click(
    within(screen.getByRole("dialog")).getByRole("button", { name: "Restore" }),
  );
  expect(await screen.findByRole("alert")).toHaveTextContent(
    "TorrPlay is temporarily unavailable.",
  );
});

it.each([
  [true, 0, "The request is too large."],
  [true, 1, "The ZIP archive is too large. The limit is 24 MiB."],
  [false, 1, "The request is too large."],
] as const)(
  "explains the ZIP limit on Android %s at 24 MiB plus %i",
  async (android, extra, message) => {
    platform.androidServer = android;
    const file = new File(["PK"], "library.zip");
    Object.defineProperty(file, "size", { value: 24 * 1024 * 1024 + extra });
    show(
      fakeBackend({
        restoreBackup: vi
          .fn()
          .mockRejectedValue(
            new ApiError(
              413,
              refused(413, "content-too-large", "Too large").problem,
              24 * 1024 * 1024,
            ),
          ),
      }),
    );
    await fireEvent.change(screen.getByLabelText("Choose a file"), { target: { files: [file] } });
    await fireEvent.click(
      within(screen.getByRole("dialog")).getByRole("button", { name: "Restore" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(message);
  },
);
