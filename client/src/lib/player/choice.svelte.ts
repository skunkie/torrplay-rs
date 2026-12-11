// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { untrack } from "svelte";
import { SvelteMap, SvelteSet } from "svelte/reactivity";

import { ApiError, createHttp, type Http, type Schemas, unwrap } from "../api/http";
import { httpBackend } from "../backend";
import { requestConfirmation } from "../confirmation.svelte";
import { t } from "../i18n/index.svelte";
import { addressSignal, location, navigate, navigatePlayback } from "../navigation.svelte";
import { profiles } from "../profile.svelte";
import { demo, match, pagePath } from "../routes";
import { session } from "../session.svelte";
import { unauthorized } from "../unauthorized";
import { PlaybackPreload, type PreloadProgress, resumeOffset } from "./preload.svelte";
import { type Sample, validSample } from "./progress";

export type Player = "built_in" | "torrplay" | "installed";

type TorrPlayerBuffer = "standard" | "larger" | "largest";

interface Options {
  player: Player;
  generation: number;
  preferences_revision: number;
  torrplay: boolean;
  torrplayer_buffer: TorrPlayerBuffer;
  installed: string | null;
  installed_configured: boolean;
  installed_active: boolean;
  external: boolean;
  torrplay_active?: boolean;
  launch_pending: boolean;
  torrplay_starting: boolean;
  installed_starting: boolean;
  recovery_pending: boolean;
  required_player_settings_version?: number;
  required_progress_version?: number;
  unconfirmed: boolean;
}

type Choice =
  | { action: "options" | "pick_application" | "clear_application" }
  | { action: "invalidate"; sign_out?: boolean }
  | { action: "set"; player: Player }
  | { action: "set_torrplayer_buffer"; preset: TorrPlayerBuffer }
  | { action: "stop"; stopped_installed: boolean }
  | { action: "recover"; profile_id: string; credential: string | undefined }
  | {
      action: "save_built_in";
      visit: number;
      expected_revision: string;
      target: PlayTarget;
      terminal: boolean;
      sample: { position_seconds: number; duration_seconds: number; viewed: boolean };
    }
  | {
      action: "launch";
      player: Player;
      generation: number;
      stopped_installed: boolean;
      target: PlayTarget;
    };

interface PlayTarget {
  profile_id: string;
  torrent_id: string;
  file_id: string;
  credential: string | undefined;
}

interface LaunchPreparation {
  begin: () => Promise<void>;
  finish: () => Promise<void>;
  desktop?: { current: PreloadProgress | undefined; skip: () => void; cancel: () => void };
}

export type PlaybackHandoff = (
  joined?: boolean,
  preparation?: LaunchPreparation,
) => Promise<number | undefined>;

export interface OutgoingPlayback {
  release: Promise<void>;
  startAt?: number;
  offset?: number | undefined;
  onCancel?: () => void;
}
type InvokeChoice = (
  choice: Choice,
  before?: PlaybackHandoff,
) => Promise<Options | { suspended_writer: number } | null>;

declare global {
  interface Window {
    __TORRPLAY_PLAYER_CHOICE__?: InvokeChoice & {
      playbackAction: () => InvokeChoice | undefined;
    };
  }
}

export interface ExternalPreparation {
  torrentId: string;
  fileId: string;
  preload: { current: PreloadProgress | undefined; skip: () => void };
  cancel: () => void;
}

function playbackHttp(credential: string | undefined) {
  return createHttp({
    baseUrl: window.location.origin,
    token: () => credential,
    unauthorized: () => {
      if (session.token === credential) unauthorized();
    },
  });
}

class RemoteNavigation extends Error {}

const REMOTE_COMMAND_TIMEOUT_MS = 12_000;

// Ready playback can survive a same-window reload. Remember only whether
// a stop may be needed, never a credential or a media identifier.
const NATIVE_ACTIVE = "torrplay.native-active";
function rememberNativePlayback(active: boolean) {
  try {
    if (active) sessionStorage.setItem(NATIVE_ACTIVE, "1");
    else sessionStorage.removeItem(NATIVE_ACTIVE);
  } catch {
    // The current document still has its last acknowledged options.
  }
}

function mayHaveNativePlayback(): boolean {
  try {
    return sessionStorage.getItem(NATIVE_ACTIVE) !== null;
  } catch {
    return true;
  }
}

function remoteChoice() {
  let available = false;
  const found = () => (available = true);
  window.addEventListener("torrplay-remote-player-ready", found, { once: true });
  window.dispatchEvent(new Event("torrplay-remote-player-discover"));
  window.removeEventListener("torrplay-remote-player-ready", found);
  if (!available) return;

  // Preserve a distinct request namespace even on an approved HTTP origin.
  const documentId = Array.from(crypto.getRandomValues(new Uint32Array(4)), (part) =>
    part.toString(16).padStart(8, "0"),
  ).join("");
  let request = 0;
  const send = <T>(command: Record<string, unknown>): Promise<T> => {
    const id = `${documentId}:${++request}`;
    return new Promise((resolve, reject) => {
      // The shell discards replies addressed to the previous URL.
      const signal = addressSignal();
      const stop = () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", canceled);
        window.removeEventListener("torrplay-remote-player-response", receive);
      };
      const canceled = () => {
        stop();
        reject(new RemoteNavigation());
      };
      signal.addEventListener("abort", canceled);
      const timer = setTimeout(
        () => {
          stop();
          reject(new Error("Remote player request timed out"));
        },
        command.action === "stop" || command.action === "prepare"
          ? 23_000
          : REMOTE_COMMAND_TIMEOUT_MS,
      );
      const receive = (event: Event) => {
        const reply = JSON.parse((event as CustomEvent<string>).detail) as {
          id: string;
          ok: boolean;
          value: T;
          error?: { required_player_settings_version: number } | null;
        };
        if (reply.id !== id) return;
        stop();
        if (reply.ok) resolve(reply.value);
        else
          reject(
            Object.assign(new Error("Remote player request was rejected"), {
              required_player_settings_version: reply.error?.required_player_settings_version,
            }),
          );
      };
      window.addEventListener("torrplay-remote-player-response", receive);
      window.dispatchEvent(
        new CustomEvent("torrplay-remote-player-request", {
          detail: JSON.stringify({ id, ...command }),
        }),
      );
    });
  };
  const invoke: InvokeChoice = async (choice, before) => {
    if (choice.action === "options" || choice.action === "set") {
      return send<Options>(choice);
    }
    if (choice.action === "stop") return send<Options>({ action: "stop" });
    if (choice.action === "invalidate") {
      return send<Options>({ action: "invalidate", sign_out: choice.sign_out ?? false });
    }
    if (choice.action !== "launch") return send<Options>({ action: "options" });
    if (choice.player === "built_in") {
      await before?.();
      return send<Options>({ action: "stop" });
    }
    const { credential, ...target } = choice.target;
    const address = addressSignal();
    const visit = location.visit;
    const checkCurrent = () => {
      if (
        address.aborted ||
        location.visit !== visit ||
        playerChoice.changingIdentity ||
        profiles.current?.id !== target.profile_id ||
        session.token !== credential
      )
        throw new Error("Playback request changed");
    };
    const expires = performance.now() + HANDOFF_TIMEOUT_MS;
    const { generation } = await send<Pick<Options, "generation">>({ action: "options" });
    checkCurrent();
    const http = playbackHttp(credential);
    const abort = new AbortController();
    const timer = setTimeout(() => abort.abort(), expires - performance.now());
    let grant: string;
    try {
      const reply = await http.POST("/api/v1/native-playback-grants", {
        body: target,
        signal: AbortSignal.any([address, abort.signal]),
      });
      if (abort.signal.aborted || performance.now() >= expires)
        throw new Error("Playback handoff timed out");
      grant = unwrap(reply).grant;
    } finally {
      clearTimeout(timer);
    }
    checkCurrent();
    const reserved = await send<{ focused: true } | { reservation: number }>({
      action: "reserve",
      deadline_unix_ms:
        Date.now() + Math.min(REMOTE_COMMAND_TIMEOUT_MS, Math.floor(expires - performance.now())),
      grant,
      generation,
    });
    if ("focused" in reserved) {
      await before?.(true);
      return send<Options>({ action: "options" });
    }
    const { reservation } = reserved;
    const operation = (action: string) => ({ action, reservation });
    let preload = $state<PreloadProgress>();
    let canceled = false;
    const cancel = () => {
      if (canceled) return;
      canceled = true;
      void send(operation("cancel")).catch(() => {});
    };
    const preparation: LaunchPreparation = {
      begin: async () => {
        await send(operation("prepare"));
      },
      finish: async () => {
        // Metadata and recovery, the native 120-second preload, then
        // final validation and startup each get a separate time budget.
        let deadline = performance.now() + 120_000;
        let sawPreload = false;
        while (!canceled && performance.now() < deadline) {
          const status = await send<{
            active: boolean;
            ready: boolean;
            preload?: PreloadProgress | null;
          }>(operation("status"));
          if (canceled) throw new Error("Playback canceled");
          if (status.ready) return;
          if (!status.active) throw new Error("Remote playback stopped before launch");
          if (!sawPreload && status.preload) {
            sawPreload = true;
            deadline = performance.now() + 130_000;
          } else if (preload && !status.preload) {
            deadline = performance.now() + 60_000;
          }
          preload = status.preload ?? undefined;
          await new Promise((resolve) => setTimeout(resolve, 250));
        }
        throw new Error("Remote playback did not start");
      },
      desktop: {
        get current() {
          return preload;
        },
        skip: () => {
          void send(operation("skip")).catch(() => {});
        },
        cancel,
      },
    };
    try {
      // A reload must be able to distinguish a lost bridge from a first launch.
      sessionStorage.setItem(NATIVE_ACTIVE, "1");
      if (sessionStorage.getItem(NATIVE_ACTIVE) !== "1")
        throw new Error("Playback marker unavailable");
      if (before) await before(false, preparation);
      else {
        await preparation.begin();
        await preparation.finish();
      }
      if (canceled) throw new Error("Playback canceled");
      return await send<Options>(operation("accept"));
    } catch (error) {
      cancel();
      throw error;
    }
  };
  return Object.assign(invoke, { playbackAction: () => invoke });
}

const remotePlayback = !demo && !window.__TORRPLAY_PLAYER_CHOICE__ ? remoteChoice() : undefined;
if (remotePlayback) window.__TORRPLAY_PLAYER_CHOICE__ = remotePlayback;

export const playerChoice = $state({
  supported: !demo && typeof window.__TORRPLAY_PLAYER_CHOICE__ === "function",
  remote: remotePlayback !== undefined,
  options: undefined as Options | undefined,
  optionsFailed: false,
  pending: false,
  preparing: undefined as ExternalPreparation | undefined,
  reservingVisit: undefined as number | undefined,
  changingIdentity: false,
  explicitInvalidations: 0,
  explicitSignOuts: 0,
  failed: false,
  holdAfterFailure: false,
  unconfirmed: false,
});

export async function confirmInstalledStop(): Promise<boolean> {
  const visit = location.visit;
  const generation = playerChoice.options?.generation;
  const profile = profiles.current?.id;
  const credential = session.token;
  const stopped = await requestConfirmation(t().playerChoice.stopInstalled, t().common.play);
  return (
    stopped &&
    !playerChoice.changingIdentity &&
    location.visit === visit &&
    playerChoice.options?.generation === generation &&
    profiles.current?.id === profile &&
    session.token === credential
  );
}

let choiceRequest = 0;
let appliedChoiceRequest = 0;

export async function updateChoice(
  choice: Choice,
  before?: PlaybackHandoff,
  invoke: InvokeChoice | undefined = window.__TORRPLAY_PLAYER_CHOICE__,
): Promise<void> {
  if (playerChoice.supported) {
    const request = ++choiceRequest;
    const identity = identityChanges;
    let next;
    try {
      next = await invoke?.(choice, before);
    } catch (error) {
      // The next poll will rediscover options for the new URL.
      if (choice.action === "options" && error instanceof RemoteNavigation) return;
      // Discovery only proves that the adapter script loaded. Once the
      // bridge has answered, native playback may need an explicit stop.
      if (playerChoice.remote && choice.action === "options" && !playerChoice.options) {
        if (!mayHaveNativePlayback()) {
          playerChoice.supported = false;
          playerChoice.remote = false;
          return;
        }
        playerChoice.optionsFailed = true;
      }
      throw error;
    }
    if (!playerChoice.supported) return;
    // An unrelated launch can be declined while another player is pending.
    if (next === null) return;
    if (next && "suspended_writer" in next) {
      if (choice.action === "recover") {
        if (
          identity !== identityChanges ||
          profiles.current?.id !== choice.profile_id ||
          session.token !== choice.credential
        )
          return;
      }
      if (latestBuiltInWatch?.writer === next.suspended_writer) latestBuiltInWatch.readOnly = true;
      return;
    }
    const current = playerChoice.options;
    if (next) playerChoice.optionsFailed = false;
    if (!next || !current) {
      if (remotePlayback && next && !playerChoice.pending) rememberNativePlayback(next.external);
      playerChoice.options = next;
      appliedChoiceRequest = request;
      return;
    }
    // A slow poll can return after the launch or invalidation it overlapped.
    const freshStatus =
      next.generation > current.generation ||
      (next.generation === current.generation && request >= appliedChoiceRequest);
    const status = freshStatus ? next : current;
    // A poll can capture old settings while a save is in progress.
    const preferences =
      next.preferences_revision === current.preferences_revision
        ? status
        : next.preferences_revision > current.preferences_revision
          ? next
          : current;
    if (freshStatus) {
      appliedChoiceRequest = request;
      if (remotePlayback && !playerChoice.pending) rememberNativePlayback(next.external);
    }
    if (status !== preferences) {
      playerChoice.options = {
        ...status,
        player: preferences.player,
        preferences_revision: preferences.preferences_revision,
        installed: preferences.installed,
        installed_configured: preferences.installed_configured,
        torrplayer_buffer: preferences.torrplayer_buffer,
      };
    } else if (freshStatus) {
      playerChoice.options = next;
    }
  }
}

/** A starting external player can accept another request for the same file. */
export function launchPending(player?: Player): boolean {
  return (
    playerChoice.pending ||
    (playerChoice.options?.launch_pending === true &&
      !(player === "installed" && playerChoice.options.installed_starting)) ||
    (player !== "torrplay" && playerChoice.options?.torrplay_starting === true)
  );
}

export function preservingOutgoingPlayback(visit = location.visit): boolean {
  return playerChoice.reservingVisit === visit;
}

let builtInSaves = Promise.resolve();
const finalRemoteSaves = new SvelteSet<string>();
type SaveOutcome = true | { expectedRevision: string | undefined; expiresAt: number };
const pendingBuiltInSaves = new SvelteMap<
  string,
  { credential: string | undefined; settled: Promise<SaveOutcome> }
>();
type Checkpoint = Pick<Schemas["ProgressCheckpointRequest"], "checkpoint_id" | "progress">;
interface BuiltInWatch {
  routeVisit: number;
  writer: number;
  retired: boolean;
  readOnly: boolean;
}
export interface WatchProgress {
  viewed: boolean;
  checkpoint?: PlayTarget & {
    identity: Promise<void>;
    revision: string;
    watch: BuiltInWatch;
    pending?: Checkpoint;
    confirmed?: Checkpoint;
  };
}
let builtInWriter = 0;
let latestBuiltInWatch: BuiltInWatch | undefined;
let identityChanges = Promise.resolve();
const HANDOFF_TIMEOUT_MS = 15_000;
const BUILT_IN_PROGRESS_TIMEOUT_MS = 5_000;
const BUILT_IN_UNCERTAIN_SAVE_WINDOW_MS = 30_000;
// The shell gives the same reservation 20 seconds to dispatch after preparation.
const DISPATCH_MS = 20_000;

let cancelStalePreparation: (() => void) | undefined;

export function checkLaunchPreparation(): void {
  cancelStalePreparation?.();
}

/** Use the saved start as an estimate; the native session still resolves progress at launch. */
async function savedResumeOffset(
  http: ReturnType<typeof createHttp>,
  { profile_id, torrent_id, file_id }: PlayTarget,
  cancellation: AbortSignal,
): Promise<number | undefined> {
  const signal = AbortSignal.any([cancellation, AbortSignal.timeout(1_000)]);
  try {
    const [file, progress] = await Promise.all([
      http
        .GET("/api/v1/torrents/{torrent_id}/files/{file_id}", {
          params: { path: { torrent_id, file_id } },
          signal,
        })
        .then(unwrap),
      http
        .GET("/api/v1/profiles/{profile_id}/torrents/{torrent_id}/progress/{file_id}", {
          params: { path: { profile_id, torrent_id, file_id } },
          signal,
        })
        .then(unwrap),
    ]);
    return resumeOffset(progress.position_seconds, progress.duration_seconds, file.size_bytes);
  } catch {
    return undefined;
  }
}

async function checkPlayable(
  http: ReturnType<typeof createHttp>,
  torrent_id: string,
  file_id: string,
  signal: AbortSignal,
): Promise<void> {
  const torrentPath = { params: { path: { torrent_id } }, cache: "no-store" as const, signal };
  const [torrent, configuration] = await Promise.all([
    http.GET("/api/v1/torrents/{torrent_id}", torrentPath).then(unwrap),
    http.GET("/api/v1/torrents/{torrent_id}/configuration", torrentPath).then(unwrap),
    http
      .GET("/api/v1/torrents/{torrent_id}/files/{file_id}", {
        ...torrentPath,
        params: { path: { torrent_id, file_id } },
      })
      .then(unwrap),
  ]);
  if (
    configuration.desired_state !== "started" ||
    (torrent.observed_state !== "downloading" && torrent.observed_state !== "in_grace")
  ) {
    throw new Error("The torrent does not admit playback");
  }
}

export function hasUnconfirmedBuiltInCheckpoint(progress: WatchProgress): boolean {
  const state = progress.checkpoint;
  return state?.pending !== undefined && state.identity === identityChanges;
}

export function builtInSavingSuspended(progress: WatchProgress): boolean {
  const state = progress.checkpoint;
  return (
    state?.watch.readOnly === true &&
    state.identity === identityChanges &&
    state.credential === session.token &&
    state.profile_id === profiles.current?.id
  );
}

function hasUnconfirmedBuiltInCompletion(progress: WatchProgress): boolean {
  const state = progress.checkpoint;
  if (!state?.pending || state.identity !== identityChanges) return false;
  const { position_seconds, duration_seconds } = state.pending.progress;
  return Math.round(position_seconds * 1000) * 10 >= Math.round(duration_seconds * 1000) * 9;
}

async function builtInProgressSnapshot(http: Http, target: Omit<PlayTarget, "credential">) {
  return unwrap(
    await http.GET(
      "/api/v1/profiles/{profile_id}/torrents/{torrent_id}/progress/{file_id}/snapshot",
      {
        params: { path: target },
        signal: AbortSignal.timeout(BUILT_IN_PROGRESS_TIMEOUT_MS),
      },
    ),
  );
}

export async function readBuiltInProgress(
  profile_id: string,
  torrent_id: string,
  file_id: string,
  progress: WatchProgress,
  routeVisit = location.visit,
) {
  const watch = $state({ routeVisit, writer: ++builtInWriter, retired: false, readOnly: false });
  if (!remotePlayback && latestBuiltInWatch?.routeVisit === routeVisit)
    latestBuiltInWatch.retired = true;
  latestBuiltInWatch = watch;
  const credential = session.token;
  const identity = identityChanges;
  const target = { profile_id, torrent_id, file_id };
  const key = JSON.stringify(target);
  const predecessor = untrack(() => pendingBuiltInSaves.get(key));
  let predecessorOutcome: SaveOutcome | undefined = true;
  if (predecessor && predecessor.credential === credential) {
    let timer: number | undefined;
    try {
      const deadline = new Promise<undefined>((resolve) => {
        timer = window.setTimeout(resolve, BUILT_IN_PROGRESS_TIMEOUT_MS);
      });
      predecessorOutcome = await Promise.race([predecessor.settled, deadline]);
    } finally {
      clearTimeout(timer);
    }
    if (identityChanges !== identity || session.token !== credential || watch.retired)
      throw new Error("Playback request changed");
  }
  const http = playbackHttp(credential);
  let snapshot;
  try {
    snapshot = await builtInProgressSnapshot(http, target);
  } catch (error) {
    if (error instanceof ApiError && error.status < 500) throw error;
    snapshot = await builtInProgressSnapshot(http, target);
  }
  if (predecessorOutcome === undefined) {
    watch.readOnly = true;
  } else if (predecessorOutcome !== true) {
    const { expectedRevision, expiresAt } = predecessorOutcome;
    // A delayed checkpoint cannot commit after its expected revision changes.
    watch.readOnly =
      performance.now() < expiresAt &&
      (expectedRevision === undefined || snapshot.revision === expectedRevision);
    if (!watch.readOnly && pendingBuiltInSaves.get(key) === predecessor)
      pendingBuiltInSaves.delete(key);
  }
  progress.checkpoint = {
    ...target,
    credential,
    identity,
    revision: snapshot.revision,
    watch,
  };
  if (identityChanges === identity && session.token === credential && latestBuiltInWatch === watch)
    playerChoice.unconfirmed = false;
  return snapshot.progress ?? undefined;
}

export function saveBuiltIn(
  torrent_id: string,
  file_id: string,
  sample: Sample,
  visit: number,
  progress?: WatchProgress,
  keepalive = false,
  pagehide = false,
): Promise<void> | undefined {
  const profile_id = profiles.current?.id;
  const credential = session.token;
  const outgoing = preservingOutgoingPlayback(visit);
  if (
    !validSample(sample) ||
    !profile_id ||
    playerChoice.changingIdentity ||
    (playerChoice.pending && !outgoing) ||
    (playerChoice.options?.external && !outgoing)
  )
    return;
  const identity = identityChanges;
  const target = { profile_id, torrent_id, file_id };
  const key = JSON.stringify(target);
  const baseline = progress?.checkpoint;
  if (baseline?.watch.readOnly) return;
  const predecessor = untrack(() => pendingBuiltInSaves.get(key));
  const final = !!remotePlayback && pagehide;
  if (remotePlayback && finalRemoteSaves.has(key)) return;
  if (final) finalRemoteSaves.add(key);
  const current = () =>
    !playerChoice.changingIdentity &&
    identityChanges === identity &&
    profiles.current?.id === profile_id &&
    session.token === credential &&
    (!remotePlayback || final || !finalRemoteSaves.has(key)) &&
    (keepalive || baseline?.watch.retired !== true);

  const active = () => current() && baseline?.watch === latestBuiltInWatch;
  const save = async (): Promise<SaveOutcome | undefined> => {
    if (!current() || baseline?.watch.readOnly) return undefined;
    let submitted = false;
    let expectedRevision: string | undefined;
    try {
      if (
        !progress ||
        !baseline ||
        baseline.identity !== identity ||
        baseline.credential !== credential ||
        baseline.profile_id !== profile_id ||
        baseline.torrent_id !== torrent_id ||
        baseline.file_id !== file_id
      ) {
        throw new Error("No progress revision for this playback session");
      }
      // Preserve the replay position if completion already committed.
      // The server resets the position when this save first marks the file viewed.
      const completing = hasUnconfirmedBuiltInCompletion(progress);
      const update = {
        position_seconds: sample.position,
        duration_seconds: sample.duration,
        viewed: progress.viewed || completing,
      };
      if (remotePlayback) {
        const http = playbackHttp(credential);

        const matchesSample = (checkpoint?: Checkpoint) =>
          checkpoint?.progress.position_seconds === sample.position &&
          checkpoint.progress.duration_seconds === sample.duration;
        // The prior save may have succeeded while this flush waited in the queue.
        if (!baseline.pending && matchesSample(baseline.confirmed)) return true;
        const previous = baseline.pending;
        const sameSample = matchesSample(previous);
        const writeCheckpoint = async (checkpoint: Checkpoint, after?: Checkpoint) => {
          const expected_revision = baseline.revision;
          submitted = true;
          expectedRevision = after ? undefined : expected_revision;
          const reply = await http.PUT(
            "/api/v1/profiles/{profile_id}/torrents/{torrent_id}/progress/{file_id}",
            {
              params: { path: target },
              body: { expected_revision, ...checkpoint, ...(after && { after }) },
              keepalive: keepalive || final,
              ...(!final && { signal: AbortSignal.timeout(BUILT_IN_PROGRESS_TIMEOUT_MS) }),
            },
          );
          let saved;
          try {
            saved = unwrap(reply);
          } catch (error) {
            if (error instanceof ApiError && error.type === "stale-progress-save") {
              baseline.watch.readOnly = true;
              delete baseline.pending;
            }
            if (error instanceof ApiError && [400, 422].includes(error.status)) {
              // Invalid input cannot commit. Leave later samples free to use the same revision.
              delete baseline.pending;
              if (checkpoint === previous && !sameSample) return;
              submitted = false;
            }
            throw error;
          }
          if (!saved.revision) throw new Error("Missing committed progress revision");
          if (!current()) return;
          baseline.revision = saved.revision;
          baseline.confirmed = checkpoint;
          delete baseline.pending;
          progress.viewed = saved.viewed;
        };
        if (!final && previous) {
          await writeCheckpoint(previous);
          if (sameSample) {
            if (active()) playerChoice.unconfirmed = false;
            return true;
          }
          if (!current()) return true;
          update.viewed = progress.viewed;
        }
        const checkpoint_id = Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) =>
          byte.toString(16).padStart(2, "0"),
        ).join("");
        const checkpoint = { checkpoint_id, progress: update };
        if (final) {
          await writeCheckpoint(checkpoint, previous);
        } else {
          baseline.pending = checkpoint;
          await writeCheckpoint(checkpoint);
        }
      } else {
        submitted = true;
        const result = await window.__TORRPLAY_PLAYER_CHOICE__?.({
          action: "save_built_in",
          visit: baseline.watch.writer,
          expected_revision: baseline.revision,
          target: { ...target, credential },
          terminal: sample.position >= sample.duration,
          sample: update,
        });
        if (
          result &&
          "suspended_writer" in result &&
          result.suspended_writer === baseline.watch.writer
        ) {
          // An empty journal does not make this watch's revision safe again.
          baseline.watch.readOnly = true;
          return true;
        }
      }
      if (active()) playerChoice.unconfirmed = false;
      return true;
    } catch (error) {
      if (active()) playerChoice.unconfirmed = true;
      // The local bridge times out before dispatch if the page isn't bound.
      // Preserve any predecessor, but this sample cannot commit later.
      if (
        !submitted ||
        (!remotePlayback && error instanceof DOMException && error.name === "TimeoutError")
      )
        return undefined;
      if (error instanceof ApiError && error.type === "stale-progress-save") return true;
      return { expectedRevision, expiresAt: performance.now() + BUILT_IN_UNCERTAIN_SAVE_WINDOW_MS };
    }
  };
  const attempt = final ? save() : builtInSaves.then(save);
  const saved = attempt.then(() => {});
  const settled = attempt.then(
    (outcome) =>
      outcome ??
      (predecessor && predecessor.credential === credential ? predecessor.settled : true),
  );
  const pending = { credential, settled };
  pendingBuiltInSaves.set(key, pending);
  void settled.then((outcome) => {
    const forget = () => {
      if (pendingBuiltInSaves.get(key) === pending) pendingBuiltInSaves.delete(key);
    };
    if (outcome === true) forget();
    else window.setTimeout(forget, Math.max(0, outcome.expiresAt - performance.now()));
  });
  builtInSaves = final ? Promise.all([builtInSaves, saved]).then(() => {}) : saved;
  return saved;
}

export function availablePlayers(): Player[] {
  const options = playerChoice.options;
  return [
    "built_in",
    ...(options?.torrplay ? (["torrplay"] as const) : []),
    ...(options?.installed ? (["installed"] as const) : []),
  ];
}

export function playerLabel(player: Player): string {
  const labels = t().playerChoice;
  switch (player) {
    case "built_in":
      return labels.builtIn;
    case "torrplay":
      return labels.torrplay;
    case "installed":
      return playerChoice.options?.installed ?? labels.installed;
  }
}

let selection = $state<{ visit: number; path: string; player: Player }>();

export function selectedPlaybackPlayer(path: string): Player | undefined {
  return selection?.visit === location.visit &&
    selection.path === path &&
    availablePlayers().includes(selection.player)
    ? selection.player
    : undefined;
}

export function selectPlaybackPlayer(path: string, player: Player | undefined): void {
  selection = player ? { visit: location.visit, path, player } : undefined;
}

export function followPlaybackAction(path: string, useSelection: boolean): boolean {
  const selected = useSelection ? selectedPlaybackPlayer(path) : undefined;
  if (!selected) return explicitPlayback(path);
  const choice = selection;
  return explicitPlayback(path, selected, undefined, undefined, () => {
    if (selection === choice) selection = undefined;
  });
}

export function explicitPlayback(
  path: string,
  player?: Player,
  handoff?: () => OutgoingPlayback,
  invoke?: InvokeChoice,
  onAccepted?: () => void,
  onLaunched?: () => void,
  installedStopConfirmed = false,
): boolean {
  if (!playerChoice.supported) return false;
  if (playerChoice.pending || playerChoice.changingIdentity) return true;
  const target = match(pagePath(path));
  const { torrent_id, file_id } = target?.params ?? {};
  const profile_id = profiles.current?.id;
  if (!torrent_id || !file_id || !profile_id) return false;
  const credential = session.token;
  const playTarget = { profile_id, torrent_id, file_id, credential };
  const visit = location.visit;
  const address = remotePlayback && addressSignal();
  const sameAction = () =>
    !address?.aborted &&
    location.visit === visit &&
    !playerChoice.changingIdentity &&
    profiles.current?.id === profile_id &&
    session.token === credential;
  const current = playerChoice.options;
  // The saved-choice lookup and the stop prompt can outlast the click's activation.
  const authorized =
    invoke ??
    (!current || current.installed_active
      ? window.__TORRPLAY_PLAYER_CHOICE__?.playbackAction()
      : undefined);
  if (!current) {
    playerChoice.pending = true;
    void updateChoice({ action: "options" })
      .finally(() => (playerChoice.pending = false))
      .then(() => {
        if (!sameAction()) return;
        if (playerChoice.supported && !playerChoice.options)
          throw new Error("Player options are unavailable");
        if (!explicitPlayback(path, player, handoff, authorized, onAccepted, onLaunched)) {
          navigatePlayback(path);
        }
      })
      .catch(() => {
        if (!sameAction()) return;
        playerChoice.failed = true;
        playerChoice.holdAfterFailure = !handoff;
        if (!handoff) navigate(path);
      });
    return true;
  }
  const selected = player ?? current.player;
  if (launchPending(selected)) return true;
  const needsStop =
    current.installed_active && !(selected === "installed" && current.installed_starting);
  if (needsStop && !installedStopConfirmed) {
    void confirmInstalledStop().then((stopped) => {
      if (stopped)
        explicitPlayback(path, selected, handoff, authorized, onAccepted, onLaunched, true);
    });
    return true;
  }
  if (selected === "built_in" && !current.external) {
    onAccepted?.();
    return false;
  }
  playerChoice.reservingVisit = selected !== "built_in" && handoff ? visit : undefined;
  playerChoice.pending = true;
  const expires = performance.now() + HANDOFF_TIMEOUT_MS;
  let handingOff = false;
  let acknowledged = false;
  let acknowledgementTimer: ReturnType<typeof setTimeout> | undefined;
  const timeout = () => new Error("Playback handoff timed out");
  const acknowledgement = new Promise<never>((_, reject) => {
    acknowledgementTimer = setTimeout(() => reject(timeout()), HANDOFF_TIMEOUT_MS);
  });

  let preload: PlaybackPreload | undefined;
  let preparedForDispatch = false;
  let dismissed = false;
  let restoreAfterCancel: (() => void) | undefined;

  async function ready(
    joined = false,
    preparation?: LaunchPreparation,
  ): Promise<number | undefined> {
    const remaining = expires - performance.now();
    if (remaining <= 0) throw timeout();
    if (!sameAction()) throw new Error("Playback request changed");
    acknowledged = true;
    clearTimeout(acknowledgementTimer);
    playerChoice.failed = false;
    playerChoice.holdAfterFailure = false;
    onAccepted?.();
    if (joined) {
      playerChoice.reservingVisit = undefined;
      return;
    }
    let handoffTimer: ReturnType<typeof setTimeout> | undefined;
    const deadline = new Promise<never>((_, reject) => {
      handoffTimer = setTimeout(() => reject(timeout()), remaining);
    });
    try {
      const outgoing = selected === "built_in" ? undefined : handoff?.();
      handingOff = !!outgoing;
      restoreAfterCancel = outgoing?.onCancel;
      playerChoice.reservingVisit = undefined;
      await Promise.race([Promise.all([builtInSaves, outgoing?.release]), deadline]);
      if (!sameAction()) throw new Error("Playback request changed");
      if (performance.now() >= expires) throw timeout();
      clearTimeout(handoffTimer);
      if (preparation) await prepareExternal(preparation, outgoing);
      return outgoing?.startAt;
    } finally {
      clearTimeout(handoffTimer);
    }
  }
  async function prepareExternal(
    preparation: LaunchPreparation,
    outgoing: OutgoingPlayback | undefined,
  ): Promise<void> {
    if (preparation.desktop) {
      const desktop = preparation.desktop;
      const cancel = () => {
        dismissed = true;
        desktop.cancel();
      };
      cancelStalePreparation = () => {
        if (!sameAction()) cancel();
      };
      window.addEventListener("pagehide", cancel);
      try {
        await preparation.begin();
        if (!sameAction()) throw new Error("Playback request changed");
        playerChoice.preparing = {
          torrentId: playTarget.torrent_id,
          fileId: playTarget.file_id,
          preload: desktop,
          cancel,
        };
        await preparation.finish();
        preparedForDispatch = true;
      } finally {
        window.removeEventListener("pagehide", cancel);
        cancelStalePreparation = undefined;
        playerChoice.preparing = undefined;
      }
      return;
    }
    await preparation.begin();
    if (!sameAction()) throw new Error("Playback request changed");
    // Capture the original credential so even late cancellation goes to the same server and identity.
    const { torrent_id, file_id } = playTarget;
    const http = playbackHttp(credential);
    const abort = new AbortController();
    const cancel = () => {
      if (preparedForDispatch) return;
      abort.abort();
      preload?.abandon();
    };
    cancelStalePreparation = () => {
      if (!sameAction()) cancel();
    };
    window.addEventListener("pagehide", cancel);
    try {
      let offset: number | Promise<number | undefined> | undefined;
      if (selected === "torrplay") {
        offset =
          outgoing?.startAt === undefined
            ? savedResumeOffset(http, playTarget, abort.signal)
            : outgoing.offset;
      }
      preload = new PlaybackPreload(httpBackend(http), torrent_id, file_id, offset, true);
      playerChoice.preparing = {
        torrentId: torrent_id,
        fileId: file_id,
        preload,
        cancel: () => {
          dismissed = true;
          cancel();
        },
      };
      await preload.waiting;
      playerChoice.preparing = undefined;
      if (!sameAction() || abort.signal.aborted) throw new Error("Playback request changed");
      await preparation.finish();
      const dispatchSignal = AbortSignal.any([abort.signal, AbortSignal.timeout(DISPATCH_MS)]);
      await checkPlayable(http, torrent_id, file_id, dispatchSignal);
      if (!sameAction() || dispatchSignal.aborted) throw new Error("Playback request changed");
      preparedForDispatch = true;
    } finally {
      if (!preparedForDispatch) abort.abort();
      window.removeEventListener("pagehide", cancel);
      cancelStalePreparation = undefined;
      playerChoice.preparing = undefined;
    }
  }

  const launched = updateChoice(
    {
      action: "launch",
      player: selected,
      generation: current.generation,
      stopped_installed: needsStop && installedStopConfirmed,
      target: playTarget,
    },
    ready,
    authorized,
  );
  void Promise.race([launched, acknowledgement])
    .then(() => {
      if (!sameAction()) return;
      if (selected === "built_in") navigatePlayback(path);
      else if (acknowledged) onLaunched?.();
    })
    .catch(async (error: unknown) => {
      if (!preparedForDispatch || (error instanceof Error && error.name === "LaunchRejected")) {
        preload?.abandon();
      }
      if (dismissed || !sameAction()) return;
      // A failed acknowledgement can leave an outstanding installed-player
      // handoff. Refresh it before offering to start built-in playback.
      if (acknowledged) await updateChoice({ action: "options" }).catch(() => {});
      if (!sameAction()) return;
      playerChoice.failed = true;
      playerChoice.holdAfterFailure = handingOff || !handoff;
      if (playerChoice.holdAfterFailure) navigate(path);
    })
    .finally(() => {
      clearTimeout(acknowledgementTimer);
      playerChoice.reservingVisit = undefined;
      playerChoice.pending = false;
      if (dismissed && sameAction()) restoreAfterCancel?.();
    });
  return true;
}

/** Invalidate pending launches. Ready remote playback may survive a profile switch. */
export async function changePlaybackIdentity<T>(
  change: () => Promise<T>,
  signOut = false,
): Promise<T> {
  if (!playerChoice.supported) return change();
  selection = undefined;
  playerChoice.changingIdentity = true;
  // An admitted write still owns its place when the same profile reopens.
  if (signOut) pendingBuiltInSaves.clear();
  if (remotePlayback) builtInSaves = Promise.resolve();
  const next = identityChanges.then(async () => {
    await updateChoice({ action: "invalidate", sign_out: signOut });
    playerChoice.explicitInvalidations++;
    if (signOut) playerChoice.explicitSignOuts++;
    return change();
  });
  const settled = next.then(
    () => {},
    () => {},
  );
  identityChanges = settled;
  try {
    return await next;
  } finally {
    if (identityChanges === settled) playerChoice.changingIdentity = false;
  }
}

/** Keeps the user's Play action while the Add page is waiting for file metadata. */
export function playbackAction(
  open: (path: string) => void,
  retainTorrent: () => void,
): (path: string) => void {
  const invoke = window.__TORRPLAY_PLAYER_CHOICE__?.playbackAction();
  const profile = profiles.current?.id;
  const credential = session.token;
  const player = playerChoice.options?.player;
  const generation = playerChoice.options?.generation;
  const launch: InvokeChoice | undefined =
    invoke &&
    ((choice, before) => {
      retainTorrent();
      return invoke(choice, before);
    });
  return (path) => {
    if (
      invoke &&
      (profiles.current?.id !== profile ||
        session.token !== credential ||
        (generation !== undefined && playerChoice.options?.generation !== generation))
    )
      return;
    if (!explicitPlayback(path, player, undefined, launch)) open(path);
  };
}
