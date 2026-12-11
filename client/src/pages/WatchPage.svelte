<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { tick, untrack } from "svelte";

  import PlayerChooser from "../components/PlayerChooser.svelte";
  import { ApiError } from "../lib/api/http";
  import type { PlaybackGrant, Progress, Torrent, TorrentFile } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { playbackSubtitle, torrentTitle } from "../lib/describe";
  import { episodeNeighbors, playables } from "../lib/episodes";
  import { failureMessage, t } from "../lib/i18n/index.svelte";
  import {
    goBack,
    hasPlaybackIntent,
    location,
    navigatePlayback,
    returnTo,
  } from "../lib/navigation.svelte";
  import { namePage } from "../lib/page-title.svelte";
  import { playbackGrants, posterUrl, withGrant } from "../lib/playback";
  import { trackLabel } from "../lib/player/audio";
  import { AudioTracks } from "../lib/player/audio-tracks.svelte";
  import {
    builtInSavingSuspended,
    confirmInstalledStop,
    explicitPlayback,
    hasUnconfirmedBuiltInCheckpoint,
    launchPending,
    playerChoice,
    preservingOutgoingPlayback,
    readBuiltInProgress,
    saveBuiltIn,
    selectedPlaybackPlayer,
    selectPlaybackPlayer,
    updateChoice,
    type WatchProgress,
  } from "../lib/player/choice.svelte";
  import { feedOf, sampleOf, subtitleHost, trackPlayback } from "../lib/player/media";
  import { PlaybackPreload, resumeOffset } from "../lib/player/preload.svelte";
  import { ProgressSaver, type Sample, startPosition } from "../lib/player/progress";
  import { playSource } from "../lib/player/remux";
  import { subtitleFiles } from "../lib/player/subtitle-files";
  import { subtitleLabel, Subtitles } from "../lib/player/subtitles.svelte";
  import { profiles } from "../lib/profile.svelte";
  import { addPath, titlePath, watchPath } from "../lib/routes";
  import WatchView from "./WatchView.svelte";

  interface Props {
    torrentId: string;
    fileId: string;
    exitPlaybackFullscreen: (media: HTMLMediaElement | undefined) => Promise<void>;
  }

  let { torrentId, fileId, exitPlaybackFullscreen }: Props = $props();

  const backend = useBackend();
  const grants = playbackGrants(backend);

  let torrent = $state.raw<Torrent>();
  let files = $state.raw<TorrentFile[]>();
  /** The profile's progress of the file, once read; `null` before. */
  let progress = $state.raw<Progress | undefined | null>(null);
  /** Read once rather than the renewed one: a new token in the content's URL would
   * load the file playing again. */
  let grant = $state.raw<PlaybackGrant | undefined | null>(null);
  let error = $state<string>();
  let progressFailed = $state(false);
  let missingTorrent = $state(false);
  let adding = $state(false);
  let added = $state(false);
  let libraryError = $state<string>();
  /** Each visit owns its viewed flag and checkpoint state. */
  let watchProgress = $state.raw<WatchProgress>({ viewed: false });
  let loadSequence = 0;
  let saver: ProgressSaver | undefined;

  let preload = $state<PlaybackPreload>();
  let media = $state<HTMLMediaElement>();
  let playerControlsElement = $state<HTMLDivElement>();
  let audio = $state<AudioTracks>();
  let subtitles = $state<Subtitles>();

  const watchVisit = untrack(() => location.visit);
  const file = $derived(files?.find((candidate) => candidate.id === fileId));
  const profileId = $derived(profiles.current?.id);
  const blocked = $derived(
    playerChoice.supported &&
      (!playerChoice.options ||
        playerChoice.changingIdentity ||
        (!preservingOutgoingPlayback(watchVisit) &&
          (playerChoice.pending || playerChoice.options.external))),
  );
  let held = $state(false);
  let playbackRequested = $state(hasPlaybackIntent(watchVisit));
  const waitingForPlay = $derived(torrent?.retention === "temporary" && !playbackRequested);
  const waiting = $derived((playerChoice.supported && held) || waitingForPlay);
  const choiceKey = $derived(`watch:${watchPath(torrentId, fileId)}`);
  const selected = $derived(selectedPlaybackPlayer(choiceKey));

  $effect(() => {
    if (
      playerChoice.supported &&
      ((!preservingOutgoingPlayback(watchVisit) &&
        (playerChoice.options?.external || playerChoice.pending)) ||
        playerChoice.holdAfterFailure)
    )
      held = true;
  });

  async function playBuiltIn() {
    if (!playerChoice.supported || (!held && !blocked)) {
      await load();
      if (!error) playbackRequested = true;
      return;
    }
    if (launchPending() || playerChoice.changingIdentity) return;
    const installed = playerChoice.options?.installed_active === true;
    if (installed && !(await confirmInstalledStop())) return;
    if (launchPending() || playerChoice.changingIdentity) return;
    playerChoice.pending = true;
    try {
      await updateChoice({ action: "stop", stopped_installed: installed });
      selectPlaybackPlayer(choiceKey, undefined);
      playerChoice.failed = false;
      playerChoice.holdAfterFailure = false;
      await load();
      held = false;
      if (!error) playbackRequested = true;
    } catch {
      playerChoice.failed = true;
    } finally {
      playerChoice.pending = false;
    }
  }

  function handoff(resumeCurrentFile: boolean) {
    const sample = media && sampleOf(media);
    if (sample) saver?.flush(sample, false, false, hasUnconfirmedBuiltInCheckpoint(watchProgress));
    const outgoing = preload;
    const exit = exitPlaybackFullscreen(media);
    held = true;
    const release = Promise.all([exit, tick().then(() => outgoing?.release())]).then(() => {});
    const onCancel = () => {
      void tick().then(() => {
        if (document.activeElement === document.body) {
          playerControlsElement
            ?.querySelector<HTMLButtonElement>("button[popovertarget]")
            ?.focus({ preventScroll: true });
        }
      });
    };
    if (!resumeCurrentFile || !sample) return { release, onCancel };
    return {
      release,
      onCancel,
      startAt: sample.position,
      offset: file?.size_bytes
        ? resumeOffset(sample.position, sample.duration, file.size_bytes)
        : undefined,
    };
  }

  function playSelectedPlayer() {
    const player = selected;
    if (!player || player === "built_in" || launchPending(player) || playerChoice.changingIdentity)
      return;
    explicitPlayback(
      watchPath(torrentId, fileId),
      player,
      () => handoff(true),
      undefined,
      () => selectPlaybackPlayer(choiceKey, undefined),
      () => returnTo(titlePath(torrentId)),
    );
  }

  async function load(): Promise<void> {
    const loading = ++loadSequence;
    const resumeState = { viewed: false };
    if (untrack(() => progressFailed)) progress = null;
    progressFailed = false;
    error = undefined;
    missingTorrent = false;
    try {
      const id = profileId;
      const readProgress = async (): Promise<Progress | undefined> => {
        if (!id) return undefined;
        if (playerChoice.supported) {
          try {
            return await readBuiltInProgress(id, torrentId, fileId, resumeState, watchVisit);
          } catch {
            if (loading === loadSequence) {
              progressFailed = true;
              error = t().player.loadFailed;
            }
            return undefined;
          }
        }
        return (await backend.listProgress(id, torrentId)).find(
          (entry) => entry.file_id === fileId,
        );
      };
      const [read, listed, held, current] = await Promise.all([
        backend.getTorrent(torrentId).catch((failure: unknown) => {
          if (loading === loadSequence) {
            missingTorrent = failure instanceof ApiError && failure.status === 404;
          }
          throw failure;
        }),
        backend.listFiles(torrentId),
        readProgress(),
        grants.current(),
      ]);
      if (loading !== loadSequence || read.unchanged) return;
      torrent = read.data;
      files = listed;
      grant = current;
      progress = held;
      resumeState.viewed = held?.viewed ?? false;
      watchProgress = resumeState;
      if (!listed.some((candidate) => candidate.id === fileId)) {
        error = t().player.fileNotFound;
      }
    } catch (failure) {
      if (loading === loadSequence) error = failureMessage(failure);
    }
  }

  async function confirmRemoval(): Promise<void> {
    try {
      await backend.getTorrent(torrentId);
    } catch (failure) {
      if (failure instanceof ApiError && failure.status === 404) {
        missingTorrent = true;
        error = t().title.notFound;
      }
    }
  }

  /** Saves `sample` as the profile's progress; without a profile, as before
   * one is chosen, nothing is saved. */
  function save(
    sample: Sample,
    keepalive: boolean,
    pagehide: boolean | undefined,
    owner: WatchProgress,
  ): Promise<void> | undefined {
    const id = profileId;
    if (!id || error) return;
    if (playerChoice.supported) {
      if (held) return;
      return saveBuiltIn(torrentId, fileId, sample, watchVisit, owner, keepalive, pagehide);
    }
    backend
      .setProgress(
        id,
        torrentId,
        fileId,
        {
          position_seconds: sample.position,
          duration_seconds: sample.duration,
          viewed: owner.viewed,
        },
        { keepalive },
      )
      .then(
        (saved) => (owner.viewed = saved.viewed),
        // A failed save is retried by the next one.
        () => {},
      );
    return undefined;
  }

  /** Keeps the temporary torrent playing. Nothing is read again, which would
   * start its preload and progress over under the video. */
  async function addToLibrary(): Promise<void> {
    adding = true;
    libraryError = undefined;
    try {
      await backend.keepTorrent(torrentId, "memory");
      added = true;
    } catch (failure) {
      libraryError = failureMessage(failure);
    } finally {
      adding = false;
    }
  }

  $effect(() => {
    // Waits for the profiles, or it would start from the file's head and over. Once
    // read, nothing is read again under the video, even if they arrive only now.
    const known = profiles.people !== undefined || profiles.failed;
    if (known && !untrack(() => torrent)) void load();
  });

  const startAt = $derived(progress === null ? 0 : startPosition(progress));
  const startOffset = $derived(
    file ? resumeOffset(startAt, progress?.duration_seconds ?? 0, file.size_bytes) : undefined,
  );

  $effect(() => {
    if (progress === null) return;
    const owner = watchProgress;
    saver = new ProgressSaver(
      (sample, keepalive, pagehide) => save(sample, keepalive, pagehide, owner),
      startAt,
    );
  });

  $effect(() => {
    if (!file || progress === null || blocked || waiting || error) return;
    const offset = startOffset;
    // Reading its progress must not start another one.
    const started = untrack(() => new PlaybackPreload(backend, torrentId, fileId, offset));
    preload = started;
    return () => started.destroy();
  });

  const url = $derived(
    !blocked && !waiting && !error && file && grant !== null && preload?.settled
      ? withGrant(file.links.content, grant)
      : undefined,
  );

  $effect(() => {
    const beginPlayback = backend.beginPlayback;
    if (!media || !url || !file || !beginPlayback) return;
    const id = torrentId;
    const playingFileId = fileId;
    const size = file.size_bytes;
    const offsetOf = ({ position, duration }: Sample) =>
      Number.isFinite(position) && Number.isFinite(duration) && duration > 0
        ? (resumeOffset(position, duration, size) ?? 0)
        : undefined;
    return trackPlayback(media, (sample) => {
      try {
        const session = beginPlayback.call(
          backend,
          id,
          playingFileId,
          offsetOf(sample) ?? untrack(() => startOffset),
        );
        if (!session) return;
        return {
          release: session.release,
          update: (position, kind) => {
            const offset = offsetOf(position);
            if (offset !== undefined) session.move(offset, kind);
          },
        };
      } catch (failure) {
        if (failure instanceof ApiError && failure.status === 404) void confirmRemoval();
        error =
          failure instanceof ApiError && failure.type === "not-found"
            ? t().title.notFound
            : failureMessage(failure);
        return undefined;
      }
    });
  });

  /** Apart from `file`, which every refresh of the files replaces. */
  const mediaType = $derived(file?.media_type);

  $effect(() => {
    if (!media || !url) return;
    // From where playback starts, read once: a new position does not load the file again.
    const source = playSource(
      feedOf(media),
      url,
      mediaType,
      untrack(() => startAt),
    );
    const tracks = new AudioTracks(media, url, {
      nativeAudio: source.nativeAudio,
      probe: source.probe,
    });
    audio = tracks;
    return () => {
      tracks.destroy();
      audio = undefined;
      source.detach();
    };
  });

  $effect(() => {
    const video = file;
    const held = grant;
    if (!media || !url || !video || !files || held === null) return;
    const shown = new Subtitles({
      files: subtitleFiles(video, files),
      urlOf: (subtitle) => withGrant(subtitle.links.content, held),
      matroska: ["video/x-matroska", "video/webm"].includes(video.media_type) ? url : undefined,
      host: subtitleHost(media),
    });
    subtitles = shown;
    return () => {
      shown.destroy();
      subtitles = undefined;
    };
  });

  namePage(() => (torrent ? torrentTitle(torrent) : undefined));

  const episodeNavigation = $derived.by(() => {
    if (torrent?.kind !== "series" || !files) return undefined;
    const adjacent = episodeNeighbors(playables(files, []), fileId);
    if (!adjacent) return undefined;
    const following = adjacent.next;
    const episode = following?.file.episode;
    return {
      previous: adjacent.previous ? watchPath(torrentId, adjacent.previous.file.id) : undefined,
      next:
        following && episode
          ? {
              href: watchPath(torrentId, following.file.id),
              label: t().episodes.long(episode.season, episode.number),
            }
          : undefined,
    };
  });

  const subtitle = $derived(playbackSubtitle(torrent, file));
</script>

{#snippet playerControls()}
  {#if playerChoice.supported && file}
    <div bind:this={playerControlsElement} class="flex min-w-0 flex-wrap items-center gap-2">
      <PlayerChooser
        appearance="player"
        allowSingleOption={waiting}
        excludeBuiltIn={!waiting && (!selected || selected === "built_in")}
        current={waiting ? (playerChoice.options?.torrplay_active ? "torrplay" : null) : "built_in"}
        {selected}
        onselect={(player) =>
          selectPlaybackPlayer(choiceKey, !waiting && player === "built_in" ? undefined : player)}
      />
      {#if playerChoice.optionsFailed && !playerChoice.options}
        <button
          type="button"
          class="btn btn-glass"
          disabled={playerChoice.pending || playerChoice.changingIdentity}
          onclick={playBuiltIn}
        >
          {t().playerChoice.builtIn}
        </button>
      {:else if selected && (selected !== "built_in" || waiting || blocked)}
        <button
          type="button"
          class="btn btn-glass"
          disabled={launchPending(selected) || playerChoice.changingIdentity}
          onclick={selected === "built_in" ? playBuiltIn : playSelectedPlayer}
        >
          {selected !== "installed" && (media || startAt) ? t().progress.resume : t().common.play}
        </button>
      {:else if progressFailed && !blocked}
        <button type="button" class="btn btn-glass" onclick={playBuiltIn}>{t().common.retry}</button
        >
      {:else if waitingForPlay && !blocked}
        <button type="button" class="btn btn-glass" onclick={playBuiltIn}>
          {startAt ? t().progress.resume : t().common.play}
        </button>
      {/if}
      {#if launchPending() && !playerChoice.preparing}
        <p role="status" class="text-meta text-hero-muted">{t().playerChoice.launching}</p>
      {/if}
      {#if builtInSavingSuspended(watchProgress) || playerChoice.unconfirmed || playerChoice.options?.unconfirmed}
        <p role="status" class="alert text-text-muted">{t().playerChoice.progressUnconfirmed}</p>
      {/if}
    </div>
  {:else if waitingForPlay && file && !error}
    <button type="button" class="btn btn-glass" onclick={playBuiltIn}>
      {startAt ? t().progress.resume : t().common.play}
    </button>
  {/if}
{/snippet}

<WatchView
  {url}
  title={torrent ? torrentTitle(torrent) : ""}
  {subtitle}
  {startAt}
  backHref={titlePath(torrentId)}
  addHref={missingTorrent ? addPath : undefined}
  {episodeNavigation}
  {playerControls}
  waitingForPlayer={waiting}
  launchFailed={playerChoice.supported && !!file && playerChoice.failed}
  poster={torrent && posterUrl(torrent, grant)}
  preloading={!waiting && !blocked && preload && !preload.settled ? preload : undefined}
  onskippreload={() => preload?.skip()}
  {error}
  library={error || torrent?.retention !== "temporary"
    ? undefined
    : added
      ? "added"
      : adding
        ? "adding"
        : "offered"}
  {libraryError}
  onaddtolibrary={addToLibrary}
  onplayed={(sample) => saver?.played(sample)}
  onflush={(sample, closing, pagehide) =>
    saver?.flush(
      sample,
      closing,
      pagehide && playerChoice.remote,
      closing && hasUnconfirmedBuiltInCheckpoint(watchProgress),
    )}
  tracks={audio?.tracks.map(trackLabel) ?? []}
  track={audio?.selected ?? 0}
  trackFailed={audio?.failed ?? false}
  ontrack={(index) => audio?.select(index)}
  subtitleTracks={subtitles?.tracks.map((track) => ({
    label: subtitleLabel(track),
    unsupported: track.unsupported !== undefined,
  })) ?? []}
  subtitleTrack={subtitles?.tracks.findIndex((track) => track.id === subtitles?.selected) ?? -1}
  subtitlesFailed={subtitles?.failed ?? false}
  onsubtitles={(index) => subtitles?.select(subtitles.tracks[index]?.id ?? null)}
  onmedia={(element) => (media = element)}
  onwatchepisode={navigatePlayback}
  onplaynext={(href) => {
    if (!explicitPlayback(href, undefined, () => handoff(false))) navigatePlayback(href);
    return true;
  }}
  onmediaerror={() => void confirmRemoval()}
  onback={goBack}
/>
