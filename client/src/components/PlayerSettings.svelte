<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { tick } from "svelte";

  import {
    android,
    type AndroidPlayer,
    defaultAndroidPlayer,
    setAndroidPlayer,
  } from "../lib/android";
  import { formatBytes, formatDuration } from "../lib/format";
  import { t } from "../lib/i18n/index.svelte";
  import {
    availablePlayers,
    playerChoice,
    playerLabel,
    updateChoice,
  } from "../lib/player/choice.svelte";
  import SelectField from "./SelectField.svelte";

  let mobilePlayer = $state<AndroidPlayer>(android ? defaultAndroidPlayer() : "built_in");
  let busy = $state(false);
  let failure = $state<number | "generic">();
  let chooseApplication = $state<HTMLButtonElement>();
  const options = $derived(playerChoice.options);
  const players = $derived(availablePlayers());
  const bufferPresets = [
    { value: "standard", seconds: 5, mebibytes: 64 },
    { value: "larger", seconds: 10, mebibytes: 96 },
    { value: "largest", seconds: 15, mebibytes: 128 },
  ] as const;

  async function update(choice: Parameters<typeof updateChoice>[0]) {
    const bufferTrigger =
      choice.action === "set_torrplayer_buffer" &&
      document.activeElement instanceof HTMLButtonElement
        ? document.activeElement
        : undefined;
    busy = true;
    failure = undefined;
    try {
      await updateChoice(choice);
    } catch (error) {
      failure =
        error &&
        typeof error === "object" &&
        "required_player_settings_version" in error &&
        typeof error.required_player_settings_version === "number"
          ? error.required_player_settings_version
          : "generic";
    } finally {
      busy = false;
    }
    const focusTarget =
      choice.action === "clear_application" && failure === undefined
        ? chooseApplication
        : bufferTrigger;
    if (focusTarget) {
      await tick();
      if (document.activeElement === document.body) focusTarget.focus({ preventScroll: true });
    }
  }
</script>

{#if android}
  <section class="@container flex flex-col gap-3 border-b border-empty pb-4">
    <div class="grid grid-cols-1 items-center gap-2 @md:grid-cols-[minmax(0,1fr)_14rem] @md:gap-4">
      <label for="default-player" class="font-semibold">{t().playerChoice.defaultPlayer}</label>
      <SelectField
        id="default-player"
        label={t().playerChoice.defaultPlayer}
        class="field w-full"
        value={mobilePlayer}
        options={[
          { value: "built_in", label: t().playerChoice.builtIn },
          { value: "external", label: t().playerChoice.external },
        ]}
        onchange={(player: AndroidPlayer) => {
          if (setAndroidPlayer(player)) {
            mobilePlayer = player;
            failure = undefined;
          } else failure = "generic";
        }}
      />
    </div>
    {#if failure}<p role="alert" class="text-arriving-text">
        {t().playerChoice.settingsFailed}
      </p>{/if}
  </section>
{:else if options}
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
    {#if options.torrplay}
      <details>
        <summary class="w-fit cursor-pointer py-2 text-sm font-semibold">
          {t().playerChoice.advanced}
        </summary>
        <div class="flex flex-wrap items-center justify-between gap-3 pt-2">
          <div class="flex min-w-0 flex-col gap-1">
            <label for="torrplayer-buffer" class="font-semibold">{t().playerChoice.buffer}</label>
            <p id="torrplayer-buffer-hint" class="text-meta text-text-muted">
              {t().playerChoice.bufferHint}
            </p>
          </div>
          <SelectField
            id="torrplayer-buffer"
            label={t().playerChoice.buffer}
            describedBy="torrplayer-buffer-hint"
            class="field max-w-full self-start"
            value={options.torrplayer_buffer}
            options={bufferPresets.map(({ value, seconds, mebibytes }) => ({
              value,
              label: t().playerChoice.bufferPreset(
                t().playerChoice.bufferPresets[value],
                formatDuration(seconds),
                formatBytes(mebibytes * 1024 ** 2),
              ),
            }))}
            disabled={busy}
            onchange={(preset) => update({ action: "set_torrplayer_buffer", preset })}
          />
        </div>
      </details>
    {/if}
    {#if failure !== undefined}
      <p role="alert" class="alert text-arriving-text">
        {failure === "generic"
          ? t().playerChoice.settingsFailed
          : t().playerChoice.settingsVersion(failure)}
      </p>
    {/if}
  </section>
{/if}
