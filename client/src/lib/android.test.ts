// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { afterEach, expect, it, vi } from "vitest";

import { connect, origin } from "./android-test-bridge";

afterEach(() => {
  vi.unstubAllGlobals();
  vi.resetModules();
});

it("rejects only the current bridge credential and leaves HTTP responses to middleware", async () => {
  vi.resetModules();
  const { adapter, reply } = await connect();
  let token = "first";
  const reject = vi.fn();
  const stop = adapter.onAndroidUnauthorized(() => token, reject);
  const previous = adapter.androidBackup(false, token);
  token = "next";
  reply({ id: 1, status: 401 });
  await previous;
  const http = adapter.androidFetch(origin + "/api/v1/settings", {
    headers: { authorization: "Bearer next" },
  });
  reply({ id: 2, status: 401 });
  await http;
  expect(reject).not.toHaveBeenCalled();
  const current = adapter.androidBackup(true, token);
  reply({ id: 3, status: 401 });
  await current;
  expect(reject).toHaveBeenCalledOnce();
  stop();
});

it("ends only the departing Android credential's playback on authorization loss, even before binding", async () => {
  vi.resetModules();
  const { messages, reply } = await connect(origin, false);
  const { signIn, rejectCredential } = await import("./session.svelte");
  signIn({ secret: "old", id: "first" });
  rejectCredential();
  expect(messages()).toEqual([{ action: "signOut", headers: { authorization: "Bearer old" } }]);
  reply({ id: 1, status: 204 });
});

it("sends the authenticated token revocation before clearing Android playback", async () => {
  const { messages, reply } = await connect();
  const { signIn, beginSignOut } = await import("./session.svelte");
  signIn({ secret: "current", id: "token_one" });
  const finished = beginSignOut()();
  await vi.waitFor(() =>
    expect(messages()[0]).toMatchObject({
      method: "DELETE",
      path: "/api/v1/access-tokens/token_one",
      headers: { authorization: "Bearer current", "x-torrplay-sign-out": "1" },
    }),
  );
  reply({ id: 1, status: 204 });
  expect(await finished).toBe(true);
  expect(messages()[1]).toMatchObject({ action: "signOut" });
  reply({ id: 2, status: 204 });
});

it("uses the listener only at the bundled origin", async () => {
  const { adapter, messages } = await connect("https://other.invalid");
  expect(adapter.android).toBe(false);
  await expect(adapter.androidMedia("/content", undefined, "video")).rejects.toThrow();
  expect(messages()).toEqual([]);
});

it("does not forward requests to another origin or accept a late response", async () => {
  const { adapter, messages, reply } = await connect();
  await expect(adapter.androidFetch("https://other.invalid/api/v1")).rejects.toThrow();
  const controller = new AbortController();
  const pending = adapter.androidFetch(origin + "/api/v1/profiles", { signal: controller.signal });
  controller.abort();
  await expect(pending).rejects.toThrow();
  reply({ id: 1, status: 200 });
  const request = adapter.androidFetch(origin + "/api/v1/profiles");
  expect(messages()).toHaveLength(2);
  reply({ id: 2, status: 200, body: btoa("[]"), headers: { etag: '"v1"' } });
  const response = await request;
  expect(response.headers.get("etag")).toBe('"v1"');
  expect(await response.json()).toEqual([]);
});

it.each(["timeout", "switch"])("revokes pending subtitle selection on %s", async (reason) => {
  const { adapter, messages } = await connect();
  vi.useFakeTimers();
  try {
    const controller = new AbortController();
    const pending = adapter.readAndroidSubtitle("/track", undefined, "watch", controller.signal);
    const rejection = expect(pending).rejects.toThrow();
    const selection = messages()[0]?.selection;
    expect(selection).toBeTruthy();
    if (reason === "switch") controller.abort();
    else await vi.advanceTimersByTimeAsync(40000);
    await rejection;
    expect(messages()[1]).toMatchObject({ action: "cancelSubtitle", owner: "watch", selection });
  } finally {
    vi.useRealTimers();
  }
});

it("ties progress to its native writer and reports a rejected checkpoint", async () => {
  const { adapter, messages, reply } = await connect();
  const reading = adapter.androidWatch("p", "t", "f", "test");
  const path = "/api/v1/profiles/p/torrents/t/progress/f";
  expect(messages()[0]).toMatchObject({ action: "snapshot", path });
  reply({ id: 1, status: 200, body: btoa('{"progress":null}'), writer: "first" });
  const watch = await reading;
  expect(watch.progress).toBeUndefined();
  const saved = watch.save?.(10, 100);
  expect(messages()[1]).toMatchObject({
    action: "checkpoint",
    path,
    position: 10,
    duration: 100,
    writer: "first",
  });
  reply({ id: 2, status: 409 });
  await expect(saved).rejects.toBeInstanceOf(adapter.CheckpointRejected);
});

it("keeps playback read-only when recovery has not confirmed the previous write", async () => {
  const { adapter, reply } = await connect();
  const pending = adapter.androidWatch("p", "t", "f", undefined);
  reply({ id: 1, status: 200, body: btoa('{"progress":{"position_seconds":17}}') });
  const watch = await pending;
  expect(watch.progress?.position_seconds).toBe(17);
  expect(watch.save).toBeUndefined();
});

it("binds mutations and cancellation to the original backend", async () => {
  const { adapter, messages, reply } = await connect();
  const controller = new AbortController();
  const launch = adapter.launchAndroidPlayer("/file", "key", controller.signal);
  const request = messages()[0];
  expect(request).toMatchObject({
    generation: "backend-a",
    action: "external",
    path: "/file",
    headers: { authorization: "Bearer key" },
  });
  controller.abort();
  await expect(launch).resolves.toBeUndefined();
  expect(messages()[1]).toEqual({
    generation: "backend-a",
    action: "cancelExternal",
    request: request?.request,
  });
  reply({ id: 1, status: 204 });
});

it("preserves the reason Android refused a backup", async () => {
  const { adapter, reply } = await connect();
  const transfer = adapter.androidBackup(false, undefined);
  reply({ id: 1, status: 409, conflict: "foreground" });
  await expect(transfer).resolves.toMatchObject({ status: 409, conflict: "foreground" });
});

it("asks the service to stream a backup without sending archive bytes", async () => {
  const { adapter, messages, reply } = await connect();
  const pending = adapter.androidBackup(true, "credential");
  expect(messages()[0]).toEqual({
    action: "backup",
    id: 3,
    generation: "backend-a",
    restore: true,
    headers: { authorization: "Bearer credential" },
  });
  reply({ id: 1, status: 413, capacity: "inspection32" });
  await expect(pending).resolves.toEqual({ status: 413, capacity: "inspection32" });
  expect(messages()).toHaveLength(1);
});

it("gives the password write a fresh deadline after a slow Android confirmation", async () => {
  vi.resetModules();
  const { messages, reply } = await connect();
  const { createHttp } = await import("./api/http");
  const { httpBackend } = await import("./backend");
  const backend = httpBackend(createHttp({ token: () => undefined, unauthorized: () => {} }));
  vi.useFakeTimers();
  const timeout = vi.spyOn(AbortSignal, "timeout").mockImplementation((delay) => {
    const controller = new AbortController();
    setTimeout(() => controller.abort(), delay);
    return controller.signal;
  });
  try {
    const pending = backend.setPassword({ password: "new phrase", revoke_access_tokens: true });
    const outcome = pending.then(
      () => "saved",
      () => "failed",
    );
    // Library admission can take 15 seconds before the native dialog appears.
    await vi.advanceTimersByTimeAsync(15_000 + 34_000);
    expect(messages()[0]).toMatchObject({ action: "confirmPassword" });
    reply({ id: 1, status: 200, session: "approved" });
    await vi.advanceTimersByTimeAsync(11_999);
    expect(messages()[1]).toMatchObject({ method: "PUT", confirmation: "approved" });
    reply({
      id: 2,
      status: 200,
      body: btoa("{}"),
      headers: { "content-type": "application/json" },
    });
    expect(await outcome).toBe("saved");
    const stalled = backend.setPassword({ password: "another phrase", revoke_access_tokens: true });
    const failure = expect(stalled).rejects.toThrow();
    await vi.advanceTimersByTimeAsync(0);
    reply({ id: 3, status: 200, session: "approved" });
    await vi.advanceTimersByTimeAsync(12_000);
    expect(messages()[3]).toMatchObject({ method: "PUT" });
    await failure;
  } finally {
    timeout.mockRestore();
    vi.useRealTimers();
  }
});

it("does not send a password when the caller cancels during native confirmation", async () => {
  vi.resetModules();
  const { messages, reply } = await connect();
  const { createHttp } = await import("./api/http");
  const { httpBackend } = await import("./backend");
  const backend = httpBackend(createHttp({ token: () => undefined, unauthorized: () => {} }));
  const controller = new AbortController();
  const pending = backend.setPassword(
    { password: "secret", revoke_access_tokens: true },
    controller.signal,
  );
  await vi.waitFor(() => expect(messages()[0]).toMatchObject({ action: "confirmPassword" }));
  expect(messages()[0]).not.toHaveProperty("body");
  controller.abort();
  await expect(pending).rejects.toThrow();
  reply({ id: 1, status: 200, session: "late" });
  expect(messages()).toHaveLength(1);
});

it("keeps the backup pending while the native provider reports bytes", async () => {
  const { adapter, reply } = await connect();
  const progress = vi.fn();
  const pending = adapter.androidBackup(false, undefined, progress);
  reply({ id: 1, status: 102, transferred: 65536 });
  expect(progress).toHaveBeenCalledWith(65536);
  reply({ id: 1, status: 200 });
  await expect(pending).resolves.toEqual({ status: 200, capacity: undefined });
});

it("can inspect and disable foreground mode before binding a replacement backend", async () => {
  const { adapter, messages, reply } = await connect(origin, false);
  const status = adapter.androidForeground("status");
  expect(messages()[0]).toMatchObject({ action: "foreground", command: "status" });
  reply({ id: 1, status: 200, session: "first" });
  const stop = adapter.androidForeground("stop", (await status).owner);
  expect(messages()[1]).toMatchObject({ command: "stop", session: "first" });
  reply({ id: 2, status: 200 });
  expect((await stop).owner).toBeUndefined();
});

it("allows a second prompt after late foreground approval", async () => {
  const { adapter, reply } = await connect();
  vi.useFakeTimers();
  try {
    const start = adapter.androidForeground("start");
    const active = expect(start).resolves.toMatchObject({ active: true });
    // Library admission, opt-in, then notification permission and promotion.
    await vi.advanceTimersByTimeAsync(15_000 + 34_000 + 34_000);
    reply({ id: 1, status: 200, session: "first", active: true });
    await active;
  } finally {
    vi.useRealTimers();
  }
});

it("authorizes foreground mode and scopes Stop to the observed session", async () => {
  const { adapter, messages, reply } = await connect();
  const started = adapter.androidForeground("start", undefined, "secret");
  expect(messages()[0]).toMatchObject({
    action: "foreground",
    command: "start",
    headers: { authorization: "Bearer secret" },
  });
  reply({ id: 1, status: 200, session: "first" });
  const stopped = adapter.androidForeground("stop", (await started).owner);
  expect(messages()[1]).toMatchObject({ command: "stop", session: "first", headers: {} });
  reply({ id: 2, status: 200, session: "replacement" });
  await expect(stopped).resolves.toEqual({ status: 200, owner: "replacement" });
});

it("binds LAN setup to the visible generation and lets the owner stop it without credentials", async () => {
  const { adapter, messages, reply } = await connect();
  const lan = { network: "approved", hosts: "tv.example", port: 8642 };
  const start = adapter.androidForeground("start", "one", "secret", lan);
  expect(messages()[0]).toMatchObject({
    action: "foreground",
    command: "start",
    generation: "backend-a",
    session: "one",
    headers: { authorization: "Bearer secret" },
    lan,
  });
  reply({ id: 1, status: 200, session: "one" });
  const stop = adapter.androidForeground("lanStop", (await start).owner);
  expect(messages()[1]).toMatchObject({ command: "lanStop", session: "one", headers: {} });
  expect(messages()[1]).not.toHaveProperty("lan");
  reply({ id: 2, status: 200, session: "one", active: true });
  await expect(stop).resolves.toMatchObject({ owner: "one", active: true });
});

it("asks the service to restore only a saved preference after authorization", async () => {
  const { adapter, messages, reply } = await connect();
  const pending = adapter.androidForeground("resume", undefined, "credential");
  expect(messages()[0]).toMatchObject({
    action: "foreground",
    command: "resume",
    generation: "backend-a",
    headers: { authorization: "Bearer credential" },
  });
  reply({ id: 1, status: 200, active: false });
  await expect(pending).resolves.toMatchObject({ status: 200, active: false, owner: undefined });
});

it("waits for the replacement backend before loading Security after password removal", async () => {
  const { adapter, messages, reply } = await connect();
  let password: Promise<Response> | undefined;
  const close = adapter.onAndroidPasswordRemoved(() => {
    password = adapter.androidFetch(origin + "/api/v1/password");
  });
  try {
    document.dispatchEvent(new Event("torrplay-password-removed"));
    await vi.waitFor(() => expect(messages()).toEqual([{ id: 3, action: "bind" }]));
    reply({ id: 1, status: 200, generation: "backend-b" });
    await vi.waitFor(() =>
      expect(messages()[1]).toMatchObject({ generation: "backend-b", path: "/api/v1/password" }),
    );
    reply({ id: 2, status: 404 });
    await expect(password).resolves.toMatchObject({ status: 404 });
  } finally {
    close();
  }
});

it("requests foreground service recovery only on a visible launch or return", async () => {
  const { adapter, messages, reply } = await connect();
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
  const close = adapter.resumeAndroidForeground("token");
  try {
    expect(messages()).toHaveLength(0);
    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(messages()[0]).toMatchObject({ action: "recoverProgress" });
    expect(messages()[1]).toMatchObject({ action: "foreground", command: "resume" });
    reply({ id: 1, status: 204 });
    reply({ id: 2, status: 200 });
  } finally {
    close();
    hidden.mockRestore();
  }
  document.dispatchEvent(new Event("visibilitychange"));
  expect(messages()).toHaveLength(2);
});

it("retries foreground authorization when native attachment follows visibility", async () => {
  const { adapter, messages, reply } = await connect();
  const close = adapter.resumeAndroidForeground("token");
  reply({ id: 1, status: 503 });
  reply({ id: 2, status: 503 });
  document.dispatchEvent(new Event("torrplay-android-ready"));
  expect(messages()[2]).toMatchObject({ action: "recoverProgress" });
  expect(messages()[3]).toMatchObject({
    command: "resume",
    headers: { authorization: "Bearer token" },
  });
  reply({ id: 3, status: 204 });
  reply({ id: 4, status: 200 });
  close();
  document.dispatchEvent(new Event("torrplay-android-ready"));
  expect(messages()).toHaveLength(4);
});

it("accepts a locally journaled final sample without suspending the writer", async () => {
  const { adapter, messages, reply } = await connect();
  const read = adapter.androidWatch("p", "t", "f", "token");
  reply({ id: 1, status: 200, body: btoa('{"progress":null}'), writer: "w" });
  const watch = await read;
  const saved = watch.save?.(50, 100, true);
  expect(messages()[1]).toMatchObject({ writer: "w", final: true, generation: "backend-a" });
  reply({ id: 2, status: 202 });
  await expect(saved).resolves.toBe(false);
});

it("keeps native torrent bytes outside the preview and create bridge messages", async () => {
  const { adapter, messages, reply } = await connect();
  const { httpBackend } = await import("./backend");
  const { createHttp } = await import("./api/http");
  const api = httpBackend(createHttp({ token: () => undefined, unauthorized: () => {} }));
  const file = adapter.androidImport("one-use");
  const preview = api.previewTorrent(file);
  await vi.waitFor(() => expect(messages()).toHaveLength(1));
  expect(messages()[0]).toMatchObject({
    path: "/api/v1/torrent-previews",
    headers: { "x-torrplay-import": "one-use" },
  });
  expect(messages()[0]).not.toHaveProperty("body");
  reply({ id: 1, status: 200, body: btoa("{}") });
  await preview;
  const create = api.createTorrent({ file }, { retention: "persisted", storageMode: "disk" });
  await vi.waitFor(() => expect(messages()).toHaveLength(2));
  expect(messages()[1]).toMatchObject({
    path: "/api/v1/torrents",
    headers: {
      "x-torrplay-import": "one-use",
      "x-torrplay-storage": "disk",
      "x-torrplay-retention": "persisted",
    },
  });
  expect(messages()[1]).not.toHaveProperty("body");
  reply({ id: 2, status: 201, body: btoa("{}") });
  await create;
  adapter.discardImport(file);
  expect(messages()[2]).toMatchObject({ action: "discardImport", handle: "one-use" });
  reply({ id: 3, status: 204 });
});

it("opens the native document picker without expecting torrent bytes in the reply", async () => {
  const { adapter, messages, reply } = await connect();
  const pick = adapter.pickAndroidTorrent();
  expect(messages()[0]).toMatchObject({ action: "pickTorrent", generation: "backend-a" });
  reply({ id: 1, status: 204 });
  await expect(pick).resolves.toBeNull();
});

it("reports whether Settings is reachable without adding a second poll", async () => {
  const { adapter, messages, reply } = await connect();
  const stop = adapter.pollInbox(() => true);
  try {
    expect(messages()[0]).toMatchObject({ action: "inbox", settings: true });
    reply({ id: 1, status: 200 });
  } finally {
    stop();
  }
});

it("refuses unstaged Android files before the HTTP adapter can serialize them", async () => {
  const { adapter, messages } = await connect();
  expect(() => adapter.importHeaders(new File([], "large.torrent"))).toThrow();
  expect(messages()).toHaveLength(0);
});

it.each([204, 409, 503])(
  "checks whether an import survived a failed create (%s)",
  async (status) => {
    const { adapter, messages, reply } = await connect();
    const available = adapter.importAvailable(adapter.androidImport("private"));
    expect(messages()[0]).toMatchObject({ action: "importAvailable", handle: "private" });
    reply({ id: 1, status });
    await expect(available).resolves.toBe(status === 503 ? undefined : status === 204);
  },
);

it("waits for native cancellation before reporting a restore timeout", async () => {
  const { adapter, reply } = await connect();
  vi.useFakeTimers();
  try {
    const done = vi.fn();
    const pending = adapter.androidBackup(true, undefined).then(done, done);
    await vi.advanceTimersByTimeAsync(15 * 60_000);
    expect(done).not.toHaveBeenCalled();
    reply({ id: 1, status: 499 });
    await pending;
    expect(done).toHaveBeenCalledWith({ status: 499, capacity: undefined });
  } finally {
    vi.useRealTimers();
  }
});

it("retries only the observed promotion after a journal failure and reload", async () => {
  const first = await connect();
  const keep = first.adapter.androidPromoted("saved", "observed");
  first.reply({ id: 1, status: 503 });
  await expect(keep).resolves.toBeUndefined();
  expect(first.adapter.androidPromotionFailed()).toBe(true);
  vi.resetModules();
  const { adapter, messages, reply } = await connect();
  const recovery = adapter.recoverAndroidProgress("token");
  expect(messages()[0]).toMatchObject({ action: "promoted", torrent: "saved", hash: "observed" });
  reply({ id: 1, status: 204 });
  await vi.waitFor(() => expect(messages()[1]).toMatchObject({ action: "recoverProgress" }));
  reply({ id: 2, status: 204 });
  await expect(recovery).resolves.toBe(true);
  expect(adapter.androidPromotionFailed()).toBe(false);
  expect(localStorage.getItem("torrplay.android.promotions")).toBeNull();
});

it("still recovers on return if promotion succeeded while hidden", async () => {
  vi.resetModules();
  const { adapter, messages, reply } = await connect();
  const keep = adapter.androidPromoted("saved", "observed");
  reply({ id: 1, status: 503 });
  await keep;
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  const close = adapter.resumeAndroidForeground("token");
  try {
    expect(messages()[1]).toMatchObject({ action: "promoted" });
    expect(messages()[2]).toMatchObject({ command: "resume" });
    hidden.mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    reply({ id: 2, status: 204 });
    reply({ id: 3, status: 200 });
    await vi.waitFor(() => expect(adapter.androidPromotionFailed()).toBe(false));
    expect(messages()).toHaveLength(3);
    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(messages().slice(3)).toMatchObject([
      { action: "recoverProgress" },
      { command: "resume" },
    ]);
    reply({ id: 4, status: 204 });
    reply({ id: 5, status: 200 });
  } finally {
    close();
    hidden.mockRestore();
  }
});

it("preserves the replay signal on the final Android checkpoint", async () => {
  vi.resetModules();
  const { adapter, messages, reply } = await connect();
  const read = adapter.androidWatch("p", "t", "f", undefined);
  reply({ id: 1, status: 200, body: btoa("{}"), writer: "w" });
  const watch = await read;
  const final = watch.save?.(0, 100, true, false, true);
  expect(messages()[1]).toMatchObject({
    action: "checkpoint",
    position: 0,
    final: true,
    replay: true,
  });
  reply({ id: 2, status: 204 });
  await expect(final).resolves.toBe(true);
});

it("requests a journal-only final after an ambiguous checkpoint failure", async () => {
  const { adapter, messages, reply } = await connect();
  const read = adapter.androidWatch("p", "t", "f", undefined);
  reply({ id: 1, status: 200, body: btoa("{}"), writer: "w" });
  const watch = await read;
  const final = watch.save?.(100, 100, true, true);
  expect(messages()[1]).toMatchObject({
    action: "checkpoint",
    writer: "w",
    final: true,
    journalOnly: true,
  });
  reply({ id: 2, status: 202 });
  await expect(final).resolves.toBe(false);
});

it("guards later writers against a delayed same-hash promotion", async () => {
  const { adapter, messages, reply } = await connect();
  const keep = adapter.androidPromoted("previous", "hash");
  reply({ id: 1, status: 503 });
  await keep;
  const opening = adapter.androidWatch("p", "later", "f", undefined);
  expect(messages()[1]).toMatchObject({ action: "promoted", torrent: "previous" });
  // A stalled promotion must not delay an unrelated player.
  expect(messages()[2]).toMatchObject({ action: "snapshot", pendingPromotions: { hash: true } });
  reply({ id: 3, status: 200, body: btoa("{}"), session: "session" });
  await opening;
  reply({ id: 2, status: 204 });
  await vi.waitFor(() => expect(adapter.androidPromotionFailed()).toBe(false));
});

it("retries later promotions even if the first batch keeps failing", async () => {
  const key = "torrplay.android.promotions";
  localStorage.setItem(
    key,
    JSON.stringify(Array.from({ length: 9 }, (_, i) => ["t" + i, "hash" + i])),
  );
  try {
    const { adapter, messages, reply } = await connect();
    for (const offset of [0, 9]) {
      const retry = adapter.recoverAndroidProgress(undefined);
      expect(messages()[offset]).toMatchObject({
        action: "promoted",
        torrent: offset ? "t8" : "t0",
      });
      for (let id = 1; id <= 8; id++) reply({ id: offset + id, status: 503 });
      await vi.waitFor(() =>
        expect(messages()[offset + 8]).toMatchObject({ action: "recoverProgress" }),
      );
      reply({ id: offset + 9, status: 204 });
      await retry;
    }
  } finally {
    localStorage.removeItem(key);
  }
});

it("leaves dispatch uncertain when Android does not reply", async () => {
  const { adapter, messages } = await connect();
  vi.useFakeTimers();
  try {
    const result = adapter.launchAndroidPlayer("/file", undefined, new AbortController().signal);
    await vi.advanceTimersByTimeAsync(40000);
    await expect(result).resolves.toBeUndefined();
    expect(messages()[1]).toMatchObject({
      action: "cancelExternal",
      request: messages()[0]?.request,
    });
  } finally {
    vi.useRealTimers();
  }
});

it("reports an unsent launch when the Android bridge throws synchronously", async () => {
  const { adapter, bridge, messages } = await connect();
  vi.mocked(bridge.postMessage).mockImplementationOnce(() => {
    throw new Error("closed");
  });
  await expect(
    adapter.launchAndroidPlayer("/file", undefined, new AbortController().signal),
  ).resolves.toBe(false);
  expect(messages()).toHaveLength(1);
});

it("reports a definite launch failure when the bridge cannot accept a request", async () => {
  const { adapter, messages, reply } = await connect();
  const pending = Array.from({ length: 32 }, () => adapter.androidFetch(origin + "/readyz"));
  await expect(
    adapter.launchAndroidPlayer("/file", undefined, new AbortController().signal),
  ).resolves.toBe(false);
  expect(messages()).toHaveLength(32);
  pending.forEach((_, index) => reply({ id: index + 1, status: 204 }));
  await Promise.all(pending);
});

it("delivers owner cleanup even when the launch occupies the last reply slot", async () => {
  const { adapter, messages, reply } = await connect();
  const controller = new AbortController();
  const pending = Array.from({ length: 31 }, () => adapter.androidFetch(origin + "/readyz"));
  const launching = adapter.launchAndroidPlayer("/file", undefined, controller.signal);
  controller.abort();
  adapter.endAndroidWatch("watch");
  adapter.releaseMedia(origin + "/android-media/token");
  adapter.endAndroidSession("key");
  await expect(launching).resolves.toBeUndefined();
  expect(messages().slice(32)).toEqual([
    { action: "cancelExternal", request: messages()[31]?.request, generation: "backend-a" },
    { action: "endWatch", owner: "watch", generation: "backend-a" },
    { method: "DELETE", path: "/android-media/token", headers: {}, generation: "backend-a" },
    { action: "signOut", headers: { authorization: "Bearer key" }, generation: "backend-a" },
  ]);
  pending.forEach((_, index) => reply({ id: index + 1, status: 204 }));
  await Promise.all(pending);
});

it("orders a close behind a grant awaiting the initial bind", async () => {
  const { adapter, messages, reply } = await connect(origin, false);
  const grant = adapter.androidMedia("/video", undefined, "video", "a");
  adapter.endAndroidWatch("a");
  reply({ id: 1, status: 200, generation: "bound" });
  await vi.waitFor(() => expect(messages()).toHaveLength(3));
  expect(messages()[1]).toMatchObject({ grant: "video", owner: "a" });
  expect(messages()[2]).toEqual({ action: "endWatch", owner: "a", generation: "bound" });
  reply({ id: 2, status: 503 });
  await expect(grant).rejects.toThrow();
});

it.each([404, 200, 401])(
  "checks a restored Android credential before issuing media grants (%i)",
  async (status) => {
    vi.resetModules();
    const key = "torrplay.access-token";
    const stored = JSON.stringify({ secret: "old", id: "first" });
    localStorage.setItem(key, stored);
    try {
      const { adapter, messages, reply } = await connect(origin, false);
      const { session } = await import("./session.svelte");
      const grant = adapter.androidMedia("/video", session.token, "video", "a");
      const ready = adapter.androidFetch(origin + "/readyz");
      reply({ id: 1, status: 200, generation: "backend-a" });
      await vi.waitFor(() =>
        expect(messages()[1]).toMatchObject({
          method: "GET",
          path: "/api/v1/password",
          headers: { authorization: "Bearer old" },
          generation: "backend-a",
        }),
      );
      reply({ id: 2, status });
      await vi.waitFor(() => expect(messages().at(-1)?.path).toBe("/readyz"));
      const removed = status === 404;
      expect(session.token).toBe(removed ? undefined : "old");
      expect(localStorage.getItem(key)).toBe(removed ? null : stored);
      const media = messages().find((message) => message.grant === "video");
      expect(media?.headers).toEqual(removed ? {} : { authorization: "Bearer old" });
      reply({ id: 3, status: 204, url: "http://127.0.0.1/android-media/grant" });
      reply({ id: 4, status: 204 });
      await Promise.all([grant, ready]);
    } finally {
      localStorage.removeItem(key);
    }
  },
);

it("retries an unavailable password check and preserves a newer Android login", async () => {
  vi.resetModules();
  const key = "torrplay.access-token";
  localStorage.setItem(key, JSON.stringify({ secret: "old", id: "first" }));
  try {
    const { adapter, messages, reply } = await connect(origin, false);
    const { session, signIn } = await import("./session.svelte");
    const first = adapter.androidFetch(origin + "/readyz");
    reply({ id: 1, status: 200, generation: "backend-a" });
    await vi.waitFor(() => expect(messages()[1]?.path).toBe("/api/v1/password"));
    reply({ id: 2, status: 503 });
    await expect(first).rejects.toThrow();
    expect(session.token).toBe("old");
    const retry = adapter.androidFetch(origin + "/readyz");
    reply({ id: 3, status: 200, generation: "backend-b" });
    await vi.waitFor(() => expect(messages()[3]?.path).toBe("/api/v1/password"));
    signIn({ secret: "new", id: "second" });
    reply({ id: 4, status: 404 });
    await vi.waitFor(() => expect(messages()[4]?.path).toBe("/readyz"));
    reply({ id: 5, status: 204 });
    await retry;
    expect(session.token).toBe("new");
    expect(localStorage.getItem(key)).toContain("second");
  } finally {
    localStorage.removeItem(key);
  }
});

it("forgets the stored credential even when native sign-out throws", async () => {
  const values = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => values.get(key),
    setItem: (key: string, value: string) => values.set(key, value),
    removeItem: (key: string) => values.delete(key),
  });
  const { bridge } = await connect();
  const { signIn, signOut } = await import("./session.svelte");
  signIn({ secret: "departing", id: "first" });
  expect(values.has("torrplay.access-token")).toBe(true);
  vi.mocked(bridge.postMessage).mockImplementation(() => {
    throw new Error("detached");
  });
  signOut();
  expect(values.has("torrplay.access-token")).toBe(false);
});

it("distinguishes a network interruption from picker cancellation", async () => {
  const { adapter, reply } = await connect();
  const pending = adapter.androidBackup(false, undefined);
  reply({ id: 1, status: 503, interruption: "network" });
  await expect(pending).resolves.toMatchObject({ status: 503, interruption: "network" });
});

it("preserves uncertainty after the service submits a restore", async () => {
  const { adapter, reply } = await connect();
  const pending = adapter.androidBackup(true, undefined);
  reply({ id: 1, status: 502, uncertain: true });
  await expect(pending).resolves.toMatchObject({ status: 502, uncertain: true });
});

it("recovers a dirty editor once after stale replies without replaying its mutation", async () => {
  vi.resetModules();
  const { adapter, messages, reply } = await connect();
  const release = (await import("./navigation-guard")).guardNavigation();
  const close = adapter.resumeAndroidForeground("token");
  try {
    const write = adapter.androidFetch(origin + "/api/v1/settings", { method: "PATCH" });
    reply({ id: 1, status: 410 });
    reply({ id: 2, status: 410 });
    document.dispatchEvent(new Event("torrplay-android-ready"));
    expect(messages().map((m) => m.action)).toEqual([
      "recoverProgress",
      "foreground",
      undefined,
      "bind",
    ]);
    reply({ id: 4, status: 200, generation: "backend-b" });
    await vi.waitFor(() => expect(messages()).toHaveLength(6));
    expect(messages().slice(4)).toMatchObject([
      {
        action: "recoverProgress",
        generation: "backend-b",
        headers: { authorization: "Bearer token" },
      },
      { command: "resume", generation: "backend-b", headers: { authorization: "Bearer token" } },
    ]);
    reply({ id: 3, status: 410 });
    expect((await write).status).toBe(410);
    reply({ id: 5, status: 204 });
    reply({ id: 6, status: 200 });
    expect(messages()).toHaveLength(6);
    expect(window.location.reload).not.toHaveBeenCalled();
  } finally {
    close();
    release();
  }
});

it.each(["hidden", "signed out", "failed", "unchanged"])(
  "guards replacement recovery when %s",
  async (state) => {
    vi.resetModules();
    const { adapter, messages, reply } = await connect();
    const release = (await import("./navigation-guard")).guardNavigation();
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
    let active = true;
    const close = adapter.resumeAndroidForeground("token", () => active);
    try {
      reply({ id: 1, status: 410 });
      reply({ id: 2, status: 410 });
      expect(messages()[2]).toMatchObject({ action: "bind" });
      active = state !== "signed out";
      hidden.mockReturnValue(state === "hidden");
      reply(
        state === "failed"
          ? { id: 3, status: 503 }
          : { id: 3, status: 200, generation: state === "unchanged" ? "backend-a" : "backend-b" },
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(messages()).toHaveLength(3);
      if (state === "signed out") return;
      hidden.mockReturnValue(false);
      document.dispatchEvent(new Event("visibilitychange"));
      if (state === "failed") {
        expect(messages()[3]).toMatchObject({ action: "bind" });
        reply({ id: 4, status: 200, generation: "backend-b" });
      }
      await vi.waitFor(() =>
        expect(messages().slice(-2)).toMatchObject([
          { action: "recoverProgress" },
          { command: "resume" },
        ]),
      );
      reply({ id: messages().length - 1, status: 204 });
      reply({ id: messages().length, status: 200 });
    } finally {
      close();
      release();
      hidden.mockRestore();
    }
  },
);

it("keeps unsaved edits across a backend restart without replaying a stale mutation", async () => {
  const { adapter, reply, messages } = await connect();
  const { guardNavigation } = await import("./navigation-guard");
  const release = guardNavigation();
  try {
    const pending = adapter.androidFetch(origin + "/api/v1/settings", { method: "PATCH" });
    const late = adapter.androidFetch(origin + "/readyz");
    reply({ id: 1, status: 410 });
    expect((await pending).status).toBe(410);
    expect(messages()).toHaveLength(2);
    const fresh = adapter.androidFetch(origin + "/readyz");
    expect(messages()[2]?.action).toBe("bind");
    reply({ id: 3, status: 200, generation: "backend-b" });
    await vi.waitFor(() => expect(messages()[3]?.generation).toBe("backend-b"));
    release();
    reply({ id: 2, status: 410 });
    await late;
    expect(window.location.reload).not.toHaveBeenCalled();
    reply({ id: 4, status: 204 });
    expect((await fresh).status).toBe(204);
    const next = adapter.androidFetch(origin + "/readyz");
    reply({ id: 5, status: 410 });
    await next;
    expect(window.location.reload).toHaveBeenCalledOnce();
  } finally {
    release();
  }
});

it("keeps an unfinished magnet when the document picker sees a stale service generation", async () => {
  const { adapter, reply, messages } = await connect();
  const bridgeWindow = window;
  vi.unstubAllGlobals();
  const { mount, unmount, tick } = await import("svelte");
  const { default: AddView } = await import("../pages/AddView.svelte");
  const { hasUnsavedEdits } = await import("./navigation-guard");
  const failed = vi.fn();
  const target = document.createElement("div");
  document.body.append(target);
  const view = mount(AddView, {
    target,
    props: {
      source: undefined,
      preview: undefined,
      existing: undefined,
      storage: "memory",
      busy: false,
      waiting: false,
      readError: undefined,
      error: undefined,
      pickNativeFile: adapter.pickAndroidTorrent,
      onfile: vi.fn(),
      onfileerror: failed,
      onmagnet: vi.fn(),
      onstorage: vi.fn(),
      onplay: vi.fn(),
      onadd: vi.fn(),
      onreset: vi.fn(),
      onretry: undefined,
    },
  });
  try {
    const input = target.querySelector<HTMLInputElement>('input[type="text"]');
    const button = target.querySelector("button");
    if (!input || !button) throw new Error("Expected the magnet field and file picker");
    input.value = "magnet:?xt=urn:";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    button.click();
    expect(messages()[0]).toMatchObject({ action: "pickTorrent", generation: "backend-a" });
    // Only the bridge uses the reload spy. Keep the real DOM for the draft.
    vi.stubGlobal("window", bridgeWindow);
    try {
      reply({ id: 1, status: 410 });
    } finally {
      vi.unstubAllGlobals();
    }
    await vi.waitFor(() => expect(failed).toHaveBeenCalledOnce());
    expect(bridgeWindow.location.reload).not.toHaveBeenCalled();
    expect(messages()).toHaveLength(1);
    expect(input.value).toBe("magnet:?xt=urn:");
    input.value = "";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    expect(hasUnsavedEdits()).toBe(false);
  } finally {
    await unmount(view);
    target.remove();
  }
});

it("keeps focused category text when an Android request detects a backend restart", async () => {
  vi.resetModules();
  const { adapter, reply } = await connect();
  const bridgeWindow = window;
  vi.unstubAllGlobals();
  const { mount, unmount, tick } = await import("svelte");
  const { default: EditView } = await import("../pages/EditView.svelte");
  const { configuration } = await import("../testing");
  const target = document.createElement("div");
  document.body.append(target);
  const held = configuration();
  const view = mount(EditView, {
    target,
    props: {
      configuration: held,
      stored: held,
      partlySaved: false,
      name: "Harbor Lights",
      automaticKind: null,
      poster: undefined,
      hasPoster: false,
      cancelHref: "/",
      busy: false,
      error: undefined,
      fieldErrors: {},
      stale: false,
      onreload: vi.fn(),
      onedit: vi.fn(),
      onsave: vi.fn(),
    },
  });
  try {
    const input = target.querySelector<HTMLInputElement>('input[aria-label="Add to Categories"]');
    if (!input) throw new Error("Expected the category input");
    input.focus();
    input.value = "Mystery";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await tick();
    vi.stubGlobal("window", bridgeWindow);
    try {
      const pending = adapter.androidFetch(origin + "/readyz");
      reply({ id: 1, status: 410 });
      expect((await pending).status).toBe(410);
    } finally {
      vi.unstubAllGlobals();
    }
    expect(bridgeWindow.location.reload).not.toHaveBeenCalled();
    expect(input).toHaveFocus();
    expect(input.value).toBe("Mystery");
  } finally {
    await unmount(view);
    target.remove();
  }
});

it("keeps password cancellation distinct from a busy native service", async () => {
  vi.resetModules();
  const { adapter, messages, reply } = await connect();
  const { UserCancelled } = await import("./user-cancelled");
  const submit = () => adapter.androidFetch(origin + "/api/v1/password", { method: "PUT" });
  const canceled = submit();
  reply({ id: 1, status: 499 });
  await expect(canceled).rejects.toBeInstanceOf(UserCancelled);
  const busy = submit();
  reply({ id: 2, status: 503 });
  expect((await busy).status).toBe(503);
  expect(messages().every((message) => message.action === "confirmPassword")).toBe(true);
});

it("sends dialog language changes without binding the engine", async () => {
  vi.resetModules();
  const { adapter, messages } = await connect(origin, false);
  adapter.setAndroidLanguage("ru");
  adapter.setAndroidLanguage("en-US");
  expect(messages()).toEqual([
    { action: "language", locale: "ru" },
    { action: "language", locale: "en-US" },
  ]);
});

it("releases only the canceled snapshot attempt", async () => {
  const { adapter, messages, reply } = await connect();
  const controller = new AbortController();
  const first = adapter.androidWatch("p", "t", "f", undefined, controller.signal);
  const second = adapter.androidWatch("p", "t", "f", undefined);
  controller.abort();
  await expect(first).rejects.toMatchObject({ name: "AbortError" });
  const [a, b, c] = messages();
  expect(a?.request).toBeTruthy();
  expect(a?.request).not.toBe(b?.request);
  expect(c).toMatchObject({ action: "cancelSnapshot", request: a?.request });
  reply({ id: 2, status: 200, body: btoa('{"progress":null}'), writer: "second" });
  expect((await second).save).toBeDefined();
});
