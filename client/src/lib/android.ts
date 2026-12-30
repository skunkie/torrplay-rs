// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { createSubscriber } from "svelte/reactivity";

import type { Schemas } from "./api/http";
import { CREDENTIAL_WRITE_TIMEOUT_MS } from "./api/timeouts";
import { hasUnsavedEdits } from "./navigation-guard";
import { AndroidPromotions } from "./player/android-promotions";
import { readStored, writeStored } from "./storage";
import { UserCancelled } from "./user-cancelled";

export interface AndroidLan {
  reason?:
    | "reset_required"
    | "stop_required"
    | "binding_changed"
    | "permission_required"
    | "listener_failed";
  enabled: boolean;
  network?: string;
  savedHost?: string;
  host?: string;
  addresses?: { network: string; host: string }[];
  origin?: string;
  port: number;
  hosts: string;
}

interface Reply {
  journalClear?: boolean;
  lan?: AndroidLan;
  active?: boolean;
  uncertain?: boolean;
  interruption?: "network" | "background";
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

// Dialogs can appear before network consent or an engine session exists.
export function setAndroidLanguage(locale: "en-US" | "ru") {
  bridge?.postMessage(JSON.stringify({ action: "language", locale }));
}

// The bridge can wait 15 seconds for library access before Android opens
// the 35-second prompt. Leave five seconds for reply delivery.
const PROMPT_REPLY_TIMEOUT_MS = 55_000;
// After opting in, Android can still ask for notification permission.
const FOREGROUND_START_TIMEOUT_MS = PROMPT_REPLY_TIMEOUT_MS + 35_000;
// The longer LAN disclosure has a two-minute reading window before
// the same permission and service-start budget.
const LAN_START_TIMEOUT_MS = PROMPT_REPLY_TIMEOUT_MS + 120_000;
let serial = 0;
const pending = new Map<number, (value: Reply) => void>();
let generation: string | undefined;
// A dirty editor may keep the WebView alive through a service restart.
// Invalidate generation-bound reads even when navigation is suppressed.
let backendEpoch = 0;
let refreshBackend: (() => void) | undefined;
const observeBackend = createSubscriber((update) => {
  refreshBackend = update;
  return () => {
    refreshBackend = undefined;
  };
});

function invalidateBackend() {
  generation = undefined;
  backendEpoch++;
  refreshBackend?.();
}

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
    pending.get(result.id)?.(result);
  };
}

let rejectedCredential: ((authorization: string | undefined) => void) | undefined;

// Native actions bypass the HTTP middleware. Only a rejection of the
// credential still in use may sign the current user out.
export function onAndroidUnauthorized(token: () => string | undefined, unauthorized: () => void) {
  const reject = (authorization: string | undefined) => {
    const current = token();
    if (authorization === (current === undefined ? undefined : "Bearer " + current)) unauthorized();
  };
  rejectedCredential = reject;
  return () => {
    if (rejectedCredential === reject) rejectedCredential = undefined;
  };
}

// A visible profile owns these callbacks. A replacement binding may finish
// after the original editor, profile or credential has gone away.
let attachment: { stale: (previous: string) => void; bound: () => void } | undefined;

function ensureBinding() {
  binding ??= bind()
    .then((reply) => {
      generation = reply.generation;
      attachment?.bound();
      return reply;
    })
    .finally(() => {
      binding = undefined;
    });
  return binding;
}

function send(
  message: { headers?: Record<string, string | undefined>; [key: string]: unknown },
  signal?: AbortSignal,
  timeout: number | null = 40000,
  progress?: (count: number) => void,
  posted?: () => void,
): Promise<Reply> {
  function dispatch(bound: string) {
    const result = post({ ...message, generation: bound }, signal, timeout, progress, posted);
    // Ordinary androidFetch requests already use createHttp, including its
    // deliberate exception for signing out an old token.
    if (!message.headers || (!message.action && !message.grant)) return result;
    const authorization = message.headers.authorization;
    return result.then((reply) => {
      if (reply.status === 401) rejectedCredential?.(authorization);
      return reply;
    });
  }
  if (generation) return dispatch(generation);
  return ensureBinding().then((reply) => {
    // Calls queued on the same bind already captured the old credential.
    if (reply.removed && message.headers?.authorization === reply.removed) {
      const headers = { ...message.headers };
      delete headers.authorization;
      message = { ...message, headers };
    }
    return dispatch(reply.generation);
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
      if (
        reply?.status === 410 &&
        generation &&
        "generation" in message &&
        message.generation === generation
      ) {
        // A normal service restart can leave a live editor in the WebView.
        // Rebind only future calls. Never replay the stale operation. A
        // remote library replacement explicitly reloads the WebView in native code.
        const previous = generation;
        invalidateBackend();
        if (!hasUnsavedEdits()) window.location.reload();
        else attachment?.stale(previous);
      }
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
    if (approved.status === 499) throw new UserCancelled();
    if (approved.status !== 200 || !approved.session)
      return new Response(null, { status: approved.status >= 400 ? approved.status : 403 });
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

export async function recoverAndroidProgress(
  token: string | undefined,
  path?: string,
  claim?: () => boolean,
) {
  if (promotions.pending) await promotions.retry();
  if (claim && !claim()) return false;
  const revision = promotions.revision;
  const result = await send({
    action: "recoverProgress",
    path,
    headers: token ? { authorization: "Bearer " + token } : {},
  }).catch(() => undefined);
  if (result?.journalClear) promotions.journalClear(revision);
  return result?.status === 204;
}

export function releaseMedia(url: string) {
  release({ method: "DELETE", path: new URL(url).pathname, headers: {} });
}

export function onAndroidPasswordRemoved(recovered: () => void) {
  const restart = () => {
    // Removing the password closes the old backend. The next requests
    // share a new bind and wait for the replacement library to be ready.
    invalidateBackend();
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
  return reply?.status === 204 ? true : reply?.status === 409 ? false : undefined;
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
  const cancel = () => artworkQueue.delete(job);
  const job = () => {
    signal.removeEventListener("abort", cancel);
    loadingImages++;
    void start()
      .catch(() => {})
      .finally(() => {
        loadingImages--;
        pump();
      });
  };
  signal.addEventListener("abort", cancel, { once: true });
  artworkQueue.add(job);
  pump();
}

// createSubscriber keeps one URL until the last component releases it.
const images = new Map<string, () => string | undefined>();
let capacityReleased: (() => void) | undefined;
const waitForImageSlot = createSubscriber((update) => {
  capacityReleased = update;
  return () => {
    capacityReleased = undefined;
  };
});

export function androidImage(path: string, version: string, token: string | undefined) {
  const match = /^\/api\/v1\/(?:profiles\/([\w-]+)\/avatar|torrents\/([\w-]+)\/poster)$/.exec(path);
  if (!match) return undefined;
  observeBackend();
  const epoch = backendEpoch;
  const key = JSON.stringify([epoch, path, version, token]);
  let read = images.get(key);
  if (!read) {
    if (images.size >= 96) {
      // Previous rows can still hold slots until Svelte finishes teardown.
      waitForImageSlot();
      return undefined;
    }
    let url: string | undefined;
    const subscribe = createSubscriber((update) => {
      const controller = new AbortController();
      let waiting = false;
      let reattached = false;
      const stopListening = () => {
        document.removeEventListener("torrplay-android-ready", retry);
        document.removeEventListener("visibilitychange", retry);
      };
      const retry = () => {
        if (document.hidden || controller.signal.aborted) return;
        if (!waiting) {
          reattached = true;
          return;
        }
        stopListening();
        scheduleImage(load, controller.signal);
      };
      const load = async () => {
        // A ready event may precede the reply from a detached WebView.
        waiting = false;
        const options = { signal: controller.signal };
        document.addEventListener("torrplay-android-ready", retry, options);
        document.addEventListener("visibilitychange", retry, options);
        let reply: Reply | undefined;
        for (const delay of [0, 150, 500, 1500]) {
          if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
          if (controller.signal.aborted || epoch !== backendEpoch) return;
          reattached = false;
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
        if (controller.signal.aborted || epoch !== backendEpoch) return;
        if (!reply || reply.status === 503) {
          // A detached WebView may outlive the entire bounded retry burst.
          // Only still-mounted subscribers get another burst on return.
          waiting = true;
          if (reattached) retry();
          return;
        }
        stopListening();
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
        capacityReleased?.();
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
  signal?: AbortSignal,
) {
  if (promotions.pending) void promotions.retry();
  const path = androidProgressPath(profile, torrent, file);
  const headers = token ? { authorization: "Bearer " + token } : {};
  const request = crypto.randomUUID();
  const cancel = () => release({ action: "cancelSnapshot", request });
  signal?.addEventListener("abort", cancel, { once: true });
  let result: Reply;
  try {
    result = await send(
      { action: "snapshot", request, path, headers, ...promotions.guard() },
      signal,
    );
  } catch (error) {
    if (!signal?.aborted) cancel();
    throw error;
  } finally {
    signal?.removeEventListener("abort", cancel);
  }
  if (result.status !== 200 || !result.body) throw new TypeError("Progress unavailable");
  const data = new TextDecoder().decode(Uint8Array.from(atob(result.body), (c) => c.charCodeAt(0)));
  const snapshot = JSON.parse(data) as Schemas["FileProgressSnapshot"];
  const writer = result.writer;
  return {
    progress: snapshot.progress ?? undefined,
    save: writer
      ? async (
          position: number,
          duration: number,
          final = false,
          journalOnly = false,
          replay = false,
        ) => {
          const saved = await send({
            action: "checkpoint",
            path,
            headers,
            writer,
            final,
            ...(journalOnly && { journalOnly }),
            ...(replay && { replay }),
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

/** Undefined means Android may have started the player before the reply was lost. */
export async function launchAndroidPlayer(
  path: string,
  token: string | undefined,
  signal: AbortSignal,
): Promise<boolean | undefined> {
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
  } catch {
    if (!posted) return false;
    if (!signal.aborted) cancel();
    return undefined;
  } finally {
    signal.removeEventListener("abort", cancel);
  }
}

// The retention PATCH already committed. Retry only its observed identity,
// even when a lost bridge reply causes the WebView to reload.
const promotions = new AndroidPromotions(android, async (torrent, hash, uncertainPromotions) => {
  const reply = await send(
    { action: "promoted", torrent, hash, uncertainPromotions },
    undefined,
    3000,
  ).catch(() => undefined);
  return reply?.status === 204;
});

export function androidPromotionFailed() {
  return promotions.failed;
}

export function androidPromoted(torrent: string, hash: string) {
  return promotions.promoted(torrent, hash);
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
    ...(reply.interruption && { interruption: reply.interruption }),
  };
}

export async function androidForeground(
  command: "start" | "status" | "stop" | "resume" | "lanStop",
  owner?: string,
  token?: string,
  lan?: Pick<AndroidLan, "network" | "port" | "hosts">,
): Promise<{
  status: number;
  owner?: string | undefined;
  active?: boolean | undefined;
  lan?: AndroidLan | undefined;
}> {
  const authorize = command === "start" || command === "resume";
  const request = authorize ? send : post;
  const reply = await request(
    {
      action: "foreground",
      command,
      session: command === "stop" || command === "lanStop" || lan ? owner : undefined,
      lan,
      headers: authorize && token ? { authorization: "Bearer " + token } : {},
    },
    undefined,
    lan ? LAN_START_TIMEOUT_MS : command === "start" ? FOREGROUND_START_TIMEOUT_MS : undefined,
  );
  return { status: reply.status, owner: reply.session, active: reply.active, lan: reply.lan };
}

// Recheck authorization while visible. Only the native service knows
// whether the user enabled the preference on this device.
export function resumeAndroidForeground(
  token: string | undefined,
  authorized: () => boolean = () => true,
) {
  let previous: string | undefined;
  let needsRecovery = true;
  const current = () => attachment === owner && !document.hidden && authorized();

  function refresh() {
    if (!current()) return;
    if (!generation) {
      // Share a single bounded attempt with ordinary requests. A failed
      // bind waits for a later ready/visibility event or a successful bind.
      void ensureBinding().catch(() => {});
      return;
    }
    const bound = generation;
    const unchanged = bound === previous;
    previous = undefined;
    if (unchanged) return;
    if (needsRecovery || promotions.pending) {
      // Promotion can finish while hidden. Only consume the pending
      // recovery when the current attachment can actually dispatch it.
      needsRecovery = true;
      void recoverAndroidProgress(token, undefined, () => {
        if (!needsRecovery || !current() || generation !== bound) return false;
        needsRecovery = false;
        return true;
      });
    }
    void androidForeground("resume", undefined, token).catch(() => {});
  }

  const owner = {
    stale(old: string) {
      previous = old;
      needsRecovery = true;
      refresh();
    },
    bound: refresh,
  };
  attachment = owner;
  const ready = () => {
    needsRecovery = true;
    refresh();
  };
  refresh();
  document.addEventListener("visibilitychange", refresh);
  document.addEventListener("torrplay-android-ready", ready);
  return () => {
    if (attachment === owner) attachment = undefined;
    document.removeEventListener("visibilitychange", refresh);
    document.removeEventListener("torrplay-android-ready", ready);
  };
}
