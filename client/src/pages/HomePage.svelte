<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { untrack } from "svelte";

  import RetryAlert from "../components/RetryAlert.svelte";
  import { android, defaultAndroidPlayer } from "../lib/android";
  import { ApiError } from "../lib/api/http";
  import {
    cursorOf,
    type Torrent,
    type TorrentPage,
    type UpNextEntry,
    type UpNextPage,
  } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { pollFailure } from "../lib/engine.svelte";
  import { imageGrant, refreshGrant } from "../lib/grant.svelte";
  import { deferredFailure, t } from "../lib/i18n/index.svelte";
  import { posterUrl } from "../lib/playback";
  import {
    playerChoice,
    selectedPlaybackPlayer,
    selectPlaybackPlayer,
  } from "../lib/player/choice.svelte";
  import { poll } from "../lib/poll";
  import { chooseProfile, loadProfiles, profiles } from "../lib/profile.svelte";
  import HomeView from "./HomeView.svelte";
  import ProfileChooser from "./ProfileChooser.svelte";

  const UP_NEXT_SIZE = 20;
  const RECENT_SIZE = 24;
  const TEMPORARY_SIZE = 3;
  const POLL_MS = 5000;

  const backend = useBackend();

  let entries = $state.raw<UpNextEntry[]>();
  let recent = $state.raw<Torrent[]>();
  let temporary = $state.raw<TorrentPage>();
  let error = $state<() => string>();
  interface CachedPage {
    cursor: string | undefined;
    pageSize: number;
    data: UpNextPage;
    etag: string | undefined;
  }
  let upNextPages: CachedPage[] = [];
  let recentTag: string | undefined;
  let temporaryTag: string | undefined;
  /** Counts profile changes, so a response for an earlier one is ignored. */
  let generation = 0;

  /** Android can shorten a page to fit the bridge. Each ETag covers only
   * its own page, so even a 304 can lead to a changed next page. */
  async function readUpNext(profileId: string, mine: number) {
    const previous = upNextPages;
    const pages: CachedPage[] = [];
    const items: UpNextEntry[] = [];
    let cursor: string | undefined;
    let changed = false;
    do {
      const pageSize = UP_NEXT_SIZE - items.length;
      const cached = previous.find((p) => p.cursor === cursor && p.pageSize === pageSize);
      const result = await backend.listUpNext(profileId, {
        pageSize,
        ...(cursor ? { cursor } : {}),
        ...(cached?.etag ? { etag: cached.etag } : {}),
      });
      if (mine !== generation || previous !== upNextPages) return;
      const page = result.unchanged
        ? cached
        : { cursor, pageSize, data: result.data, etag: result.etag };
      if (!page) return;
      changed ||= !result.unchanged;
      pages.push(page);
      // Progress can move an entry across the cursor between requests.
      for (const item of page.data.items) {
        if (!items.some((entry) => entry.id === item.id)) items.push(item);
      }
      cursor = cursorOf(page.data.links.next);
    } while (
      cursor &&
      items.length < UP_NEXT_SIZE &&
      pages.length < UP_NEXT_SIZE &&
      !pages.some((p) => p.cursor === cursor)
    );
    if (changed) return { previous, pages, entries: items };
  }

  // The listing ETag includes the global listing version. A 304 on the
  // first request covers the entire row, unlike the per-page Up Next tags.
  async function readRecent(mine: number) {
    const first = await backend.listTorrents(
      {},
      { pageSize: RECENT_SIZE, ...(recentTag ? { etag: recentTag } : {}) },
    );
    if (first.unchanged || mine !== generation) return;
    const items = [...first.data.items];
    let etag = first.etag;
    const seen: string[] = [];
    let cursor = cursorOf(first.data.links.next);
    while (
      cursor &&
      items.length < RECENT_SIZE &&
      seen.length < RECENT_SIZE - 1 &&
      !seen.includes(cursor)
    ) {
      seen.push(cursor);
      const page = await backend.listTorrents({}, { cursor, pageSize: RECENT_SIZE - items.length });
      if (mine !== generation || page.unchanged) return;
      // A row assembled across listing versions needs a fresh read even
      // if the first version becomes current again before the next poll.
      if (page.data.facets.listing_version !== first.data.facets.listing_version) etag = undefined;
      for (const item of page.data.items) {
        if (!items.some((held) => held.id === item.id)) items.push(item);
      }
      cursor = cursorOf(page.data.links.next);
    }
    return { items, etag };
  }

  /** Reads up next for `profileId` and the newest torrents, each only
   * when it changed since the last read. */
  async function refresh(profileId: string, mine: number): Promise<void> {
    try {
      const [next, newest] = await Promise.all([readUpNext(profileId, mine), readRecent(mine)]);
      if (mine !== generation) return;
      if (next && next.previous === upNextPages) {
        entries = next.entries;
        upNextPages = next.pages;
      }
      if (newest) {
        recent = newest.items;
        recentTag = newest.etag;
      }
      error = undefined;
    } catch (failure) {
      if (mine !== generation) return;
      if (failure instanceof ApiError && failure.type === "not-found") {
        // The profile was deleted elsewhere; choose again.
        await loadProfiles(backend);
        return;
      }
      error = pollFailure(failure);
    }
  }

  async function dismiss(entry: UpNextEntry): Promise<void> {
    const profileId = profiles.current?.id;
    if (!profileId) return;
    const mine = generation;
    const current = () => mine === generation && profiles.current?.id === profileId;
    entries = entries?.filter((held) => held.id !== entry.id);
    try {
      await backend.dismissUpNext(profileId, entry.id);
    } catch (failure) {
      if (!current()) return;
      error = deferredFailure(failure);
    }
    if (!current()) return;
    upNextPages = [];
    await refresh(profileId, mine);
  }

  async function refreshTemporary(): Promise<void> {
    const page = await backend.listTorrents(
      { retention: "temporary" },
      {
        pageSize: TEMPORARY_SIZE,
        ...(temporaryTag ? { etag: temporaryTag } : {}),
      },
    );
    if (!page.unchanged) {
      temporary = page.data;
      temporaryTag = page.etag;
    }
  }

  /** Its ID alone, since reading the profiles again gives the same one anew, which
   * must not start polling over. */
  const watching = $derived(profiles.current?.id);

  $effect(() => {
    const profileId = watching;
    const mine = ++generation;
    entries = undefined;
    error = undefined;
    upNextPages = [];
    if (!profileId) return;
    return poll(() => refresh(profileId, mine), POLL_MS);
  });

  $effect(() => {
    void refreshGrant(backend);
  });

  // This row refreshes independently of the profile and the saved library.
  $effect(() => untrack(() => poll(refreshTemporary, POLL_MS)));
</script>

{#if profiles.current}
  <HomeView
    {entries}
    {recent}
    {temporary}
    error={error?.()}
    canResume={android
      ? defaultAndroidPlayer() === "built_in"
      : playerChoice.options?.player !== "installed"}
    selectedPlayer={selectedPlaybackPlayer}
    onselectplayer={selectPlaybackPlayer}
    poster={(torrent) => posterUrl(torrent, imageGrant.current)}
    ondismiss={dismiss}
    onretry={() => {
      upNextPages = [];
      recentTag = undefined;
      const profileId = profiles.current?.id;
      if (profileId) void refresh(profileId, generation);
    }}
  />
{:else if profiles.people && profiles.people.length > 0}
  <ProfileChooser people={profiles.people} onchoose={chooseProfile} />
{:else if profiles.failed}
  <RetryAlert message={t().profiles.readFailed} onretry={() => loadProfiles(backend)} />
{:else if profiles.people}
  <p class="text-text-muted">{t().profiles.none}</p>
{:else}
  <p class="text-text-muted" role="status">{t().common.loading}</p>
{/if}
