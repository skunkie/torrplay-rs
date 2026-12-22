// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { createHttp, unwrap } from "../api/http";
import { httpBackend, type Progress } from "../backend";
import { requestConfirmation } from "../confirmation.svelte";
import { t } from "../i18n/index.svelte";
import { location, navigate, navigatePlayback } from "../navigation.svelte";
import { profiles } from "../profile.svelte";
import { demo, match, pagePath } from "../routes";
import { session } from "../session.svelte";
import { PlaybackPreload, resumeOffset } from "./preload.svelte";
import type { Sample } from "./progress";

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
  unconfirmed: boolean;
  saving_stopped: boolean;
}

type Choice =
  | { action: "options" | "pick_application" | "clear_application" | "invalidate" }
  | { action: "set"; player: Player }
  | { action: "set_torrplayer_buffer"; preset: TorrPlayerBuffer }
  | { action: "stop"; stopped_installed: boolean }
  | { action: "recover"; profile_id: string; credential: string | undefined }
  | { action: "promoted"; torrent_id: string; info_hash: string }
  | { action: "resume_built_in"; target: PlayTarget }
  | {
      action: "save_built_in";
      writer: number;
      sequence: number;
      target: PlayTarget;
      terminal: boolean;
      preceding: ViewedSample | undefined;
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
interface Resume {
  progress: Progress | null;
  writer: number | null;
}
interface Recovered {
  recovery: { pending: boolean; previous_failed: boolean; suspended_writer: number | null };
}
type InvokeChoice = (
  choice: Choice,
  before?: PlaybackHandoff,
) => Promise<Options | Resume | Recovered | null>;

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
  preload: PlaybackPreload;
  cancel: () => void;
}

export const playerChoice = $state({
  supported: !demo && typeof window.__TORRPLAY_PLAYER_CHOICE__ === "function",
  options: undefined as Options | undefined,
  pending: false,
  preparing: undefined as ExternalPreparation | undefined,
  reservingVisit: undefined as number | undefined,
  changingIdentity: false,
  failed: false,
  holdAfterFailure: false,
  unconfirmed: false,
  suspendedWriter: undefined as number | undefined,
  previousSaveFailed: false,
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

let playbackIdentity = 0;

function currentIdentity(profile: string, credential: string | undefined) {
  const identity = playbackIdentity;
  return () =>
    identity === playbackIdentity &&
    !playerChoice.changingIdentity &&
    profile === profiles.current?.id &&
    credential === session.token;
}

let choiceRequest = 0;
let appliedChoiceRequest = 0;
let lastResume: Resume | undefined;

export async function updateChoice(
  choice: Choice,
  before?: PlaybackHandoff,
  invoke: InvokeChoice | undefined = window.__TORRPLAY_PLAYER_CHOICE__,
): Promise<void> {
  if (playerChoice.supported) {
    const request = ++choiceRequest;
    if (choice.action === "invalidate") {
      playbackIdentity++;
      lastResume = undefined;
      playerChoice.unconfirmed = false;
      playerChoice.suspendedWriter = undefined;
      playerChoice.previousSaveFailed = false;
      pendingWriter = undefined;
    }
    const watch = lastResume;
    const save = latestSave;
    const currentRecovery =
      choice.action === "recover"
        ? currentIdentity(choice.profile_id, choice.credential)
        : undefined;
    const next = await invoke?.(choice, before).catch((failure: unknown) => {
      if (currentRecovery && !currentRecovery()) return null;
      throw failure;
    });
    // An unrelated launch can be declined while another player is pending.
    if (next === null || (next && "writer" in next)) return;
    if (next && "recovery" in next) {
      if (currentRecovery?.()) {
        const { pending, previous_failed, suspended_writer } = next.recovery;
        // A poll can finish after another watch opens or a new save starts.
        if (watch === lastResume && save === latestSave) playerChoice.unconfirmed = pending;
        if (suspended_writer !== null) {
          if (watch !== lastResume && suspended_writer !== lastResume?.writer)
            playerChoice.previousSaveFailed = true;
          else playerChoice.suspendedWriter = suspended_writer;
        }
        if (previous_failed) playerChoice.previousSaveFailed = true;
      }
      return;
    }
    const current = playerChoice.options;
    if (!next || !current) {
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
    if (freshStatus) appliedChoiceRequest = request;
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
let identityChanges = Promise.resolve();
const HANDOFF_TIMEOUT_MS = 15_000;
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

/** Serialize opening a watch behind the outgoing writer, even on a same-file return. */
export async function resumeBuiltIn(
  profile_id: string,
  torrent_id: string,
  file_id: string,
  visit: number,
): Promise<Resume> {
  const credential = session.token;
  const current = currentIdentity(profile_id, credential);
  const resume = builtInSaves.then(async () => {
    if (visit !== location.visit || !current()) throw new Error("Playback identity changed");
    const result = await window.__TORRPLAY_PLAYER_CHOICE__?.({
      action: "resume_built_in",
      target: { profile_id, torrent_id, file_id, credential },
    });
    if (!current()) throw new Error("Playback identity changed");
    if (!result || !("writer" in result)) throw new Error("Missing progress snapshot");
    if (playerChoice.suspendedWriter !== undefined) playerChoice.previousSaveFailed = true;
    playerChoice.suspendedWriter = undefined;
    pendingWriter = undefined;
    lastResume = result;
    playerChoice.unconfirmed = result.writer === null;
    return result;
  });
  builtInSaves = resume.then(
    () => {},
    () => {},
  );
  return resume;
}

interface ViewedSample {
  sequence: number;
  position_seconds: number;
  duration_seconds: number;
}
let queued:
  | { writer: number; sample: Sample; sequence: number; preceding: ViewedSample | undefined }
  | undefined;
let latestSave = 0;
let lastViewed: (ViewedSample & { writer: number }) | undefined;
let pendingWriter: number | undefined;

/** A pause or hide can enqueue the same position the page closes on. */
export function needsFinalSave(writer: number | null): boolean {
  return writer !== null && pendingWriter === writer;
}

export function saveBuiltIn(
  torrent_id: string,
  file_id: string,
  sample: Sample,
  visit: number,
  writer: number,
  final = false,
  replay = false,
): void {
  const profile_id = profiles.current?.id;
  const credential = session.token;
  const outgoing = preservingOutgoingPlayback(visit);
  if (
    !profile_id ||
    playerChoice.suspendedWriter === writer ||
    playerChoice.changingIdentity ||
    (playerChoice.pending && !outgoing) ||
    (playerChoice.options?.external && !outgoing)
  )
    return;
  const current = currentIdentity(profile_id, credential);
  const prior = lastViewed?.writer === writer ? lastViewed : undefined;
  // Ignore media resets after EOF, but allow seeks after a 90% sample.
  const afterEof = prior && prior.position_seconds >= prior.duration_seconds;
  if (afterEof && !replay) return;
  const terminal = final || sample.position >= sample.duration;
  pendingWriter = terminal ? undefined : writer;
  const sequence = ++latestSave;
  // A close can overtake an earlier IPC call or replace a queued pause.
  // Preserve the sample that earned the viewed mark before a backward seek.
  const viewed = Math.round(sample.position * 1000) * 10 >= Math.round(sample.duration * 1000) * 9;
  // An unconfirmed EOF also tells the native writer that a later position
  // is a replay. Keep that signal across subsequent 90% samples.
  const pending = { writer, sample, sequence, preceding: afterEof || !viewed ? prior : undefined };
  if (viewed && (!afterEof || sample.position >= sample.duration))
    lastViewed = {
      writer,
      sequence,
      position_seconds: sample.position,
      duration_seconds: sample.duration,
    };
  if (!terminal && queued?.writer === writer) {
    Object.assign(queued, pending);
    return;
  }
  queued = terminal ? undefined : pending;
  const dispatch = async () => {
    if (!terminal && queued !== pending) return;
    if (queued === pending) queued = undefined;
    const { sample, sequence, preceding } = pending;
    if (!current()) return;
    try {
      const result = await window.__TORRPLAY_PLAYER_CHOICE__?.({
        action: "save_built_in",
        target: { profile_id, torrent_id, file_id, credential },
        writer,
        sequence,
        preceding,
        terminal,
        sample: {
          position_seconds: sample.position,
          duration_seconds: sample.duration,
          viewed: false,
        },
      });
      if (!current()) return;
      if (result && "writer" in result && result.writer === null)
        playerChoice.suspendedWriter = writer;
      if (sequence === latestSave) {
        playerChoice.unconfirmed = false;
        pendingWriter = undefined;
      }
    } catch {
      if (current() && sequence === latestSave) playerChoice.unconfirmed = true;
    }
  };
  // The native bridge must see the final sample while it can still interrupt
  // the periodic HTTP wait. Handoffs continue to await both IPC calls.
  builtInSaves = terminal
    ? Promise.all([builtInSaves, dispatch()]).then(() => {})
    : builtInSaves.then(dispatch);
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
  const sameAction = () =>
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
        if (!playerChoice.options) throw new Error("Player options are unavailable");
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
      const confirmed =
        playerChoice.unconfirmed || playerChoice.suspendedWriter !== undefined
          ? undefined
          : outgoing;
      if (preparation) await prepareExternal(preparation, confirmed);
      return confirmed?.startAt;
    } finally {
      clearTimeout(handoffTimer);
    }
  }
  async function prepareExternal(
    preparation: LaunchPreparation,
    outgoing: OutgoingPlayback | undefined,
  ): Promise<void> {
    await preparation.begin();
    if (!sameAction()) throw new Error("Playback request changed");
    // Capture the original credential so even late cancellation goes to the same server and identity.
    const { torrent_id, file_id } = playTarget;
    const http = createHttp({
      baseUrl: window.location.origin,
      token: () => credential,
      unauthorized: () => {},
    });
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

/** Stop playback under the old identity before mutating credentials. */
export async function changePlaybackIdentity<T>(change: () => Promise<T>): Promise<T> {
  if (!playerChoice.supported) return change();
  selection = undefined;
  playerChoice.changingIdentity = true;
  const next = identityChanges.then(async () => {
    await updateChoice({ action: "invalidate" });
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
