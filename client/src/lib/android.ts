// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { createSubscriber, SvelteSet } from "svelte/reactivity";

import type { Schemas } from "./api/http";
import { CREDENTIAL_WRITE_TIMEOUT_MS } from "./api/timeouts";
import { readStored, removeStored, writeStored } from "./storage";

interface Reply {
  active?: boolean;
  uncertain?: boolean;
  capacity?: string;
  conflict?: "foreground";
  generation?: string;
  session?: string;
  transferred?: number;
  writer?: string;
  id: number;
  status: number;
  headers?: Record<string, string>;
  body?: string;
  url?: string;
  item?: NonNullable<Window["torrplayInbox"]>[number];
}

declare global {
  interface Window {
    TorrPlayAndroid?: {
      postMessage(data: string): void;
      onmessage: ((event: MessageEvent<string>) => void) | null;
    };
  }
}

const bridge =
  window.location.origin === "https://tauri.localhost" ? window.TorrPlayAndroid : undefined;
export const android = bridge !== undefined;
// The bridge can wait 15 seconds for library access before Android opens
// the 35-second prompt. Leave five seconds for reply delivery.
const PROMPT_REPLY_TIMEOUT_MS = 55_000;
// After opting in, Android can still ask for notification permission.
const FOREGROUND_START_TIMEOUT_MS = PROMPT_REPLY_TIMEOUT_MS + 35_000;
let serial = 0;
const pending = new Map<number, (value: Reply) => void>();
let generation: string | undefined;
let binding: Promise<{ generation: string; removed?: string }> | undefined;
let restored: { authorization: string; forget: () => void } | undefined;

export function checkStoredAndroidCredential(secret: string, forget: () => void) {
  restored = { authorization: "Bearer " + secret, forget };
}

// Password removal can commit just before Android kills the WebView.
// An open backend ignores stale credentials on API reads but rejects
// them when issuing media grants. Reconcile once before the first call.
async function bind() {
  const { generation } = await post({ action: "bind" });
  if (!generation) throw new TypeError("Backend unavailable");
  if (!restored) return { generation };
  const { authorization, forget } = restored;
  const { status } = await post({
    generation,
    method: "GET",
    path: "/api/v1/password",
    headers: { authorization },
  });
  if (status !== 404 && status !== 200 && status !== 401)
    throw new TypeError("Password state unavailable");
  restored = undefined;
  if (status === 404) {
    forget();
    return { generation, removed: authorization };
  }
  return { generation };
}

if (bridge) {
  bridge.onmessage = (event) => {
    const result: Reply = JSON.parse(event.data);
    if (result.status === 410) window.location.reload();
    pending.get(result.id)?.(result);
  };
}

function send(
  message: { headers?: Record<string, string | undefined>; [key: string]: unknown },
  signal?: AbortSignal,
  timeout: number | null = 40000,
  progress?: (count: number) => void,
  posted?: () => void,
): Promise<Reply> {
  if (generation) return post({ ...message, generation }, signal, timeout, progress, posted);
  binding ??= bind().finally(() => {
    binding = undefined;
  });
  return binding.then((reply) => {
    generation = reply.generation;
    // Calls queued on the same bind already captured the old credential.
    if (reply.removed && message.headers?.authorization === reply.removed) {
      const headers = { ...message.headers };
      delete headers.authorization;
      message = { ...message, headers };
    }
    return post({ ...message, generation }, signal, timeout, progress, posted);
  });
}

// Cleanup never consumes a reply slot. A close during initial binding must
// follow the grant already waiting on that same binding.
function release(message: object, credentialOnly = false) {
  const dispatch = (bound?: string) => {
    if (!bound && !credentialOnly) return;
    try {
      bridge?.postMessage(JSON.stringify({ ...message, generation: bound }));
    } catch {
      // A detached WebView must not interrupt local disposal or credential removal.
    }
  };
  if (generation || credentialOnly) dispatch(generation);
  else
    void binding?.then(
      (reply) => dispatch(reply.generation),
      () => {},
    );
}

function post(
  message: object,
  signal?: AbortSignal,
  timeout: number | null = 40000,
  progress?: (count: number) => void,
  posted?: () => void,
): Promise<Reply> {
  return new Promise((resolve, reject) => {
    if (!bridge || pending.size >= 32) return reject(new TypeError("Android bridge unavailable"));
    signal?.throwIfAborted();
    const id = ++serial;
    const timer = timeout === null ? undefined : setTimeout(() => finish(), timeout);
    const abort = () => finish();
    function finish(reply?: Reply) {
      if (reply?.transferred !== undefined) {
        progress?.(reply.transferred);
        return;
      }
      clearTimeout(timer);
      pending.delete(id);
      signal?.removeEventListener("abort", abort);
      if (reply) resolve(reply);
      else reject(signal?.reason ?? new TypeError("Android request failed"));
    }
    pending.set(id, finish);
    signal?.addEventListener("abort", abort, { once: true });
    try {
      bridge.postMessage(JSON.stringify({ ...message, id }));
      posted?.();
    } catch {
      finish();
    }
  });
}

function encode(bytes: Uint8Array) {
  const parts: string[] = [];
  for (let at = 0; at < bytes.length; at += 24576)
    parts.push(btoa(String.fromCharCode(...bytes.subarray(at, at + 24576))));
  return parts.join("");
}

export const androidFetch: typeof fetch = async (input, init) => {
  const request = new Request(input, init);
  const url = new URL(request.url);
  if (url.origin !== window.location.origin) throw new TypeError("Unexpected backend origin");
  // The dialog carries no password. A late confirmation cannot dispatch
  // the mutation after the caller has timed out or left the page.
  let confirmation: string | undefined;
  if (request.method === "PUT" && url.pathname === "/api/v1/password") {
    const approved = await send(
      { action: "confirmPassword" },
      request.signal,
      PROMPT_REPLY_TIMEOUT_MS,
    );
    if (!approved.session) return new Response(null, { status: 403 });
    confirmation = approved.session;
  }
  const reply = await send(
    {
      confirmation,
      method: request.method,
      path: url.pathname + url.search,
      headers: Object.fromEntries(request.headers),
      body: request.body ? encode(new Uint8Array(await request.arrayBuffer())) : undefined,
    },
    request.signal,
    confirmation ? CREDENTIAL_WRITE_TIMEOUT_MS : undefined,
  );
  const body = reply.body ? Uint8Array.from(atob(reply.body), (c) => c.charCodeAt(0)) : null;
  return new Response(body, { status: reply.status, headers: reply.headers ?? {} });
};

export async function androidMedia(
  path: string,
  token: string | undefined,
  kind: "video",
  owner = crypto.randomUUID() as string,
) {
  const reply = await send({
    method: "HEAD",
    path,
    grant: kind,
    owner,
    headers: token ? { authorization: "Bearer " + token } : {},
  });
  if (!reply.url || reply.status !== 204) throw new TypeError("Media access denied");
  return reply.url;
}

export async function readAndroidSubtitle(
  path: string,
  token: string | undefined,
  owner: string,
  signal: AbortSignal,
) {
  const selection = crypto.randomUUID();
  try {
    const reply = await send(
      {
        method: "HEAD",
        path,
        grant: "subtitle",
        owner,
        selection,
        headers: token ? { authorization: "Bearer " + token } : {},
      },
      signal,
    );
    if (!reply.url || reply.status !== 204) throw new TypeError("Media access denied");
    const response = await fetch(reply.url, { signal });
    if (!response.ok) throw new Error("Subtitle read failed");
    return new Uint8Array(await response.arrayBuffer());
  } finally {
    release({ action: "cancelSubtitle", owner, selection });
  }
}

/** Authorization loss can precede a DELETE response or a new backend binding. */
export function endAndroidSession(secret: string) {
  release({ action: "signOut", headers: { authorization: "Bearer " + secret } }, true);
}

export function endAndroidWatch(owner: string) {
  release({ action: "endWatch", owner });
}

export async function recoverAndroidProgress(token: string | undefined, path?: string) {
  if (promotions.size) await retryPromotions();
  const result = await send({
    action: "recoverProgress",
    path,
    headers: token ? { authorization: "Bearer " + token } : {},
  }).catch(() => undefined);
  return result?.status === 204;
}

export function releaseMedia(url: string) {
  release({ method: "DELETE", path: new URL(url).pathname, headers: {} });
}

export function onAndroidPasswordRemoved(recovered: () => void) {
  const restart = () => {
    // Removing the password closes the old backend. The next requests
    // share a new bind and wait for the replacement library to be ready.
    generation = undefined;
    recovered();
  };
  document.addEventListener("torrplay-password-removed", restart);
  return () => document.removeEventListener("torrplay-password-removed", restart);
}

export async function canRecoverPassword() {
  const reply = await send({ action: "canRecoverPassword" });
  return reply.status === 200 && reply.active === true;
}

export function recoverPassword() {
  void send({ action: "recover" }).catch(() => {});
}

// Native content URIs can be much larger than a WebView message. The file
// object carries display metadata only. Its handle never leaves the bridge.
const imports = new WeakMap<File, string>();

export async function pickAndroidTorrent(): Promise<null> {
  const result = await send({ action: "pickTorrent" });
  if (result.status !== 204) throw new TypeError("Document picker unavailable");
  // The picker can outlive this WebView. Receive its result in the inbox.
  return null;
}

export function androidImport(handle: string) {
  const file = new File([], "import.torrent", { type: "application/x-bittorrent" });
  imports.set(file, handle);
  return file;
}

export function importHeaders(file: File, retention?: string, storage?: string) {
  const handle = imports.get(file);
  if (!handle) {
    if (android) throw new TypeError("Android imports require the document picker");
    return;
  }
  return {
    "x-torrplay-import": handle,
    ...(retention ? { "x-torrplay-retention": retention } : {}),
    ...(storage ? { "x-torrplay-storage": storage } : {}),
  };
}

export async function importAvailable(file: File) {
  const handle = imports.get(file);
  if (!handle) return true;
  const reply = await post({ action: "importAvailable", handle }, undefined, 2000).catch(
    () => undefined,
  );
  return reply?.status === 204;
}

export function discardImport(file: File) {
  const handle = imports.get(file);
  if (handle) void post({ action: "discardImport", handle }).catch(() => {});
}

export function pollInbox(settingsAvailable: () => boolean) {
  let busy = false;
  const poll = async () => {
    if (busy || document.hidden) return;
    busy = true;
    try {
      const { item } = await send({ action: "inbox", settings: settingsAvailable() });
      if (item) {
        window.torrplayInbox = [item];
        window.dispatchEvent(new Event("torrplay-inbox"));
      }
    } catch {
      // A new activity reestablishes the bridge.
    } finally {
      busy = false;
    }
  };
  const timer = setInterval(() => void poll(), 1000);
  void poll();
  return () => clearInterval(timer);
}

// Leave bridge slots available for playback controls and progress.
const artworkQueue = new Set<() => void>();
let loadingImages = 0;
function scheduleImage(start: () => Promise<void>, signal: AbortSignal) {
  const pump = () => {
    for (const job of artworkQueue) {
      if (loadingImages >= 4) break;
      artworkQueue.delete(job);
      job();
    }
  };
  const job = () => {
    loadingImages++;
    void start()
      .catch(() => {})
      .finally(() => {
        loadingImages--;
        pump();
      });
  };
  signal.addEventListener("abort", () => artworkQueue.delete(job), { once: true });
  artworkQueue.add(job);
  pump();
}

// createSubscriber keeps one URL until the last component releases it.
const images = new Map<string, () => string | undefined>();
export function androidImage(path: string, version: string, token: string | undefined) {
  const match = /^\/api\/v1\/(?:profiles\/([\w-]+)\/avatar|torrents\/([\w-]+)\/poster)$/.exec(path);
  if (!match) return undefined;
  const key = JSON.stringify([path, version, token]);
  let read = images.get(key);
  if (!read) {
    if (images.size >= 96) return undefined;
    let url: string | undefined;
    const subscribe = createSubscriber((update) => {
      const controller = new AbortController();
      const load = async () => {
        let reply: Reply | undefined;
        for (const delay of [0, 150, 500, 1500]) {
          if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
          if (controller.signal.aborted) return;
          reply = await send(
            {
              action: "image",
              kind: match[1] ? "avatar" : "poster",
              resource: match[1] ?? match[2],
              headers: token ? { authorization: "Bearer " + token } : {},
            },
            controller.signal,
          ).catch(() => undefined);
          if (reply && reply.status !== 503) break;
        }
        if (!reply) return;
        const type = reply.headers?.["content-type"];
        if (
          controller.signal.aborted ||
          reply.status !== 200 ||
          !reply.body ||
          !type ||
          !/^image\/(avif|gif|jpeg|png|webp)$/.test(type)
        )
          return;
        const data = Uint8Array.from(atob(reply.body), (c) => c.charCodeAt(0));
        if (data.length > 1024 * 1024) return;
        url = URL.createObjectURL(new Blob([data], { type }));
        update();
      };
      scheduleImage(load, controller.signal);
      return () => {
        controller.abort();
        if (url) URL.revokeObjectURL(url);
        images.delete(key);
      };
    });
    read = () => {
      subscribe();
      return url;
    };
    images.set(key, read);
  }
  return read();
}

export function androidProgressPath(profile: string, torrent: string, file: string) {
  return (
    "/api/v1/profiles/" +
    encodeURIComponent(profile) +
    "/torrents/" +
    encodeURIComponent(torrent) +
    "/progress/" +
    encodeURIComponent(file)
  );
}

/** The service explicitly refused this writer. A missing reply is ambiguous. */
export class CheckpointRejected extends Error {}

export async function androidWatch(
  profile: string,
  torrent: string,
  file: string,
  token: string | undefined,
) {
  if (promotions.size) void retryPromotions();
  const path = androidProgressPath(profile, torrent, file);
  const headers = token ? { authorization: "Bearer " + token } : {};
  const result = await send({
    action: "snapshot",
    path,
    headers,
    pendingPromotions: pendingHashes(),
  });
  if (result.status !== 200 || !result.body) throw new TypeError("Progress unavailable");
  const data = new TextDecoder().decode(Uint8Array.from(atob(result.body), (c) => c.charCodeAt(0)));
  const snapshot = JSON.parse(data) as Schemas["FileProgressSnapshot"];
  const writer = result.writer;
  return {
    progress: snapshot.progress ?? undefined,
    save: writer
      ? async (position: number, duration: number, final = false, journalOnly = false) => {
          const saved = await send({
            action: "checkpoint",
            path,
            headers,
            writer,
            final,
            ...(journalOnly && { journalOnly }),
            position,
            duration,
          });
          if (saved.status === 409) throw new CheckpointRejected("Writer rejected");
          if (saved.status !== 204 && saved.status !== 202)
            throw new TypeError("Progress not saved");
          // A journal receipt preserves progress but cannot authorize handoff.
          return saved.status === 204;
        }
      : undefined,
  };
}

const playerKey = "torrplay.android.player";
export type AndroidPlayer = "built_in" | "external";

export function defaultAndroidPlayer(): AndroidPlayer {
  return readStored(playerKey) === "external" ? "external" : "built_in";
}

export function setAndroidPlayer(player: AndroidPlayer): boolean {
  writeStored(playerKey, player);
  return readStored(playerKey) === player;
}

export async function launchAndroidPlayer(
  path: string,
  token: string | undefined,
  signal: AbortSignal,
): Promise<boolean> {
  if (signal.aborted) return false;
  let posted = false;
  const request = crypto.randomUUID();
  const cancel = () => release({ action: "cancelExternal", request });
  signal.addEventListener("abort", cancel, { once: true });
  try {
    const response = await send(
      {
        action: "external",
        request,
        path,
        headers: token ? { authorization: "Bearer " + token } : {},
      },
      signal,
      undefined,
      undefined,
      () => {
        posted = true;
      },
    );
    return response.status === 204;
  } catch (error) {
    if (!posted) return false;
    if (!signal.aborted) cancel();
    throw error;
  } finally {
    signal.removeEventListener("abort", cancel);
  }
}

// The retention PATCH already committed. Retry only its observed identity,
// even when a lost bridge reply causes the WebView to reload.
const promotionKey = "torrplay.android.promotions";
const promotions = new Map<string, string>();
const promotionFailures = new SvelteSet<string>();
const attempts = new Map<string, Promise<void>>();
if (android) {
  try {
    const saved: unknown = JSON.parse(readStored(promotionKey) ?? "[]");
    if (Array.isArray(saved))
      for (const pair of saved) {
        if (!Array.isArray(pair) || typeof pair[0] !== "string" || typeof pair[1] !== "string")
          continue;
        promotions.set(pair[0], pair[1]);
        promotionFailures.add(pair[0]);
      }
  } catch {
    removeStored(promotionKey);
  }
}

export function androidPromotionFailed() {
  return promotionFailures.size > 0;
}

function storePromotions() {
  if (promotions.size) writeStored(promotionKey, JSON.stringify([...promotions]));
  else removeStored(promotionKey);
}

function notifyPromotion(torrent: string, hash: string) {
  const pending = attempts.get(torrent);
  if (pending) return pending;
  const attempt = send({ action: "promoted", torrent, hash }, undefined, 3000)
    .catch(() => undefined)
    .then((reply) => {
      attempts.delete(torrent);
      if (reply?.status !== 204) {
        // Rotate failures behind registrations still waiting for a turn.
        promotions.delete(torrent);
        promotions.set(torrent, hash);
        storePromotions();
        promotionFailures.add(torrent);
        return;
      }
      promotions.delete(torrent);
      promotionFailures.delete(torrent);
      storePromotions();
    });
  attempts.set(torrent, attempt);
  return attempt;
}

function pendingHashes() {
  if (promotions.size)
    return Object.fromEntries(Array.from(promotions.values(), (hash) => [hash, true]));
}

async function retryPromotions() {
  // Bound each recovery attempt even when native storage stays unavailable.
  await Promise.all(
    [...promotions].slice(0, 8).map(([torrent, hash]) => notifyPromotion(torrent, hash)),
  );
}

export function androidPromoted(torrent: string, hash: string) {
  promotions.set(torrent, hash);
  storePromotions();
  return notifyPromotion(torrent, hash);
}

export async function androidBackup(
  restore: boolean,
  token: string | undefined,
  progress?: (count: number) => void,
) {
  const reply = await send(
    { action: "backup", restore, headers: token ? { authorization: "Bearer " + token } : {} },
    undefined,
    // Native owns the deadline from confirmation through commit. A second
    // timer could report failure while a restore is still able to commit.
    null,
    progress,
  );
  return {
    status: reply.status,
    capacity: reply.capacity,
    conflict: reply.conflict,
    ...(reply.uncertain && { uncertain: true }),
  };
}

export async function androidForeground(
  command: "start" | "status" | "stop" | "resume",
  owner?: string,
  token?: string,
) {
  const authorize = command === "start" || command === "resume";
  const request = authorize ? send : post;
  const reply = await request(
    {
      action: "foreground",
      command,
      session: command === "stop" ? owner : undefined,
      headers: authorize && token ? { authorization: "Bearer " + token } : {},
    },
    undefined,
    command === "start" ? FOREGROUND_START_TIMEOUT_MS : undefined,
  );
  return { status: reply.status, owner: reply.session, active: reply.active };
}

// Recheck authorization while visible. Only the native service knows
// whether the user enabled the preference on this device.
export function resumeAndroidForeground(token: string | undefined) {
  const resume = () => {
    if (!document.hidden) void androidForeground("resume", undefined, token).catch(() => {});
  };
  resume();
  const visible = () => {
    if (!document.hidden && promotions.size) void recoverAndroidProgress(token);
    resume();
  };
  document.addEventListener("visibilitychange", visible);
  const ready = () => {
    if (!document.hidden) recoverAndroidProgress(token);
    resume();
  };
  document.addEventListener("torrplay-android-ready", ready);
  return () => {
    document.removeEventListener("visibilitychange", visible);
    document.removeEventListener("torrplay-android-ready", ready);
  };
}
