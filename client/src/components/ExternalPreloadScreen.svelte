<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { Torrent, TorrentFile } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { playbackSubtitle, torrentTitle } from "../lib/describe";
  import { imageGrant } from "../lib/grant.svelte";
  import { t } from "../lib/i18n/index.svelte";
  import { posterUrl } from "../lib/playback";
  import type { ExternalPreparation } from "../lib/player/choice.svelte";
  import PreloadScreen from "./PreloadScreen.svelte";

  let { preparation }: { preparation: ExternalPreparation } = $props();
  const backend = useBackend();

  let torrent = $state.raw<Torrent>();
  let file = $state.raw<TorrentFile>();

  $effect(() => {
    const { torrentId, fileId } = preparation;
    let current = true;
    void backend
      .getTorrent(torrentId)
      .then((result) => {
        if (current && !result.unchanged) torrent = result.data;
      })
      .catch(() => {});
    void backend
      .getFile(torrentId, fileId)
      .then((result) => {
        if (current) file = result;
      })
      .catch(() => {});
    return () => {
      current = false;
    };
  });
</script>

<dialog
  aria-labelledby="external-preloading"
  class="fixed inset-0 m-0 size-full max-h-none max-w-none p-0"
  {@attach (dialog) => {
    dialog.showModal();
    dialog.querySelector<HTMLButtonElement>("[data-skip-preload]")?.focus();
    return () => dialog.close();
  }}
  oncancel={(event) => {
    event.preventDefault();
    preparation.cancel();
  }}
>
  <PreloadScreen
    headingId="external-preloading"
    title={torrent ? torrentTitle(torrent) : t().common.untitled}
    subtitle={playbackSubtitle(torrent, file)}
    poster={torrent && posterUrl(torrent, imageGrant.current)}
    preload={preparation.preload.current}
    onskip={() => preparation.preload.skip()}
    onback={preparation.cancel}
  />
</dialog>
