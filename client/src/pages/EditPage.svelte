<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import RetryAlert from "../components/RetryAlert.svelte";
  import { ApiError } from "../lib/api/http";
  import {
    type Torrent,
    type TorrentConfiguration,
    type TorrentConfigurationPatch,
  } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { torrentTitle } from "../lib/describe";
  import { FormErrors } from "../lib/form-errors.svelte";
  import { imageGrant, refreshGrant } from "../lib/grant.svelte";
  import { deferredFailure, t } from "../lib/i18n/index.svelte";
  import { location, navigate } from "../lib/navigation.svelte";
  import { namePage } from "../lib/page-title.svelte";
  import { posterUrl } from "../lib/playback";
  import { titlePath } from "../lib/routes";
  import EditView, { type EditValues, type PosterChange } from "./EditView.svelte";

  interface Props {
    torrentId: string;
  }

  let { torrentId }: Props = $props();

  const backend = useBackend();

  let torrent = $state.raw<Torrent>();
  let configuration = $state.raw<TorrentConfiguration>();
  /** Last configuration read or saved by this editor. */
  let stored = $state.raw<TorrentConfiguration>();
  /** Whether the last save stored all but the poster. */
  let partlySaved = $state(false);
  let etag: string | undefined;
  let loadError = $state<() => string>();
  const errors = new FormErrors(() => {
    const edit = t().edit;
    return {
      title: { label: edit.name },
      kind: { label: edit.kind },
      year: { label: edit.year },
      imdb_id: { label: edit.imdbId },
      description: { label: edit.description },
      categories: { label: edit.categories },
      genres: { label: edit.genres },
      poster: { label: edit.poster },
    };
  });
  /** Whether saving lost to a change made elsewhere. */
  let stale = $state(false);
  let busy = $state(false);

  async function load(): Promise<void> {
    loadError = undefined;
    errors.clear();
    stale = false;
    configuration = undefined;
    try {
      const [read, held] = await Promise.all([
        backend.getTorrent(torrentId),
        backend.getConfiguration(torrentId),
      ]);
      if (!read.unchanged) torrent = read.data;
      configuration = held.data;
      stored = held.data;
      etag = held.etag;
    } catch (failure) {
      loadError = deferredFailure(failure);
    }
  }

  $effect(() => {
    void load();
    void refreshGrant(backend);
  });

  namePage(() => (torrent ? torrentTitle(torrent) : undefined));

  /** What differs from what was read, as a merge patch. */
  function changes(values: EditValues): TorrentConfigurationPatch {
    const held = stored;
    const patch: TorrentConfigurationPatch = {};
    if (!held) return patch;
    if (values.title !== held.title) patch.title = values.title;
    if (values.kind !== held.kind) patch.kind = values.kind;
    if (values.year !== held.year) patch.year = values.year;
    if (values.imdb_id !== held.imdb_id) patch.imdb_id = values.imdb_id;
    if (values.description !== held.description) patch.description = values.description;
    if (values.categories.join("\n") !== held.categories.join("\n")) {
      patch.categories = values.categories;
    }
    if (values.genres.join("\n") !== held.genres.join("\n")) patch.genres = values.genres;
    return patch;
  }

  function report(failure: unknown): void {
    if (failure instanceof ApiError && failure.status === 412) {
      stale = true;
      return;
    }
    errors.report(failure);
  }

  async function save(values: EditValues, poster: PosterChange): Promise<void> {
    if (busy) return;
    const visit = location.visit;
    const id = torrentId;
    busy = true;
    errors.clear();
    stale = false;
    partlySaved = false;
    let saved = false;
    try {
      const patch = changes(values);
      if (etag && Object.keys(patch).length > 0) {
        // A later read could already include edits from another client.
        const updated = await backend.updateConfiguration(id, patch, etag);
        stored = updated.data;
        etag = updated.etag;
        saved = true;
      }
      if (poster.kind === "set") await backend.setPoster(id, poster.file);
      else if (poster.kind === "remove") await backend.deletePoster(id);
      if (location.visit === visit) navigate(titlePath(id));
    } catch (failure) {
      if (location.visit !== visit) return;
      report(failure);
      partlySaved = saved;
    } finally {
      busy = false;
    }
  }
</script>

{#if configuration && torrent}
  {#key configuration}
    <EditView
      {configuration}
      stored={stored ?? configuration}
      {partlySaved}
      name={torrent.name ?? t().common.untitled}
      automaticKind={configuration.kind === null ? torrent.kind : null}
      poster={posterUrl(torrent, imageGrant.current)}
      hasPoster={Boolean(torrent.poster)}
      cancelHref={titlePath(torrentId)}
      {busy}
      error={errors.general}
      fieldErrors={errors.fields}
      {stale}
      onreload={load}
      onedit={(key) => errors.clear(key)}
      onsave={save}
    />
  {/key}
{:else if loadError}
  <RetryAlert message={loadError()} onretry={load} />
{:else}
  <p class="text-text-muted" role="status">{t().common.loading}</p>
{/if}
