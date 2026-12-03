<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { TorrentStatistics } from "../lib/backend";
  import { t } from "../lib/i18n/index.svelte";
  import { pieceCounts, pieceState } from "../lib/pieces";
  import Dotted from "./Dotted.svelte";
  import PieceLegend from "./PieceLegend.svelte";
  import PieceMap from "./PieceMap.svelte";

  interface Props {
    statistics: TorrentStatistics;
    /** Whether downloaded pieces show muted, as on a paused torrent. */
    muted: boolean;
    onhide: () => void;
  }

  let { statistics, muted, onhide }: Props = $props();

  const pieces = $derived(statistics.pieces);
  const counts = $derived(pieces ? pieceCounts(pieces) : undefined);
  const summary = $derived(
    pieces && counts
      ? t().download.piecesSummary(counts.downloaded, pieces.piece_count, counts.arriving)
      : [],
  );

  function stateLabel(state: "downloaded" | "arriving" | "missing"): string {
    if (state === "downloaded") return t().download.tileDownloaded;
    return state === "arriving" ? t().download.tileArriving : t().download.tileMissing;
  }
</script>

{#if pieces}
  <section aria-labelledby="all-pieces" class="flex flex-col gap-3 rounded-panel bg-tile p-4.5">
    <div class="flex flex-wrap items-center gap-x-4 gap-y-1">
      <h2 id="all-pieces" class="font-bold">{t().download.allPieces}</h2>
      <Dotted parts={summary} class="mr-auto mono text-text-muted" />
      <button type="button" class="btn btn-secondary" onclick={onhide}>{t().download.hide}</button>
    </div>

    <PieceMap
      {statistics}
      {muted}
      label={summary.join(" · ")}
      describe={(piece) => t().download.pieceHover(piece, stateLabel(pieceState(pieces, piece)))}
    />

    <PieceLegend missing {muted} />
  </section>
{/if}
