// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { afterEach, expect, it, vi } from "vitest";

import { location } from "../navigation.svelte";
import {
  changePlaybackIdentity,
  checkLaunchPreparation,
  explicitPlayback,
  followPlaybackAction,
  playbackAction,
  playerChoice,
  preservingOutgoingPlayback,
  resumeBuiltIn,
  saveBuiltIn,
  selectPlaybackPlayer,
  updateChoice,
} from "./choice.svelte";

vi.mock("../profile.svelte", () => ({ profiles: { current: { id: "profile" } } }));
vi.mock("../session.svelte", () => ({ session: { token: undefined } }));

afterEach(() => {
  delete window.__TORRPLAY_PLAYER_CHOICE__;
  playerChoice.supported = false;
  playerChoice.options = undefined;
  playerChoice.failed = false;
  playerChoice.unconfirmed = false;
  playerChoice.previousSaveFailed = false;
  playerChoice.suspendedWriter = undefined;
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
      saving_stopped: false,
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
    saving_stopped: false,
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
        saving_stopped: false,
      };
    },
    { playbackAction: () => undefined },
  );
  playerChoice.supported = true;

  const changed = changePlaybackIdentity(async () => {
    observed.push("replace credentials");
  });
  expect(explicitPlayback("/watch/torrent/file", "torrplay")).toBe(true);
  saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, location.visit, 1);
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
    saving_stopped: false,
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

  saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, location.visit, 1);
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
      saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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
    saving_stopped: false,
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

it.each(["stale", "unconfirmed"])(
  "preloads committed progress when the handoff save is %s",
  async (failure) => {
    vi.useFakeTimers();
    const flow = externalLaunch("torrplay");
    flow.ready();
    flow.launch();
    try {
      if (failure === "stale") playerChoice.suspendedWriter = 1;
      else playerChoice.unconfirmed = true;
      flow.release.open();
      await vi.advanceTimersByTimeAsync(0);
      expect(flow.create).toHaveBeenCalledExactlyOnceWith({
        expires_in_seconds: 120,
        offset_bytes: 200,
      });
      expect(flow.submitted).toHaveBeenCalledExactlyOnceWith(undefined);
    } finally {
      playerChoice.suspendedWriter = undefined;
      playerChoice.unconfirmed = false;
    }
  },
);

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

it("keeps only the latest unsent sample, then suspends a superseded writer until the next watch", async () => {
  const gateSave = gate();
  const writes: number[] = [];
  let writer = 0;
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "resume_built_in") return { progress: null, writer: ++writer };
      if (choice.action === "save_built_in") {
        writes.push(choice.sample.position_seconds);
        if (writes.length === 1) await gateSave.pending;
        else return { progress: null, writer: null };
      }
      return null;
    },
    { playbackAction: () => undefined },
  );
  const resume = () => resumeBuiltIn("profile", "torrent", "file", location.visit);
  const save = (position: number) =>
    saveBuiltIn("torrent", "file", { position, duration: 100 }, location.visit, 1);
  expect((await resume()).writer).toBe(1);
  save(10);
  await vi.waitFor(() => expect(writes).toEqual([10]));
  save(20);
  save(30);
  gateSave.open();
  await vi.waitFor(() => expect(playerChoice.suspendedWriter).toBe(1));
  save(40);
  expect((await resume()).writer).toBe(2);
  expect(writes).toEqual([10, 30]);
  expect(playerChoice.suspendedWriter).toBeUndefined();
});

it("keeps the viewed mark when a seek and close overtake a queued 95% save", async () => {
  const blocked = gate();
  const calls: Extract<
    Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0],
    { action: "save_built_in" }
  >[] = [];
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "save_built_in") {
        calls.push(choice);
        if (calls.length === 1) await blocked.pending;
      }
      return null;
    },
    { playbackAction: () => undefined },
  );
  const save = (position: number, final = false) =>
    saveBuiltIn("torrent", "file", { position, duration: 100 }, location.visit, 34, final);
  try {
    save(10);
    await vi.waitFor(() => expect(calls).toHaveLength(1));
    save(95);
    save(15, true);
    expect(calls.at(-1)?.sample.position_seconds).toBe(15);
    expect(calls.at(-1)?.preceding).toMatchObject({ position_seconds: 95, duration_seconds: 100 });
  } finally {
    blocked.open();
  }
});

it("carries the completion when replay closes before the EOF reply", async () => {
  const blocked = gate();
  const calls: Extract<
    Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0],
    { action: "save_built_in" }
  >[] = [];
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "save_built_in") {
        calls.push(choice);
        if (calls.length === 1) await blocked.pending;
      }
      return null;
    },
    { playbackAction: () => undefined },
  );
  try {
    saveBuiltIn("torrent", "file", { position: 100, duration: 100 }, location.visit, 12);
    saveBuiltIn("torrent", "file", { position: 0, duration: 100 }, location.visit, 12, true);
    expect(calls).toHaveLength(1);
    saveBuiltIn("torrent", "file", { position: 5, duration: 100 }, location.visit, 12, true, true);
    expect(calls).toHaveLength(2);
    expect(calls[1]?.preceding).toMatchObject({
      sequence: calls[0]?.sequence,
      duration_seconds: 100,
    });
    saveBuiltIn(
      "torrent",
      "file",
      { position: 95, duration: 100 },
      location.visit,
      12,
      false,
      true,
    );
    saveBuiltIn("torrent", "file", { position: 15, duration: 100 }, location.visit, 12, true, true);
    expect(calls.at(-1)?.preceding).toMatchObject({
      sequence: calls[0]?.sequence,
      position_seconds: 100,
    });
  } finally {
    blocked.open();
  }
});
it("dispatches completion while a periodic save is blocked and skips the queued position", async () => {
  const blocked = gate();
  const writes: number[] = [];
  const sequences: number[] = [];
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "save_built_in") {
        writes.push(choice.sample.position_seconds);
        sequences.push(choice.sequence);
        if (!choice.terminal) {
          await blocked.pending;
          throw new Error("interrupted");
        }
        return { progress: null, writer: null };
      }
      return null;
    },
    { playbackAction: () => undefined },
  );
  const save = (position: number) =>
    saveBuiltIn("torrent", "file", { position, duration: 100 }, location.visit, 9);
  save(10);
  await vi.waitFor(() => expect(writes).toEqual([10]));
  save(20);
  save(100);
  try {
    await vi.waitFor(() => expect(writes).toEqual([10, 100]));
    const [periodic = 0, final = 0] = sequences;
    expect(periodic).toBeGreaterThan(0);
    expect(final).toBeGreaterThan(periodic);
    await vi.waitFor(() => expect(playerChoice.suspendedWriter).toBe(9));
  } finally {
    blocked.open();
  }
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(writes).toEqual([10, 100]);
  expect(playerChoice.unconfirmed).toBe(false);
});

it.each([42, null])(
  "keeps a stale background save visible after recovery for writer %s",
  async (writer) => {
    playerChoice.supported = true;
    playerChoice.unconfirmed = true;
    const recover = { action: "recover", profile_id: "profile", credential: undefined } as const;
    await updateChoice(recover, undefined, async () => ({
      recovery: { pending: false, previous_failed: writer === null, suspended_writer: writer },
    }));
    expect(playerChoice.unconfirmed).toBe(false);
    expect(playerChoice.suspendedWriter).toBe(writer ?? undefined);
    expect(playerChoice.previousSaveFailed).toBe(writer === null);
  },
);

it("keeps a late suspension from replacing the next watch's progress warning", async () => {
  playerChoice.supported = true;
  const delayed = gate();
  const recovery = updateChoice(
    { action: "recover", profile_id: "profile", credential: undefined },
    undefined,
    async () => {
      await delayed.pending;
      return { recovery: { pending: false, previous_failed: false, suspended_writer: 1 } };
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(async () => ({ progress: null, writer: 2 }), {
    playbackAction: () => undefined,
  });
  await resumeBuiltIn("profile", "torrent", "next", location.visit);
  playerChoice.suspendedWriter = 2;
  playerChoice.unconfirmed = true;
  delayed.open();
  await recovery;
  expect(playerChoice.previousSaveFailed).toBe(true);
  expect(playerChoice.suspendedWriter).toBe(2);
  expect(playerChoice.unconfirmed).toBe(true);
});

it("ignores a recovery report for another profile", async () => {
  playerChoice.supported = true;
  playerChoice.unconfirmed = true;
  await updateChoice(
    { action: "recover", profile_id: "other", credential: undefined },
    undefined,
    async () => ({ recovery: { pending: false, previous_failed: true, suspended_writer: 42 } }),
  );
  expect(playerChoice.unconfirmed).toBe(true);
  expect(playerChoice.suspendedWriter).toBeUndefined();
});

it("keeps a failed final visible after a later empty recovery poll", async () => {
  playerChoice.supported = true;
  for (const previous_failed of [true, false]) {
    await updateChoice(
      { action: "recover", profile_id: "profile", credential: undefined },
      undefined,
      async () => ({
        recovery: { pending: false, previous_failed, suspended_writer: null },
      }),
    );
    expect(playerChoice.previousSaveFailed).toBe(true);
  }
});

it.each(["stale", "error"])(
  "ignores a late %s save response after identity invalidation",
  async (outcome) => {
    const blocked = gate();
    playerChoice.supported = true;
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
      async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
        if (choice.action !== "save_built_in") return null;
        await blocked.pending;
        if (outcome === "error") throw new Error("lost reply");
        return { progress: null, writer: null };
      },
      { playbackAction: () => undefined },
    );
    saveBuiltIn("torrent", "file", { position: 30, duration: 100 }, location.visit, 10, true);
    await changePlaybackIdentity(async () => {});
    blocked.open();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(playerChoice.suspendedWriter).toBeUndefined();
    expect(playerChoice.unconfirmed).toBe(false);
  },
);
