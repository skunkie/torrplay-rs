// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { tick } from "svelte";
import { on } from "svelte/events";

import { isBackKey } from "./arrows";
import { labelVisible } from "./poster-labels";
import { revealPosterStatus, stopRowPan, visiblePosterRect } from "./poster-viewport";

interface ActiveLabels {
  trigger: HTMLElement | undefined;
  pinned: boolean;
  dismiss: () => void;
}

export function createPosterBadges() {
  const overlays = new Map<HTMLElement, ActiveLabels & { anchor: DOMRect | undefined }>();

  // Moving an existing list item can blur the link before the browser
  // reinserts it. Preserve the card's current labels through that move,
  // including a previous Back dismissal or a deliberate scroll away.
  let moving: HTMLAnchorElement | undefined;
  function preserveFocus(grid: HTMLElement) {
    const link = document.activeElement;
    if (!(link instanceof HTMLAnchorElement) || !grid.contains(link)) return;
    moving = link;
    const previous = link.matches(":focus-visible") ? visiblePosterRect(link) : undefined;
    void tick().then(() => {
      if (moving !== link) return;
      if (link.isConnected && grid.contains(link) && document.activeElement === document.body)
        link.focus({ preventScroll: true });
      moving = undefined;
      if (!previous || link !== document.activeElement) return;
      const current = link.getBoundingClientRect();
      if (previous.top !== current.top || previous.left !== current.left) revealPosterStatus(link);
    });
  }

  function movingFocus(link: HTMLAnchorElement) {
    return moving === link;
  }

  function registerLabels(overlay: HTMLElement, labels: ActiveLabels) {
    const anchor = labels.pinned ? labels.trigger?.getBoundingClientRect() : undefined;
    overlays.set(overlay, { ...labels, anchor });
    return () => overlays.delete(overlay);
  }

  function watchGrid(grid: HTMLElement) {
    const offEdge = on(grid, "keydown", stopRowPan);
    const offDown = on(
      window,
      "pointerdown",
      (event) => {
        const path = event.composedPath();
        for (const [overlay, { trigger, dismiss }] of overlays) {
          if (!path.includes(overlay) && !(trigger && path.includes(trigger))) dismiss();
        }
      },
      { capture: true },
    );

    // Tapping an icon does not focus the link in every WebView.
    const offFocus = on(window, "focusin", () => {
      for (const { pinned, dismiss } of overlays.values()) if (pinned) dismiss();
    });
    // Scroll anchoring can change scrollY without moving the pinned icon
    // when a temporary row disappears above Recently added.
    const offScroll = on(
      window,
      "scroll",
      () => {
        for (const { trigger, anchor, dismiss } of overlays.values()) {
          if (!trigger || !anchor) continue;
          const current = trigger.getBoundingClientRect();
          if (Math.abs(current.y - anchor.y) >= 1 || Math.abs(current.x - anchor.x) >= 1) dismiss();
        }
      },
      { capture: true },
    );

    // Focus and hover can belong to different posters. One Back dismisses
    // every visible label without consuming Back for hidden or offscreen ones.
    const offKey = on(window, "keydown", (event) => {
      if (event.defaultPrevented || !isBackKey(event) || !overlays.size) return;
      if (document.querySelector("dialog[open], :popover-open")) return;
      // Pointer hit testing skips the engine banner even when it covers a label.
      const notices = Array.from(document.querySelectorAll("[data-fixed-notice]"), (node) =>
        node.getBoundingClientRect(),
      );
      for (const [overlay, { dismiss }] of overlays) {
        if (!labelVisible(overlay, notices)) continue;
        event.preventDefault();
        dismiss();
      }
    });
    return () => {
      offEdge();
      offDown();
      offFocus();
      offScroll();
      offKey();
    };
  }

  return { preserveFocus, movingFocus, registerLabels, watchGrid };
}
