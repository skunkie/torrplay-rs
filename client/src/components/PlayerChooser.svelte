<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { tick } from "svelte";

  import { t } from "../lib/i18n/index.svelte";
  import { navigate } from "../lib/navigation.svelte";
  import {
    availablePlayers,
    explicitPlayback,
    type Player,
    playerChoice,
    playerLabel,
  } from "../lib/player/choice.svelte";

  interface Props {
    path: string;
    onselect?: (player: Player) => void;
  }

  let { path, onselect }: Props = $props();
  let open = $state(false);
  let trigger: HTMLButtonElement | undefined = $state();
  let first: HTMLButtonElement | undefined = $state();
  const players = $derived(availablePlayers());

  async function toggle() {
    open = !open;
    if (open) {
      await tick();
      first?.focus();
    }
  }

  function choose(player: Player) {
    open = false;
    trigger?.focus();
    if (onselect) onselect(player);
    else if (!explicitPlayback(path, player)) navigate(path);
  }
</script>

{#if players.length > 1}
  <!-- Escape applies to the trigger and all of the popup's buttons. -->
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <div
    class="relative"
    onfocusout={(event) => {
      if (!event.currentTarget.contains(event.relatedTarget as Node | null)) open = false;
    }}
    onkeydown={(event) => {
      if (open && event.key === "Escape") {
        event.stopPropagation();
        open = false;
        trigger?.focus();
      }
    }}
    role="group"
  >
    <button
      type="button"
      class="btn btn-glass"
      aria-expanded={open}
      bind:this={trigger}
      onclick={toggle}
      disabled={playerChoice.pending}>{t().playerChoice.choose}</button
    >
    {#if open}
      <ul
        class="absolute inset-e-0 top-full z-10 mt-1 w-max max-w-60 rounded-panel bg-raised p-1 shadow-lg"
      >
        {#each players as player, index (player)}
          <li>
            {#if index === 0}
              <button
                type="button"
                class="btn w-full justify-start"
                bind:this={first}
                onclick={() => choose(player)}
              >
                {playerLabel(player)}
              </button>
            {:else}
              <button type="button" class="btn w-full justify-start" onclick={() => choose(player)}>
                {playerLabel(player)}
              </button>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </div>
{/if}
