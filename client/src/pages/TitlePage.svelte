<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { untrack } from "svelte";

  import { android, defaultAndroidPlayer } from "../lib/android";
  import { ApiError } from "../lib/api/http";
  import {
    type Backend,
    changeTorrent,
    type Progress,
    type Torrent,
    type TorrentFile,
    type TorrentStatistics,
  } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { fileName, torrentTitle } from "../lib/describe";
  import { engine, pollFailure } from "../lib/engine.svelte";
  import { playables } from "../lib/episodes";
  import { imageGrant, refreshGrant } from "../lib/grant.svelte";
  import { deferredFailure, t } from "../lib/i18n/index.svelte";
  import { returnAfterDelete } from "../lib/navigation.svelte";
  import { namePage } from "../lib/page-title.svelte";
  import { posterUrl } from "../lib/playback";
  import {
    playerChoice,
    selectedPlaybackPlayer,
    selectPlaybackPlayer,
  } from "../lib/player/choice.svelte";
  import { poll } from "../lib/poll";
  import { loadProfiles, profiles } from "../lib/profile.svelte";
  import TitleView from "./TitleView.svelte";

  const POLL_MS = 5000;
  /** How often the measurements refresh while every piece shows. */
  const PIECES_POLL_MS = 2000;

  interface Props {
    torrentId: string;
  }

  let { torrentId }: Props = $props();

  const backend = useBackend();

  let torrent = $state.raw<Torrent>();
  let desiredPaused = $state<boolean>();
  let files = $state.raw<TorrentFile[]>();
  let progress = $state.raw<Progress[]>([]);
  let missing = $state(false);
  let error = $state<() => string>();
  /** Why the last change failed. Polling clears `error`, but this stays until
   * the next change, so it can be read. */
  let actionError = $state<() => string>();
  let statistics = $state.raw<TorrentStatistics>();
  let busy = $state(false);
  let piecesOpen = $state(false);
  let etag: string | undefined;
  /** Counts profile changes, so a response for an earlier one is ignored. */
  let generation = 0;

  /** Reads the measurements, whose absence only leaves the panel's old ones. */
  async function readStatistics(id: string, mine: number): Promise<void> {
    try {
      const read = await backend.getTorrentStatistics(id);
      if (mine === generation) statistics = read;
    } catch {
      // The engine may be starting or stopping; the next run tries again.
    }
  }

  /** Makes a change to the torrent and shows the result. */
  async function act(change: (backend: Backend, id: string) => Promise<void>): Promise<void> {
    busy = true;
    actionError = undefined;
    try {
      await change(backend, torrentId);
      etag = undefined;
      await refresh(torrentId, profiles.current?.id, generation);
    } catch (failure) {
      actionError = deferredFailure(failure);
    } finally {
      busy = false;
    }
  }

  /** Reads the torrent when it changed, its files once its metadata is
   * known, and the profile's progress, which playback elsewhere changes. */
  async function refresh(id: string, profileId: string | undefined, mine: number): Promise<void> {
    if (missing) return;
    let torrentAvailable = false;
    try {
      const read = await backend.getTorrent(id, etag);
      if (mine !== generation) return;
      if (!read.unchanged) {
        torrent = read.data;
        etag = read.etag;
      }
      const desired =
        torrent?.observed_state === "in_grace" ? await backend.getConfiguration(id) : undefined;
      if (mine !== generation) return;
      desiredPaused = desired && desired.data.desired_state === "paused";
      torrentAvailable = true;
      await readStatistics(id, mine);
      if (torrent?.observed_state === "retrieving_metadata") return;
      const [listed, held] = await Promise.all([
        files ?? backend.listFiles(id),
        profileId ? backend.listProgress(profileId, id) : [],
      ]);
      if (mine !== generation) return;
      files = listed;
      progress = held;
      error = undefined;
    } catch (failure) {
      if (mine !== generation) return;
      if (failure instanceof ApiError && failure.type === "not-found") {
        // A torrent can expire between reading it and its configuration.
        // Once those reads finish, a missing profile can explain a 404.
        if (torrentAvailable) await loadProfiles(backend);
        else missing = true;
      } else if (!(failure instanceof ApiError && failure.type === "lifecycle-conflict")) {
        // A lifecycle conflict means the metadata is not known yet.
        error = pollFailure(failure);
      }
    }
  }

  /** Its ID alone, since reading the profiles again gives the same one anew, which
   * must not start polling over. */
  const profileId = $derived(profiles.current?.id);

  $effect(() => {
    const id = torrentId;
    const watching = profileId;
    const mine = ++generation;
    // The application remakes this page for another title.
    untrack(() => {
      progress = [];
      error = undefined;
    });
    // Started untracked: the page's state that polling reads and writes
    // must not restart it.
    return untrack(() => poll(() => refresh(id, watching, mine), POLL_MS));
  });

  $effect(() => {
    if (!piecesOpen) return;
    const id = torrentId;
    return poll(() => readStatistics(id, generation), PIECES_POLL_MS);
  });

  $effect(() => {
    void refreshGrant(backend);
  });

  namePage(() => (missing ? t().title.notFound : torrent && torrentTitle(torrent)));
</script>

<TitleView
  {torrent}
  items={files && (!playerChoice.supported || profiles.people !== undefined || profiles.failed)
    ? playables(files, progress)
    : undefined}
  {missing}
  error={error?.()}
  canResume={android
    ? defaultAndroidPlayer() === "built_in"
    : playerChoice.options?.player !== "installed"}
  selectedPlayer={selectedPlaybackPlayer}
  onselectplayer={selectPlaybackPlayer}
  poster={torrent && posterUrl(torrent, imageGrant.current)}
  actionError={actionError?.()}
  {statistics}
  busy={busy || engine.status !== "ready"}
  {desiredPaused}
  {piecesOpen}
  ontogglepieces={() => (piecesOpen = !piecesOpen)}
  fileNameOf={(fileId) => {
    const file = files?.find((held) => held.id === fileId);
    return file ? fileName(file) : undefined;
  }}
  onretry={() => {
    etag = undefined;
    void refresh(torrentId, profiles.current?.id, generation);
  }}
  onpause={() => act((api, id) => changeTorrent(api, id, { desired_state: "paused" }))}
  onresume={() => act((api, id) => changeTorrent(api, id, { desired_state: "started" }))}
  onrestart={() =>
    act(async (api, id) => {
      // Pausing and then starting is what restarts a failed torrent.
      await changeTorrent(api, id, { desired_state: "paused" });
      await changeTorrent(api, id, { desired_state: "started" });
    })}
  onkeepondisk={() => act((api, id) => changeTorrent(api, id, { storage_mode: "disk" }))}
  onkeepinmemory={() => act((api, id) => changeTorrent(api, id, { storage_mode: "memory" }))}
  onaddtolibrary={() => act((api, id) => api.keepTorrent(id, "memory"))}
  ondelete={async () => {
    const temporary = torrent?.retention === "temporary";
    busy = true;
    actionError = undefined;
    try {
      await backend.deleteTorrent(torrentId);
      returnAfterDelete(temporary);
    } catch (failure) {
      if (failure instanceof ApiError && failure.type === "not-found") returnAfterDelete(temporary);
      else actionError = deferredFailure(failure);
    } finally {
      busy = false;
    }
  }}
/>
