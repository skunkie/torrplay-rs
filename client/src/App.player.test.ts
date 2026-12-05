// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, within } from "@testing-library/svelte";
import { expect, it, vi } from "vitest";

import App from "./App.svelte";
import { navigate } from "./lib/navigation.svelte";
import { playerChoice } from "./lib/player/choice.svelte";
import { PlaybackPreload } from "./lib/player/preload.svelte";
import { homePath, watchPath } from "./lib/routes";
import { fakeBackend, file, preload, torrent } from "./testing";

// As after an upgrade, when an open page asks for what is no longer there.
vi.mock("./pages/WatchPage.svelte", () => {
  throw new Error("the chunk is gone");
});

it("says so when the player cannot load, with a way out", async () => {
  navigate(watchPath("trr_1", "fil_1"));
  render(App, { backend: fakeBackend() });

  expect(await screen.findByRole("alert")).toHaveTextContent("The player could not be loaded.");
  expect(screen.getByRole("button", { name: "Try again" })).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Go home" })).toBeInTheDocument();
});

it("shows the shared full preload screen with the selected title and Play now", async () => {
  let current = preload("queued", 0);
  const show = torrent(1, { title: "Harbor Lights", kind: "movie", file_count: 1 });
  const episode = file(show, "S01E02.mkv", { season: 1, number: 2 });
  const backend = fakeBackend({
    getTorrent: async () => ({ unchanged: false, data: show, etag: undefined }),
    getFile: vi.fn(async () => episode),
    createPreload: vi.fn(async () => current),
    getPreload: vi.fn(async () => current),
  });
  const pending = new PlaybackPreload(backend, show.id, episode.id, undefined);
  navigate(homePath);
  playerChoice.preparing = {
    torrentId: show.id,
    fileId: episode.id,
    preload: pending,
    cancel: vi.fn(),
  };
  try {
    render(App, { backend });
    const screenElement = within(await screen.findByRole("dialog", { name: "Harbor Lights" }));
    expect(await screenElement.findByText("Waiting for other preloads")).toBeInTheDocument();
    expect(screenElement.getByRole("heading", { name: "Harbor Lights" })).toBeInTheDocument();
    expect(await screenElement.findByText("Season 1, Episode 2")).toBeInTheDocument();
    expect(backend.getFile).toHaveBeenCalledWith(show.id, episode.id);
    expect(screenElement.getByRole("button", { name: "Play now" })).toHaveFocus();

    current = preload("downloading", 8);
    await screenElement.findByRole("progressbar", { value: { now: 25 } });
    expect(screenElement.getByRole("status")).toHaveTextContent(/^25% · 8\sB \/ 32\sB$/);
    await fireEvent.click(screenElement.getByRole("button", { name: "Play now" }));
    expect(pending.settled).toBe(true);
    expect(window.location.pathname).toBe(homePath);
    expect(backend.deletePreload).not.toHaveBeenCalled();
  } finally {
    playerChoice.preparing = undefined;
    pending.destroy();
  }
});

it.each(["Back", "Escape"])("lets %s cancel the external preload screen", async (action) => {
  const queued = async () => preload("queued", 0);
  const backend = fakeBackend({
    getTorrent: async () => ({ unchanged: true }),
    createPreload: queued,
    getPreload: queued,
  });
  navigate(homePath);
  render(App, { backend });
  const pending = new PlaybackPreload(backend, "torrent", "file", undefined);
  const cancel = vi.fn();
  playerChoice.preparing = { torrentId: "torrent", fileId: "file", preload: pending, cancel };
  try {
    const dialog = await screen.findByRole("dialog");
    if (action === "Back")
      await fireEvent.click(within(dialog).getByRole("button", { name: "Back" }));
    else await fireEvent(dialog, new Event("cancel", { cancelable: true }));
    expect(cancel).toHaveBeenCalledOnce();
    expect(window.location.pathname).toBe(homePath);
  } finally {
    playerChoice.preparing = undefined;
    pending.destroy();
  }
});
