<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { onDestroy } from "svelte";

  import { menuOrDialogOpen, onLabelBack } from "../lib/label-dismissal";
  import { lastInputWasKey } from "../lib/navigation.svelte";
  import { positionTooltip, watchAnchor } from "../lib/tooltip";
  import { type Bounds, type TooltipConstraints, tooltipGap } from "../lib/tooltip-geometry";
  import { intersects, visibleArea, watchViewport } from "../lib/viewport";

  let {
    onactive,
    constraints,
    watchRelease,
  }: {
    onactive?: (active: boolean) => void;
    constraints?: (node: HTMLElement, anchor: DOMRect) => TooltipConstraints | undefined;
    watchRelease?: (dismiss: () => void) => (() => void) | undefined;
  } = $props();

  // A focused button and a different hovered button can both have a hint.
  let focused = $state<HTMLElement>();
  let hovered = $state<HTMLElement>();
  let touched = $state<HTMLElement>();
  const owners = $derived([
    ...new Set([focused, hovered, touched].filter((node) => node !== undefined)),
  ]);
  const labels = new WeakMap<Element, HTMLElement>();
  const paths = new WeakMap<HTMLElement, Bounds>();
  let leaveTimer: ReturnType<typeof setTimeout> | undefined;
  let holdTimer: ReturnType<typeof setTimeout> | undefined;
  let holding = $state(false);
  let suppressClick: HTMLElement | undefined;

  function trigger(target: EventTarget | null) {
    if (!(target instanceof Element)) return;
    return labels.get(target) ?? target.closest<HTMLElement>("[data-tooltip]") ?? undefined;
  }

  function cancelLeave() {
    clearTimeout(leaveTimer);
    leaveTimer = undefined;
  }

  function close() {
    cancelLeave();
    clearTimeout(holdTimer);
    holding = false;
    focused = hovered = touched = undefined;
  }
  onDestroy(close);

  $effect(() => {
    onactive?.(!!hovered || holding);
  });

  $effect(() => {
    if (!owners.length) return;
    return onLabelBack(() => {
      close();
      return true;
    });
  });

  function enter(event: PointerEvent) {
    if (event.pointerType === "touch" || event.buttons) return;
    if (!holding) touched = undefined;
    const node = trigger(event.target);
    if (node && trigger(event.relatedTarget) !== node && !menuOrDialogOpen()) {
      cancelLeave();
      hovered = node;
    }
  }

  function leave(event: PointerEvent) {
    if (event.pointerType === "touch" || !hovered) return;
    if (trigger(event.target) !== hovered || trigger(event.relatedTarget) === hovered) return;
    travel(event);
  }

  // A shifted hint can require crossing a rounded corner or another control.
  // Allow slow diagonal travel without putting an invisible hit target there.
  function travel(event: PointerEvent) {
    cancelLeave();
    const path = hovered && paths.get(hovered);
    if (
      !path ||
      event.clientX < path.left ||
      event.clientX > path.right ||
      event.clientY < path.top ||
      event.clientY > path.bottom
    ) {
      hovered = undefined;
      return;
    }
    leaveTimer = setTimeout(() => {
      leaveTimer = undefined;
      hovered = undefined;
    }, 300);
  }

  // A label is passive. Removing it on pointerdown would send the release
  // to the video underneath, where the player interprets it as a tap.
  function onLabel(event: MouseEvent) {
    if (!(event.target instanceof HTMLElement) || !labels.has(event.target)) return false;
    event.preventDefault();
    event.stopPropagation();
    return true;
  }

  function press(event: PointerEvent) {
    if (onLabel(event)) return;
    close();
    suppressClick = undefined;
    if (event.pointerType !== "touch" || !event.isPrimary) return;
    const node = trigger(event.target);
    if (!node) return;
    holdTimer = setTimeout(() => {
      if (!node.isConnected) return;
      if (!node.matches(":disabled")) suppressClick = node;
      if (menuOrDialogOpen()) return;
      holding = true;
      touched = node;
    }, 500);
  }

  function click(event: MouseEvent) {
    if (onLabel(event)) return;
    const held = suppressClick;
    suppressClick = undefined;
    if (held && event.detail && trigger(event.target) === held) {
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    close();
  }

  function focus(event: FocusEvent) {
    // Touch release may focus the player before the button. A disabled
    // button emits no click, so use the input source to recognize keyboard focus.
    if (touched && !lastInputWasKey()) return;
    touched = undefined;
    const node = trigger(event.target);
    if (node?.matches(":focus-visible") && !menuOrDialogOpen()) focused = node;
  }

  $effect(() => {
    if (touched && !holding)
      return watchRelease?.(() => {
        touched = undefined;
      });
  });

  function show(label: HTMLElement, node: HTMLElement) {
    labels.set(label, node);
    label.showPopover();
    function dismiss() {
      if (focused === node) focused = undefined;
      if (hovered === node) hovered = undefined;
      if (touched === node) {
        touched = undefined;
        holding = false;
      }
    }
    const position = () => {
      const anchor = node.getBoundingClientRect();
      if (!node.isConnected || !anchor.width || !anchor.height) {
        dismiss();
        return;
      }
      const area = visibleArea();
      if (!intersects(anchor, area)) {
        dismiss();
        return;
      }
      const neighbors = owners
        .filter((other) => other !== node)
        .map((other) => other.getBoundingClientRect());
      paths.set(node, positionTooltip(label, anchor, area, neighbors, constraints?.(node, anchor)));
    };
    $effect(position);
    // A queued scroll event can arrive just after hover or keyboard focus.
    const stopWatching = watchViewport([node, label], position, () => {
      if (node.matches(":hover, :focus-visible") || label.matches(":hover")) position();
      else dismiss();
    });
    const stopTracking = watchAnchor(node, position, dismiss);
    return () => {
      labels.delete(label);
      paths.delete(node);
      stopWatching();
      stopTracking();
      label.hidePopover();
    };
  }
</script>

<svelte:window
  onpointerover={enter}
  onpointerout={leave}
  onpointermove={(event) => {
    if (leaveTimer !== undefined && event.pointerType !== "touch") travel(event);
  }}
  onpointerdowncapture={press}
  onpointerupcapture={(event) => {
    onLabel(event);
    clearTimeout(holdTimer);
    holding = false;
  }}
  onpointercancel={() => {
    suppressClick = undefined;
    close();
  }}
  onclickcapture={click}
  onfocusin={focus}
  onfocusout={(event) => {
    if (event.target === focused) focused = undefined;
  }}
  onblur={close}
/>

<!-- Buttons already have localized accessible names. The transparent
     extension joins each label to its button even during slow travel. -->
{#each owners as node (node)}
  <span
    {@attach (label) => show(label, node)}
    popover="manual"
    aria-hidden="true"
    data-tooltip-label
    style:--tooltip-gap={`${tooltipGap}px`}
    class="pointer-events-auto fixed inset-auto m-0 overflow-visible tooltip-label after:absolute after:left-(--bridge-start) after:h-(--tooltip-gap) after:w-(--bridge-size) data-above:after:top-full data-below:after:bottom-full data-beside:after:top-(--bridge-start) data-beside:after:left-full data-beside:after:h-(--bridge-size) data-beside:after:w-(--tooltip-gap)"
    >{node.dataset.tooltip}</span
  >
{/each}
