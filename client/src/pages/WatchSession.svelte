<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import "@videojs/html/i18n";
  import "@videojs/html/video/player";
  import "@videojs/html/video/ui";
  import "../lib/player/labels";

  import type { Snippet } from "svelte";

  import type { AndroidPlaybackSession } from "../lib/player/android-session";
  import type { BrowserCheckpoints } from "../lib/player/browser-checkpoints";
  import { exitPlayerFullscreen } from "../lib/player/media";
  import WatchPage from "./WatchPage.svelte";

  interface Props {
    mobileSession: AndroidPlaybackSession;
    browserSession: BrowserCheckpoints;
    torrentId: string;
    fileId: string;
    playbackNotice: Snippet;
  }

  let { browserSession, mobileSession, torrentId, fileId, playbackNotice }: Props = $props();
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
      {#key `${torrentId}/${fileId}`}
        <WatchPage {browserSession} {mobileSession} {torrentId} {fileId} {exitPlaybackFullscreen} />
      {/key}
      {@render playbackNotice()}
    </media-container>
  </video-player>
</media-i18n>
