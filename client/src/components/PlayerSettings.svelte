<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { t } from "../lib/i18n/index.svelte";
  import {
    availablePlayers,
    playerChoice,
    playerLabel,
    updateChoice,
  } from "../lib/player/choice.svelte";
  import SelectField from "./SelectField.svelte";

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
    <SelectField
      id="default-player"
      label={t().playerChoice.defaultPlayer}
      class="field max-w-full self-start"
      value={options.player}
      options={[
        ...(!players.includes(options.player)
          ? [{ value: options.player, label: playerLabel(options.player), disabled: true }]
          : []),
        ...players.map((value) => ({ value, label: playerLabel(value) })),
      ]}
      disabled={busy}
      onchange={(player) => update({ action: "set", player })}
    />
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
