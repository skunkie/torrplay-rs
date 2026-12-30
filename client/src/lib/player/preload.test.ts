// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { fakeBackend, preload } from "../../testing";
import { CheckpointRejected } from "../android";
import { ApiError } from "../api/http";
import { type Preload, PRELOAD_SECONDS } from "../backend";
import { AndroidPlaybackSession } from "./android-session";
import { PlaybackPreload, resumeOffset } from "./preload.svelte";

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
});

it.each([
  { seconds: 0, duration: 100, size: 1000, offset: undefined },
  { seconds: 10, duration: 0, size: 1000, offset: undefined },
  { seconds: 25, duration: 100, size: 1000, offset: 250 },
  { seconds: 100, duration: 100, size: 1000, offset: 999 },
  { seconds: 150, duration: 100, size: 1000, offset: 999 },
])("resumes $seconds of $duration seconds at $offset", ({ seconds, duration, size, offset }) => {
  expect(resumeOffset(seconds, duration, size)).toBe(offset);
});

it("waits for the preload, following its progress", async () => {
  const getPreload = vi
    .fn()
    .mockResolvedValueOnce(preload("downloading", 8))
    .mockResolvedValue(preload("ready", 32));
  const backend = fakeBackend({
    createPreload: vi.fn(async () => preload("queued", 0)),
    getPreload,
  });
  const held = new PlaybackPreload(backend, "t", "f", 42);
  await vi.advanceTimersByTimeAsync(0);
  expect(backend.createPreload).toHaveBeenCalledWith("t", "f", 42);
  expect(held.settled).toBe(false);
  await vi.advanceTimersByTimeAsync(0);
  expect(held.current?.completed_bytes).toBe(8);
  expect(held.settled).toBe(false);
  await vi.advanceTimersByTimeAsync(500);
  expect(held.settled).toBe(true);
  await vi.advanceTimersByTimeAsync(5000);
  expect(getPreload).toHaveBeenCalledTimes(2);
  held.destroy();
  expect(backend.deletePreload).not.toHaveBeenCalled();
});

it.each(["expired", "failed"] as const)("plays anyway once the preload has %s", async (state) => {
  const backend = fakeBackend({
    createPreload: vi.fn(async () => preload("downloading", 0)),
    getPreload: vi.fn(async () => preload(state, 0)),
  });
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await vi.advanceTimersByTimeAsync(0);
  expect(held.settled).toBe(true);
});

it("plays anyway when no preload can be created or read", async () => {
  const refused = new PlaybackPreload(
    fakeBackend({
      createPreload: vi.fn(async () => {
        throw new Error("conflict");
      }),
    }),
    "t",
    "f",
    undefined,
  );
  await vi.advanceTimersByTimeAsync(0);
  expect(refused.settled).toBe(true);

  const unread = new PlaybackPreload(
    fakeBackend({
      createPreload: vi.fn(async () => preload("downloading", 0)),
      getPreload: vi.fn(async () => {
        throw new Error("gone");
      }),
    }),
    "t",
    "f",
    undefined,
  );
  await vi.advanceTimersByTimeAsync(0);
  expect(unread.settled).toBe(true);
});

it("keeps the preload when skipped, and stops reading it", async () => {
  const backend = fakeBackend({
    createPreload: vi.fn(async () => preload("downloading", 0)),
    getPreload: vi.fn(async () => preload("downloading", 1)),
  });
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await vi.advanceTimersByTimeAsync(0);
  held.skip();
  expect(held.settled).toBe(true);
  const reads = vi.mocked(backend.getPreload).mock.calls.length;
  await vi.advanceTimersByTimeAsync(5000);
  expect(backend.getPreload).toHaveBeenCalledTimes(reads);
  held.destroy();
  expect(backend.deletePreload).not.toHaveBeenCalled();
});

it("cancels the preload when the page leaves first", async () => {
  const backend = fakeBackend({
    createPreload: vi.fn(async () => preload("downloading", 0)),
    getPreload: vi.fn(async () => preload("downloading", 1)),
  });
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await vi.advanceTimersByTimeAsync(0);
  held.destroy();
  expect(backend.deletePreload).toHaveBeenCalledWith("t", "f", preload("ready", 0).id);
});

it("cancels a preload created after the page left", async () => {
  const backend = fakeBackend({ createPreload: vi.fn(async () => preload("downloading", 0)) });
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  held.destroy();
  await vi.advanceTimersByTimeAsync(0);
  expect(backend.deletePreload).toHaveBeenCalledTimes(1);
  expect(backend.getPreload).not.toHaveBeenCalled();
});

it("releases an expired preload for a player handoff", async () => {
  const backend = fakeBackend({
    createPreload: vi.fn(async () => preload("ready", 32)),
    deletePreload: vi.fn().mockRejectedValue(new ApiError(404, undefined)),
  });
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await expect(held.release()).resolves.toBeUndefined();
  expect(backend.deletePreload).toHaveBeenCalledWith("t", "f", preload("ready", 32).id);
});

it("reads no progress when playback started before the preload was created", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const backend = fakeBackend({
    createPreload: vi.fn(async () => preload("downloading", 0)),
    getPreload: vi.fn(async () => preload("downloading", 1)),
  });
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  held.skip();

  await vi.advanceTimersByTimeAsync(5000);

  expect(backend.getPreload).not.toHaveBeenCalled();
  held.destroy();
  vi.useRealTimers();
});

function pendingPreload() {
  let resolve!: (result: Preload) => void;
  const promise = new Promise<Preload>((complete) => (resolve = complete));
  return { promise, resolve };
}

it("ends a bounded creation wait without retrying and can cancel a late reply", async () => {
  const created = pendingPreload();
  const backend = fakeBackend({ createPreload: vi.fn(() => created.promise) });
  const held = new PlaybackPreload(backend, "t", "f", undefined, true);

  await vi.advanceTimersByTimeAsync(9_999);
  expect(held.settled).toBe(false);
  await vi.advanceTimersByTimeAsync(1);
  await held.waiting;
  held.abandon();
  created.resolve(preload("queued", 0));
  await vi.advanceTimersByTimeAsync(0);
  expect(backend.createPreload).toHaveBeenCalledOnce();
  expect(backend.deletePreload).toHaveBeenCalledOnce();
  expect(backend.getPreload).not.toHaveBeenCalled();
});

it("ends a bounded readiness wait at the server expiry even if polling hangs", async () => {
  const queued = { ...preload("queued", 0), expires_at: new Date(Date.now() + 1000).toISOString() };
  const read = pendingPreload();
  const backend = fakeBackend({
    createPreload: vi.fn(async () => queued),
    getPreload: vi.fn(() => read.promise),
  });
  const held = new PlaybackPreload(backend, "t", "f", undefined, true);

  await vi.advanceTimersByTimeAsync(999);
  expect(held.settled).toBe(false);
  await vi.advanceTimersByTimeAsync(1);
  await held.waiting;

  read.resolve(preload("ready", 32));
  await vi.advanceTimersByTimeAsync(5_000);
  expect(held.current).toEqual(queued);
  expect(backend.getPreload).toHaveBeenCalledOnce();
});

it("retries only failed preload releases and shares concurrent attempts", async () => {
  const backend = fakeBackend();
  vi.mocked(backend.deletePreload).mockRejectedValueOnce(new Error("offline"));
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await held.waiting;
  await expect(held.release()).rejects.toThrow("offline");
  await Promise.all([held.release(), held.release()]);
  await held.release();
  expect(backend.deletePreload).toHaveBeenCalledTimes(2);
  expect(vi.mocked(backend.deletePreload).mock.calls[0]).toEqual(
    vi.mocked(backend.deletePreload).mock.calls[1],
  );
});

it("retries a detached release that fails after Android reconnects", async () => {
  const backend = fakeBackend();
  let fail!: (error: Error) => void;
  const deletion = new Promise<void>((_, reject) => (fail = reject));
  vi.mocked(backend.deletePreload).mockReturnValueOnce(deletion);
  const session = new AndroidPlaybackSession();
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await held.waiting;
  session.release(held);
  await vi.advanceTimersByTimeAsync(0);
  expect(backend.deletePreload).toHaveBeenCalledOnce();
  session.reattached();
  fail(new Error("detached"));
  await expect(session.settled()).resolves.toBe(true);
  expect(backend.deletePreload).toHaveBeenCalledTimes(2);
});

it("blocks Android handoff while release is uncertain and retires expired retries", async () => {
  const backend = fakeBackend();
  vi.mocked(backend.deletePreload).mockRejectedValue(new Error("offline"));
  const session = new AndroidPlaybackSession();
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await held.waiting;
  session.release(held);
  const blocked = vi.fn();
  await expect(session.settled(true, null, blocked)).resolves.toBe(false);
  expect(blocked).not.toHaveBeenCalled();
  expect(backend.deletePreload).toHaveBeenCalledTimes(2);
  await vi.advanceTimersByTimeAsync(PRELOAD_SECONDS * 1000);
  await expect(session.settled(true)).resolves.toBe(true);
  expect(backend.deletePreload).toHaveBeenCalledTimes(2);
});

it("releases a journaled handoff only after matching recovery and ignores obsolete replies", async () => {
  const session = new AndroidPlaybackSession();
  session.writer("first", async () => false, vi.fn())(10, 100, true);
  await expect(session.settled(true)).resolves.toBe(false);
  session.writer("second", async () => true, vi.fn());
  const replay = vi.fn(async () => false);
  await session.recover(replay);
  expect(replay).toHaveBeenCalledWith("first");
  await expect(session.settled(true)).resolves.toBe(false);
  await session.recover(async () => true);
  await expect(session.settled(true)).resolves.toBe(true);
  session.writer("first", async () => false, vi.fn())(10, 100, true);
  session.writer("first", async () => true, vi.fn());
  await expect(session.settled(true)).resolves.toBe(true);
});

it("keeps a suspended Android writer bound to its original file across navigation", async () => {
  const session = new AndroidPlaybackSession();
  const save = vi.fn(async () => false);
  const suspended = vi.fn();
  const write = session.writer("profile-a/file", save, suspended);
  write(10, 100, false);
  session.writer("profile-b/file", async () => true, vi.fn());
  await expect(session.settled()).resolves.toBe(false);
  expect(suspended).toHaveBeenCalledOnce();
  write(15, 100, false);
  write(20, 100, true);
  await session.settled();
  expect(save.mock.calls).toEqual([
    [10, 100, false],
    [20, 100, true],
  ]);
  const replay = vi.fn(async () => true);
  await session.recover(replay);
  expect(replay).toHaveBeenCalledExactlyOnceWith("profile-a/file");
  await expect(session.settled()).resolves.toBe(true);
});

it.each([true, false])(
  "retains stale rejection across overlapping replies (stale first=%s)",
  async (first) => {
    const session = new AndroidPlaybackSession();
    const save = vi
      .fn()
      .mockImplementationOnce(async () => {
        if (!first) await Promise.resolve();
        throw new CheckpointRejected();
      })
      .mockImplementationOnce(async () => {
        if (first) await Promise.resolve();
        throw new TypeError("unknown");
      });
    const write = session.writer("p/a", save, vi.fn());
    write(10, 100, false);
    write(25, 100, false);
    await expect(session.settled(true, "p/a")).resolves.toBe(false);
    write(100, 100, true);
    expect(save).toHaveBeenCalledTimes(2);
    const replay = vi.fn(async () => false);
    await session.recover(replay);
    expect(replay).not.toHaveBeenCalled();
    await expect(session.settled(true, "p/a")).resolves.toBe(true);
  },
);

it("cancels one handoff after rejection even if the original profile is deleted", async () => {
  const session = new AndroidPlaybackSession();
  session.writer(
    "deleted/a",
    async () => {
      throw new CheckpointRejected("stale");
    },
    vi.fn(),
  )(30, 100, true);
  await expect(session.settled(true, "other/b")).resolves.toBe(false);
  const replay = vi.fn(async () => false);
  await session.recover(replay);
  expect(replay).not.toHaveBeenCalled();
  await expect(session.settled(true, "other/b")).resolves.toBe(true);
});

it("keeps journal recovery scoped to the original file after a cancelled handoff", async () => {
  const session = new AndroidPlaybackSession();
  session.writer("p/a", async () => false, vi.fn())(30, 100, true);
  await expect(session.settled(true, "p/b")).resolves.toBe(false);
  await session.recover(async () => false);
  await expect(session.settled(true, "p/b")).resolves.toBe(true);
  await expect(session.settled(true, "p/a")).resolves.toBe(false);
});

it("bounds recovery after many failed files and checks displaced destinations natively", async () => {
  const session = new AndroidPlaybackSession();
  for (let i = 0; i < 200; i++) {
    session.writer("p/" + i, async () => false, vi.fn())(10, 100, true);
    await session.settled();
  }
  const verify = vi.fn(async () => false);
  expect(await session.settled(true, "p/0", undefined, verify)).toBe(false);
  const replay = vi.fn(async () => true);
  await session.recover(replay);
  expect(replay).toHaveBeenCalledExactlyOnceWith("p/199");
  expect(await session.settled(true, "p/0", undefined, verify)).toBe(false);
  expect(verify).toHaveBeenCalledExactlyOnceWith("p/0");
  verify.mockResolvedValue(true);
  expect(await session.settled(true, "p/0", undefined, verify)).toBe(true);
});

it("checks the journal after a lost reply before reopening the same file", async () => {
  const session = new AndroidPlaybackSession();
  session.writer(
    "p/a",
    async () => {
      throw new TypeError("timeout");
    },
    vi.fn(),
  )(30, 100, true);
  await expect(session.settled(true, "p/a")).resolves.toBe(false);
  await session.recover(async () => false);
  await expect(session.settled(true, "p/a")).resolves.toBe(false);
  await session.recover(async () => true);
  await expect(session.settled(true, "p/a")).resolves.toBe(true);
});

it.each([true, false])(
  "retains finals only after ambiguous failure (rejected=%s)",
  async (rejected) => {
    const session = new AndroidPlaybackSession();
    const save = vi
      .fn(async () => false)
      .mockRejectedValueOnce(rejected ? new CheckpointRejected() : new TypeError());
    const write = session.writer("p/a", save, vi.fn());
    write(20, 100, false);
    await expect(session.settled()).resolves.toBe(false);
    write(40, 100, false);
    write(100, 100, true);
    await session.settled();
    expect(save).toHaveBeenCalledTimes(rejected ? 1 : 2);
    if (!rejected) expect(save).toHaveBeenLastCalledWith(100, 100, true, true);
  },
);

it.each([
  [new TypeError("reply lost"), false],
  [new ApiError(503, undefined), false],
  [new ApiError(409, undefined), true],
] as const)("gates handoff after preload creation error %s", async (error, allowed) => {
  const backend = fakeBackend();
  vi.mocked(backend.createPreload).mockRejectedValue(error);
  const session = new AndroidPlaybackSession();
  const held = new PlaybackPreload(backend, "t", "f", undefined);
  await held.waiting;
  session.release(held);
  await expect(session.settled(true)).resolves.toBe(allowed);
  await vi.advanceTimersByTimeAsync(PRELOAD_SECONDS * 1000 - 1);
  await expect(session.settled(true)).resolves.toBe(allowed);
  await vi.advanceTimersByTimeAsync(1);
  await expect(session.settled(true)).resolves.toBe(true);
  expect(backend.deletePreload).not.toHaveBeenCalled();
});
