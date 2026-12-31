// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { on } from "svelte/events";

// A poster can move or disappear under a finger. The release can land
// outside the grid or even on another page, so the guard lives with the app.
export function startPosterPressGuard() {
  const presses = new Map<number, NonNullable<ReturnType<typeof posterTarget>>>();
  let released: number | undefined;

  // A release need not produce a click. Keep only the latest release for
  // browsers that send a MouseEvent without a pointer ID.
  function forgetRelease() {
    if (released !== undefined) presses.delete(released);
    released = undefined;
  }

  function down(event: PointerEvent) {
    forgetRelease();
    presses.delete(event.pointerId);
    if (event.button !== 0 && event.button !== 1) return;
    const target = posterTarget(event);
    if (target) presses.set(event.pointerId, target);
  }

  function up(event: PointerEvent) {
    forgetRelease();
    if (presses.has(event.pointerId)) released = event.pointerId;
  }

  function click(event: MouseEvent) {
    if (released === undefined || !event.detail || (event.button !== 0 && event.button !== 1))
      return;
    const id =
      "pointerId" in event && typeof event.pointerId === "number" ? event.pointerId : released;
    const previous = presses.get(id);
    forgetRelease();
    if (!previous) return;
    const current = posterTarget(event);
    if (
      previous.node !== current?.node ||
      previous.index !== current.index ||
      previous.state !== current.state
    ) {
      event.preventDefault();
      event.stopPropagation();
    }
  }

  const capture = { capture: true };
  const stop = [
    on(window, "pointerdown", down, capture),
    on(window, "pointerup", up, capture),
    on(window, "pointercancel", (event) => presses.delete(event.pointerId), capture),
    on(window, "click", click, capture),
    on(window, "auxclick", click, capture),
  ];
  return () => stop.forEach((off) => off());
}

function posterTarget(event: MouseEvent) {
  if (!(event.target instanceof Element)) return;
  const link = event.target.closest<HTMLElement>("a[data-poster-index]");
  if (!link) return;
  // Artwork, title and metadata are one target. A label and an icon
  // have distinct lifetimes even when both describe the same badge.
  const node =
    event.target.closest<HTMLElement>("[data-poster-badge],[data-poster-tooltip]") ?? link;
  const badge = node.dataset.posterBadge ?? node.dataset.posterTooltip;
  return {
    node,
    index: link.dataset.posterIndex,
    state: badge === "status" ? link.dataset.posterState : undefined,
  };
}
