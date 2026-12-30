<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { Torrent } from "../lib/backend";
  import { createPosterBadges } from "../lib/poster-badges";
  import { posterVisibility } from "../lib/poster-visibility";
  import PosterCard from "./PosterCard.svelte";

  interface Props {
    torrents: Torrent[];
    poster: (torrent: Torrent) => string | undefined;
    focusFirst?: boolean;
    class?: string;
  }

  let { torrents, poster, focusFirst = false, class: classes = "" }: Props = $props();
  const badges = createPosterBadges();
  const { observe, visible } = posterVisibility();
  let grid: HTMLUListElement;

  $effect.pre(() => {
    void torrents;
    if (grid) badges.preserveFocus(grid);
  });
</script>

<ul
  bind:this={grid}
  class="poster-grid {classes}"
  hidden={!torrents.length}
  {@attach badges.watchGrid}
>
  {#each torrents as torrent, index (torrent.id)}
    <li use:observe={torrent.id}>
      <PosterCard
        {torrent}
        {index}
        {badges}
        focusStart={focusFirst && index === 0}
        url={visible(torrent.id) ? poster(torrent) : undefined}
      />
    </li>
  {/each}
</ul>
