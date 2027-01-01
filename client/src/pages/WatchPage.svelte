<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { onDestroy, type Snippet, tick, untrack } from "svelte";

  import Icon from "../components/Icon.svelte";
  import PlayerChooser from "../components/PlayerChooser.svelte";
  import {
    android,
    androidForeground,
    androidMedia,
    androidProgressPath,
    androidWatch,
    defaultAndroidPlayer,
    endAndroidWatch,
    launchAndroidPlayer,
    readAndroidSubtitle,
    recoverAndroidProgress,
    releaseMedia,
  } from "../lib/android";
  import { ApiError } from "../lib/api/http";
  import type { PlaybackGrant, Progress, Torrent, TorrentFile } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { playbackSubtitle, torrentTitle } from "../lib/describe";
  import { episodeNeighbors, playables } from "../lib/episodes";
  import { deferredFailure, failureMessage, t } from "../lib/i18n/index.svelte";
  import {
    finishAndroidHandoff,
    goBack,
    hasPlaybackIntent,
    location,
    navigatePlayback,
    replaceAndroidEpisode,
    returnTo,
  } from "../lib/navigation.svelte";
  import { namePage } from "../lib/page-title.svelte";
  import { playbackGrants, posterUrl, withGrant } from "../lib/playback";
  import type { AndroidPlaybackSession } from "../lib/player/android-session";
  import { trackLabel } from "../lib/player/audio";
  import { AudioTracks } from "../lib/player/audio-tracks.svelte";
  import type { BrowserCheckpoints } from "../lib/player/browser-checkpoints";
  import {
    confirmInstalledStop,
    explicitPlayback,
    launchPending,
    needsFinalSave,
    playerChoice,
    preservingOutgoingPlayback,
    resumeBuiltIn,
    saveBuiltIn,
    selectedPlaybackPlayer,
    selectPlaybackPlayer,
    updateChoice,
  } from "../lib/player/choice.svelte";
  import {
    capturePausedFrame,
    feedOf,
    pausePlayback,
    sampleOf,
    subtitleHost,
    trackPlayback,
  } from "../lib/player/media";
  import { PlaybackPreload, resumeOffset } from "../lib/player/preload.svelte";
  import { ProgressSaver, type Sample, startPosition } from "../lib/player/progress";
  import { playSource } from "../lib/player/remux";
  import { subtitleFiles } from "../lib/player/subtitle-files";
  import { subtitleLabel, Subtitles } from "../lib/player/subtitles.svelte";
  import { profiles } from "../lib/profile.svelte";
  import { addPath, demo, titlePath, watchPath } from "../lib/routes";
  import { androidServer } from "../lib/server-platform";
  import { recheckPasswordRemoval, session } from "../lib/session.svelte";
  import WatchView from "./WatchView.svelte";

  interface Props {
    playbackNotice: Snippet;
    mobileSession: AndroidPlaybackSession;
    browserSession: BrowserCheckpoints;
    torrentId: string;
    fileId: string;
    exitPlaybackFullscreen: (media: HTMLMediaElement | undefined) => Promise<void>;
  }

  let {
    torrentId,
    fileId,
    exitPlaybackFullscreen,
    mobileSession,
    browserSession,
    playbackNotice,
  }: Props = $props();

  const backend = useBackend();
  const useBrowserCheckpoints = androidServer && !demo;
  const grants = playbackGrants(backend);

  let torrent = $state.raw<Torrent>();
  let files = $state.raw<TorrentFile[]>();
  /** The profile's progress of the file, once read; `null` before. */
  let progress = $state.raw<Progress | undefined | null>(null);
  /** Read once rather than the renewed one: a new token in the content's URL would
   * load the file playing again. */
  let grant = $state.raw<PlaybackGrant | undefined | null>(null);
  let error = $state<() => string>();
  let missingTorrent = $state(false);
  let adding = $state(false);
  let added = $state(false);
  let libraryError = $state<() => string>();
  /** Whether the file is viewed, which every save keeps. */
  let viewed = false;
  let replaying = false;
  let mobileSave: ReturnType<AndroidPlaybackSession["writer"]> | undefined;
  let writer = $state<number | null>(null);
  let suspended = $state(false);
  let readOnly = $state(false);
  let snapshotRequest: AbortController | undefined;

  function cancelSnapshot() {
    snapshotRequest?.abort();
    snapshotRequest = undefined;
  }

  async function openSnapshot(profile: string) {
    const request = new AbortController();
    snapshotRequest = request;
    try {
      return await androidWatch(profile, torrentId, fileId, session.token, request.signal);
    } finally {
      if (snapshotRequest === request) snapshotRequest = undefined;
    }
  }
  let browserWriter: Awaited<ReturnType<BrowserCheckpoints["open"]>> | undefined;
  onDestroy(() => {
    loadGeneration++;
    cancelSnapshot();
    browserWriter?.close();
  });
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
  // Only an explicit Play may launch another app. Hold the built-in
  // preload, media grant and writer until a one-time fallback is requested.
  const preferExternal = android && defaultAndroidPlayer() === "external";
  const explicit = hasPlaybackIntent(watchVisit);
  // The browser preserves the current entry when the bridge reloads after
  // service replacement. Remember only the fallback, never grant or replay.
  let held = $state(preferExternal || (android && !explicit));
  let externalAttempted = $state(
    preferExternal && !explicit && window.history.state?.androidHandoff === true,
  );
  let preview = $state.raw<{
    frame: HTMLCanvasElement;
    profile: string | undefined;
    tokenId: typeof session.tokenId;
  }>();
  const pausedFrame = $derived(
    preview && preview.profile === profileId && preview.tokenId === session.tokenId && !error
      ? preview.frame
      : undefined,
  );
  let startingMobile = $state(false);
  let usingFallback = $state(false);
  let playbackRequested = $state(explicit);
  const waitingForPlay = $derived(torrent?.retention === "temporary" && !playbackRequested);
  const waiting = $derived(held || waitingForPlay);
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

  let resumePosition = $state<number>();
  let opening: AbortController | undefined;
  $effect(() => {
    const profile = profileId;
    const visit = location.visit;
    const token = session.token;
    return () => {
      if (visit === watchVisit || profile !== profileId || token !== session.token)
        opening?.abort();
    };
  });
  let openingPlayer = $state(false);
  let externalFailed = $state(false);
  let handoffProgressFailed = $state(false);
  $effect(() => {
    if (!android) return;
    return mobileSession.observe(() =>
      untrack(() => {
        if (openingPlayer) {
          // The changed visibility epoch prevents dispatch. Wake the launch
          // to release its preload without interrupting an intent already sent.
          preload?.skip();
          return;
        }
        playbackRequested = false;
        // The bridge can detach before even the initial snapshot resolves.
        // Ignore its result and reload only the held page on return.
        loadGeneration++;
        cancelSnapshot();
        if (!torrent) retryAndroidLoad = true;
        if (media && !held) {
          // A profile may have advanced on another device. Only an anonymous
          // watch has no authoritative snapshot to resume from.
          const sample = sampleOf(media);
          if (
            !profileId &&
            !profiles.failed &&
            Number.isFinite(sample.position) &&
            sample.position > 0 &&
            sample.position < sample.duration
          )
            resumePosition = sample.position;
          const frame = capturePausedFrame(media);
          preview = frame ? { frame, profile: profileId, tokenId: session.tokenId } : undefined;
          pausePlayback(media);
        }
        held = true;
      }),
    );
  });

  async function openAndroidPlayer() {
    if (!file || openingPlayer || document.hidden) return;
    const epoch = mobileSession.visibility;
    const path = file.links.content;
    const id = profileId;
    const controller = new AbortController();
    openingPlayer = true;
    externalAttempted = true;
    externalFailed = false;
    handoffProgressFailed = false;
    try {
      // Play can come from a restored page without another load. Resolve
      // a late password removal before capturing the launch credential.
      await recheckPasswordRemoval(backend);
      if (!mobileSession.current(epoch) || watchVisit !== location.visit || id !== profileId)
        throw new Error();
      opening = controller;
      resumePosition = undefined;
      const outgoing = handoff(false);
      await outgoing.release;
      const destination = id ? androidProgressPath(id, torrentId, fileId) : null;
      if (
        !(await mobileSession.settled(
          true,
          destination,
          () => {
            handoffProgressFailed = true;
          },
          (path) => recoverAndroidProgress(session.token, path),
        ))
      ) {
        suspended = true;
        const token = session.token;
        void mobileSession.recover((path) => recoverAndroidProgress(token, path));
        throw new Error();
      }
      if (!mobileSession.current(epoch) || watchVisit !== location.visit || id !== profileId)
        throw new Error();
      window.history.replaceState({ ...window.history.state, androidHandoff: true }, "");
      const token = session.token;
      const active = () =>
        !controller.signal.aborted &&
        mobileSession.current(epoch) &&
        watchVisit === location.visit &&
        id === profileId &&
        session.token === token;
      const status = await androidForeground("status");
      if (!active()) throw new Error();
      if (!status.active && !(await androidForeground("start", undefined, token)).active)
        throw new Error("Foreground service required");
      if (!active()) throw new Error();
      const incoming = new PlaybackPreload(backend, torrentId, fileId, undefined, true);
      preload = incoming;
      let dispatched = false;
      try {
        controller.signal.addEventListener("abort", () => incoming.skip(), { once: true });
        await incoming.waiting;
        if (!active()) throw new Error();
        // A lost reply cannot tell us whether Android accepted the intent.
        dispatched = (await launchAndroidPlayer(path, token, controller.signal)) !== false;
        if (!dispatched) throw new Error("No external player");
      } finally {
        if (dispatched) incoming.destroy();
        else mobileSession.release(incoming);
        if (preload === incoming) preload = undefined;
      }
      // ACTION_VIEW can hide TorrPlay before the reply. Close only this
      // visit and keep the fallback hidden while history moves back.
      if (controller.signal.aborted) throw new Error();
      if (watchVisit === location.visit) finishAndroidHandoff(titlePath(torrentId));
    } catch {
      controller.abort();
      externalFailed = true;
      openingPlayer = false;
    } finally {
      opening = undefined;
    }
  }

  async function playBuiltIn() {
    if (android) {
      if (startingMobile || openingPlayer) return;
      startingMobile = true;
      handoffProgressFailed = false;
      try {
        externalFailed = false;
        const epoch = mobileSession.visibility;
        // A confirmed password removal changes the credential for this load.
        try {
          await recheckPasswordRemoval(backend);
        } catch (failure) {
          if (externalAttempted) externalFailed = true;
          else error = deferredFailure(failure);
          return;
        }
        if (!mobileSession.current(epoch) || watchVisit !== location.visit) return;
        const profile = profileId;
        const token = session.token;
        const current = () =>
          mobileSession.current(epoch) && watchVisit === location.visit && token === session.token;
        let loaded = await load(profile, true);
        // Recovery may have selected a profile while the held page loaded.
        // Retry once under that profile before releasing the player.
        if (!loaded && current() && !profile && profileId) loaded = await load(profileId, true);
        if (!current()) return;
        if (error && externalAttempted && !missingTorrent && file) {
          error = undefined;
          externalFailed = true;
          return;
        }
        if (!loaded) return;
        preview = undefined;
        usingFallback = externalAttempted;
        held = false;
      } finally {
        startingMobile = false;
      }
      return;
    }
    if (!playerChoice.supported || (!held && !blocked)) {
      await load(profileId, true);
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
      await load(profileId, true);
      held = false;
    } catch {
      playerChoice.failed = true;
    } finally {
      playerChoice.pending = false;
    }
  }

  function handoff(resumeCurrentFile: boolean) {
    const sample = media && sampleOf(media);
    if (sample)
      saver?.flush(sample, true, android ? mobileSave?.needsFinalSave() : needsFinalSave(writer));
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
    // A background retry cannot restore this watch's writer. At EOF the
    // server resets the position to zero. Use committed progress in both cases.
    if (!resumeCurrentFile || !sample || writer === null || sample.position >= sample.duration)
      return { release, onCancel };
    return {
      release,
      onCancel,
      startAt: sample.position,
      offset: file?.size_bytes
        ? resumeOffset(sample.position, sample.duration, file.size_bytes)
        : undefined,
    };
  }

  function playEpisode(href: string) {
    if (preferExternal) replaceAndroidEpisode(href, "play");
    else navigatePlayback(href);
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

  let loadGeneration = 0;
  let retryAndroidLoad = false;
  $effect(() => {
    if (!android) return;
    const retry = () => {
      if (document.hidden || !retryAndroidLoad || !profileReady || torrent) return;
      void load(profileId);
    };
    document.addEventListener("visibilitychange", retry);
    document.addEventListener("torrplay-android-ready", retry);
    return () => {
      document.removeEventListener("visibilitychange", retry);
      document.removeEventListener("torrplay-android-ready", retry);
    };
  });
  async function load(profile: string | undefined, startingBuiltIn = false): Promise<boolean> {
    cancelSnapshot();
    const generation = ++loadGeneration;
    const currentLoad = () =>
      generation === loadGeneration && watchVisit === location.visit && profile === profileId;
    error = undefined;
    missingTorrent = false;
    try {
      const desktop =
        profile &&
        playerChoice.supported &&
        (startingBuiltIn ||
          (!held &&
            !playerChoice.pending &&
            !playerChoice.holdAfterFailure &&
            !playerChoice.options?.external));
      const [read, listed, stored, current] = await Promise.all([
        backend.getTorrent(torrentId).catch((failure: unknown) => {
          if (currentLoad()) missingTorrent = failure instanceof ApiError && failure.status === 404;
          throw failure;
        }),
        backend.listFiles(torrentId),
        profile && !desktop && !android && !useBrowserCheckpoints
          ? backend.listProgress(profile, torrentId)
          : [],
        grants.current(),
      ]);
      if (read.unchanged || !currentLoad()) return false;
      const hasFile = listed.some((candidate) => candidate.id === fileId);
      const external = preferExternal && !startingBuiltIn;
      const needsWriter = !external && (startingBuiltIn || !held);
      if (android && needsWriter && !startingBuiltIn) {
        await recheckPasswordRemoval(backend);
        if (!currentLoad()) return false;
      }
      const browser =
        useBrowserCheckpoints && profile && hasFile
          ? await browserSession.open(
              backend,
              profile,
              torrentId,
              fileId,
              read.data.info_hashes[0]?.value ?? "",
              () => {
                if (currentLoad()) suspended = true;
                else playerChoice.previousSaveFailed = true;
              },
            )
          : undefined;
      const mobile =
        android && needsWriter && profile && hasFile ? await openSnapshot(profile) : undefined;
      const resume =
        desktop && profile && hasFile
          ? await resumeBuiltIn(profile, torrentId, fileId, watchVisit)
          : undefined;
      if (!currentLoad()) {
        browser?.close();
        return false;
      }
      browserWriter?.close();
      browserWriter = browser;
      retryAndroidLoad = false;
      if (android && profile) resumePosition = undefined;
      mobileSave = undefined;
      if (mobile?.save && profile) {
        const write = mobileSession.writer(
          androidProgressPath(profile, torrentId, fileId),
          mobile.save,
          () => {
            if (mobileSave === write) suspended = true;
          },
        );
        mobileSave = write;
      }
      writer = resume?.writer ?? null;
      // Late profile recovery cannot safely adopt a revision mid-watch.
      readOnly =
        (useBrowserCheckpoints &&
          (profiles.failed || (!!profile && (!browser || browser.suspended)))) ||
        (android && needsWriter && (profiles.failed || (!!profile && !mobile?.save)));
      suspended = resume?.writer === null || (playerChoice.supported && !profile);
      torrent = read.data;
      files = listed;
      grant = current;
      progress =
        browser?.progress ??
        mobile?.progress ??
        resume?.progress ??
        stored.find((entry) => entry.file_id === fileId);
      viewed = progress?.viewed ?? false;
      if (!hasFile) error = () => t().player.fileNotFound;
      else if (startingBuiltIn) playbackRequested = true;
      else if (external && playbackRequested && !externalAttempted) void openAndroidPlayer();
      return hasFile;
    } catch (failure) {
      if (currentLoad()) error = deferredFailure(failure);
      return false;
    }
  }

  async function confirmRemoval(): Promise<void> {
    try {
      await backend.getTorrent(torrentId);
    } catch (failure) {
      if (failure instanceof ApiError && failure.status === 404) {
        missingTorrent = true;
        error = () => t().title.notFound;
      }
    }
  }

  /** Saves `sample` as the profile's progress; without a profile, as before
   * one is chosen, nothing is saved. */
  function save(sample: Sample, keepalive: boolean): void {
    const id = profileId;
    if (!id || error) return;
    const replay = replaying;
    if (sample.position >= sample.duration) replaying = false;
    if (useBrowserCheckpoints) {
      browserWriter?.save(sample, keepalive, replay);
      return;
    }
    if (android) {
      mobileSave?.(sample.position, sample.duration, keepalive, replay);
      return;
    }
    if (playerChoice.supported) {
      if (!held && writer !== null)
        saveBuiltIn(torrentId, fileId, sample, watchVisit, writer, keepalive, replay);
      return;
    }
    backend
      .setProgress(
        id,
        torrentId,
        fileId,
        { position_seconds: sample.position, duration_seconds: sample.duration, viewed },
        { keepalive },
      )
      .then(
        (saved) => (viewed = saved.viewed),
        // A failed save is retried by the next one.
        () => {},
      );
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
      libraryError = deferredFailure(failure);
    } finally {
      adding = false;
    }
  }

  // A reloaded window may already have a companion holding the writer.
  // Wait for its initial status without tracking subsequent poll snapshots.
  const profileReady = $derived(profiles.people !== undefined || profiles.failed);
  const playerReady = $derived(
    !playerChoice.supported || held || playerChoice.options !== undefined,
  );
  $effect(() => {
    if (!profileReady || !playerReady) return;
    const profile = profileId;
    untrack(() => {
      if (!torrent && (!android || !document.hidden)) void load(profile);
    });
    return cancelSnapshot;
  });

  const startAt = $derived(resumePosition ?? (progress === null ? 0 : startPosition(progress)));
  const startOffset = $derived(
    file ? resumeOffset(startAt, progress?.duration_seconds ?? 0, file.size_bytes) : undefined,
  );

  $effect(() => {
    if (progress === null) return;
    saver = new ProgressSaver(save, startAt);
  });

  $effect(() => {
    if (!file || progress === null || blocked || waiting || error) return;
    const offset = startOffset;
    // Reading its progress must not start another one.
    const started = untrack(() => new PlaybackPreload(backend, torrentId, fileId, offset));
    preload = started;
    return () => {
      if (android) {
        mobileSession.release(started);
        if (preload === started) preload = undefined;
      } else started.destroy();
    };
  });

  const rawUrl = $derived(
    !blocked && !waiting && !error && file && grant !== null && preload?.settled
      ? withGrant(file.links.content, grant)
      : undefined,
  );

  let androidSource = $state<{ url: string; owner: string }>();
  $effect(() => {
    if (!android || !rawUrl || !file) return;
    let closed = false;
    let owned: string | undefined;
    androidSource = undefined;
    const owner = crypto.randomUUID();
    const epoch = mobileSession.visibility;
    void androidMedia(file.links.content, session.token, "video", owner).then(
      (value) => {
        if (closed || !mobileSession.current(epoch)) releaseMedia(value);
        else {
          owned = value;
          androidSource = { url: value, owner };
        }
      },
      (failure) => {
        endAndroidWatch(owner);
        if (closed || !mobileSession.current(epoch)) return;
        if (usingFallback) {
          held = true;
          usingFallback = false;
          externalFailed = true;
        } else error = deferredFailure(failure);
      },
    );
    return () => {
      closed = true;
      endAndroidWatch(owner);
      if (owned) releaseMedia(owned);
    };
  });
  const url = $derived(android ? rawUrl && androidSource?.url : rawUrl);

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
        error = () =>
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
    const owner = androidSource?.owner;
    const shown = new Subtitles({
      files: subtitleFiles(video, files),
      urlOf: (subtitle) => withGrant(subtitle.links.content, held),
      ...(android
        ? {
            readFile: async (subtitle: TorrentFile, signal: AbortSignal) => {
              if (!owner) throw new Error("Player unavailable");
              return readAndroidSubtitle(subtitle.links.content, session.token, owner, signal);
            },
          }
        : {}),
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
  const progressNotice = $derived(
    (!playerChoice.supported && !android && !useBrowserCheckpoints) || !file
      ? undefined
      : readOnly
        ? t().playerChoice.progressSuspended
        : suspended ||
            playerChoice.suspendedWriter === writer ||
            playerChoice.options?.saving_stopped
          ? t().playerChoice.progressStopped
          : playerChoice.unconfirmed || playerChoice.options?.unconfirmed
            ? t().playerChoice.progressUnconfirmed
            : undefined,
  );
</script>

{#snippet playerControls()}
  {#if android && file}
    {#if openingPlayer}
      <p role="status" class="text-meta text-hero-muted">{t().playerChoice.launching}</p>
    {:else if pausedFrame}
      <button
        type="button"
        class="player-play disabled:opacity-50"
        disabled={startingMobile}
        aria-label={t().progress.resume}
        onclick={playBuiltIn}
      >
        <Icon name="play" class="size-(--player-icon-size)" />
      </button>
    {:else if waiting && !error}
      {#if handoffProgressFailed}
        <p role="alert" class="alert text-hero-muted">{t().playerChoice.progressUnconfirmed}</p>
      {/if}
      <button
        type="button"
        class="btn btn-hero max-w-full whitespace-normal"
        disabled={startingMobile}
        onclick={preferExternal && !externalAttempted ? openAndroidPlayer : playBuiltIn}
      >
        {externalAttempted && !usingFallback
          ? t().playerChoice.playBuiltIn
          : startAt
            ? t().progress.resume
            : t().common.play}
      </button>
    {/if}
  {:else if playerChoice.supported && file}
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
      {#if selected && (selected !== "built_in" || waiting || blocked)}
        <button
          type="button"
          class="btn btn-glass"
          disabled={launchPending(selected) || playerChoice.changingIdentity}
          onclick={selected === "built_in" ? playBuiltIn : playSelectedPlayer}
        >
          {selected !== "installed" && (media || startAt) ? t().progress.resume : t().common.play}
        </button>
      {:else if waitingForPlay && !blocked}
        <button type="button" class="btn btn-glass" onclick={playBuiltIn}>
          {startAt ? t().progress.resume : t().common.play}
        </button>
      {/if}
      {#if launchPending() && !playerChoice.preparing}
        <p role="status" class="text-meta text-hero-muted">{t().playerChoice.launching}</p>
      {/if}
      {#if !url && progressNotice}
        <p role="status" class="alert text-text-muted">{progressNotice}</p>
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
  {pausedFrame}
  {playbackNotice}
  {progressNotice}
  waitingForPlayer={waiting}
  launchFailed={(externalFailed && !handoffProgressFailed) ||
    (playerChoice.supported && !!file && playerChoice.failed)}
  poster={torrent && posterUrl(torrent, grant)}
  preloading={(!waiting || openingPlayer) && !blocked && preload && !preload.settled
    ? preload
    : undefined}
  onskippreload={() => preload?.skip()}
  error={error?.()}
  library={error || torrent?.retention !== "temporary"
    ? undefined
    : added
      ? "added"
      : adding
        ? "adding"
        : "offered"}
  libraryError={libraryError?.()}
  onaddtolibrary={addToLibrary}
  onreplay={() => {
    replaying = true;
  }}
  onplayed={(sample) => saver?.played(sample)}
  onflush={(sample, closing, hidden) =>
    saver?.flush(
      sample,
      closing || (!!hidden && !playerChoice.supported),
      android ? mobileSave?.needsFinalSave() : needsFinalSave(writer),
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
  nextRequiresPlay={preferExternal}
  onautonext={preferExternal
    ? (href) => replaceAndroidEpisode(href, "countdown")
    : navigatePlayback}
  onwatchepisode={playEpisode}
  onplaynext={(href) => {
    if (!explicitPlayback(href, undefined, () => handoff(false))) playEpisode(href);
    return true;
  }}
  onmediaerror={() => void confirmRemoval()}
  onback={goBack}
/>
