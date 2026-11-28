<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { t } from "../lib/i18n/index.svelte";
  import {
    availablePlayers,
    type Player,
    playerChoice,
    playerLabel,
    updateChoice,
  } from "../lib/player/choice.svelte";

  let busy = $state(false);
  let failed = $state(false);
  const options = $derived(playerChoice.options);
  const players = $derived(availablePlayers());

  async function update(choice: Parameters<typeof updateChoice>[0]) {
    busy = true;
    failed = false;
    try {
      await updateChoice(choice);
    } catch {
      failed = true;
    } finally {
      busy = false;
    }
  }
</script>

{#if options}
  <section class="flex flex-col gap-3 border-b border-empty pb-4">
    <label for="default-player" class="font-semibold">{t().playerChoice.defaultPlayer}</label>
    <select
      id="default-player"
      class="field max-w-full self-start"
      value={options.player}
      disabled={busy}
      onchange={(event) => update({ action: "set", player: event.currentTarget.value as Player })}
    >
      {#if !players.includes(options.player)}
        <option value={options.player} disabled>{playerLabel(options.player)}</option>
      {/if}
      {#each players as player (player)}
        <option value={player}>{playerLabel(player)}</option>
      {/each}
    </select>
    {#if options.player === "torrplay"}
      <p class="text-meta text-text-muted">{t().playerChoice.separateWindow}</p>
    {:else if options.player === "installed"}
      <p class="text-meta text-text-muted">{t().playerChoice.installedPlayback}</p>
    {/if}
    <div class="flex flex-wrap items-center gap-2">
      <button
        type="button"
        class="btn"
        disabled={busy}
        onclick={() => update({ action: "pick_application" })}
      >
        {t().playerChoice.chooseApplication}
      </button>
      {#if options.installed}
        <span>{options.installed}</span>
      {/if}
    </div>
    {#if failed}
      <p role="alert" class="text-arriving-text">{t().playerChoice.settingsFailed}</p>
    {/if}
  </section>
{/if}
