<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { type ComponentProps, onDestroy } from "svelte";

  import type { Torrent } from "../lib/backend";
  import { torrentDetails, torrentTitle } from "../lib/describe";
  import { t } from "../lib/i18n/index.svelte";
  import type { createPosterBadges } from "../lib/poster-badges";
  import { positionPosterLabels } from "../lib/poster-labels";
  import { followPosterFocus } from "../lib/poster-viewport";
  import { titlePath } from "../lib/routes";
  import Dotted from "./Dotted.svelte";
  import Icon from "./Icon.svelte";
  import Poster from "./Poster.svelte";

  type Badge = "disk" | "status";
  type IconName = ComponentProps<typeof Icon>["name"];
  interface Props {
    torrent: Torrent;
    url: string | undefined;
    index: number;
    focusStart?: boolean;
    badges: ReturnType<typeof createPosterBadges>;
  }

  let { torrent, url, index, focusStart, badges }: Props = $props();

  const stateIcons = {
    idle: "moon",
    downloading: "download",
    retrieving_metadata: "search",
    paused: "pause",
    in_grace: "clock",
    failed: "warning",
  } as const satisfies Record<Torrent["observed_state"], IconName>;

  const observedState = $derived(torrent.observed_state);
  const status = $derived(
    Object.hasOwn(stateIcons, observedState) ? stateIcons[observedState] : undefined,
  );
  const statusLabel = $derived(
    observedState === "downloading" ? t().system.downloading : t().states[observedState],
  );
  const disk = $derived(torrent.storage_mode === "disk");

  let link: HTMLAnchorElement;
  let keyboard = $state<"shown" | "dismissed">();
  const focused = $derived(keyboard !== undefined);
  const showFocus = $derived(keyboard === "shown");
  let pointer = $state.raw<{ mode: "hover" | "pinned"; badge: Badge }>();
  let leaveTimer: ReturnType<typeof setTimeout> | undefined;

  // Back can hide the labels without blurring the link. Focus can also
  // temporarily mask a hover that should resume when the link loses focus.
  function focus() {
    if (badges.movingFocus(link) || !link.matches(":focus-visible")) return;
    keyboard = "shown";
    if (pointer?.mode === "pinned") pointer = undefined;
  }

  function blur(event: FocusEvent) {
    if (!event.relatedTarget && badges.movingFocus(link)) return;
    keyboard = undefined;
    if (pointer?.mode === "pinned") pointer = undefined;
  }

  // Closing a label must not stop following the focused link on rotation.
  $effect(() => {
    if (focused) return followPosterFocus(link);
  });

  function clearPointer() {
    pointer = undefined;
    cancelLeave();
  }

  function dismiss() {
    // Escape can switch a tapped link to keyboard focus without a new focus event.
    if (focused || link.matches(":focus-visible")) keyboard = "dismissed";
    clearPointer();
  }

  function activate(event: MouseEvent) {
    if (!(event.target instanceof Element)) return;
    const badge = event.target.closest<HTMLElement>("[data-poster-badge]")?.dataset.posterBadge;
    if (badge !== "disk" && badge !== "status") return;
    // A middle click on a badge must not follow the enclosing link.
    if (event.button === 1) event.preventDefault();
    if (event.button !== 0 || event.defaultPrevented) return;
    event.preventDefault();
    const close = pointer?.mode === "pinned" && pointer.badge === badge;
    dismiss();
    if (!close) pointer = { mode: "pinned", badge };
  }

  function enter(event: PointerEvent, badge: Badge) {
    if (event.pointerType === "touch" || event.buttons || pointer?.mode === "pinned") return;
    cancelLeave();
    pointer = { mode: "hover", badge };
  }

  function cancelLeave() {
    clearTimeout(leaveTimer);
    leaveTimer = undefined;
  }
  onDestroy(cancelLeave);

  // Allow diagonal travel from either icon to its label across the title.
  function leave(badge: Badge) {
    if (pointer?.mode !== "hover" || pointer.badge !== badge) return;
    cancelLeave();
    leaveTimer = setTimeout(() => {
      leaveTimer = undefined;
      if (pointer?.mode === "hover" && pointer.badge === badge) pointer = undefined;
    }, 300);
  }

  function move() {
    if (leaveTimer !== undefined && pointer) leave(pointer.badge);
  }

  // Polling may supply a new torrent object without changing its position.
  const order = $derived(index);
  $effect(() => {
    void order;
    return clearPointer;
  });

  // A hover follows a change of status, a pin refers to the old status.
  function watchIcon(node: HTMLElement, badge: Badge) {
    if (badge === "status") void observedState;
    return () => {
      if (pointer?.badge === badge && (pointer.mode === "pinned" || node.matches(":active")))
        clearPointer();
    };
  }
  $effect(() => {
    if (pointer && !(pointer.badge === "disk" ? disk : status)) clearPointer();
  });

  function watchLabels(overlay: HTMLElement) {
    const active = pointer;
    const trigger = active
      ? (link.querySelector<HTMLElement>(`[data-poster-badge="${active.badge}"]`) ?? undefined)
      : undefined;
    const unregister = badges.registerLabels(overlay, {
      trigger,
      pinned: active?.mode === "pinned",
      dismiss,
    });
    const placement = positionPosterLabels(overlay, link, trigger, showFocus, dismiss);
    // A keyed move changes position without necessarily changing size.
    $effect(() => {
      void order;
      placement.reposition();
    });
    return () => {
      placement.destroy();
      unregister();
    };
  }
</script>

{#snippet indicator(badge: Badge, icon: IconName, label: string)}
  <span
    role="img"
    aria-label={label}
    data-poster-badge={badge}
    class="flex justify-end any-pointer-coarse:size-12 {badge === 'disk'
      ? 'w-(--disk-target) items-start pt-1 pr-1 text-hero-text sm:pt-2 sm:pr-2 @max-[8rem]:pr-0.5'
      : 'size-6 min-w-6 items-center'}"
    onpointerenter={(event) => enter(event, badge)}
    onpointerleave={() => leave(badge)}
    {@attach (node) => watchIcon(node, badge)}
  >
    <span
      class="flex size-6 items-center justify-center rounded-inner {badge === 'disk'
        ? 'bg-scrim/80'
        : 'bg-tile text-text-muted @max-[7.25rem]:size-5'}"
    >
      <Icon name={icon} class={badge === "disk" ? "size-3.5" : "size-4"} />
    </span>
  </span>
{/snippet}

{#snippet label(badge: Badge, text: string)}
  <!-- Keep the same bounds under a stationary mouse when keyboard
       focus changes. Only the available space determines the padding. -->
  <span
    data-poster-tooltip={badge}
    aria-hidden="true"
    class="pointer-events-auto block max-w-full py-1 group-data-beside:py-1 short:py-0"
    onpointerenter={(event) => enter(event, badge)}
    onpointerleave={() => leave(badge)}
  >
    <span
      class="block rounded-inner bg-raised px-2 py-1 text-xs font-medium wrap-anywhere shadow-lg ring-1 ring-text/15 @max-[8rem]:px-1 @max-[8rem]:tracking-tight @max-[6.5rem]:px-0.5 short:py-px short:leading-3.5"
      >{text}</span
    >
  </span>
{/snippet}

<a
  bind:this={link}
  href={titlePath(torrent.id)}
  data-focus-start={focusStart || undefined}
  data-focus-group="posters"
  data-poster-index={index}
  data-poster-state={observedState}
  onclickcapture={activate}
  onauxclickcapture={activate}
  class="@container relative flex flex-col rounded-button [--disk-target:1.75rem] sm:[--disk-target:2rem] any-pointer-coarse:[--disk-target:3rem]"
  onfocus={focus}
  onblur={blur}
  onpointermove={move}
>
  <span class="relative block">
    <Poster {url} title={torrentTitle(torrent)} kind={torrent.kind} showTitle={false} />
    {#if (showFocus || pointer) && (disk || status)}
      <!-- A displaced label can lie beyond the next row's disk badge.
           Keep it above the hover label that appears on the way there. -->
      <span
        {@attach watchLabels}
        data-drive={pointer?.badge === "disk" && !showFocus ? "" : undefined}
        class="group pointer-events-none absolute right-0 bottom-0 z-1 flex w-max max-w-full flex-col items-end gap-1 text-text data-beside:right-(--disk-target) data-beside:z-2 data-beside:max-w-[calc(100%-var(--disk-target))] data-drive:top-(--disk-target) data-drive:bottom-auto short:gap-[4px]"
      >
        {#if disk && (showFocus || pointer?.badge === "disk")}{@render label(
            "disk",
            t().add.disk,
          )}{/if}
        {#if status && (showFocus || pointer?.badge === "status")}{@render label(
            "status",
            statusLabel,
          )}{/if}
      </span>
    {/if}
  </span>
  <span class="mx-(--poster-title-margin,0) mt-2 truncate text-sm font-semibold short:mt-[6px]"
    >{torrentTitle(torrent)}</span
  >
  <span
    class="mt-2 flex min-h-6 items-center justify-between gap-1 text-xs text-text-muted @max-[7.25rem]:gap-0.5 any-pointer-coarse:mt-0 any-pointer-coarse:-mb-3 any-pointer-coarse:min-h-12"
  >
    <!-- Let the status target narrow before it can intercept taps on the media type. -->
    <Dotted
      parts={torrentDetails(torrent)}
      class="shrink-0 @max-[8rem]:[--spacing-dot:1em] @max-[7.25rem]:text-caption @max-[7.25rem]:tracking-tight @max-[7.25rem]:[--spacing-dot:0.8em]"
    />
    {#if status}{@render indicator("status", status, statusLabel)}{/if}
  </span>
  {#if disk}
    <span class="absolute inset-x-0 top-0 flex justify-end">
      {@render indicator("disk", "drive", t().add.disk)}
    </span>
  {/if}
</a>
