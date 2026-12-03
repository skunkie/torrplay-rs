<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { VideoPlayerElement } from "@videojs/html/video";
  import { tick } from "svelte";

  import { isBackKey } from "../lib/arrows";
  import { t } from "../lib/i18n/index.svelte";
  import {
    availablePlayers,
    launchPending,
    type Player,
    playerChoice,
    playerLabel,
  } from "../lib/player/choice.svelte";
  import Icon from "./Icon.svelte";

  interface Props {
    selected?: Player | undefined;
    /** The player in use. Null means it is unknown during recovery. */
    current?: Player | null;
    allowSingleOption?: boolean;
    excludeBuiltIn?: boolean;
    appearance: "hero" | "player";
    onselect: (player: Player) => void;
  }

  let {
    selected,
    current,
    allowSingleOption = false,
    excludeBuiltIn = false,
    appearance,
    onselect,
  }: Props = $props();
  const popupId = $props.id();
  let open = $state(false);
  let trigger: HTMLButtonElement | undefined = $state();
  let popup: HTMLUListElement | undefined = $state();
  const players = $derived(
    availablePlayers().filter((player) => !excludeBuiltIn || player !== "built_in"),
  );
  const activePlayer = $derived(
    selected ?? (current === undefined ? (playerChoice.options?.player ?? "built_in") : current),
  );
  const label = $derived(activePlayer ? playerLabel(activePlayer) : t().playerChoice.choose);

  function position() {
    if (!trigger || !popup || !open) return;

    const gap = 4;
    const edge = 8;
    const anchor = trigger.getBoundingClientRect();
    const viewport = document.documentElement;
    if (
      anchor.bottom <= 0 ||
      anchor.top >= viewport.clientHeight ||
      anchor.right <= 0 ||
      anchor.left >= viewport.clientWidth
    ) {
      popup.hidePopover();
      return;
    }
    const below = viewport.clientHeight - anchor.bottom - gap - edge;
    const above = anchor.top - gap - edge;
    const placeAbove = below < popup.scrollHeight && above > below;
    popup.style.maxHeight = `${Math.max(0, placeAbove ? above : below)}px`;
    popup.style.top = `${placeAbove ? anchor.top - gap - popup.offsetHeight : anchor.bottom + gap}px`;
    const rightmost = viewport.clientWidth - popup.offsetWidth - edge;
    const left = anchor.left <= rightmost ? anchor.left : anchor.right - popup.offsetWidth;
    popup.style.left = `${Math.max(edge, Math.min(left, rightmost))}px`;
  }

  $effect(() => {
    if (!open) return;
    const releaseControls = popup
      ?.closest<VideoPlayerElement>("video-player")
      ?.store.requestControlsLock();
    window.addEventListener("resize", position);
    window.addEventListener("scroll", position, { capture: true });
    return () => {
      releaseControls?.();
      window.removeEventListener("resize", position);
      window.removeEventListener("scroll", position, { capture: true });
    };
  });

  $effect.pre(() => {
    if (!open || !popup) return;
    const options = players;
    const list = popup;
    const focused = document.activeElement;
    const choice = focused?.getAttribute("data-player-option");
    const restoreFocus =
      list.contains(focused) && choice && !options.some((player) => player === choice);

    // Capture focus before Svelte removes an option, then measure the updated list.
    void tick().then(() => {
      if (!open || popup !== list) return;
      position();
      if (open && restoreFocus && document.activeElement === document.body) {
        list
          .querySelector<HTMLButtonElement>("button:not(:disabled)")
          ?.focus({ preventScroll: true });
      }
    });
  });

  async function showOptions(event: ToggleEvent) {
    if (event.newState !== "open") return;
    await tick();
    position();
    popup
      ?.querySelector<HTMLButtonElement>("button:not(:disabled)")
      ?.focus({ preventScroll: true });
  }

  function closeAndRestoreFocus() {
    popup?.hidePopover();
    trigger?.focus();
  }

  function choose(player: Player) {
    onselect(player);
    closeAndRestoreFocus();
  }
</script>

{#if players.length > 1 || (players.length === 1 && (allowSingleOption || excludeBuiltIn))}
  <!-- Let the popover close before the watch page handles Escape as Back. -->
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <div
    class="max-w-full"
    data-player-chooser-open={open || undefined}
    onfocusout={(event) => {
      // In WebKit a pointer can blur the focused option without focusing the
      // clicked button. The popover handles outside pointer dismissal itself.
      if (
        open &&
        event.relatedTarget &&
        !event.currentTarget.contains(event.relatedTarget as Node)
      ) {
        popup?.hidePopover();
      }
    }}
    onkeydown={(event) => {
      if (!open) return;
      if (isBackKey(event)) {
        event.preventDefault();
        event.stopPropagation();
        closeAndRestoreFocus();
      } else if (
        appearance === "player" &&
        !event.altKey &&
        !event.ctrlKey &&
        !event.metaKey &&
        /^[a-z]$/i.test(event.key)
      ) {
        // The document's playback shortcuts must not act through the chooser.
        event.stopPropagation();
      }
    }}
    role="group"
  >
    <button
      type="button"
      class={[
        "btn max-w-full btn-glass",
        appearance === "hero" && "h-12 rounded-button px-5 max-md:px-3",
      ]}
      aria-expanded={open}
      aria-controls={popupId}
      popovertarget={popupId}
      bind:this={trigger}
      disabled={players.every((player) => launchPending(player))}
    >
      <span class="truncate">{label}</span>
      <Icon name="chevron-down" class="size-4 shrink-0" />
    </button>
    <ul
      id={popupId}
      popover
      bind:this={popup}
      onbeforetoggle={(event) => (open = event.newState === "open")}
      ontoggle={showOptions}
      class="fixed inset-auto m-0 player-menu overflow-y-auto shadow-lg"
    >
      {#if open}
        {#each players as player (player)}
          <li>
            <button
              type="button"
              class="player-menu-item w-full text-start enabled:hover:bg-tile disabled:opacity-50"
              disabled={launchPending(player)}
              aria-current={player === activePlayer ? "true" : undefined}
              data-player-option={player}
              onmousedown={(event) => {
                // Keep WebKit from moving focus outside the popover before click.
                if (event.button === 0) event.preventDefault();
              }}
              onclick={() => choose(player)}
            >
              {playerLabel(player)}
            </button>
          </li>
        {/each}
      {/if}
    </ul>
  </div>
{/if}
