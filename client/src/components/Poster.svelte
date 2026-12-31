<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { TorrentKind } from "../lib/backend";
  import { breakParts } from "../lib/describe";
  import { toneOf } from "../lib/tone";
  import MediaIcon from "./MediaIcon.svelte";

  interface Props {
    /** The poster's URL, or `undefined` for a tile in the title's color. */
    url: string | undefined;
    title: string;
    /** Hide the caption when the surrounding layout already displays the title. */
    showTitle?: boolean;
    /** The media type for the icon on a tile without a poster. */
    kind?: TorrentKind | null;
  }

  let { url, title, showTitle = true, kind }: Props = $props();

  const tone = $derived(toneOf(title));
</script>

<span
  data-poster-tile
  class="relative block aspect-2/3 overflow-hidden rounded-button"
  style:background={tone.background}
  style:color={tone.color}
>
  {#if url}
    <img src={url} alt="" loading="lazy" class="absolute inset-0 size-full object-cover" />
  {:else}
    <MediaIcon {kind} class="absolute inset-0 m-auto h-auto w-[28%]" />
  {/if}
</span>
{#if showTitle}
  <span class="line-clamp-3 text-sm font-semibold wrap-break-word">
    {#each breakParts(title) as part, index (index)}{part}<wbr />{/each}
  </span>
{/if}
