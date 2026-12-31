<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import Dotted from "../components/Dotted.svelte";
  import Hero from "../components/Hero.svelte";
  import Icon from "../components/Icon.svelte";
  import MediaIcon from "../components/MediaIcon.svelte";
  import PlayerChooser from "../components/PlayerChooser.svelte";
  import PosterGrid from "../components/PosterGrid.svelte";
  import RetryAlert from "../components/RetryAlert.svelte";
  import TemporaryTorrentRows from "../components/TemporaryTorrentRows.svelte";
  import Tooltip from "../components/Tooltip.svelte";
  import WatchedBar from "../components/WatchedBar.svelte";
  import type { Torrent, TorrentPage, UpNextEntry } from "../lib/backend";
  import {
    entryReason,
    entrySubject,
    heroTitleClasses,
    resumeNote,
    torrentTitle,
  } from "../lib/describe";
  import { t } from "../lib/i18n/index.svelte";
  import type { Player } from "../lib/player/choice.svelte";
  import { libraryPath, temporaryTorrentsPath, titlePath, watchPath } from "../lib/routes";
  import { toneOf } from "../lib/tone";

  interface Props {
    /** What the profile can resume or watch next, or `undefined` before
     * it is read. */
    entries: UpNextEntry[] | undefined;
    /** The library's newest torrents, or `undefined` before they are read. */
    recent: Torrent[] | undefined;
    temporary: TorrentPage | undefined;
    error: string | undefined;
    canResume: boolean;
    selectedPlayer: (path: string) => Player | undefined;
    onselectplayer: (path: string, player: Player) => void;
    /** The URL of a torrent's poster, or `undefined` without one. */
    poster: (torrent: Torrent) => string | undefined;
    ondismiss: (entry: UpNextEntry) => void;
    onretry: () => void;
  }

  let {
    entries,
    recent,
    temporary,
    error,
    canResume,
    selectedPlayer,
    onselectplayer,
    poster,
    ondismiss,
    onretry,
  }: Props = $props();

  const lead = $derived(entries?.[0]);
  const rest = $derived(entries?.slice(1) ?? []);

  // Only the nearest Remove button in each direction can block this
  // column. Stop there even when Up next spans many rows.
  function removeConstraints(node: HTMLElement, anchor: DOMRect) {
    const cell = node.closest("li");
    if (!cell) return;
    const adjacent: DOMRect[] = [];
    for (const direction of ["previousElementSibling", "nextElementSibling"] as const) {
      for (let other = cell[direction]; other; other = other[direction]) {
        const rect = other.querySelector("[data-tooltip]")?.getBoundingClientRect();
        if (rect && rect.left < anchor.right && rect.right > anchor.left) {
          adjacent.push(rect);
          break;
        }
      }
    }
    return { adjacent };
  }
</script>

<Tooltip constraints={removeConstraints} />

{#snippet dismiss(entry: UpNextEntry, classes: string)}
  <button
    type="button"
    class="btn size-11 px-0 {classes}"
    aria-label={t().home.remove(torrentTitle(entry.torrent))}
    data-tooltip={t().home.removeHint}
    onclick={() => ondismiss(entry)}
  >
    <svg
      class="size-4"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2.2"
      aria-hidden="true"><path d="M6 6l12 12M18 6L6 18" /></svg
    >
  </button>
{/snippet}

<div class="flex flex-col gap-6">
  {#if error}
    <RetryAlert message={error} {onretry} />
  {/if}

  {#if entries === undefined}
    <p class="text-text-muted" role="status">{t().common.loading}</p>
  {:else if lead}
    {@const playback = watchPath(lead.torrent.id, lead.file.id)}
    {@const selected = selectedPlayer(playback)}
    {@const resume = selected === undefined ? canResume : selected !== "installed"}
    {@const subject = entrySubject(lead)}
    {@const note = lead.reason === "next_episode" ? undefined : resumeNote(lead.progress)}
    <Hero
      url={poster(lead.torrent)}
      title={torrentTitle(lead.torrent)}
      labelledby="continue"
      class="@container min-h-65 rounded-panel md:min-h-85 md:rounded-3xl"
      gutter="max-md:pt-16 md:px-12 md:py-10"
    >
      <!-- Resuming needs no words here: the button says it. -->
      {#if lead.reason === "next_episode" || subject}
        <p class="mono text-accent-text uppercase">
          <Dotted
            parts={[lead.reason === "next_episode" ? t().progress.nextEpisode : undefined, subject]}
          />
        </p>
      {/if}
      <h1 id="continue" class={heroTitleClasses(torrentTitle(lead.torrent))}>
        {torrentTitle(lead.torrent)}
      </h1>
      {#if note}
        <p class="text-meta text-hero-muted md:text-base">{note}</p>
      {/if}
      <div class="mt-2 flex flex-wrap items-center gap-2 md:gap-4">
        <!-- When the actions stack, this spans both sides so Up and Down can reach Dismiss. -->
        <a
          href={playback}
          data-playback
          data-playback-choice
          data-focus-start
          class="btn btn-hero max-md:px-3 max-md:@max-[18rem]:h-auto max-md:@max-[18rem]:min-h-12 max-md:@max-[18rem]:w-full max-md:@max-[18rem]:wrap-anywhere"
        >
          <Icon name="play" class="size-4" />
          {resume && lead.reason !== "next_episode" ? t().progress.resume : t().common.play}
        </a>
        <PlayerChooser
          appearance="hero"
          {selected}
          onselect={(player) => onselectplayer(playback, player)}
        />
        <!-- On phones, keep this link in the same column as Dismiss. -->
        <a
          href={titlePath(lead.torrent.id)}
          class="btn h-12 rounded-button btn-glass px-5 max-md:ml-auto max-md:px-3"
        >
          {lead.torrent.kind === "series" ? t().home.episodes : t().home.details}
        </a>
        {@render dismiss(
          lead,
          "btn-glass rounded-button max-md:absolute max-md:top-4 max-md:right-4 md:size-12",
        )}
        {#if lead.progress}
          <WatchedBar
            ratio={lead.progress.completion_ratio}
            class="h-1.5 w-full bg-hero-text/25 md:w-45"
          />
        {/if}
      </div>
    </Hero>

    {#if rest.length > 0}
      <section aria-labelledby="up-next" class="flex flex-col gap-3">
        <h2 id="up-next" class="text-lg font-bold">{t().home.upNext}</h2>
        <ul class="row-grid">
          {#each rest as entry (entry.id)}
            {@const url = poster(entry.torrent)}
            {@const subject = entrySubject(entry)}
            {@const tone = toneOf(torrentTitle(entry.torrent))}
            <li class="flex items-center gap-2 rounded-2xl bg-tile pr-2">
              <a
                href={watchPath(entry.torrent.id, entry.file.id)}
                data-playback
                class="flex min-h-19 min-w-0 grow items-center gap-3.5 rounded-2xl pl-4"
              >
                <span
                  class="grid size-11 shrink-0 place-items-center overflow-hidden rounded-xl"
                  style:background={tone.background}
                  style:color={tone.color}
                  aria-hidden="true"
                >
                  {#if url}
                    <img src={url} alt="" loading="lazy" class="size-full object-cover" />
                  {:else}
                    <MediaIcon kind={entry.torrent.kind} class="size-6" />
                  {/if}
                </span>
                <span class="flex min-w-0 flex-col gap-0.5">
                  <span class="truncate font-semibold">{torrentTitle(entry.torrent)}</span>
                  <span class="flex items-baseline gap-1.5 text-meta text-text-muted">
                    {#if subject}
                      <span class={entry.file.episode ? "shrink-0" : "truncate"}>{subject}</span>
                      <span aria-hidden="true">·</span>
                    {/if}
                    <span class="min-w-0 wrap-break-word">{entryReason(entry)}</span>
                  </span>
                </span>
              </a>
              {@render dismiss(entry, "text-text-muted")}
            </li>
          {/each}
        </ul>
      </section>
    {/if}
  {:else}
    <section class="flex flex-col gap-2">
      <h1 class="text-lg font-bold">{t().home.upNext}</h1>
      <p class="text-text-muted">{t().home.upNextEmpty}</p>
    </section>
  {/if}

  {#if temporary && temporary.items.length > 0}
    <section aria-labelledby="temporary-torrents" class="flex flex-col gap-3">
      <div class="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <h2 id="temporary-torrents" class="text-lg font-bold">{t().temporaryTorrents.title}</h2>
        {#if temporary.links.next}
          <a href={temporaryTorrentsPath} class="text-sm font-semibold text-accent-text">
            {t().temporaryTorrents.seeAll}
          </a>
        {/if}
      </div>
      <TemporaryTorrentRows torrents={temporary.items} {poster} focusFirst={!lead} />
    </section>
  {/if}

  <section aria-labelledby="recent" class="flex flex-col gap-3">
    <div class="flex flex-wrap items-baseline gap-x-3 gap-y-1">
      <h2 id="recent" class="text-lg font-bold">{t().home.recent}</h2>
      <a href={libraryPath} class="text-sm font-semibold text-accent-text">{t().home.seeLibrary}</a>
    </div>
    {#if recent === undefined}
      <p class="text-text-muted" role="status">{t().common.loading}</p>
    {:else if recent.length === 0}
      <p class="text-text-muted">{t().home.libraryEmpty}</p>
    {/if}
    <PosterGrid torrents={recent ?? []} {poster} class="max-md:[&>li:nth-child(n+13)]:hidden" />
  </section>
</div>
