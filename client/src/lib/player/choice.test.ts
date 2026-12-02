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
  updateChoice,
} from "./choice.svelte";

vi.mock("../profile.svelte", () => ({ profiles: { current: { id: "profile" } } }));
vi.mock("../session.svelte", () => ({ session: { token: undefined } }));

afterEach(() => {
  delete window.__TORRPLAY_PLAYER_CHOICE__;
  playerChoice.supported = false;
  playerChoice.options = undefined;
  playerChoice.failed = false;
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
        generation: 0,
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
    generation: 0,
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
    generation: 0,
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
    generation: 0,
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
    expect.objectContaining({
      action: "launch",
      player: "torrplay",
      generation: status.generation,
    }),
    expect.any(Promise),
  );
});

it("refreshes the installed-player handoff before allowing recovery from a launch error", async () => {
  const status = {
    player: "installed" as const,
    torrplay: true,
    installed: "Test Media App",
    external: false,
    generation: 0,
    installed_active: false,
    unconfirmed: false,
  };
  const bridge: NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]> = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "launch") throw new Error("The OS did not confirm the launch");
      return { ...status, external: true, installed_active: true };
    },
    { playbackAction: () => undefined },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = bridge;
  playerChoice.supported = true;
  playerChoice.options = status;

  expect(explicitPlayback("/watch/torrent/file")).toBe(true);
  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));

  expect(playerChoice.failed).toBe(true);
  expect(playerChoice.options?.installed_active).toBe(true);
});

it("ignores a native options response from before identity invalidation", async () => {
  const current = {
    player: "built_in" as const,
    generation: 1,
    torrplay: true,
    installed: null,
    installed_active: false,
    external: false,
    unconfirmed: false,
  };
  playerChoice.supported = true;
  playerChoice.options = current;

  await updateChoice({ action: "options" }, undefined, async () => ({
    ...current,
    generation: 0,
  }));

  expect(playerChoice.options?.generation).toBe(1);
});

it("keeps a completed installed-player handoff when an older poll returns", async () => {
  const inactive = {
    player: "installed" as const,
    generation: 0,
    torrplay: true,
    installed: "Test Media App",
    installed_active: false,
    external: false,
    unconfirmed: false,
  };
  playerChoice.supported = true;
  playerChoice.options = inactive;

  const reading = gate();
  const poll = updateChoice({ action: "options" }, undefined, async () => {
    await reading.pending;
    return inactive;
  });
  await updateChoice(
    {
      action: "launch",
      player: "installed",
      generation: 0,
      stopped_installed: false,
      target: {
        profile_id: "profile",
        torrent_id: "torrent",
        file_id: "file",
        credential: undefined,
      },
    },
    undefined,
    async () => ({ ...inactive, installed_active: true, external: true }),
  );
  reading.open();
  await poll;

  expect(playerChoice.options?.installed_active).toBe(true);
  expect(playerChoice.options?.external).toBe(true);
});
