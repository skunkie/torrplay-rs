<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { tick } from "svelte";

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
  let chooseApplication = $state<HTMLButtonElement>();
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
    if (choice.action === "clear_application" && !failed) {
      await tick();
      if (document.activeElement === document.body) chooseApplication?.focus();
    }
  }
</script>

{#if options}
  <section class="flex flex-col gap-3 border-b border-empty pb-4">
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div class="flex min-w-0 flex-col gap-1">
        <label for="default-player" class="font-semibold">{t().playerChoice.defaultPlayer}</label>
        {#if options.player === "torrplay"}
          <p id="default-player-hint" class="text-meta text-text-muted">
            {t().playerChoice.separateWindow}
          </p>
        {:else if options.player === "installed"}
          <p id="default-player-hint" class="text-meta text-text-muted">
            {t().playerChoice.installedPlayback}
          </p>
        {/if}
      </div>
      <SelectField
        id="default-player"
        label={t().playerChoice.defaultPlayer}
        {...options.player === "built_in" ? {} : { describedBy: "default-player-hint" }}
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
    </div>
    {#if options.installed_picker !== false}
      <div class="flex flex-wrap items-center gap-2">
        <button
          type="button"
          class="btn btn-secondary"
          bind:this={chooseApplication}
          disabled={busy}
          onclick={() => update({ action: "pick_application" })}
        >
          {t().playerChoice.chooseApplication}
        </button>
        {#if options.installed}
          <span class="min-w-0 text-meta wrap-break-word text-text-muted">{options.installed}</span>
        {/if}
        {#if options.installed_configured}
          <button
            type="button"
            class="btn btn-secondary"
            disabled={busy}
            onclick={() => update({ action: "clear_application" })}
          >
            {t().playerChoice.removeApplication}
          </button>
        {/if}
      </div>
    {/if}
    {#if failed}
      <p role="alert" class="alert text-arriving-text">{t().playerChoice.settingsFailed}</p>
    {/if}
  </section>
{/if}
