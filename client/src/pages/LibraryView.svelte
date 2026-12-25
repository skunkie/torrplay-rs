<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { SvelteSet } from "svelte/reactivity";

  import Dotted from "../components/Dotted.svelte";
  import Poster from "../components/Poster.svelte";
  import RetryAlert from "../components/RetryAlert.svelte";
  import SelectField from "../components/SelectField.svelte";
  import { android } from "../lib/android";
  import type { Schemas } from "../lib/api/http";
  import type { Torrent, TorrentKind, TorrentQuery } from "../lib/backend";
  import { stateLabel, torrentDetails, torrentTitle } from "../lib/describe";
  import { t } from "../lib/i18n/index.svelte";
  import { titlePath } from "../lib/routes";

  // Subscribe only near the viewport. Scrolling releases offscreen blobs.
  const visible = new SvelteSet<string>();
  function observe(node: HTMLElement, id: string) {
    if (!android) return;
    const update = (show: boolean) => {
      if (show) visible.add(id);
      else visible.delete(id);
    };
    let active = true;
    const observer = new IntersectionObserver(
      (entries) => {
        // One observer per tile. Rapid scrolling can queue both entry and exit.
        if (!active || !entries.length) return;
        const latest = entries.reduce((a, b) => (a.time > b.time ? a : b));
        update(latest.isIntersecting);
      },
      { rootMargin: "240px" },
    );
    observer.observe(node);
    return {
      destroy() {
        active = false;
        observer.disconnect();
        update(false);
      },
    };
  }
  interface Props {
    torrents: Torrent[];
    facets: Schemas["TorrentFacets"] | undefined;
    /** How many torrents match, or `undefined` before the first page. */
    total: number | undefined;
    query: TorrentQuery;
    loading: boolean;
    error: string | undefined;
    hasMore: boolean;
    /** The URL of a torrent's poster, or `undefined` without one. */
    poster: (torrent: Torrent) => string | undefined;
    onsearch: (text: string) => void;
    onfilter: (query: TorrentQuery) => void;
    onloadmore: () => void;
    onretry: () => void;
  }

  let {
    torrents,
    facets,
    total,
    query,
    loading,
    error,
    hasMore,
    poster,
    onsearch,
    onfilter,
    onloadmore,
    onretry,
  }: Props = $props();

  /** The category choice for torrents without one; labels hold no
   * control characters, so no category has this name. */
  const UNCATEGORIZED = "\u0000";

  const kinds: { value: TorrentKind | undefined; label: string }[] = $derived([
    { value: undefined, label: t().library.all },
    { value: "movie", label: t().library.movies },
    { value: "series", label: t().library.series },
    { value: "other", label: t().library.other },
  ]);

  function category(value: string): void {
    const { category: _, uncategorized: __, ...rest } = query;
    onfilter(
      value === ""
        ? rest
        : value === UNCATEGORIZED
          ? { ...rest, uncategorized: true }
          : { ...rest, category: value },
    );
  }

  function genre(value: string): void {
    const { genre: _, ...rest } = query;
    onfilter(value === "" ? rest : { ...rest, genre: value });
  }

  function kind(value: TorrentKind | undefined): void {
    const { kind: _, ...rest } = query;
    onfilter(value ? { ...rest, kind: value } : rest);
  }
</script>

<div class="flex flex-col gap-4">
  <div class="flex flex-wrap items-center gap-3">
    <h1 class="mr-auto text-2xl font-bold">{t().library.title}</h1>
    <!-- From 1024 pixels, the header's search box is this one. -->
    <label class="flex items-center gap-2 lg:hidden">
      <span class="sr-only">{t().library.search}</span>
      <input
        type="search"
        placeholder={t().library.searchPlaceholder}
        value={query.search ?? ""}
        oninput={(event) => onsearch(event.currentTarget.value)}
        class="field w-64 max-w-full"
      />
    </label>
  </div>

  <div class="flex flex-wrap items-center gap-3">
    <div class="segments max-w-full flex-wrap" role="group" aria-label={t().library.kind}>
      {#each kinds as option (option.value ?? "")}
        <button
          type="button"
          aria-pressed={query.kind === option.value}
          onclick={() => kind(option.value)}
          class="segment shrink-0 max-sm:px-2"
        >
          {option.label}
        </button>
      {/each}
    </div>

    {#if facets && (query.category || query.uncategorized || facets.categories.length > 0 || facets.uncategorized_count > 0)}
      <div class="flex max-w-full items-center gap-2 text-sm">
        <label for="library-category" class="text-text-muted">{t().library.category}</label>
        <SelectField
          id="library-category"
          label={t().library.category}
          value={query.uncategorized ? UNCATEGORIZED : (query.category ?? "")}
          options={[
            { value: "", label: t().library.allCount(facets.total_count) },
            ...facets.categories.map(({ name, torrent_count }) => ({
              value: name,
              label: `${name} (${torrent_count})`,
            })),
            ...(query.category && !facets.categories.some(({ name }) => name === query.category)
              ? [{ value: query.category, label: query.category }]
              : []),
            ...(facets.uncategorized_count > 0 || query.uncategorized
              ? [
                  {
                    value: UNCATEGORIZED,
                    label: t().library.uncategorized(facets.uncategorized_count),
                  },
                ]
              : []),
          ]}
          onchange={category}
          class="field"
        />
      </div>
    {/if}

    {#if facets && (query.genre || facets.genres.length > 0)}
      <div class="flex max-w-full items-center gap-2 text-sm">
        <label for="library-genre" class="text-text-muted">{t().library.genre}</label>
        <SelectField
          id="library-genre"
          label={t().library.genre}
          value={query.genre ?? ""}
          options={[
            { value: "", label: t().library.all },
            ...facets.genres.map(({ name, torrent_count }) => ({
              value: name,
              label: `${name} (${torrent_count})`,
            })),
            ...(query.genre && !facets.genres.some(({ name }) => name === query.genre)
              ? [{ value: query.genre, label: query.genre }]
              : []),
          ]}
          onchange={genre}
          class="field"
        />
      </div>
    {/if}
  </div>

  {#if error}
    <RetryAlert message={error} {onretry} />
  {/if}

  {#if total === 0 && !loading}
    <p class="text-text-muted">
      {query.search || query.kind || query.category || query.uncategorized || query.genre
        ? t().library.nothingMatches
        : t().library.empty}
    </p>
  {/if}

  <ul class="poster-grid">
    {#each torrents as torrent, index (torrent.id)}
      {@const url = !android || visible.has(torrent.id) ? poster(torrent) : undefined}
      <li use:observe={torrent.id}>
        <a
          href={titlePath(torrent.id)}
          data-focus-start={index === 0 || undefined}
          class="flex flex-col gap-2 rounded-button"
        >
          <Poster
            {url}
            title={torrentTitle(torrent)}
            kind={torrent.kind}
            badge={stateLabel(torrent)}
            diskLabel={torrent.storage_mode === "disk" ? t().add.disk : undefined}
          />
          <Dotted parts={torrentDetails(torrent)} class="text-xs text-text-muted" />
        </a>
      </li>
    {/each}
  </ul>

  {#if loading}
    <p class="text-text-muted" role="status">{t().common.loading}</p>
  {:else if hasMore}
    <button type="button" onclick={onloadmore} class="btn self-center btn-secondary">
      {t().library.showMore}
    </button>
  {/if}
</div>
