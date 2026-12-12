// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { createHttp, unwrap } from "../api/http";
import { httpBackend } from "../backend";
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
  desktop?: { skip: () => void; cancel: () => void };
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
type InvokeChoice = (choice: Choice, before?: PlaybackHandoff) => Promise<Options | null>;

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
  preload: Pick<PlaybackPreload, "current" | "skip">;
  cancel: () => void;
}

function remoteChoice() {
  let available = false;
  const found = () => (available = true);
  window.addEventListener("torrplay-remote-player-ready", found, { once: true });
  window.dispatchEvent(new Event("torrplay-remote-player-discover"));
  window.removeEventListener("torrplay-remote-player-ready", found);
  if (!available) return;

  let request = 0;
  const send = <T>(command: Record<string, unknown>): Promise<T> => {
    const id = ++request;
    return new Promise((resolve, reject) => {
      const stop = () => window.removeEventListener("torrplay-remote-player-response", receive);
      const timer = setTimeout(
        () => {
          stop();
          reject(new Error("Remote player request timed out"));
        },
        command.action === "stop" || command.action === "prepare" ? 23_000 : 12_000,
      );
      const receive = (event: Event) => {
        const reply = JSON.parse((event as CustomEvent<string>).detail) as {
          id: number;
          ok: boolean;
          value: T;
        };
        if (reply.id !== id) return;
        clearTimeout(timer);
        stop();
        if (reply.ok) resolve(reply.value);
        else reject(new Error("Remote player request was rejected"));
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
      await send({ action: "stop" });
      return send<Options>({ action: "options" });
    }
    const { credential, ...target } = choice.target;
    const visit = location.visit;
    const checkCurrent = () => {
      if (
        location.visit !== visit ||
        playerChoice.changingIdentity ||
        profiles.current?.id !== target.profile_id ||
        session.token !== credential
      )
        throw new Error("Playback request changed");
    };
    const { generation } = await send<Pick<Options, "generation">>({ action: "options" });
    checkCurrent();
    const http = createHttp({ token: () => credential, unauthorized: () => {} });
    const { grant } = unwrap(await http.POST("/api/v1/native-playback-grants", { body: target }));
    checkCurrent();
    const reserved = await send<{ focused: true } | { reservation: number }>({
      action: "reserve",
      grant,
      generation,
    });
    if ("focused" in reserved) {
      await before?.(true);
      return send<Options>({ action: "options" });
    }
    const { reservation } = reserved;
    const operation = (action: string) => ({ action, reservation });
    let canceled = false;
    const cancel = () => {
      canceled = true;
      void send(operation("cancel")).catch(() => {});
    };
    const preparation: LaunchPreparation = {
      begin: async () => {
        await send(operation("prepare"));
      },
      finish: async () => {
        const deadline = performance.now() + 135_000;
        while (!canceled && performance.now() < deadline) {
          const status = await send<{ active: boolean; started: boolean }>(operation("status"));
          if (status.started) return;
          if (!status.active) throw new Error("Remote playback stopped before launch");
          await new Promise((resolve) => setTimeout(resolve, 250));
        }
        throw new Error("Remote playback did not start");
      },
      desktop: {
        skip: () => {
          void send(operation("skip")).catch(() => {});
        },
        cancel,
      },
    };
    try {
      if (before) await before(false, preparation);
      else {
        await preparation.begin();
        await preparation.finish();
      }
    } catch (error) {
      cancel();
      throw error;
    }
    return send<Options>({ action: "options" });
  };
  return Object.assign(invoke, { playbackAction: () => invoke });
}

const remotePlayback = !demo && !window.__TORRPLAY_PLAYER_CHOICE__ ? remoteChoice() : undefined;
if (remotePlayback) window.__TORRPLAY_PLAYER_CHOICE__ = remotePlayback;

export const playerChoice = $state({
  supported: !demo && typeof window.__TORRPLAY_PLAYER_CHOICE__ === "function",
  remote: remotePlayback !== undefined,
  options: undefined as Options | undefined,
  pending: false,
  preparing: undefined as ExternalPreparation | undefined,
  reservingVisit: undefined as number | undefined,
  changingIdentity: false,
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
    const next = await invoke?.(choice, before);
    // An unrelated launch can be declined while another player is pending.
    if (next === null) return;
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

export function saveBuiltIn(
  torrent_id: string,
  file_id: string,
  sample: Sample,
  visit: number,
  progress?: { viewed: boolean },
): void {
  const profile_id = profiles.current?.id;
  const credential = session.token;
  const outgoing = preservingOutgoingPlayback(visit);
  if (
    !profile_id ||
    playerChoice.changingIdentity ||
    (playerChoice.pending && !outgoing) ||
    (playerChoice.options?.external && !outgoing)
  )
    return;
  builtInSaves = builtInSaves.then(async () => {
    if (
      playerChoice.changingIdentity ||
      profiles.current?.id !== profile_id ||
      session.token !== credential
    )
      return;
    try {
      const target = { profile_id, torrent_id, file_id };
      const update = {
        position_seconds: sample.position,
        duration_seconds: sample.duration,
        viewed: progress?.viewed ?? false,
      };
      if (remotePlayback) {
        const http = createHttp({
          baseUrl: window.location.origin,
          token: () => credential,
          unauthorized: () => {},
        });
        const saved = await httpBackend(http).setProgress(profile_id, torrent_id, file_id, update);
        if (progress) progress.viewed = saved.viewed;
      } else {
        await window.__TORRPLAY_PLAYER_CHOICE__?.({
          action: "save_built_in",
          visit,
          target: { ...target, credential },
          terminal: sample.position >= sample.duration,
          sample: update,
        });
      }
      playerChoice.unconfirmed = false;
    } catch {
      playerChoice.unconfirmed = true;
    }
  });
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
          preload: { current: undefined, skip: desktop.skip },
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
export async function changePlaybackIdentity<T>(
  change: () => Promise<T>,
  signOut = false,
): Promise<T> {
  if (!playerChoice.supported) return change();
  selection = undefined;
  playerChoice.changingIdentity = true;
  const next = identityChanges.then(async () => {
    await updateChoice({ action: "invalidate", sign_out: signOut });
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
