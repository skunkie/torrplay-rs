// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { afterEach, expect, it, vi } from "vitest";

import {
  changePlaybackIdentity,
  explicitPlayback,
  playbackAction,
  playerChoice,
  saveBuiltIn,
} from "./choice.svelte";

vi.mock("../profile.svelte", () => ({ profiles: { current: { id: "profile" } } }));
vi.mock("../session.svelte", () => ({ session: { token: undefined } }));

afterEach(() => {
  delete window.__TORRPLAY_PLAYER_CHOICE__;
  playerChoice.supported = false;
  playerChoice.options = undefined;
});

function gate() {
  let open = () => {};
  const pending = new Promise<void>((resolve) => {
    open = () => resolve();
  });
  return { open, pending };
}

it("closes the old player before a credential mutation and blocks a new launch meanwhile", async () => {
  const closed = gate();
  const observed: string[] = [];
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      observed.push(choice.action);
      await closed.pending;
      return {
        player: "torrplay" as const,
        torrplay: true,
        installed: null,
        external: false,
        can_pick_application: true,
        installed_active: false,
        unconfirmed: false,
      };
    },
    { playbackAction: () => undefined },
  );
  playerChoice.supported = true;

  const changed = changePlaybackIdentity(async () => {
    observed.push("replace credentials");
  });
  expect(explicitPlayback("/watch/torrent/file", "torrplay")).toBe(true);
  saveBuiltIn("torrent", "file", { position: 30, duration: 100 });
  await vi.waitFor(() => expect(observed).toEqual(["invalidate"]));
  closed.open();
  await changed;
  expect(observed).toEqual(["invalidate", "replace credentials"]);
  expect(playerChoice.changingIdentity).toBe(false);
});

it("dispatches the external player after both the outgoing save and preload release settle", async () => {
  const status = {
    player: "torrplay" as const,
    torrplay: true,
    installed: null,
    external: false,
    can_pick_application: true,
    installed_active: false,
    unconfirmed: false,
  };
  const save = gate();
  const release = gate();
  const dispatched: string[] = [];
  const bridge: NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]> = Object.assign(
    async (
      choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0],
      before?: Promise<void>,
    ) => {
      await before;
      dispatched.push(choice.action);
      if (choice.action === "save_built_in") await save.pending;
      return status;
    },
    { playbackAction: () => undefined },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = bridge;
  playerChoice.supported = true;
  playerChoice.options = status;

  saveBuiltIn("torrent", "file", { position: 30, duration: 100 });
  expect(explicitPlayback("/watch/torrent/file", "torrplay", 30, () => release.pending)).toBe(true);
  await vi.waitFor(() => expect(dispatched).toEqual(["save_built_in"]));
  save.open();
  await Promise.resolve();
  expect(dispatched).toEqual(["save_built_in"]);
  release.open();
  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  expect(dispatched).toEqual(["save_built_in", "launch"]);
});

it("retains a temporary torrent when a deferred Play action dispatches externally", async () => {
  const status = {
    player: "torrplay" as const,
    torrplay: true,
    installed: null,
    external: false,
    can_pick_application: true,
    installed_active: false,
    unconfirmed: false,
  };
  const dispatched: string[] = [];
  const bridge = vi.fn(async () => {
    dispatched.push("launch");
    return status;
  });
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(bridge, { playbackAction: () => bridge });
  playerChoice.supported = true;
  playerChoice.options = status;
  const open = vi.fn();
  const play = playbackAction(open, () => dispatched.push("retain torrent"));

  play("/watch/torrent/file");

  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  expect(open).not.toHaveBeenCalled();
  expect(dispatched).toEqual(["retain torrent", "launch"]);
});

it("honors the first Play click while the saved default is still loading", async () => {
  const status = {
    player: "torrplay" as const,
    torrplay: true,
    installed: null,
    external: false,
    can_pick_application: true,
    installed_active: false,
    unconfirmed: false,
  };
  const options = gate();
  const launch = vi.fn(async () => status);
  const bridge = vi.fn(async () => {
    await options.pending;
    return status;
  });
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(bridge, { playbackAction: () => launch });
  playerChoice.supported = true;
  const path = "/watch/torrent/file";

  expect(explicitPlayback(path)).toBe(true);
  expect(explicitPlayback(path)).toBe(true);
  expect(playerChoice.pending).toBe(true);
  expect(bridge).toHaveBeenCalledExactlyOnceWith({ action: "options" }, undefined);
  expect(launch).not.toHaveBeenCalled();

  options.open();
  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  expect(launch).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ action: "launch", player: "torrplay" }),
    expect.any(Promise),
  );
});
