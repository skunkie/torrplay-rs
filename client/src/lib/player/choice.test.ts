// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { afterEach, expect, it, vi } from "vitest";

import { location } from "../navigation.svelte";
import {
  changePlaybackIdentity,
  explicitPlayback,
  playbackAction,
  playerChoice,
  preservingOutgoingPlayback,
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
  playerChoice.reservingVisit = undefined;
  playerChoice.holdAfterFailure = false;
  vi.useRealTimers();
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
        launch_pending: false,
        torrplay_starting: false,
        installed_starting: false,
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
  saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, location.visit);
  await vi.waitFor(() => expect(observed).toEqual(["invalidate"]));
  closed.open();
  await changed;
  expect(observed).toEqual(["invalidate", "replace credentials"]);
  expect(playerChoice.changingIdentity).toBe(false);
});

it("reserves external playback before releasing the preload and dispatches after the save settles", async () => {
  const status = {
    player: "torrplay" as const,
    torrplay: true,
    installed: null,
    external: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    unconfirmed: false,
  };
  const save = gate();
  const reservation = gate();
  const release = gate();
  const finish = gate();
  const onLaunched = vi.fn();
  const dispatched: string[] = [];
  const bridge: NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]> = Object.assign(
    async (
      choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0],
      before?: () => Promise<number | undefined>,
    ) => {
      if (choice.action === "launch") {
        dispatched.push("reserve");
        await reservation.pending;
        expect(await before?.()).toBe(42);
      }
      dispatched.push(choice.action);
      if (choice.action === "save_built_in") await save.pending;
      if (choice.action === "launch") await finish.pending;
      return status;
    },
    { playbackAction: () => undefined },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = bridge;
  playerChoice.supported = true;
  playerChoice.options = status;

  saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, location.visit);
  const releasePreload = vi.fn(() => release.pending);
  expect(
    explicitPlayback(
      "/watch/torrent/file",
      "torrplay",
      () => ({ release: releasePreload(), startAt: 42 }),
      undefined,
      undefined,
      onLaunched,
    ),
  ).toBe(true);
  await vi.waitFor(() => expect(dispatched).toEqual(["reserve", "save_built_in"]));
  expect(preservingOutgoingPlayback()).toBe(true);
  expect(releasePreload).not.toHaveBeenCalled();
  reservation.open();
  await vi.waitFor(() => expect(releasePreload).toHaveBeenCalledOnce());
  expect(preservingOutgoingPlayback()).toBe(false);
  release.open();
  await Promise.resolve();
  expect(dispatched).toEqual(["reserve", "save_built_in"]);
  save.open();
  await vi.waitFor(() => expect(dispatched).toEqual(["reserve", "save_built_in", "launch"]));
  expect(onLaunched).not.toHaveBeenCalled();
  finish.open();
  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  expect(onLaunched).toHaveBeenCalledOnce();
});

it.each(["the deadline passes", "the viewer leaves"])(
  "does not release playback or dispatch a reservation acknowledged after %s",
  async (reason) => {
    vi.useFakeTimers();
    const originalVisit = location.visit;
    const reservation = gate();
    const requestFinished = gate();
    const dispatch = vi.fn();
    const status = {
      player: "built_in" as const,
      torrplay: true,
      installed: null,
      external: false,
      generation: 0,
      installed_active: false,
      launch_pending: false,
      torrplay_starting: false,
      installed_starting: false,
      unconfirmed: false,
    };
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
      async (
        _choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0],
        before?: () => Promise<number | undefined>,
      ) => {
        await reservation.pending;
        try {
          await before?.();
          dispatch();
          return status;
        } finally {
          requestFinished.open();
        }
      },
      { playbackAction: () => undefined },
    );
    playerChoice.supported = true;
    playerChoice.options = status;
    const handoff = vi.fn(() => ({ release: Promise.resolve() }));

    try {
      expect(explicitPlayback("/watch/torrent/file", "torrplay", handoff)).toBe(true);
      if (reason === "the deadline passes") {
        await vi.advanceTimersByTimeAsync(15_001);
        expect(playerChoice.pending).toBe(false);
        expect(playerChoice.failed).toBe(true);
      } else {
        location.visit++;
        expect(preservingOutgoingPlayback()).toBe(false);
      }
      reservation.open();
      await requestFinished.pending;
      await vi.advanceTimersByTimeAsync(0);
      expect(handoff).not.toHaveBeenCalled();
      expect(dispatch).not.toHaveBeenCalled();
      expect(playerChoice.pending).toBe(false);
      expect(playerChoice.holdAfterFailure).toBe(false);
      expect(location.visit).toBe(originalVisit + (reason === "the viewer leaves" ? 1 : 0));
    } finally {
      location.visit = originalVisit;
    }
  },
);

it("retains a temporary torrent when a deferred Play action dispatches externally", async () => {
  const status = {
    player: "torrplay" as const,
    torrplay: true,
    installed: null,
    external: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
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
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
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
    expect.any(Function),
  );
});

it("forwards a repeated TorrPlayer request during startup while built-in recovery waits", async () => {
  const status = {
    player: "torrplay" as const,
    torrplay: true,
    installed: null,
    external: true,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: true,
    installed_starting: false,
    unconfirmed: false,
  };
  const bridge = vi.fn(async () => ({ ...status, torrplay_starting: false }));
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(bridge, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.options = status;
  const path = "/watch/torrent/file";

  expect(explicitPlayback(path, "built_in")).toBe(true);
  expect(bridge).not.toHaveBeenCalled();
  expect(explicitPlayback(path)).toBe(true);
  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  expect(bridge).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ action: "launch", player: "torrplay" }),
    expect.any(Function),
  );
});

it("joins a pending installed launch without repeating the outgoing handoff", async () => {
  const status = {
    player: "installed" as const,
    torrplay: true,
    installed: "Test Media App",
    external: true,
    generation: 0,
    installed_active: false,
    launch_pending: true,
    torrplay_starting: false,
    installed_starting: true,
    unconfirmed: false,
  };
  const bridge = vi.fn(
    async (_choice: unknown, before?: (joined?: boolean) => Promise<unknown>) => {
      await before?.(true);
      return {
        ...status,
        launch_pending: false,
        installed_starting: false,
        installed_active: true,
      };
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(bridge, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.options = status;
  const accepted = vi.fn();
  const handoff = vi.fn(() => ({ release: Promise.resolve() }));
  const path = "/watch/torrent/file";

  expect(explicitPlayback(path, "built_in")).toBe(true);
  expect(bridge).not.toHaveBeenCalled();
  expect(explicitPlayback(path, "installed", handoff, undefined, accepted)).toBe(true);
  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  expect(handoff).not.toHaveBeenCalled();
  expect(accepted).toHaveBeenCalledOnce();
  expect(bridge).toHaveBeenCalledExactlyOnceWith(
    expect.objectContaining({ action: "launch", player: "installed" }),
    expect.any(Function),
  );
  expect(playerChoice.options?.installed_active).toBe(true);
});

it("ignores a busy response for a different file without consuming its one-time choice", async () => {
  const status = {
    player: "built_in" as const,
    torrplay: true,
    installed: "Test Media App",
    external: true,
    generation: 0,
    installed_active: false,
    launch_pending: true,
    torrplay_starting: false,
    installed_starting: true,
    unconfirmed: false,
  };
  const bridge = vi.fn(async () => null);
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(bridge, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.options = status;
  playerChoice.failed = true;
  playerChoice.holdAfterFailure = true;
  const accepted = vi.fn();
  const visit = location.visit;

  expect(
    explicitPlayback("/watch/torrent/other", "installed", undefined, undefined, accepted),
  ).toBe(true);
  await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  expect(bridge).toHaveBeenCalledOnce();
  expect(accepted).not.toHaveBeenCalled();
  expect(location.visit).toBe(visit);
  expect(playerChoice.failed).toBe(true);
  expect(playerChoice.holdAfterFailure).toBe(true);
  expect(playerChoice.options).toEqual(status);
});

it("refreshes the installed-player handoff before allowing recovery from a launch error", async () => {
  const status = {
    player: "installed" as const,
    torrplay: true,
    installed: "Test Media App",
    external: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    unconfirmed: false,
  };
  const bridge: NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]> = Object.assign(
    async (
      choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0],
      before?: () => Promise<number | undefined>,
    ) => {
      if (choice.action === "launch") {
        await before?.();
        throw new Error("The OS did not confirm the launch");
      }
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
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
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
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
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
