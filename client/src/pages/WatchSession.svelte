<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import "@videojs/html/i18n";
  import "@videojs/html/video/player";
  import "@videojs/html/video/ui";
  import "../lib/player/labels";

  import { playerChoice } from "../lib/player/choice.svelte";
  import { exitPlayerFullscreen } from "../lib/player/media";
  import { profiles } from "../lib/profile.svelte";
  import WatchPage from "./WatchPage.svelte";

  interface Props {
    torrentId: string;
    fileId: string;
  }

  let { torrentId, fileId }: Props = $props();
  let container = $state<HTMLElement>();

  async function exitPlaybackFullscreen(media: HTMLMediaElement | undefined): Promise<void> {
    if (container) await exitPlayerFullscreen(container, media);
  }
</script>

<!-- Fullscreen belongs to the session. Only per-file playback state resets. -->
<media-i18n class="fixed inset-0 z-50 block">
  <video-player class="block size-full">
    <media-container
      bind:this={container}
      class="@container-size relative block size-full overflow-hidden"
    >
      {#key `${torrentId}/${fileId}/${playerChoice.supported ? (profiles.current?.id ?? "") : ""}`}
        <WatchPage {torrentId} {fileId} {exitPlaybackFullscreen} />
      {/key}
    </media-container>
  </video-player>
</media-i18n>
