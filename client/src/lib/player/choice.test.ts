// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { isDeepStrictEqual } from "node:util";
import { afterEach, expect, it, vi } from "vitest";

import { progressSnapshot } from "../../testing";
import type { Schemas } from "../api/http";
import { location } from "../navigation.svelte";
import {
  builtInSavingSuspended,
  changePlaybackIdentity,
  checkLaunchPreparation,
  explicitPlayback,
  followPlaybackAction,
  playbackAction,
  playerChoice,
  preservingOutgoingPlayback,
  readBuiltInProgress,
  saveBuiltIn,
  selectPlaybackPlayer,
  updateChoice,
} from "./choice.svelte";
import { ProgressSaver } from "./progress";

vi.mock("../profile.svelte", () => ({
  profiles: { current: { id: "profile" } },
  resetProfiles: vi.fn(),
}));
vi.mock("../session.svelte", () => ({ session: { token: undefined }, rejectCredential: vi.fn() }));

afterEach(() => {
  sessionStorage.clear();
  delete window.__TORRPLAY_PLAYER_CHOICE__;
  playerChoice.supported = false;
  playerChoice.options = undefined;
  playerChoice.failed = false;
  playerChoice.reservingVisit = undefined;
  playerChoice.holdAfterFailure = false;
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

function gate() {
  let open = () => {};
  const pending = new Promise<void>((resolve) => {
    open = () => resolve();
  });
  return { open, pending };
}

it.each([
  ["before", true],
  ["after", false],
] as const)(
  "keeps the saved buffer preset when an older poll snapshot resolves %s the save reply",
  async (_order, pollFirst) => {
    const saved = gate();
    const polled = gate();
    const status = {
      player: "torrplay" as const,
      torrplay: true,
      recovery_pending: false,
      preferences_revision: 0,
      torrplayer_buffer: "standard" as const,
      installed: null,
      installed_configured: false,
      external: false,
      generation: 0,
      installed_active: false,
      launch_pending: false,
      torrplay_starting: false,
      installed_starting: false,
      unconfirmed: false,
    };
    const invoke: NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]> = Object.assign(
      async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
        if (choice.action === "set_torrplayer_buffer") {
          await saved.pending;
          return { ...status, preferences_revision: 1, torrplayer_buffer: "largest" as const };
        }
        await polled.pending;
        return { ...status, torrplay_active: true };
      },
      { playbackAction: () => undefined },
    );
    playerChoice.supported = true;
    playerChoice.options = status;

    const save = updateChoice(
      { action: "set_torrplayer_buffer", preset: "largest" },
      undefined,
      invoke,
    );
    const poll = updateChoice({ action: "options" }, undefined, invoke);
    if (pollFirst) {
      polled.open();
      await poll;
    }
    saved.open();
    await save;
    polled.open();
    await poll;

    expect(playerChoice.options?.torrplayer_buffer).toBe("largest");
    expect(playerChoice.options?.torrplay_active).toBe(true);
  },
);

it("requests launch for the newly picked player after a poll captured old settings", async () => {
  const picked = gate();
  const unavailable = {
    player: "built_in" as const,
    generation: 0,
    torrplay: false,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
    installed_active: false,
    external: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    unconfirmed: false,
  };
  const available = {
    ...unavailable,
    preferences_revision: 1,
    installed: "Test Media App",
    installed_configured: true,
  };
  const invoke = vi.fn(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "pick_application") {
        await picked.pending;
        return available;
      }
      return choice.action === "launch" ? available : unavailable;
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.options = unavailable;

  const pick = updateChoice({ action: "pick_application" });
  await updateChoice({ action: "options" });
  picked.open();
  await pick;

  const path = "/watch/torrent/file";
  try {
    selectPlaybackPlayer(path, "installed");
    expect(followPlaybackAction(path, true)).toBe(true);
    expect(invoke).toHaveBeenCalledWith(
      expect.objectContaining({ action: "launch", player: "installed" }),
      expect.any(Function),
    );
    await vi.waitFor(() => expect(playerChoice.pending).toBe(false));
  } finally {
    selectPlaybackPlayer(path, undefined);
  }
});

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
        recovery_pending: false,
        preferences_revision: 0,
        torrplayer_buffer: "standard" as const,
        installed: null,
        installed_configured: false,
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

it("assigns a new progress writer when playback restarts on the same Watch page", async () => {
  const pendingWrite = gate();
  const writes: { visit: number; revision: string }[] = [];
  let committed = revision;
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "save_built_in") {
        writes.push({ visit: choice.visit, revision: choice.expected_revision });
        if (writes.length === 1) {
          await pendingWrite.pending;
          committed = nextRevision;
        }
      }
      return null;
    },
    { playbackAction: () => undefined },
  );
  playerChoice.supported = true;
  const visit = location.visit;
  const sample = { position: 30, duration: 100 };
  const previous = await localSnapshot();
  const first = saveBuiltIn("torrent", "file", sample, visit, previous);
  await vi.waitFor(() => expect(writes).toHaveLength(1));
  const queued = saveBuiltIn("torrent", "file", sample, visit, previous);

  const resumed = { viewed: false };
  const snapshot = vi.fn(async (request: Request) => progressSnapshot(request, committed));
  vi.stubGlobal("fetch", snapshot);
  const reopening = readBuiltInProgress("profile", "torrent", "file", resumed, visit);
  await readBuiltInProgress("profile", "torrent", "other", { viewed: false }, visit + 1);
  expect(snapshot).toHaveBeenCalledTimes(1);
  pendingWrite.open();
  await Promise.all([first, queued, reopening]);
  await saveBuiltIn("torrent", "file", sample, visit, resumed);

  expect(writes).toHaveLength(2);
  const original = writes[0]?.visit ?? 0;
  expect(original).toBeGreaterThan(0);
  expect(writes[0]?.revision).toBe(revision);
  expect(writes[1]?.visit).toBeGreaterThan(original);
  expect(writes[1]?.revision).toBe(nextRevision);
});

it("allows a reopened watch to save after a document binding timeout before dispatch", async () => {
  const invoke = vi
    .fn(async () => null)
    .mockRejectedValueOnce(new DOMException("unbound", "TimeoutError"));
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  const sample = { position: 30, duration: 100 };
  await saveBuiltIn("torrent", "file", sample, location.visit, await localSnapshot());
  expect(playerChoice.unconfirmed).toBe(true);
  const reopened = await localSnapshot();
  expect(builtInSavingSuspended(reopened)).toBe(false);
  await saveBuiltIn("torrent", "file", sample, location.visit, reopened);
  expect(invoke).toHaveBeenCalledTimes(2);
  expect(playerChoice.unconfirmed).toBe(false);
});

it("keeps a suspended local watch read-only after the journal warning clears", async () => {
  const invoke = vi.fn(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) =>
      choice.action === "save_built_in" ? { suspended_writer: choice.visit } : null,
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  const progress = await localSnapshot();
  const sample = { position: 30, duration: 100 };
  const first = saveBuiltIn("torrent", "file", sample, location.visit, progress);
  const queued = saveBuiltIn("torrent", "file", sample, location.visit, progress);
  await Promise.all([first, queued]);
  playerChoice.unconfirmed = false;
  expect(builtInSavingSuspended(progress)).toBe(true);
  await saveBuiltIn("torrent", "file", sample, location.visit, progress);
  expect(invoke).toHaveBeenCalledTimes(1);
  const reopened = await localSnapshot();
  expect(builtInSavingSuspended(reopened)).toBe(false);
  await saveBuiltIn("torrent", "file", sample, location.visit, reopened);
  expect(invoke).toHaveBeenCalledTimes(2);
});

it("keeps a paused watch suspended when background recovery advances its revision", async () => {
  let writer = 0;
  const invoke = vi.fn(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "save_built_in") {
        writer = choice.visit;
        throw new Error("Recovery unavailable");
      }
      return { suspended_writer: writer };
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  vi.stubGlobal("fetch", async (request: Request) => progressSnapshot(request, revision));
  const progress = { viewed: false };
  await readBuiltInProgress("profile", "torrent", "paused", progress);
  await saveBuiltIn("torrent", "paused", { position: 30, duration: 100 }, location.visit, progress);
  expect(playerChoice.unconfirmed).toBe(true);
  expect(builtInSavingSuspended(progress)).toBe(false);
  const recover = { action: "recover", profile_id: "profile", credential: undefined } as const;
  await updateChoice(recover);
  playerChoice.unconfirmed = false;
  expect(builtInSavingSuspended(progress)).toBe(true);
  await updateChoice(recover);
  expect(builtInSavingSuspended(progress)).toBe(true);
  const reopened = { viewed: false };
  await readBuiltInProgress("profile", "torrent", "other", reopened);
  await updateChoice(recover);
  expect(builtInSavingSuspended(reopened)).toBe(false);
});

it("keeps a previously viewed mark when saving an earlier playback position", async () => {
  const invoke = vi.fn(async () => null);
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;

  const progress = await localSnapshot(true);
  saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, location.visit, progress);

  await vi.waitFor(() =>
    expect(invoke).toHaveBeenCalledWith(
      expect.objectContaining({
        action: "save_built_in",
        expected_revision: revision,
        sample: { position_seconds: 30, duration_seconds: 100, viewed: true },
      }),
    ),
  );
});

it("reserves external playback before releasing the preload and dispatches after the save settles", async () => {
  const status = {
    player: "torrplay" as const,
    torrplay: true,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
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

  const progress = await localSnapshot();
  saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, location.visit, progress);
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
      recovery_pending: false,
      preferences_revision: 0,
      torrplayer_buffer: "standard" as const,
      installed: null,
      installed_configured: false,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: "Test Media App",
    installed_configured: true,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: "Test Media App",
    installed_configured: true,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: "Test Media App",
    installed_configured: true,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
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
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: "Test Media App",
    installed_configured: true,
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

function externalLaunch(
  player: "installed" | "torrplay",
  options: {
    observedState?: string;
    desiredState?: string;
    fileStatus?: number;
    createGate?: Promise<void>;
    preloadStatus?: number;
    useSavedProgress?: boolean;
    rejectLaunch?: boolean;
  } = {},
) {
  const status = {
    player,
    torrplay: true,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: "Example",
    installed_configured: true,
    external: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    unconfirmed: false,
  };
  const submitted = vi.fn();
  const begin = vi.fn(async () => {});
  const finish = vi.fn(async () => {});
  type Bridge = NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>;
  const bridge: Bridge = Object.assign(
    async (...[choice, before]: Parameters<Bridge>) => {
      if (choice.action === "launch") {
        submitted(await before?.(false, { begin, finish }));
        if (options.rejectLaunch) {
          const error = new Error("The OS rejected the launch");
          error.name = "LaunchRejected";
          throw error;
        }
      }
      return status;
    },
    { playbackAction: () => undefined },
  );
  const create = vi.fn();
  const cancel = vi.fn();
  const checks = vi.fn();
  let ready = false;
  const preload = () => ({
    id: "preload",
    state: ready ? "ready" : "downloading",
    expires_at: new Date(Date.now() + 120_000).toISOString(),
  });
  const read = vi.fn(preload);
  vi.stubGlobal("fetch", async (request: Request) => {
    const path = new URL(request.url).pathname;
    switch (request.method) {
      case "POST":
        create(await request.json());
        await options.createGate;
        return Response.json(preload());
      case "DELETE":
        cancel(path);
        return new Response(null, { status: 204 });
      default:
        if (path.endsWith("/preloads/preload")) {
          const data = read();
          return Response.json(data, { status: options.preloadStatus ?? 200 });
        }
        if (path.includes("/progress/")) {
          return Response.json({ position_seconds: 20, duration_seconds: 100 });
        }
        checks(path);
        if (path.endsWith("/configuration")) {
          return Response.json({ desired_state: options.desiredState ?? "started" });
        }
        if (path.endsWith("/files/file")) {
          return Response.json(
            { id: "file", size_bytes: 1000 },
            { status: options.fileStatus ?? 200 },
          );
        }
        return Response.json({ observed_state: options.observedState ?? "in_grace" });
    }
  });
  window.__TORRPLAY_PLAYER_CHOICE__ = bridge;
  playerChoice.supported = true;
  playerChoice.options = status;
  const release = gate();
  const launch = () =>
    explicitPlayback(
      "/watch/torrent/file",
      player,
      options.useSavedProgress
        ? undefined
        : () => ({ release: release.pending, startAt: 30, offset: 400 }),
    );
  return {
    launch,
    release,
    submitted,
    begin,
    finish,
    create,
    cancel,
    checks,
    read,
    ready: () => (ready = true),
  };
}

it("waits past the outgoing handoff deadline for the TorrPlayer preload to become ready", async () => {
  vi.useFakeTimers();
  const flow = externalLaunch("torrplay");
  expect(flow.launch()).toBe(true);
  expect(flow.begin).not.toHaveBeenCalled();
  flow.release.open();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.begin).toHaveBeenCalledOnce();
  expect(flow.create).toHaveBeenCalledExactlyOnceWith({
    expires_in_seconds: 120,
    offset_bytes: 400,
  });
  await vi.advanceTimersByTimeAsync(21_000);
  expect(flow.submitted).not.toHaveBeenCalled();
  expect(flow.checks).not.toHaveBeenCalled();

  flow.ready();
  await vi.advanceTimersByTimeAsync(500);
  expect(flow.finish).toHaveBeenCalledOnce();
  expect(flow.checks).toHaveBeenCalledTimes(3);
  expect(flow.submitted).toHaveBeenCalledExactlyOnceWith(30);
  expect(flow.cancel).not.toHaveBeenCalled();
});

it("lets an installed player play now during head-and-tail preload creation", async () => {
  vi.useFakeTimers();
  const creating = gate();
  const flow = externalLaunch("installed", { createGate: creating.pending });
  flow.launch();
  flow.release.open();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.create).toHaveBeenCalledExactlyOnceWith({ expires_in_seconds: 120 });
  playerChoice.preparing?.preload.skip();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.submitted).toHaveBeenCalledOnce();
  creating.open();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.read).not.toHaveBeenCalled();
  expect(flow.cancel).not.toHaveBeenCalled();
});

it("cancels a dismissed external preload without opening the failure screen", async () => {
  vi.useFakeTimers();
  const flow = externalLaunch("installed");
  flow.launch();
  flow.release.open();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.create).toHaveBeenCalledOnce();
  playerChoice.preparing?.cancel();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.finish).not.toHaveBeenCalled();
  expect(flow.submitted).not.toHaveBeenCalled();
  expect(flow.cancel).toHaveBeenCalledOnce();
  expect(playerChoice.failed).toBe(false);
  expect(playerChoice.pending).toBe(false);
});

it.each([{ observedState: "failed" }, { desiredState: "paused" }, { fileStatus: 404 }])(
  "checks playability after a missing preload status (%j)",
  async (unplayable) => {
    vi.useFakeTimers();
    const flow = externalLaunch("installed", { ...unplayable, preloadStatus: 404 });
    flow.launch();
    flow.release.open();
    await vi.advanceTimersByTimeAsync(0);
    expect(flow.checks).toHaveBeenCalledTimes(3);
    expect(flow.submitted).not.toHaveBeenCalled();
    expect(flow.cancel).toHaveBeenCalledOnce();
    expect(playerChoice.failed).toBe(true);
  },
);

it("cancels a late creation reply after navigation invalidates the launch", async () => {
  vi.useFakeTimers();
  const creating = gate();
  const flow = externalLaunch("installed", { createGate: creating.pending });
  const visit = location.visit;
  try {
    flow.launch();
    flow.release.open();
    await vi.advanceTimersByTimeAsync(0);
    expect(flow.create).toHaveBeenCalledOnce();
    location.visit++;
    checkLaunchPreparation();
    await vi.advanceTimersByTimeAsync(0);
    expect(flow.finish).not.toHaveBeenCalled();
    expect(flow.submitted).not.toHaveBeenCalled();
    creating.open();
    await vi.advanceTimersByTimeAsync(0);
    expect(flow.cancel).toHaveBeenCalledOnce();
    expect(flow.read).not.toHaveBeenCalled();
  } finally {
    location.visit = visit;
  }
});

it("preloads near the saved position for a TorrPlayer Resume action", async () => {
  vi.useFakeTimers();
  const flow = externalLaunch("torrplay", { useSavedProgress: true });
  flow.ready();
  flow.launch();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.create).toHaveBeenCalledExactlyOnceWith({
    expires_in_seconds: 120,
    offset_bytes: 200,
  });
  expect(flow.submitted).toHaveBeenCalledExactlyOnceWith(undefined);
});

it("launches a playable file after a missing preload and cancels if the OS rejects it", async () => {
  vi.useFakeTimers();
  const flow = externalLaunch("installed", { preloadStatus: 404, rejectLaunch: true });
  flow.launch();
  flow.release.open();
  await vi.advanceTimersByTimeAsync(0);
  expect(flow.submitted).toHaveBeenCalledOnce();
  expect(flow.cancel).toHaveBeenCalledOnce();
});

async function loadRemotePlayerChoice() {
  delete window.__TORRPLAY_PLAYER_CHOICE__;
  vi.resetModules();
  window.addEventListener(
    "torrplay-remote-player-discover",
    () => window.dispatchEvent(new Event("torrplay-remote-player-ready")),
    { once: true },
  );
  return import("./choice.svelte");
}

function replyToRemotePlayer(id: string, value: unknown) {
  window.dispatchEvent(
    new CustomEvent("torrplay-remote-player-response", {
      detail: JSON.stringify({ id, ok: true, value }),
    }),
  );
}

it("keeps the required player settings version when the desktop rejects a save", async () => {
  const remote = await loadRemotePlayerChoice();
  window.addEventListener(
    "torrplay-remote-player-request",
    (event) => {
      const { id } = JSON.parse((event as CustomEvent<string>).detail) as { id: string };
      window.dispatchEvent(
        new CustomEvent("torrplay-remote-player-response", {
          detail: JSON.stringify({ id, ok: false, error: { required_player_settings_version: 1 } }),
        }),
      );
    },
    { once: true },
  );
  await expect(remote.updateChoice({ action: "set", player: "torrplay" })).rejects.toMatchObject({
    required_player_settings_version: 1,
  });
});

it("preserves the native stop path across reload when the bridge stops replying", async () => {
  const remote = await loadRemotePlayerChoice();
  window.addEventListener(
    "torrplay-remote-player-request",
    (event) => {
      const { id } = JSON.parse((event as CustomEvent<string>).detail) as { id: string };
      replyToRemotePlayer(id, { external: true, generation: 1 });
    },
    { once: true },
  );
  await remote.updateChoice({ action: "options" });
  const reloaded = await loadRemotePlayerChoice();
  const fail = async () => {
    throw new Error("offline");
  };
  await expect(reloaded.updateChoice({ action: "options" }, undefined, fail)).rejects.toThrow(
    "offline",
  );
  expect(reloaded.playerChoice.supported).toBe(true);
  expect(reloaded.playerChoice.remote).toBe(true);
});

it("falls back to built-in playback only when the initial bridge lookup fails", async () => {
  const remote = await loadRemotePlayerChoice();
  const reject = (event: Event) => {
    const { id } = JSON.parse((event as CustomEvent<string>).detail) as { id: string };
    window.dispatchEvent(
      new CustomEvent("torrplay-remote-player-response", {
        detail: JSON.stringify({ id, ok: false }),
      }),
    );
  };
  window.addEventListener("torrplay-remote-player-request", reject);
  try {
    await remote.updateChoice({ action: "options" });
    expect(remote.playerChoice.supported).toBe(false);
    expect(remote.playerChoice.remote).toBe(false);
  } finally {
    window.removeEventListener("torrplay-remote-player-request", reject);
  }
});

it("uses the Stop acknowledgment directly when switching to built-in playback", async () => {
  await loadRemotePlayerChoice();
  const actions: string[] = [];
  const handle = (event: Event) => {
    const { id, action } = JSON.parse((event as CustomEvent<string>).detail) as {
      id: string;
      action: string;
    };
    actions.push(action);
    replyToRemotePlayer(id, { generation: 3 });
  };
  window.addEventListener("torrplay-remote-player-request", handle);
  try {
    const result = await window.__TORRPLAY_PLAYER_CHOICE__?.({
      action: "launch",
      player: "built_in",
      generation: 2,
      stopped_installed: false,
      target: {
        profile_id: "person",
        torrent_id: "torrent",
        file_id: "file",
        credential: undefined,
      },
    });
    expect(result).toEqual({ generation: 3 });
    expect(actions).toEqual(["stop"]);
  } finally {
    window.removeEventListener("torrplay-remote-player-request", handle);
  }
});

it("ignores a native reply from a previous document at the same address", async () => {
  const requests: string[] = [];
  const capture = (event: Event) => {
    const { id } = JSON.parse((event as CustomEvent<string>).detail) as { id: string };
    requests.push(id);
  };
  window.addEventListener("torrplay-remote-player-request", capture);
  try {
    await loadRemotePlayerChoice();
    const beforeReload = window.__TORRPLAY_PLAYER_CHOICE__?.({ action: "options" });
    await loadRemotePlayerChoice();
    const afterReload = window.__TORRPLAY_PLAYER_CHOICE__?.({ action: "options" });
    const [oldRequest, newRequest] = requests;
    if (!oldRequest || !newRequest) throw new Error("missing native requests");
    expect(newRequest).not.toEqual(oldRequest);
    replyToRemotePlayer(oldRequest, { generation: 1 });
    replyToRemotePlayer(newRequest, { generation: 2 });
    await expect(beforeReload).resolves.toEqual({ generation: 1 });
    await expect(afterReload).resolves.toEqual({ generation: 2 });
  } finally {
    window.removeEventListener("torrplay-remote-player-request", capture);
  }
});

it("keeps remote discovery available when navigation discards the first options reply", async () => {
  const remote = await loadRemotePlayerChoice();
  const navigation = await import("../navigation.svelte");
  const requests: string[] = [];
  const capture = (event: Event) => {
    const { id } = JSON.parse((event as CustomEvent<string>).detail) as { id: string };
    requests.push(id);
  };
  window.addEventListener("torrplay-remote-player-request", capture);
  try {
    const first = remote.updateChoice({ action: "options" });
    navigation.replaceQuery(new URLSearchParams("lookup=changed"));
    await first;
    expect(remote.playerChoice.supported).toBe(true);
    expect(remote.playerChoice.optionsFailed).toBe(false);
    const second = remote.updateChoice({ action: "options" });
    const [oldId, newId] = requests;
    if (!oldId || !newId) throw new Error("missing options request");
    replyToRemotePlayer(oldId, { generation: 1 });
    replyToRemotePlayer(newId, { generation: 2 });
    await second;
    expect(remote.playerChoice.options?.generation).toBe(2);
  } finally {
    window.removeEventListener("torrplay-remote-player-request", capture);
    navigation.replaceQuery(new URLSearchParams());
  }
});

it.each([
  "ready reply in flight",
  "storage quota exceeded",
  "navigation during reserve",
  "navigation during prepare",
])("cancels a native reservation once with %s", async (scenario) => {
  const write = vi.spyOn(Storage.prototype, "setItem");
  if (scenario === "storage quota exceeded") {
    expect(sessionStorage.getItem("torrplay.native-active")).toBeNull();
    write.mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
  }
  const remote = await loadRemotePlayerChoice();
  const started = gate();
  let statusId = "";
  const options: NonNullable<typeof playerChoice.options> = {
    player: "torrplay",
    generation: 0,
    torrplay: true,
    installed_active: false,
    external: false,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard",
    installed: null,
    installed_configured: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    unconfirmed: false,
  };
  remote.playerChoice.options = options;
  vi.stubGlobal("fetch", async () => Response.json({ grant: "synthetic-grant" }));
  const actions: string[] = [];
  const handle = (event: Event) => {
    const { id, action } = JSON.parse((event as CustomEvent<string>).detail) as {
      id: string;
      action: string;
    };
    actions.push(action);
    if (scenario === "navigation during " + action || action === "status") {
      statusId = id;
      started.open();
      return;
    }
    replyToRemotePlayer(id, action === "reserve" ? { reservation: 1 } : options);
  };
  window.addEventListener("torrplay-remote-player-request", handle);
  try {
    const canceled = vi.fn();
    const launched = vi.fn();
    const handoff = vi.fn(() => ({ release: Promise.resolve(), onCancel: canceled }));
    expect(
      remote.explicitPlayback(
        "/watch/torrent/file",
        "torrplay",
        handoff,
        undefined,
        undefined,
        launched,
      ),
    ).toBe(true);
    if (scenario.startsWith("navigation during")) {
      await started.pending;
      const navigation = await import("../navigation.svelte");
      navigation.replaceQuery(new URLSearchParams("playback=changed"));
      await vi.waitFor(() => expect(remote.playerChoice.pending).toBe(false));
      navigation.replaceQuery(new URLSearchParams());
      expect(remote.playerChoice.failed).toBe(false);
      expect(launched).not.toHaveBeenCalled();
      expect(actions).not.toContain("accept");
      expect(actions.filter((action) => action === "cancel")).toHaveLength(
        scenario.endsWith("prepare") ? 1 : 0,
      );
      return;
    }
    if (scenario === "ready reply in flight") {
      await started.pending;
      remote.playerChoice.preparing?.cancel();
      replyToRemotePlayer(statusId, { ready: true, active: true });
    } else {
      await vi.waitFor(() => expect(actions).toContain("cancel"));
      expect(actions).not.toContain("prepare");
      expect(handoff).not.toHaveBeenCalled();
    }
    await vi.waitFor(() => expect(remote.playerChoice.pending).toBe(false));
    if (scenario === "ready reply in flight") expect(canceled).toHaveBeenCalledOnce();
    else expect(remote.playerChoice.failed).toBe(true);
    expect(launched).not.toHaveBeenCalled();
    expect(actions.filter((action) => action === "cancel")).toHaveLength(1);
    expect(actions).not.toContain("accept");
  } finally {
    write.mockRestore();
    window.removeEventListener("torrplay-remote-player-request", handle);
  }
});

it.each(["slow launch", "slow grant", "expired grant"])(
  "bounds remote playback by phase for a %s",
  async (scenario) => {
    vi.useFakeTimers();
    await loadRemotePlayerChoice();
    const BrowserRequest = globalThis.Request;
    vi.stubGlobal(
      "Request",
      class extends BrowserRequest {
        constructor(input: RequestInfo | URL, init?: RequestInit) {
          super(typeof input === "string" ? new URL(input, window.location.href) : input, init);
        }
      },
    );
    const grant = gate();
    let signal: AbortSignal | undefined;
    vi.stubGlobal("fetch", async (request: Request) => {
      signal = request.signal;
      if (scenario === "expired grant") await grant.pending;
      if (scenario === "slow grant") vi.advanceTimersByTime(6_000);
      return Response.json({ grant: "synthetic-grant" });
    });
    let deadline: number | undefined;
    const start = Date.now();
    const actions = new Set<string>();
    const queued = { state: "queued", completed_bytes: 0, target_bytes: 100 };
    const downloading = { state: "downloading", completed_bytes: 60, target_bytes: 100 };
    const status = () => {
      const now = performance.now();
      if (now < 10_000) return { active: true, ready: false };
      if (now < 130_000)
        return { active: true, ready: false, preload: now < 10_250 ? queued : downloading };
      return { active: true, ready: now >= 140_000 };
    };
    const handle = (event: Event) => {
      const request = JSON.parse((event as CustomEvent<string>).detail) as {
        id: string;
        action: string;
      };
      if (request.action === "reserve")
        deadline = (request as { deadline_unix_ms?: number }).deadline_unix_ms;
      actions.add(request.action);
      const replies: Record<string, unknown> = {
        options: { generation: 0 },
        reserve: { reservation: 1 },
        accept: { generation: 0 },
        prepare: null,
        status: request.action === "status" ? status() : undefined,
      };
      replyToRemotePlayer(request.id, replies[request.action]);
    };
    window.addEventListener("torrplay-remote-player-request", handle);
    try {
      const ready = gate();
      let readProgress: () => unknown = () => undefined;
      const result = window.__TORRPLAY_PLAYER_CHOICE__?.(
        {
          action: "launch",
          player: "torrplay",
          generation: 0,
          stopped_installed: false,
          target: {
            profile_id: "profile",
            file_id: "file",
            torrent_id: "torrent",
            credential: undefined,
          },
        },
        async (_joined, preparation) => {
          readProgress = () => preparation?.desktop?.current;
          await preparation?.begin();
          ready.open();
          return preparation?.finish().then(() => undefined);
        },
      );
      if (scenario === "expired grant") {
        await vi.advanceTimersByTimeAsync(15_001);
        expect(signal?.aborted).toBe(true);
        grant.open();
        await expect(result).rejects.toThrow();
        expect(actions.has("reserve")).toBe(false);
        return;
      }
      await Promise.race([
        ready.pending,
        result?.then(() => {
          throw new Error("playback ended before preparation");
        }),
      ]);
      await vi.advanceTimersByTimeAsync(10_000 - performance.now());
      expect(deadline).toBe(start + (scenario === "slow grant" ? 15_000 : 12_000));
      expect(readProgress()).toEqual(queued);
      await vi.advanceTimersByTimeAsync(250);
      expect(readProgress()).toEqual(downloading);
      await vi.advanceTimersByTimeAsync(129_750);
      await expect(result).resolves.toEqual({ generation: 0 });
      expect(actions.has("accept")).toBe(true);
    } finally {
      window.removeEventListener("torrplay-remote-player-request", handle);
    }
  },
);

const revision = "0".repeat(32);
const nextRevision = "1".padStart(32, "0");

async function localSnapshot(viewed = false) {
  vi.stubGlobal("fetch", async (request: Request) =>
    progressSnapshot(request, revision, viewed ? fileProgress(0, true) : null),
  );
  const progress = { viewed };
  await readBuiltInProgress("profile", "torrent", "file", progress);
  return progress;
}

type Checkpoint = Schemas["ProgressCheckpointRequest"];

function fileProgress(
  position: number,
  viewed: boolean,
  duration = 100,
  profileId = "profile",
): Schemas["Progress"] {
  const updated = "2026-01-01T00:00:00Z";
  const profile = "/api/v1/profiles/" + profileId;
  const torrent = "/api/v1/torrents/torrent";
  const file = torrent + "/files/file";
  const self = profile + "/torrents/torrent/progress/file";
  return {
    file_id: "file",
    position_seconds: position,
    duration_seconds: duration,
    completion_ratio: position / duration,
    viewed,
    viewed_at: viewed ? updated : null,
    updated_at: updated,
    links: {
      self,
      profile,
      torrent,
      file,
      content: file + "/content",
      snapshot: self + "/snapshot",
    },
  };
}

class CheckpointFixture {
  constructor(private readonly profileId = "profile") {}

  private sequence = 0;
  private current?: Checkpoint;
  progress: Schemas["Progress"] | null = null;

  get revision() {
    return this.sequence.toString(16).padStart(32, "0");
  }

  snapshot(request: Request) {
    return progressSnapshot(request, this.revision, this.progress);
  }

  apply(checkpoint: Checkpoint) {
    if (isDeepStrictEqual(this.current, checkpoint)) {
      return Response.json({ ...this.progress, revision: this.revision });
    }
    const { expected_revision, after, progress } = checkpoint;
    if (
      expected_revision !== this.revision &&
      !(after && isDeepStrictEqual(this.current, { expected_revision, ...after }))
    ) {
      return Response.json(
        {
          type: "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
          status: 409,
          title: "Stale progress save",
        },
        { status: 409, headers: { "Content-Type": "application/problem+json" } },
      );
    }
    const { position_seconds: position, duration_seconds: duration } = progress;
    const completed = Math.round(position * 1000) * 10 >= Math.round(duration * 1000) * 9;
    const reset = completed || (progress.viewed && !this.progress?.viewed);
    const created = !this.progress;
    this.progress = fileProgress(
      reset ? 0 : position,
      completed || progress.viewed,
      duration,
      this.profileId,
    );
    this.current = checkpoint;
    this.sequence++;
    return Response.json(
      { ...this.progress, revision: this.revision },
      created ? { status: 201, headers: { Location: this.progress.links.self } } : {},
    );
  }

  competingSave(position: number) {
    this.apply({
      expected_revision: this.revision,
      checkpoint_id: "a".repeat(32),
      progress: { position_seconds: position, duration_seconds: 100, viewed: false },
    });
  }
}

async function remoteCheckpoint(request: Request) {
  expect(request.method).toBe("PUT");
  expect(request.url).toMatch(/\/progress\/file$/);
  const body = (await request.json()) as Schemas["ProgressCheckpointRequest"];
  expect(body.expected_revision).toMatch(/^[0-9a-f]{32}$/);
  expect(body.checkpoint_id).toMatch(/^[0-9a-f]{32}$/);
  return body;
}

it.each([
  [false, false],
  [true, false],
  [false, true],
  [true, true],
])(
  "coordinates a remote reopen with its outgoing save (timeout: %s, switched profiles: %s)",
  async (timedOut, switched) => {
    const started = gate();
    const commit = gate();
    const writes: Awaited<ReturnType<typeof remoteCheckpoint>>[] = [];
    const server = new CheckpointFixture();
    server.progress = fileProgress(17, true);
    const read = vi.fn((request: Request) => server.snapshot(request));
    vi.stubGlobal("fetch", async (request: Request) => {
      if (request.method === "GET") return read(request);
      const checkpoint = await remoteCheckpoint(request);
      writes.push(checkpoint);
      if (writes.length === 1) {
        started.open();
        await commit.pending;
      }
      return server.apply(checkpoint);
    });
    const remote = await loadRemotePlayerChoice();
    const outgoing = { viewed: true };
    const reopened = { viewed: true };
    await remote.readBuiltInProgress("profile", "torrent", "file", outgoing, 1);
    const closing = remote.saveBuiltIn(
      "torrent",
      "file",
      { position: 31, duration: 100 },
      1,
      outgoing,
      true,
    );
    try {
      await started.pending;
      if (switched) {
        const { profiles } = await import("../profile.svelte");
        if (!profiles.current) throw new Error("missing profile");
        const profile = profiles.current;
        const respond = (event: Event) =>
          replyToRemotePlayer(JSON.parse((event as CustomEvent<string>).detail).id, null);
        window.addEventListener("torrplay-remote-player-request", respond);
        try {
          await remote.changePlaybackIdentity(async () => {
            profiles.current = { ...profile, id: "other" };
          });
          await remote.changePlaybackIdentity(async () => {
            profiles.current = profile;
          });
        } finally {
          window.removeEventListener("torrplay-remote-player-request", respond);
        }
      }
      if (timedOut) vi.useFakeTimers();
      const opening = remote.readBuiltInProgress("profile", "torrent", "file", reopened, 2);
      expect(read).toHaveBeenCalledTimes(1);
      if (timedOut) {
        await vi.advanceTimersByTimeAsync(5_000);
      } else {
        commit.open();
      }
      expect((await opening)?.position_seconds).toBe(timedOut ? 17 : 31);
      commit.open();
      await closing;
      expect(remote.builtInSavingSuspended(reopened)).toBe(timedOut);
      await remote.saveBuiltIn("torrent", "file", { position: 42, duration: 100 }, 2, reopened);
      expect(server.progress.position_seconds).toBe(timedOut ? 31 : 42);
      expect(writes).toHaveLength(timedOut ? 1 : 2);
      if (timedOut) {
        const fresh = { viewed: true };
        expect(
          (await remote.readBuiltInProgress("profile", "torrent", "file", fresh, 3))
            ?.position_seconds,
        ).toBe(31);
        expect(remote.builtInSavingSuspended(fresh)).toBe(false);
        await remote.saveBuiltIn("torrent", "file", { position: 43, duration: 100 }, 3, fresh);
        expect(server.progress.position_seconds).toBe(43);
      }
    } finally {
      commit.open();
      await closing;
    }
  },
);

it.each([
  ["the revision changes", false],
  ["the uncertainty expires", true],
] as const)("keeps successive reopens read-only until %s", async (_, expires) => {
  vi.useFakeTimers();
  const server = new CheckpointFixture();
  const writes = vi.fn(async (request: Request) => {
    const checkpoint = await remoteCheckpoint(request);
    if (checkpoint.progress.position_seconds === 31)
      throw new TypeError("connection lost after admission");
    return server.apply(checkpoint);
  });
  vi.stubGlobal("fetch", async (request: Request) =>
    request.method === "GET" ? server.snapshot(request) : writes(request),
  );
  const remote = await loadRemotePlayerChoice();
  const outgoing = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", outgoing, 1);
  await remote.saveBuiltIn("torrent", "file", { position: 31, duration: 100 }, 1, outgoing, true);
  for (const visit of [2, 3]) {
    const reopened = { viewed: false };
    await remote.readBuiltInProgress("profile", "torrent", "file", reopened, visit);
    expect(remote.builtInSavingSuspended(reopened)).toBe(true);
    expect(
      remote.saveBuiltIn("torrent", "file", { position: 42, duration: 100 }, visit, reopened),
    ).toBeUndefined();
  }
  expect(writes).toHaveBeenCalledTimes(1);
  if (expires) {
    await vi.advanceTimersByTimeAsync(30_000);
  } else {
    server.competingSave(31);
  }
  const fresh = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", fresh, 4);
  expect(remote.builtInSavingSuspended(fresh)).toBe(false);
  await remote.saveBuiltIn("torrent", "file", { position: 43, duration: 100 }, 4, fresh);
  expect(writes).toHaveBeenCalledTimes(2);
  expect(server.progress?.position_seconds).toBe(43);
});

it("suspends queued, periodic and closing saves after a stale remote checkpoint", async () => {
  const server = new CheckpointFixture();
  const writes: string[] = [];
  vi.stubGlobal("fetch", async (request: Request) => {
    if (request.method === "GET") return server.snapshot(request);
    const checkpoint = await remoteCheckpoint(request);
    writes.push(checkpoint.expected_revision);
    return server.apply(checkpoint);
  });
  const remote = await loadRemotePlayerChoice();
  const watch = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", watch, 1);
  const sample = { position: 20, duration: 100 };
  server.competingSave(60);
  const first = remote.saveBuiltIn("torrent", "file", sample, 1, watch);
  const queued = remote.saveBuiltIn("torrent", "file", { ...sample, position: 25 }, 1, watch);
  await Promise.all([first, queued]);
  await remote.saveBuiltIn("torrent", "file", { ...sample, position: 30 }, 1, watch);
  await remote.saveBuiltIn("torrent", "file", sample, 1, watch, true, true);
  expect(writes).toEqual([revision]);
  expect(remote.builtInSavingSuspended(watch)).toBe(true);
  expect(remote.hasUnconfirmedBuiltInCheckpoint(watch)).toBe(false);

  const reopened = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", reopened, 2);
  expect(remote.builtInSavingSuspended(reopened)).toBe(false);
  await remote.saveBuiltIn("torrent", "file", sample, 2, reopened);
  expect(writes).toEqual([revision, nextRevision]);
});

it("uses the confirmed revision and viewed result for the next remote checkpoint", async () => {
  const server = new CheckpointFixture();
  const checkpoints: [string, boolean][] = [];
  let snapshots = 0;
  vi.stubGlobal("fetch", async (request: Request) => {
    if (request.method === "GET") {
      snapshots++;
      return server.snapshot(request);
    }
    const checkpoint = await remoteCheckpoint(request);
    checkpoints.push([checkpoint.expected_revision, checkpoint.progress.viewed]);
    return server.apply(checkpoint);
  });
  const remote = await loadRemotePlayerChoice();
  const progress = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", progress);

  remote.saveBuiltIn("torrent", "file", { position: 95, duration: 100 }, 0, progress);
  await remote.saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, 0, progress);

  expect(checkpoints).toEqual([
    [revision, false],
    [nextRevision, true],
  ]);
  expect(snapshots).toBe(1);
});

it.each([false, true])(
  "handles a 401 only for the current playback credential (replaced=%s)",
  async (replaced) => {
    const remote = await loadRemotePlayerChoice();
    const { session, rejectCredential } = await import("../session.svelte");
    const navigation = await import("../navigation.svelte");
    const navigate = vi.spyOn(navigation, "navigate").mockImplementation(() => {});
    vi.mocked(rejectCredential).mockClear();
    session.token = "old";
    try {
      vi.stubGlobal("fetch", async () => {
        if (replaced) session.token = "new";
        return new Response(null, { status: 401 });
      });
      await expect(
        remote.readBuiltInProgress("profile", "torrent", "file", { viewed: false }),
      ).rejects.toMatchObject({ status: 401 });
      expect(rejectCredential).toHaveBeenCalledTimes(replaced ? 0 : 1);
      expect(navigate).toHaveBeenCalledTimes(replaced ? 0 : 1);
    } finally {
      navigate.mockRestore();
      session.token = undefined;
    }
  },
);

it("never attaches invalid metadata to a corrected pagehide checkpoint", async () => {
  const server = new CheckpointFixture();
  const writes: Checkpoint[] = [];
  vi.stubGlobal("fetch", async (request: Request) => {
    if (request.method === "GET") return server.snapshot(request);
    const checkpoint = await remoteCheckpoint(request);
    writes.push(checkpoint);
    if (checkpoint.progress.duration_seconds > 1_000_000) throw new TypeError("lost response");
    return server.apply(checkpoint);
  });
  const remote = await loadRemotePlayerChoice();
  const progress = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", progress);
  await remote.saveBuiltIn(
    "torrent",
    "file",
    { position: 950_000, duration: 1_000_001 },
    0,
    progress,
  );
  await remote.saveBuiltIn(
    "torrent",
    "file",
    { position: 20, duration: 100 },
    0,
    progress,
    true,
    true,
  );
  expect(writes).toHaveLength(1);
  expect(writes[0]?.after).toBeUndefined();
  expect(server.progress?.position_seconds).toBe(20);
  expect(server.progress?.viewed).toBe(false);
});

it.each([false, true])(
  "accepts a new sample after a server validation error (retry=%s)",
  async (retry) => {
    let offline = retry;
    const server = new CheckpointFixture();
    vi.stubGlobal("fetch", async (request: Request) => {
      if (request.method === "GET") return server.snapshot(request);
      const checkpoint = await remoteCheckpoint(request);
      if (offline) {
        offline = false;
        throw new TypeError("offline");
      }
      if (checkpoint.progress.position_seconds === 10) return new Response(null, { status: 422 });
      return server.apply(checkpoint);
    });
    const remote = await loadRemotePlayerChoice();
    const progress = { viewed: false };
    await remote.readBuiltInProgress("profile", "torrent", "file", progress);
    await remote.saveBuiltIn("torrent", "file", { position: 10, duration: 100 }, 0, progress);
    await remote.saveBuiltIn("torrent", "file", { position: 20, duration: 100 }, 0, progress);
    expect(server.progress?.position_seconds).toBe(20);
  },
);

it.each([
  [30, true],
  [100, true],
  [30, false],
] as const)(
  "retries the lost sample at %s on navigation or handoff (closing=%s)",
  async (position, closing) => {
    const server = new CheckpointFixture();
    const attempts: Checkpoint[] = [];
    vi.stubGlobal("fetch", async (request: Request) => {
      if (request.method === "GET") return server.snapshot(request);
      const checkpoint = await remoteCheckpoint(request);
      attempts.push(checkpoint);
      if (attempts.length === 1) throw new TypeError("offline");
      return server.apply(checkpoint);
    });
    const remote = await loadRemotePlayerChoice();
    const progress = { viewed: false };
    await remote.readBuiltInProgress("profile", "torrent", "file", progress);
    let saved: Promise<void> | undefined;
    const saver = new ProgressSaver((sample, closing, pagehide) => {
      saved = remote.saveBuiltIn("torrent", "file", sample, 0, progress, closing, pagehide);
      return saved;
    }, 0);
    const sample = { position, duration: 100 };
    saver.flush(sample, false);
    await saved;
    saver.flush(sample, closing, false, remote.hasUnconfirmedBuiltInCheckpoint(progress));
    await saved;
    expect(attempts).toEqual([attempts[0], attempts[0]]);
    expect(server.progress?.position_seconds).toBe(position === 100 ? 0 : position);
  },
);

it("does not create a second checkpoint when a pause save succeeds during navigation", async () => {
  const server = new CheckpointFixture();
  const started = gate(),
    release = gate();
  const writes: Checkpoint[] = [];
  vi.stubGlobal("fetch", async (request: Request) => {
    if (request.method === "GET") return server.snapshot(request);
    const checkpoint = await remoteCheckpoint(request);
    writes.push(checkpoint);
    started.open();
    await release.pending;
    if (writes.length > 1) throw new TypeError("offline");
    return server.apply(checkpoint);
  });
  const remote = await loadRemotePlayerChoice();
  const progress = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", progress);
  const sample = { position: 30, duration: 100 };
  const pause = remote.saveBuiltIn("torrent", "file", sample, 0, progress);
  await started.pending;
  const closing = remote.saveBuiltIn("torrent", "file", sample, 0, progress, true);
  release.open();
  await Promise.all([pause, closing]);
  expect(writes).toHaveLength(1);
  const next = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", next);
  expect(remote.builtInSavingSuspended(next)).toBe(false);
});

it("retries a temporary snapshot failure before starting remote playback", async () => {
  const server = new CheckpointFixture();
  let reads = 0;
  const fetch = vi.fn(async (request: Request) => {
    if (request.method === "GET") {
      if (++reads === 1) return new Response(null, { status: 503 });
      return server.snapshot(request);
    }
    return server.apply(await remoteCheckpoint(request));
  });
  vi.stubGlobal("fetch", fetch);
  const remote = await loadRemotePlayerChoice();
  const progress = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", progress);
  await remote.saveBuiltIn("torrent", "file", { position: 35, duration: 100 }, 0, progress);

  expect(reads).toBe(2);
  expect(fetch).toHaveBeenCalledTimes(3);
  expect(remote.playerChoice.unconfirmed).toBe(false);
});

it("keeps a lost checkpoint through a timeout while retrying and then resumes saving", async () => {
  const server = new CheckpointFixture();
  const keepalives: boolean[] = [];
  const attempts: Awaited<ReturnType<typeof remoteCheckpoint>>[] = [];
  vi.stubGlobal("fetch", async (request: Request) => {
    if (request.method === "GET") return server.snapshot(request);
    const checkpoint = await remoteCheckpoint(request);
    attempts.push(checkpoint);
    keepalives.push(request.keepalive);
    if (attempts.length === 2) return new Response(null, { status: 408 });
    const response = server.apply(checkpoint);
    if (attempts.length === 1) throw new TypeError("response lost after commit");
    return response;
  });
  const remote = await loadRemotePlayerChoice();
  const progress = { viewed: false };
  const sample = { position: 30, duration: 100 };
  await remote.readBuiltInProgress("profile", "torrent", "file", progress);

  await remote.saveBuiltIn("torrent", "file", sample, 0, progress, true);
  expect(remote.playerChoice.unconfirmed).toBe(true);
  expect(keepalives).toEqual([true]);

  await remote.saveBuiltIn("torrent", "file", sample, 0, progress);
  expect(remote.playerChoice.unconfirmed).toBe(true);
  await remote.saveBuiltIn("torrent", "file", sample, 0, progress);
  expect(remote.playerChoice.unconfirmed).toBe(false);
  await remote.saveBuiltIn("torrent", "file", { ...sample, position: 31 }, 0, progress);
  expect(keepalives).toEqual([true, false, false, false]);
  expect(attempts[1]).toEqual(attempts[0]);
  expect(attempts[2]).toEqual(attempts[0]);
  expect(attempts[3]?.expected_revision).toBe(nextRevision);
  expect(attempts[3]?.checkpoint_id).not.toBe(attempts[0]?.checkpoint_id);
  expect(server.revision).toBe("2".padStart(32, "0"));
});

it.each([
  ["the close save arrives first", 30],
  ["the earlier checkpoint commits first", 30],
  ["another device commits first", 60],
  ["the completion response is lost", 0],
  ["the completion response is lost before replay", 30],
  ["the completion request is lost before replay", 0],
  ["the request is lost while paused", 20],
] as const)("guards the immediate pagehide save when %s", async (scenario, position) => {
  const started = gate();
  const release = gate();
  const final = gate();
  const otherDevice = scenario === "another device commits first";
  const checkpointFirst = scenario === "the earlier checkpoint commits first";
  const replay = scenario.endsWith("before replay");
  const completion = scenario.startsWith("the completion");
  const completionCommitted = completion && scenario.includes("response");
  const lost = completion || scenario === "the request is lost while paused";
  const server = new CheckpointFixture();
  let snapshots = 0;
  let writes = 0;
  let closeStatus: number | undefined;
  vi.stubGlobal("fetch", async (request: Request) => {
    if (request.method === "GET") {
      snapshots++;
      return server.snapshot(request);
    }
    const checkpoint = await remoteCheckpoint(request);
    writes++;
    if (request.keepalive) {
      final.open();
      expect(checkpoint.expected_revision).toBe(revision);
      if (completion) expect(checkpoint.progress.viewed).toBe(true);
      const result = server.apply(checkpoint);
      closeStatus = result.status;
      return result;
    }
    const reply = checkpointFirst || completionCommitted ? server.apply(checkpoint) : undefined;
    started.open();
    if (lost) throw new TypeError("connection lost");
    await release.pending;
    return reply ?? server.apply(checkpoint);
  });
  const remote = await loadRemotePlayerChoice();
  const progress = { viewed: false };
  await remote.readBuiltInProgress("profile", "torrent", "file", progress);
  let saved: Promise<void> | undefined;
  const saver = new ProgressSaver((sample, closing, pagehide) => {
    saved = remote.saveBuiltIn("torrent", "file", sample, 0, progress, closing, pagehide);
    return saved;
  }, 0);
  const initialPosition = completion ? 95 : 20;
  saver.flush({ position: initialPosition, duration: 100 }, false);
  const previous = saved;
  await started.pending;
  if (lost) await previous;
  if (otherDevice) server.competingSave(60);
  try {
    if (!lost) saver.flush({ position: 25, duration: 100 }, true);
    const queued = saved;
    saver.flush(
      { position: lost && !replay ? initialPosition : 30, duration: 100 },
      true,
      true,
      remote.hasUnconfirmedBuiltInCheckpoint(progress),
    );
    const closing = saved;
    await final.pending;
    await closing;
    expect(closeStatus).toBe(
      otherDevice ? 409 : checkpointFirst || completionCommitted ? 200 : 201,
    );
    expect(server.progress?.position_seconds).toBe(position);
    if (completion) expect(server.progress?.viewed).toBe(true);
    release.open();
    await queued;
    expect(server.progress?.position_seconds).toBe(position);
    expect(snapshots).toBe(1);
    expect(writes).toBe(2);
  } finally {
    release.open();
    await previous;
  }
});

it.each([true, false])(
  "ignores a previous profile's remote save result (success: %s)",
  async (ok) => {
    const started = gate();
    const release = gate();
    const observed = gate();
    const remote = await loadRemotePlayerChoice();
    const { profiles } = await import("../profile.svelte");
    const original = profiles.current;
    const server = new CheckpointFixture();
    const nextServer = new CheckpointFixture("next");
    const progress = { viewed: false };
    vi.stubGlobal("fetch", async (request: Request) => {
      if (request.url.includes("/profiles/next/")) {
        if (request.method === "GET") return nextServer.snapshot(request);
        observed.open();
        return nextServer.apply(await remoteCheckpoint(request));
      }
      if (request.method === "GET") return server.snapshot(request);
      const checkpoint = await remoteCheckpoint(request);
      started.open();
      await release.pending;
      if (!ok) server.competingSave(60);
      return server.apply(checkpoint);
    });
    // Model the native bridge acknowledging identity invalidation.
    const acknowledge = (event: Event) => {
      const { id } = JSON.parse((event as CustomEvent<string>).detail) as { id: string };
      replyToRemotePlayer(id, null);
    };
    window.addEventListener("torrplay-remote-player-request", acknowledge);
    try {
      const sample = { position: 30, duration: 100 };
      await remote.readBuiltInProgress("profile", "torrent", "file", progress);
      const previous = remote.saveBuiltIn(
        "torrent",
        "file",
        { ...sample, position: 95 },
        0,
        progress,
      );
      await started.pending;
      await remote.changePlaybackIdentity(async () => {
        if (original) profiles.current = { ...original, id: "next" };
      });
      const nextProgress = { viewed: false };
      await remote.readBuiltInProgress("next", "torrent", "file", nextProgress);
      const current = remote.saveBuiltIn("torrent", "file", sample, 0, nextProgress);
      await observed.pending;
      await current;
      remote.playerChoice.unconfirmed = ok;
      release.open();
      await previous;
      expect(progress.viewed).toBe(false);
      expect(remote.playerChoice.unconfirmed).toBe(ok);
    } finally {
      profiles.current = original;
      release.open();
      window.removeEventListener("torrplay-remote-player-request", acknowledge);
    }
  },
);
