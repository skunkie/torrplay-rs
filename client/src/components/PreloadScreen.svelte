<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { heroTitleClasses } from "../lib/describe";
  import { formatBytes } from "../lib/format";
  import { t } from "../lib/i18n/index.svelte";
  import type { PreloadProgress } from "../lib/player/preload.svelte";
  import Dotted from "./Dotted.svelte";
  import Hero from "./Hero.svelte";
  import Icon from "./Icon.svelte";

  interface Props {
    title: string;
    subtitle?: string | undefined;
    poster?: string | undefined;
    preload: PreloadProgress | undefined;
    onskip: () => void;
    backHref?: string;
    onback?: () => void;
    headingId?: string;
  }

  let {
    title,
    subtitle,
    poster,
    preload,
    onskip,
    backHref,
    onback,
    headingId = "preloading",
  }: Props = $props();

  const TILES = 24;
  const total = $derived(preload?.target_bytes ?? 0);
  const completed = $derived(preload?.completed_bytes ?? 0);
  const ratio = $derived(total > 0 ? completed / total : 0);
  const percent = $derived(Math.floor(ratio * 100));
  const filledTiles = $derived(Math.floor(ratio * TILES));
</script>

<Hero
  url={poster}
  {title}
  labelledby={headingId}
  class="size-full"
  gutter="md:px-10 md:py-12 short:md:py-4"
  posterEverywhere
>
  {#snippet corner()}
    {@const classes = "absolute top-4 left-4 z-10 btn size-11 btn-glass px-0 md:top-6 md:left-10"}
    {#if backHref}
      <a href={backHref} data-returns aria-label={t().common.back} class={classes}>
        <Icon name="back" />
      </a>
    {:else if onback}
      <button type="button" aria-label={t().common.back} class={classes} onclick={onback}>
        <Icon name="back" />
      </button>
    {/if}
  {/snippet}
  <p class="mono text-accent-text uppercase">
    <Dotted parts={[t().player.preloading, subtitle]} />
  </p>
  <h1
    id={headingId}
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
    aria-valuenow={total > 0 ? percent : undefined}
    class="mt-1.5 grid max-w-xl grid-cols-24 gap-0.75"
  >
    {#each { length: TILES }, tile (tile)}
      <span
        class={[
          "h-3 rounded-sm",
          tile < filledTiles ? "bg-accent" : tile === filledTiles ? "bg-arriving" : "bg-current/20",
        ]}
      ></span>
    {/each}
  </div>
  <p role="status" class="font-mono text-meta font-medium text-hero-muted">
    {#if preload?.state === "queued"}
      {t().player.preloadQueued}
    {:else if total > 0}
      <Dotted
        parts={[t().common.percent(percent), `${formatBytes(completed)} / ${formatBytes(total)}`]}
      />
    {:else}
      {t().common.loading}
    {/if}
  </p>
  <button
    type="button"
    data-skip-preload
    {@attach (button) => {
      if (!button.closest("dialog")) button.focus();
    }}
    class="mt-1 btn btn-hero self-start"
    onclick={onskip}
  >
    <Icon name="play" class="size-4" />
    {t().player.playNow}
  </button>
</Hero>
