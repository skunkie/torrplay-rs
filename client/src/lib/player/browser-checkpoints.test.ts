// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { expect, it, vi } from "vitest";

import { fakeBackend, file, progress, torrent } from "../../testing";
import { ApiError } from "../api/http";
import { BrowserCheckpoints } from "./browser-checkpoints";

const snapshot = async () => ({
  revision: "first",
  temporary: false,
  progress: null,
  links: { self: "", progress: "" },
});
const sample = { position: 1, duration: 60 };

it("retries the identical checkpoint before a final save and advances from the receipt", async () => {
  const app = fakeBackend({ progressSnapshot: snapshot });
  const save = vi.mocked(app.setProgress);
  const receipt = { ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" };
  save.mockRejectedValueOnce(new TypeError()).mockResolvedValue(receipt);
  const writer = await new BrowserCheckpoints().open(app, "p", "t", "f", "hash", vi.fn());
  writer.save(sample, false);
  writer.save({ ...sample, position: 3 }, true);
  expect(save).toHaveBeenCalledTimes(1);
  await vi.waitFor(() => expect(save).toHaveBeenCalledTimes(3));
  expect(save.mock.calls[1]).toEqual(save.mock.calls[0]);
  expect(save.mock.calls[2]?.[3]).toMatchObject({ viewed: true, position_seconds: 3 });
  expect(save.mock.calls[2]?.[4]).toMatchObject({
    keepalive: true,
    checkpoint: { expected_revision: "next" },
  });
});

it("retires the writer and drops queued samples after a restore", async () => {
  const app = fakeBackend({ progressSnapshot: snapshot });
  const retire = vi.fn();
  const save = vi.mocked(app.setProgress).mockRejectedValue(
    new ApiError(409, {
      type: "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
      status: 409,
      title: "Stale",
    }),
  );
  const writer = await new BrowserCheckpoints().open(app, "p", "t", "f", "hash", retire);
  writer.save(sample, false);
  writer.save(sample, true);
  await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
  writer.save(sample, true);
  expect(save).toHaveBeenCalledOnce();
  expect(save.mock.calls[0]?.[4]?.checkpoint?.expected_revision).toBe("first");
});

it.each([409, 404, 401, 503])(
  "holds an ambiguous %i until the next authorized watch",
  async (status) => {
    const journal = new BrowserCheckpoints();
    const app = fakeBackend({
      progressSnapshot: async () => ({ ...(await snapshot()), temporary: true }),
    });
    const retire = vi.fn();
    const save = vi.mocked(app.setProgress).mockRejectedValue(
      new ApiError(status, {
        type: status === 409 ? "/lifecycle-conflict" : "/unavailable",
        status,
        title: "pending",
      }),
    );
    const writer = await journal.open(app, "p", "old", "f", "hash", retire);
    writer.save(sample, false);
    writer.save({ ...sample, position: 3 }, true);
    await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
    expect(save).toHaveBeenCalledTimes(status === 503 ? 2 : 1);
    const blocked = await journal.open(app, "p", "new", "f", "hash", vi.fn());
    expect(blocked.suspended).toBe(true);
    const count = save.mock.calls.length;
    blocked.save(sample, true);
    expect(save).toHaveBeenCalledTimes(count);
    save.mockResolvedValue({
      ...progress(file(torrent(1), "test.mp4"), "viewed"),
      revision: "next",
    });
    const recovered = await journal.open(app, "p", "new", "f", "hash", vi.fn());
    expect(recovered.suspended).toBe(false);
    expect(save.mock.calls.at(-2)).toEqual(["p", "new", ...(save.mock.calls[0]?.slice(2) ?? [])]);
  },
);

it("keeps an independent persisted file separate until an observed promotion", async () => {
  const journal = new BrowserCheckpoints();
  let temporary = true;
  const app = fakeBackend({
    getTorrent: async () => ({ unchanged: true }),
    progressSnapshot: async () => ({ ...(await snapshot()), temporary }),
  });
  const retire = vi.fn();
  const save = vi.mocked(app.setProgress).mockRejectedValue(new ApiError(404, undefined));
  (await journal.open(app, "p", "old", "f", "hash", retire)).save(sample, false);
  await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
  temporary = false;
  await journal.open(app, "p", "other", "f", "hash", vi.fn());
  expect(save).toHaveBeenCalledOnce();
  journal.promoted("promoted", "hash");
  await journal.open(app, "p", "promoted", "f", "hash", vi.fn());
  expect(save.mock.calls[1]?.[1]).toBe("promoted");
});

it("discards a checkpoint on confirmed permanent removal", async () => {
  const journal = new BrowserCheckpoints();
  const app = fakeBackend({
    progressSnapshot: snapshot,
    getTorrent: async () => {
      throw new ApiError(404, {
        type: "tag:skunkie.github.io,2026:torrplay/problems/not-found",
        status: 404,
        title: "Gone",
      });
    },
  });
  const retire = vi.fn();
  const save = vi.mocked(app.setProgress).mockRejectedValue(new ApiError(404, undefined));
  (await journal.open(app, "p", "t", "f", "hash", retire)).save(sample, false);
  await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
  expect((await journal.open(app, "p", "t", "f", "hash", vi.fn())).suspended).toBe(false);
  expect(save).toHaveBeenCalledOnce();
});

it("waits for an outgoing save and queued final sample before resuming", async () => {
  const journal = new BrowserCheckpoints();
  const app = fakeBackend({ progressSnapshot: vi.fn(snapshot) });
  const receipt = { ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" };
  let resolve: (value: typeof receipt) => void = vi.fn();
  const pending = new Promise<typeof receipt>((done) => {
    resolve = done;
  });
  const save = vi.mocked(app.setProgress).mockReturnValueOnce(pending).mockResolvedValue(receipt);
  const first = await journal.open(app, "p", "t", "f", "hash", vi.fn());
  first.save(sample, false);
  first.save({ ...sample, position: 3 }, true);
  const opening = journal.open(app, "p", "t", "f", "hash", vi.fn());
  await vi.waitFor(() => expect(app.progressSnapshot).toHaveBeenCalledTimes(2));
  resolve(receipt);
  expect((await opening).suspended).toBe(false);
  expect(save).toHaveBeenCalledTimes(2);
  expect(app.progressSnapshot).toHaveBeenCalledTimes(3);
});

it("refreshes a snapshot that arrived after an outgoing receipt", async () => {
  const journal = new BrowserCheckpoints();
  const receipt = { ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" };
  let respond: () => void = vi.fn();
  const delayed = new Promise<Awaited<ReturnType<typeof snapshot>>>((resolve) => {
    respond = () => resolve(snapshot());
  });
  const reads = vi
    .fn()
    .mockImplementationOnce(snapshot)
    .mockReturnValueOnce(delayed)
    .mockResolvedValue({ ...(await snapshot()), progress: receipt, revision: "next" });
  const app = fakeBackend({ progressSnapshot: reads });
  vi.mocked(app.setProgress).mockResolvedValue(receipt);
  const first = await journal.open(app, "p", "t", "f", "hash", vi.fn());
  first.save(sample, true);
  const opening = journal.open(app, "p", "t", "f", "hash", vi.fn());
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  respond();
  expect((await opening).progress).toEqual(receipt);
  expect(reads).toHaveBeenCalledTimes(3);
});

it("recovers completion before a later backward seek after missing acknowledgments", async () => {
  const journal = new BrowserCheckpoints();
  const app = fakeBackend({ progressSnapshot: snapshot });
  const retire = vi.fn();
  const save = vi.mocked(app.setProgress).mockRejectedValue(new TypeError());
  const first = await journal.open(app, "p", "t", "f", "hash", retire);
  first.save(sample, false);
  first.save({ ...sample, position: 60 }, false);
  first.save({ ...sample, position: 5 }, true);
  await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
  const receipt = progress(file(torrent(1), "test.mp4"), "viewed");
  save
    .mockResolvedValueOnce({ ...receipt, viewed: false, revision: "middle" })
    .mockResolvedValue({ ...receipt, revision: "end" });
  expect((await journal.open(app, "p", "t", "f", "hash", vi.fn())).suspended).toBe(false);
  expect(save.mock.calls.map((call) => call[3].position_seconds)).toEqual([1, 1, 1, 60, 5]);
  expect(save.mock.calls.at(-1)?.[3].viewed).toBe(true);
  expect(save.mock.calls.at(-1)?.[4]?.checkpoint?.expected_revision).toBe("end");
});

it("does not invalidate the next episode's snapshot when the previous episode finishes", async () => {
  const journal = new BrowserCheckpoints();
  const receipt = { ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" };
  let respond: () => void = vi.fn();
  const delayed = new Promise<Awaited<ReturnType<typeof snapshot>>>((resolve) => {
    respond = () => resolve(snapshot());
  });
  const reads = vi.fn(snapshot).mockImplementationOnce(snapshot).mockReturnValueOnce(delayed);
  const app = fakeBackend({ progressSnapshot: reads });
  const save = vi.mocked(app.setProgress).mockResolvedValue(receipt);
  const first = await journal.open(app, "p", "t", "first", "hash", vi.fn());
  const opening = journal.open(app, "p", "t", "second", "hash", vi.fn());
  first.save(sample, false);
  first.save({ ...sample, position: 60 }, true);
  await vi.waitFor(() => expect(save).toHaveBeenCalledTimes(2));
  respond();
  const second = await opening;
  expect(second.suspended).toBe(false);
  expect(reads).toHaveBeenCalledTimes(2);
  second.save(sample, true);
  expect(save.mock.calls.at(-1)?.[2]).toBe("second");
});

it("settles a save and a same-turn snapshot before reopening", async () => {
  const journal = new BrowserCheckpoints();
  const receipt = { ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" };
  const reads = vi
    .fn()
    .mockImplementationOnce(snapshot)
    .mockImplementationOnce(snapshot)
    .mockResolvedValue({ ...(await snapshot()), progress: receipt, revision: "next" });
  const app = fakeBackend({ progressSnapshot: reads });
  vi.mocked(app.setProgress).mockResolvedValue(receipt);
  const first = await journal.open(app, "p", "t", "f", "hash", vi.fn());
  first.save(sample, true);
  const next = await journal.open(app, "p", "t", "f", "hash", vi.fn());
  expect(next.progress).toEqual(receipt);
  expect(next.suspended).toBe(false);
});

it("checks permanent removal when a live temporary writer was promoted before saving", async () => {
  const journal = new BrowserCheckpoints();
  const removed = new ApiError(404, {
    type: "tag:skunkie.github.io,2026:torrplay/problems/not-found",
    status: 404,
    title: "Gone",
  });
  const app = fakeBackend({
    progressSnapshot: async () => ({ ...(await snapshot()), temporary: true }),
    getTorrent: vi.fn().mockRejectedValue(removed),
  });
  const save = vi.mocked(app.setProgress).mockRejectedValue(removed);
  const retire = vi.fn();
  const writer = await journal.open(app, "p", "old", "f", "hash", retire);
  journal.promoted("old", "hash");
  writer.save(sample, false);
  await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
  expect(app.getTorrent).toHaveBeenCalledOnce();
  const next = await journal.open(app, "p", "new", "f", "hash", vi.fn());
  expect(next.suspended).toBe(false);
  expect(save).toHaveBeenCalledOnce();
});

it("preserves exact 90% completion before a backward seek during an outstanding save", async () => {
  const app = fakeBackend({ progressSnapshot: snapshot });
  const receipt = { ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" };
  const save = vi.mocked(app.setProgress).mockResolvedValue(receipt);
  const writer = await new BrowserCheckpoints().open(app, "p", "t", "f", "hash", vi.fn());
  writer.save(sample, false);
  writer.save({ position: 54.099, duration: 60.11 }, false);
  writer.save({ position: 5, duration: 60.11 }, true);
  await vi.waitFor(() => expect(save.mock.calls.at(-1)?.[3].position_seconds).toBe(5));
  expect(save.mock.calls.map((call) => call[3].position_seconds)).toEqual([1, 54.099, 5]);
});

it("observes a promotion on another profile and rebinds pending and live temporary files", async () => {
  const journal = new BrowserCheckpoints();
  let temporary = true;
  const app = fakeBackend({
    progressSnapshot: async () => ({ ...(await snapshot()), temporary }),
  });
  const save = vi.mocked(app.setProgress).mockRejectedValue(new TypeError());
  const retire = vi.fn();
  const live = await journal.open(app, "a", "old", "one", "hash", vi.fn());
  (await journal.open(app, "b", "old", "two", "hash", retire)).save(sample, false);
  await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
  const proof = await journal.open(app, "c", "current", "three", "hash", vi.fn());
  temporary = false;
  await journal.open(app, "d", "current", "four", "hash", vi.fn());
  proof.close();
  save.mockResolvedValue({ ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" });
  await journal.open(app, "b", "current", "two", "hash", vi.fn());
  expect(save.mock.calls.at(-1)).toEqual([
    "b",
    "current",
    "two",
    ...(save.mock.calls[0]?.slice(3) ?? []),
  ]);
  live.save(sample, true);
  expect(save.mock.calls.at(-1)?.slice(0, 3)).toEqual(["a", "current", "one"]);
});

it.each(["profile", "torrent", "uncertain"])(
  "checks permanent removal at journal capacity (%s)",
  async (kind) => {
    const journal = new BrowserCheckpoints();
    const missing = new ApiError(404, {
      type: "tag:skunkie.github.io,2026:torrplay/problems/not-found",
      status: 404,
      title: "Gone",
    });
    const app = fakeBackend({
      progressSnapshot: async (_, id) => ({ ...(await snapshot()), temporary: id === "temporary" }),
      getProfile: vi.fn().mockRejectedValue(kind === "profile" ? missing : new TypeError()),
      getTorrent: vi
        .fn()
        .mockRejectedValue(kind === "torrent" ? missing : new ApiError(404, undefined)),
    });
    const retire = vi.fn();
    const save = vi.mocked(app.setProgress).mockRejectedValue(new TypeError());
    for (let i = 0; i < 64; i++) {
      const id = i === 63 ? "persisted" : "temporary";
      (await journal.open(app, "p", id, String(i), "hash", retire)).save(sample, false);
    }
    await vi.waitFor(() => expect(retire).toHaveBeenCalledTimes(64));
    const stopped = vi.fn();
    save
      .mockClear()
      .mockResolvedValue({ ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" });
    (await journal.open(app, "other", "next", "f", "another", stopped)).save(sample, true);
    expect(app.getProfile).toHaveBeenCalledTimes(1);
    expect(vi.mocked(app.getTorrent).mock.calls.every(([id]) => id === "persisted")).toBe(true);
    expect(save).toHaveBeenCalledTimes(kind === "uncertain" ? 0 : 1);
    expect(stopped).toHaveBeenCalledTimes(kind === "uncertain" ? 1 : 0);
  },
);

it.each([false, true])(
  "distinguishes an EOF reset from a replay seeking to zero (replay %s)",
  async (replay) => {
    const journal = new BrowserCheckpoints();
    const app = fakeBackend({ progressSnapshot: snapshot });
    const retire = vi.fn();
    const save = vi.mocked(app.setProgress).mockRejectedValue(new TypeError());
    const writer = await journal.open(app, "p", "t", "f", "hash", retire);
    writer.save(sample, false);
    writer.save({ ...sample, position: 60 }, true);
    if (replay) writer.save({ ...sample, position: 30 }, false, true);
    writer.save({ ...sample, position: 0 }, true, replay);
    await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
    const receipt = progress(file(torrent(1), "test.mp4"), "viewed");
    save.mockResolvedValue({ ...receipt, revision: "end" });
    await journal.open(app, "p", "t", "f", "hash", vi.fn());
    expect(save.mock.calls.slice(3).map((call) => call[3].position_seconds)).toEqual(
      replay ? [60, 0] : [60],
    );
  },
);

it.each([
  [404, "https://proxy.example/not-found"],
  [409, "https://proxy.example/stale-progress-save"],
  [503, "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save"],
] as const)("retains an uncertain checkpoint after %i %s", async (status, type) => {
  const journal = new BrowserCheckpoints();
  const failure = new ApiError(status, { type, status, title: "Unavailable" });
  const app = fakeBackend({
    progressSnapshot: snapshot,
    getProfile: vi.fn().mockRejectedValue(failure),
    getTorrent: vi.fn().mockRejectedValue(failure),
  });
  const retire = vi.fn();
  const save = vi.mocked(app.setProgress).mockRejectedValue(failure);
  const writer = await journal.open(app, "p", "t", "f", "hash", retire);
  writer.save(sample, false);
  writer.save({ ...sample, position: 60 }, true);
  await vi.waitFor(() => expect(retire).toHaveBeenCalledOnce());
  const first = save.mock.calls[0];
  save
    .mockClear()
    .mockResolvedValue({ ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" });
  await journal.open(app, "p", "t", "f", "hash", vi.fn());
  expect(save.mock.calls[0]).toEqual(first);
  expect(save.mock.calls[1]?.[3].position_seconds).toBe(60);
});

it.each([false, true])(
  "handles a final zero while the first EOF write is outstanding (replay %s)",
  async (replay) => {
    const journal = new BrowserCheckpoints();
    const app = fakeBackend({ progressSnapshot: snapshot });
    const save = vi
      .mocked(app.setProgress)
      .mockResolvedValue({ ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" });
    const writer = await journal.open(app, "p", "t", "f", "hash", vi.fn());
    writer.save({ ...sample, position: 60 }, false);
    writer.save({ ...sample, position: 0 }, true, replay);
    await journal.open(app, "p", "t", "f", "hash", vi.fn());
    expect(save.mock.calls.map((call) => call[3].position_seconds)).toEqual(
      replay ? [60, 0] : [60],
    );
  },
);

it.each([false, true])(
  "keeps EOF after a queued 90% checkpoint and a final zero (replay %s)",
  async (replay) => {
    const journal = new BrowserCheckpoints();
    const app = fakeBackend({ progressSnapshot: snapshot });
    const save = vi
      .mocked(app.setProgress)
      .mockResolvedValue({ ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "next" });
    const writer = await journal.open(app, "p", "t", "f", "hash", vi.fn());
    writer.save(sample, false);
    writer.save({ ...sample, position: 54 }, false);
    writer.save({ ...sample, position: 60 }, false);
    writer.save({ ...sample, position: 0 }, true, replay);
    await journal.open(app, "p", "t", "f", "hash", vi.fn());
    expect(save.mock.calls.map((call) => call[3].position_seconds)).toEqual(
      replay ? [1, 60, 0] : [1, 60],
    );
  },
);

it("resumes read-only at a confirmed prefix when the queued final PUT fails", async () => {
  const journal = new BrowserCheckpoints();
  const receipt = { ...progress(file(torrent(1), "test.mp4"), 0.4), revision: "next" };
  let committed = false;
  const app = fakeBackend({
    progressSnapshot: vi.fn(async () => {
      if (committed) throw new TypeError("Snapshot unavailable");
      return snapshot();
    }),
  });
  let finish: () => void = vi.fn();
  const pending = new Promise<typeof receipt>((resolve) => {
    finish = () => {
      committed = true;
      resolve(receipt);
    };
  });
  vi.mocked(app.setProgress).mockReturnValueOnce(pending).mockRejectedValue(new TypeError());
  const first = await journal.open(app, "p", "t", "f", "hash", vi.fn());
  first.save(sample, false);
  first.save({ ...sample, position: 3 }, true);
  const opening = journal.open(app, "p", "t", "f", "hash", vi.fn());
  await vi.waitFor(() => expect(app.progressSnapshot).toHaveBeenCalledTimes(2));
  finish();
  expect(await opening).toMatchObject({ suspended: true, progress: receipt });
});

it.each([false, true])("remembers EOF after its receipt until replay (%s)", async (replay) => {
  const journal = new BrowserCheckpoints();
  const app = fakeBackend({ progressSnapshot: snapshot });
  const save = vi
    .mocked(app.setProgress)
    .mockResolvedValue({ ...progress(file(torrent(1), "test.mp4"), "viewed"), revision: "end" });
  const writer = await journal.open(app, "p", "t", "f", "hash", vi.fn());
  writer.save({ ...sample, position: 60 }, false);
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  writer.save({ ...sample, position: 0 }, true, replay);
  expect(save).toHaveBeenCalledTimes(replay ? 2 : 1);
});
