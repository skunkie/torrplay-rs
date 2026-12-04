// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { t } from "../i18n/index.svelte";
import { location, navigate, navigatePlayback } from "../navigation.svelte";
import { profiles } from "../profile.svelte";
import { demo, match, pagePath } from "../routes";
import { session } from "../session.svelte";
import type { Sample } from "./progress";

export type Player = "built_in" | "torrplay" | "installed";

interface Options {
  player: Player;
  generation: number;
  torrplay: boolean;
  installed: string | null;
  installed_active: boolean;
  external: boolean;
  torrplay_active?: boolean;
  launch_pending: boolean;
  torrplay_starting: boolean;
  installed_starting: boolean;
  unconfirmed: boolean;
}

type Choice =
  | { action: "options" | "pick_application" | "invalidate" }
  | { action: "set"; player: Player }
  | { action: "stop"; stopped_installed: boolean }
  | { action: "recover"; profile_id: string; credential: string | undefined }
  | {
      action: "save_built_in";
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

export type PlaybackHandoff = (joined?: boolean) => Promise<number | undefined>;
type InvokeChoice = (choice: Choice, before?: PlaybackHandoff) => Promise<Options | null>;

declare global {
  interface Window {
    __TORRPLAY_PLAYER_CHOICE__?: InvokeChoice & {
      playbackAction: () => InvokeChoice | undefined;
    };
  }
}

export const playerChoice = $state({
  supported: !demo && typeof window.__TORRPLAY_PLAYER_CHOICE__ === "function",
  options: undefined as Options | undefined,
  pending: false,
  reservingVisit: undefined as number | undefined,
  changingIdentity: false,
  failed: false,
  holdAfterFailure: false,
  unconfirmed: false,
});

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
    // A slow poll can return after the launch or invalidation it overlapped.
    if (
      next &&
      current &&
      (next.generation < current.generation ||
        (next.generation === current.generation && request < appliedChoiceRequest))
    )
      return;
    playerChoice.options = next;
    appliedChoiceRequest = request;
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

export function saveBuiltIn(
  torrent_id: string,
  file_id: string,
  sample: Sample,
  visit: number,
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
      await window.__TORRPLAY_PLAYER_CHOICE__?.({
        action: "save_built_in",
        target: { profile_id, torrent_id, file_id, credential },
        terminal: sample.position >= sample.duration,
        sample: {
          position_seconds: sample.position,
          duration_seconds: sample.duration,
          viewed: false,
        },
      });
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
  handoff?: () => { release: Promise<void>; startAt?: number },
  invoke?: InvokeChoice,
  onAccepted?: () => void,
  onLaunched?: () => void,
): boolean {
  if (!playerChoice.supported) return false;
  if (playerChoice.pending || playerChoice.changingIdentity) return true;
  const target = match(pagePath(path));
  const { torrent_id, file_id } = target?.params ?? {};
  const profile_id = profiles.current?.id;
  if (!torrent_id || !file_id || !profile_id) return false;
  const credential = session.token;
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
  const stopped_installed = needsStop && confirm(t().playerChoice.stopInstalled);
  if (needsStop && !stopped_installed) return true;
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

  async function ready(joined = false): Promise<number | undefined> {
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
      playerChoice.reservingVisit = undefined;
      await Promise.race([Promise.all([builtInSaves, outgoing?.release]), deadline]);
      if (!sameAction()) throw new Error("Playback request changed");
      if (performance.now() >= expires) throw timeout();
      return outgoing?.startAt;
    } finally {
      clearTimeout(handoffTimer);
    }
  }
  const launched = updateChoice(
    {
      action: "launch",
      player: selected,
      generation: current.generation,
      stopped_installed,
      target: { profile_id, torrent_id, file_id, credential },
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
    .catch(async () => {
      if (!sameAction()) return;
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
