<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { VideoPlayerElement } from "@videojs/html/video";
  import type { Snippet } from "svelte";

  import Dotted from "../components/Dotted.svelte";
  import Hero from "../components/Hero.svelte";
  import Icon from "../components/Icon.svelte";
  import TrackMenu from "../components/TrackMenu.svelte";
  import { isBackKey } from "../lib/arrows";
  import { heroTitleClasses } from "../lib/describe";
  import { formatBytes } from "../lib/format";
  import { t } from "../lib/i18n/index.svelte";
  import { lastInputWasKey } from "../lib/navigation.svelte";
  import { isPaused, sampleOf, seekBy, seekWhenReady } from "../lib/player/media";
  import type { Sample } from "../lib/player/progress";

  interface Props {
    /** The file's content URL, or `undefined` until it is known. The page
     * gives it to the video element, as it is or remuxed. */
    url: string | undefined;
    title: string;
    /** The episode or file under the title, if any. */
    subtitle: string | undefined;
    /** The position to start from, in seconds. */
    startAt: number;
    backHref: string;
    addHref?: string | undefined;
    /** The title's poster, shown while a preload runs. */
    poster: string | undefined;
    /** The preload playback waits for, if any, with `targetBytes` 0 until
     * it is created. */
    preloading: { completedBytes: number; targetBytes: number; queued: boolean } | undefined;
    onskippreload: () => void;
    /** Adjacent episodes, with both controls shown for a numbered episode. */
    episodeNavigation:
      | { previous: string | undefined; next: { href: string; label: string } | undefined }
      | undefined;
    playerControls?: Snippet;
    waitingForPlayer?: boolean;
    error: string | undefined;
    /** How far a temporary torrent got to joining the library; `undefined`
     * for one that was already there. */
    library: "offered" | "adding" | "added" | undefined;
    /** Why the torrent could not join the library. */
    libraryError: string | undefined;
    onaddtolibrary: () => void;
    /** Playback moved on, as it does several times a second. */
    onplayed: (sample: Sample) => void;
    /** Playback paused or ended, or the page is closing (`closing`). */
    onflush: (sample: Sample, closing: boolean) => void;
    /** The file's audio tracks, by label, offered when there are several. */
    tracks: string[];
    /** The index of the audio track playing. */
    track: number;
    /** Whether the audio track chosen last could not be played. */
    trackFailed: boolean;
    ontrack: (index: number) => void;
    /** The file's subtitle tracks, by label, and whether each is one the
     * player cannot show. */
    subtitleTracks: { label: string; unsupported: boolean }[];
    /** The index of the subtitle track shown, or -1 while they are off. */
    subtitleTrack: number;
    subtitlesFailed: boolean;
    /** Shows subtitle track `index`, or none for -1. */
    onsubtitles: (index: number) => void;
    /** The media element appeared, or left with `undefined`. */
    onmedia: (media: HTMLMediaElement | undefined) => void;
    /** Moves to an adjacent episode in the built-in player. */
    onwatchepisode: (href: string) => void;
    onmediaerror?: () => void;
    /** Handles an explicit Play now action when the desktop owns playback. */
    onplaynext: (href: string) => boolean;
    /** The viewer asked to leave, with a remote's back key or Escape. */
    onback: (href: string) => void;
  }

  let {
    url,
    title,
    subtitle,
    startAt,
    backHref,
    addHref,
    poster,
    preloading,
    onskippreload,
    episodeNavigation,
    playerControls,
    waitingForPlayer = false,
    error,
    library,
    libraryError,
    onaddtolibrary,
    onplayed,
    onflush,
    tracks,
    track,
    trackFailed,
    ontrack,
    subtitleTracks,
    subtitleTrack,
    subtitlesFailed,
    onsubtitles,
    onmedia,
    onwatchepisode,
    onmediaerror,
    onplaynext,
    onback,
  }: Props = $props();

  /** How many tiles show a preload's progress. */
  const PRELOAD_TILES = 24;

  const preloadRatio = $derived(
    preloading && preloading.targetBytes > 0
      ? preloading.completedBytes / preloading.targetBytes
      : 0,
  );
  const percent = $derived(Math.floor(preloadRatio * 100));

  /** How long the end of an episode waits before playing the next one. */
  const NEXT_SECONDS = 10;
  /** How far the seek buttons and arrow keys move. */
  const SEEK_SECONDS = 10;
  /** How long the bars stay without a key pressed while a remote moves among them. */
  const BARS_HELD_MS = 5000;

  let video = $state<HTMLVideoElement>();
  let duration = $state(0);
  // Reserve six characters for :MM:SS and a quarter character for font rounding.
  const seekTimeWidth = $derived(
    `${6.25 + Math.max(2, String(Math.floor(duration / 3600)).length)}ch`,
  );
  let ended = $state(false);
  let secondsLeft = $state(NEXT_SECONDS);
  /** Whether the viewer chose to stay at the end of this episode. */
  let staying = $state(false);
  let controls = $state<HTMLElement>();
  let controlsOverflow = $state(false);
  let playButton = $state<HTMLElement>();
  /** Whether keys are moving focus among the bars, which then have the arrows. With
   * the bars closed, left and right seek, and up and down open them. */
  let amongBars = $state(false);
  /** Whether the player, not the page's arrow navigation, answers the arrows. */
  const arrowsTaken = $derived(url !== undefined && !error && !ended && !amongBars);
  const next = $derived(episodeNavigation?.next);
  const chooserThatOwnsFocus = "[data-player-chooser-open] [popover]";

  function ownsKeys(event: KeyboardEvent): boolean {
    return (
      (event.target as Element).closest(
        `media-menu, media-error-dialog, ${chooserThatOwnsFocus}`,
      ) !== null
    );
  }

  $effect(() => {
    const element = controls;
    if (!element) {
      controlsOverflow = false;
      return;
    }
    const measure = () => (controlsOverflow = element.scrollHeight > element.clientHeight);
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    for (const row of element.children) observer.observe(row);
    measure();
    return () => observer.disconnect();
  });

  $effect(() => {
    const element = controls;
    if (!element) return;
    const player = element.closest<VideoPlayerElement>("video-player");
    const showWhileScrolling = () => {
      if (controlsOverflow) player?.store.toggleControls(true);
    };
    let timer: ReturnType<typeof setTimeout> | undefined;

    const hold = () => {
      clearTimeout(timer);
      timer = setTimeout(() => {
        const active = document.activeElement;
        // Pause and open menus keep the controls available.
        if ((video && isPaused(video)) || active?.closest(`media-menu, ${chooserThatOwnsFocus}`))
          hold();
        else if (active instanceof HTMLElement) active.blur();
      }, BARS_HELD_MS);
    };
    const pressed = (event: KeyboardEvent) => {
      if (amongBars) hold();
      if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
      // A menu or dialog, however it was opened, keeps its own keys.
      if (ownsKeys(event)) return;
      // The seek bar by the same step as the keys with the bars closed, rather than by
      // its own, which rounds the position first.
      const step = event.key === "ArrowRight" ? 1 : event.key === "ArrowLeft" ? -1 : 0;
      if (step && video && (event.target as Element).closest("media-time-slider")) {
        event.preventDefault();
        event.stopPropagation();
        seekBy(video, step * SEEK_SECONDS);
        return;
      }
      const opening = event.key === "ArrowUp" || event.key === "ArrowDown";
      if (opening && arrowsTaken) {
        event.preventDefault();
        event.stopPropagation();
        playButton?.focus();
      }
    };
    const pointed = () => (amongBars = false);
    const entered = (event: FocusEvent) => {
      if (!lastInputWasKey() && !(event.target as Element).closest(chooserThatOwnsFocus)) return;
      amongBars = true;
      hold();
    };
    const left = (event: FocusEvent) => {
      if (element.contains(event.relatedTarget as Node | null)) return;
      clearTimeout(timer);
      // Later: this also runs while the bars are being removed, when state cannot change.
      queueMicrotask(() => (amongBars = false));
    };
    document.addEventListener("keydown", pressed, { capture: true });
    document.addEventListener("pointerdown", pointed, { capture: true });
    element.addEventListener("focusin", entered);
    element.addEventListener("focusout", left);
    element.addEventListener("wheel", showWhileScrolling, { passive: true });
    element.addEventListener("scroll", showWhileScrolling, { passive: true });
    return () => {
      clearTimeout(timer);
      document.removeEventListener("keydown", pressed, { capture: true });
      document.removeEventListener("pointerdown", pointed, { capture: true });
      element.removeEventListener("focusin", entered);
      element.removeEventListener("focusout", left);
      element.removeEventListener("wheel", showWhileScrolling);
      element.removeEventListener("scroll", showWhileScrolling);
    };
  });

  $effect(() => {
    const leave = (event: KeyboardEvent) => {
      // A menu or dialog closes first, by its own handling of the key. In fullscreen,
      // Escape returns to the window, which a browser may not keep from the page.
      if (!isBackKey(event) || ownsKeys(event)) return;
      if (event.key === "Escape" && document.fullscreenElement) return;
      event.preventDefault();
      // A held key would otherwise go back once for every repeat.
      if (!event.repeat) onback(backHref);
    };
    document.addEventListener("keydown", leave);
    return () => document.removeEventListener("keydown", leave);
  });

  $effect(() => {
    onmedia(video);
  });

  $effect(() => {
    if (!ended || !next || staying) return;
    const { href } = next;
    secondsLeft = NEXT_SECONDS;
    const timer = setInterval(() => {
      // An episode does not start in a page nobody is looking at.
      if (document.visibilityState !== "visible") return;
      secondsLeft -= 1;
      if (secondsLeft <= 0) {
        clearInterval(timer);
        onwatchepisode(href);
      }
    }, 1000);
    return () => clearInterval(timer);
  });

  $effect(() => {
    if (video && url) seekWhenReady(video, startAt);
  });

  $effect(() => {
    const media = video;
    if (!media) return;
    const closing = () => onflush(sampleOf(media), true);
    const hidden = () => {
      if (document.visibilityState === "hidden") closing();
    };
    window.addEventListener("pagehide", closing);
    document.addEventListener("visibilitychange", hidden);
    return () => {
      window.removeEventListener("pagehide", closing);
      document.removeEventListener("visibilitychange", hidden);
      // Leaving the page within the client saves where playback stopped.
      closing();
    };
  });
</script>

{#snippet topBar()}
  <div class="flex items-center gap-4 player-gutter pt-4 md:pt-6 short:pt-2">
    <a href={backHref} data-returns aria-label={t().common.back} class="btn size-11 btn-glass px-0">
      <Icon name="back" />
    </a>
    <div class="flex min-w-0 flex-col gap-0.5">
      <h1 class="truncate font-bold md:text-lg">{title}</h1>
      {#if subtitle}
        <p class="truncate text-meta text-hero-muted">{subtitle}</p>
      {/if}
    </div>
    {@render playerControls?.()}
    {#if library === "added"}
      <p role="status" class="ml-auto flex shrink-0 items-center gap-2 text-sm font-semibold">
        <svg
          class="size-5"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          stroke-width="2.2"
          aria-hidden="true"><path d="M5 12.5l4.5 4.5L19 7.5" /></svg
        >
        <span class="max-md:sr-only">{t().player.inLibrary}</span>
      </p>
    {:else if library && !error}
      <button
        type="button"
        class="ml-auto btn shrink-0 btn-glass max-md:size-11 max-md:px-0"
        disabled={library === "adding"}
        onclick={onaddtolibrary}
      >
        <svg
          class="size-5"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          stroke-width="2.2"
          aria-hidden="true"><path d="M12 5v14M5 12h14" /></svg
        >
        <span class="max-md:sr-only">{t().common.addToLibrary}</span>
      </button>
    {/if}
  </div>
{/snippet}

{#snippet seekIcon(forward: boolean)}
  <svg
    class="size-(--player-icon-size)"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="1.8"
    aria-hidden="true"
  >
    {#if forward}
      <path d="M20 12a8 8 0 1 1-2.6-5.9" /><path d="M20 4v4h-4" />
    {:else}
      <path d="M4 12a8 8 0 1 0 2.6-5.9" /><path d="M4 4v4h4" />
    {/if}
    <text
      x="12"
      y="15"
      font-size="7"
      font-weight="700"
      text-anchor="middle"
      fill="currentColor"
      stroke="none">{SEEK_SECONDS}</text
    >
  </svg>
{/snippet}

{#snippet episodeButton(previous: boolean, href: string | undefined)}
  {@const label = previous ? t().progress.previousEpisode : t().progress.nextEpisode}
  <button
    type="button"
    class="player-seek"
    aria-label={label}
    title={label}
    disabled={!href}
    onclick={() => href && onwatchepisode(href)}
  >
    <Icon name={previous ? "previous-episode" : "next-episode"} class="size-(--player-icon-size)" />
  </button>
{/snippet}

<div
  data-hero
  data-arrows-taken={arrowsTaken || undefined}
  class="relative flex size-full flex-col bg-player text-hero-text"
>
  {#if error}
    {@render topBar()}
    <div class="m-auto flex flex-col items-center gap-4 p-4">
      <p role="alert">{error}</p>
      {#if addHref}
        <a href={addHref} class="btn btn-hero">{t().add.heading}</a>
      {/if}
    </div>
  {:else if url}
    <video
      onerror={onmediaerror}
      bind:this={video}
      autoplay
      playsinline
      class="size-full object-contain"
      ondurationchange={(event) => {
        const sample = sampleOf(event.currentTarget);
        duration = Number.isFinite(sample.duration) ? sample.duration : 0;
      }}
      onemptied={() => (duration = 0)}
      ontimeupdate={(event) => onplayed(sampleOf(event.currentTarget))}
      onpause={(event) => onflush(sampleOf(event.currentTarget), false)}
      onplay={() => {
        ended = false;
        staying = false;
      }}
      onended={(event) => {
        ended = true;
        // The bars go, whatever had focus in them.
        amongBars = false;
        onflush(sampleOf(event.currentTarget), false);
      }}
    ></video>

    <media-gesture type="tap" action="toggleControls" pointer="touch"></media-gesture>
    <media-gesture type="tap" action="togglePaused" pointer="mouse" region="center"></media-gesture>
    <media-gesture type="doubletap" action="toggleFullscreen" region="center"></media-gesture>
    <!-- On the whole page, since opening a video puts focus outside the player. -->
    <media-hotkey target="document" keys="Space" action="togglePaused"></media-hotkey>
    <media-hotkey target="document" keys="k" action="togglePaused"></media-hotkey>
    <!-- A remote's confirming key; on a control, the control takes it. -->
    <media-hotkey target="document" keys="Enter" action="togglePaused" disabled={!arrowsTaken}
    ></media-hotkey>
    <media-hotkey
      target="document"
      keys="ArrowLeft"
      action="seekStep"
      value={-SEEK_SECONDS}
      disabled={!arrowsTaken}
    ></media-hotkey>
    <media-hotkey
      target="document"
      keys="ArrowRight"
      action="seekStep"
      value={SEEK_SECONDS}
      disabled={!arrowsTaken}
    ></media-hotkey>
    <media-hotkey target="document" keys="m" action="toggleMuted"></media-hotkey>
    <media-hotkey target="document" keys="f" action="toggleFullscreen"></media-hotkey>
    <media-hotkey target="document" keys="c" action="toggleSubtitles"></media-hotkey>

    <!-- Buffering shows along the video's bottom edge, and on the seek
               bar in its place while the bars show. -->
    <media-buffering-indicator class="player-sweep player-buffering-edge text-accent"
    ></media-buffering-indicator>

    {#if !ended}
      <media-controls
        bind:this={controls}
        data-held={amongBars || undefined}
        data-overflow={controlsOverflow || undefined}
        class="player-controls"
      >
        <div class="self-start bg-linear-to-b from-scrim/85 to-transparent pb-10 short:pb-0">
          {@render topBar()}
        </div>

        <div class="flex items-center justify-center player-transport">
          {#if episodeNavigation}
            {@render episodeButton(true, episodeNavigation.previous)}
          {/if}
          <media-seek-button seconds={-SEEK_SECONDS} class="player-seek">
            {@render seekIcon(false)}
          </media-seek-button>
          <media-play-button
            bind:this={playButton}
            class="group flex size-(--player-play-size) cursor-pointer items-center justify-center rounded-panel bg-accent text-on-accent hover:opacity-85"
          >
            <svg
              class="hidden size-(--player-icon-size) group-data-paused:block"
              viewBox="0 0 24 24"
              fill="currentColor"
              aria-hidden="true"><path d="M7 4.5v15l13-7.5z" /></svg
            >
            <svg
              class="size-(--player-icon-size) group-data-paused:hidden"
              viewBox="0 0 24 24"
              fill="currentColor"
              aria-hidden="true"
              ><rect x="6" y="4" width="4" height="16" rx="1" /><rect
                x="14"
                y="4"
                width="4"
                height="16"
                rx="1"
              /></svg
            >
          </media-play-button>
          <media-seek-button seconds={SEEK_SECONDS} class="player-seek">
            {@render seekIcon(true)}
          </media-seek-button>
          {#if episodeNavigation}
            {@render episodeButton(false, next?.href)}
          {/if}
        </div>

        <div
          class="flex flex-col gap-1 self-end bg-linear-to-t from-scrim/90 to-transparent player-gutter pt-12 pb-2 md:pb-5 short:pt-0 short:pb-2"
        >
          <div
            data-arrows-seek-row
            class="flex items-center gap-2.5 md:gap-3.5"
            style:--seek-time-width={seekTimeWidth}
          >
            <!-- Reserve space for the longest timestamp in this video. -->
            <media-time
              type="current"
              class="min-w-(--seek-time-width) shrink-0 mono whitespace-nowrap"
            ></media-time>
            <media-time-slider class="player-slider min-w-0 flex-1">
              <media-slider-track class="player-track">
                <media-slider-buffer class="player-buffer"></media-slider-buffer>
                <media-slider-fill class="player-fill bg-accent"></media-slider-fill>
                <media-buffering-indicator class="player-sweep inset-0 text-arriving"
                ></media-buffering-indicator>
              </media-slider-track>
              <media-slider-thumb class="player-thumb bg-accent"></media-slider-thumb>
            </media-time-slider>
            <media-time
              type="duration"
              class="min-w-(--seek-time-width) shrink-0 text-right mono whitespace-nowrap"
            ></media-time>
          </div>
          <div class="flex items-center gap-1 md:gap-2">
            <media-mute-button class="group btn size-11 shrink-0 px-0">
              <svg
                class="size-5"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                aria-hidden="true"
              >
                <path d="M4 10v4h4l5 4V6L8 10z" />
                <path class="group-data-muted:hidden" d="M17 9a4 4 0 0 1 0 6" />
                <path class="hidden group-data-muted:block" d="M17 10l4 4M21 10l-4 4" />
              </svg>
            </media-mute-button>
            <media-volume-slider class="player-slider hidden w-24 md:flex">
              <media-slider-track class="player-track">
                <media-slider-fill class="player-fill bg-hero-text"></media-slider-fill>
              </media-slider-track>
              <media-slider-thumb class="player-thumb bg-hero-text"></media-slider-thumb>
            </media-volume-slider>
            <div class="grow"></div>
            {#if tracks.length > 1}
              <TrackMenu
                id="audio-menu"
                label={t().audio.short}
                icon="audio"
                options={tracks.map((label, value) => ({ value, label }))}
                selected={track}
                onselect={ontrack}
              />
            {/if}
            {#if subtitleTracks.length}
              <TrackMenu
                id="subtitles-menu"
                label={t().subtitles.track}
                icon="subtitles"
                options={[
                  { value: -1, label: t().subtitles.off },
                  ...subtitleTracks.map((subtitle, value) => ({
                    value,
                    label: subtitle.unsupported
                      ? `${subtitle.label} — ${t().subtitles.unsupported}`
                      : subtitle.label,
                    disabled: subtitle.unsupported,
                  })),
                ]}
                selected={subtitleTrack}
                onselect={onsubtitles}
              />
            {/if}
            <media-fullscreen-button class="group btn size-11 shrink-0 px-0">
              <svg
                class="size-5"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                aria-hidden="true"
              >
                <path
                  class="group-data-fullscreen:hidden"
                  d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5"
                />
                <path
                  class="hidden group-data-fullscreen:block"
                  d="M9 4v5H4M15 4v5h5M9 20v-5H4M15 20v-5h5"
                />
              </svg>
            </media-fullscreen-button>
          </div>
        </div>
      </media-controls>
    {/if}

    {#if ended}
      <div class="absolute inset-0 flex flex-col bg-scrim/70">
        {@render topBar()}
        <section
          aria-labelledby="after-episode"
          class="mx-4 mt-auto mb-4 flex flex-col gap-3 rounded-panel bg-surface p-5 sm:ml-auto sm:w-100 md:mr-12 md:mb-12 md:p-6"
        >
          {#if next}
            <p class="mono text-accent-text uppercase">{t().progress.nextEpisode}</p>
            <h2 id="after-episode" class="text-display-small font-bold">{next.label}</h2>
            {#if !staying}
              <p role="status" class="text-text-muted">{t().player.nextIn(secondsLeft)}</p>
              <span class="h-1.5 overflow-hidden rounded-full bg-empty" aria-hidden="true">
                <span
                  class="block h-full rounded-full bg-accent"
                  style:width="{(secondsLeft / NEXT_SECONDS) * 100}%"
                ></span>
              </span>
            {/if}
            <div class="mt-1 flex gap-2.5">
              <!-- svelte-ignore a11y_autofocus -->
              <a
                href={next.href}
                autofocus
                class="btn btn-hero grow"
                onclick={(event) => {
                  if (
                    !event.defaultPrevented &&
                    event.button === 0 &&
                    !event.altKey &&
                    !event.ctrlKey &&
                    !event.metaKey &&
                    !event.shiftKey &&
                    onplaynext(next.href)
                  )
                    event.preventDefault();
                }}
              >
                {staying ? t().common.play : t().player.playNow}
              </a>
              {#if !staying}
                <button
                  type="button"
                  class="btn h-12 rounded-button btn-secondary px-5"
                  onclick={() => (staying = true)}
                >
                  {t().player.stay}
                </button>
              {/if}
            </div>
          {:else}
            <h2 id="after-episode" class="text-display-small font-bold">
              {t().player.finished}
            </h2>
            <a href={backHref} data-returns class="btn btn-hero">{t().common.back}</a>
          {/if}
        </section>
      </div>
    {/if}

    <!-- After the end of an episode's screen, which offers the library too. -->
    {#if subtitlesFailed || trackFailed || libraryError}
      <div class="absolute inset-x-0 top-20 flex flex-col items-center gap-2 px-4 md:top-24">
        {#if subtitlesFailed}
          <p role="status" class="alert bg-surface">{t().subtitles.failed}</p>
        {/if}
        {#if trackFailed}
          <p role="status" class="alert bg-surface">{t().audio.failed}</p>
        {/if}
        {#if libraryError}
          <p role="alert" class="alert bg-surface">{libraryError}</p>
        {/if}
      </div>
    {/if}

    <media-error-dialog class="player-error">
      <media-dialog-backdrop class="absolute inset-0 bg-scrim/70"></media-dialog-backdrop>
      <media-dialog-popup
        class="relative flex max-w-md flex-col gap-3 rounded-panel bg-surface p-6"
      >
        <media-dialog-title class="text-lg font-bold"></media-dialog-title>
        <media-dialog-description class="text-text-muted"></media-dialog-description>
        {@render playerControls?.()}
        <media-dialog-close class="btn self-end btn-secondary"></media-dialog-close>
      </media-dialog-popup>
    </media-error-dialog>
  {:else if preloading}
    <Hero
      url={poster}
      {title}
      labelledby="preloading"
      class="size-full"
      gutter="md:px-10 md:py-12 short:md:py-4"
      posterEverywhere
    >
      {#snippet corner()}
        <a
          href={backHref}
          data-returns
          aria-label={t().common.back}
          class="absolute top-4 left-4 z-10 btn size-11 btn-glass px-0 md:top-6 md:left-10"
        >
          <Icon name="back" />
        </a>
      {/snippet}
      <p class="mono text-accent-text uppercase">
        <Dotted parts={[t().player.preloading, subtitle]} />
      </p>
      <h1
        id="preloading"
        class="{heroTitleClasses(
          title,
        )} short:line-clamp-2 short:text-display-small/tight md:short:text-display-small/tight"
      >
        {title}
      </h1>
      <div
        role="progressbar"
        aria-label={t().player.preloading}
        aria-valuemin="0"
        aria-valuemax="100"
        aria-valuenow={percent}
        class="mt-1.5 grid max-w-xl grid-cols-24 gap-0.75"
      >
        {#each { length: PRELOAD_TILES }, tile (tile)}
          {@const held = preloadRatio * PRELOAD_TILES}
          <span
            class="h-3 rounded-sm {tile < Math.floor(held)
              ? 'bg-accent'
              : tile === Math.floor(held)
                ? 'bg-arriving'
                : 'bg-hero-text/20'}"
          ></span>
        {/each}
      </div>
      <p role="status" class="font-mono text-meta font-medium text-hero-muted">
        {#if preloading.queued}
          {t().player.preloadQueued}
        {:else if preloading.targetBytes > 0}
          <Dotted
            parts={[
              t().common.percent(percent),
              `${formatBytes(preloading.completedBytes)} / ${formatBytes(preloading.targetBytes)}`,
            ]}
          />
        {:else}
          {t().common.loading}
        {/if}
      </p>
      <!-- Not `autofocus`, which gives way to the page's own focus on opening. -->
      <button
        type="button"
        {@attach (button) => button.focus()}
        class="mt-1 btn btn-hero self-start"
        onclick={onskippreload}
      >
        <Icon name="play" class="size-4" />
        {t().player.playNow}
      </button>
    </Hero>
  {:else}
    {@render topBar()}
    {#if !waitingForPlayer}
      <p class="m-auto text-hero-muted" role="status">{t().common.loading}</p>
    {/if}
  {/if}
</div>
