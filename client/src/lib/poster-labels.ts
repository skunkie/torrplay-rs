// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { intersects, visibleArea, watchViewport } from "./poster-viewport";

export function labelVisible(overlay: HTMLElement, notices: readonly DOMRect[] = []) {
  const area = visibleArea();
  return Array.from(overlay.children).some((label) => {
    // Ignore transparent space for pointer travel around the label.
    const rect = (label.firstElementChild ?? label).getBoundingClientRect();
    if (!intersects(rect, area)) return false;
    return !notices.some(
      (notice) =>
        notice.left <= Math.max(rect.left, area.left) &&
        notice.right >= Math.min(rect.right, area.right) &&
        notice.top <= Math.max(rect.top, area.top) &&
        notice.bottom >= Math.min(rect.bottom, area.bottom),
    );
  });
}

type Area = ReturnType<typeof visibleArea>;

function moveTo(overlay: HTMLElement, rect: DOMRect, left: number, top: number) {
  if (left !== rect.left || top !== rect.top)
    overlay.style.translate = `${left - rect.left}px ${top - rect.top}px`;
}

function besideIcon(overlay: HTMLElement, icon: DOMRect, tile: DOMRect, area: Area) {
  let rect = overlay.getBoundingClientRect();
  const before = rect.right - area.left;
  const after = area.right - icon.right;
  const useRight = before < rect.width && after > before;
  const space = useRight ? after : before;

  // CSS leaves a disk target's width free for the next row. If zoom
  // leaves less than one target on either side, try the other axis
  // before wrapping a long label into a column of single letters.
  const target = tile.right - rect.right;
  if (space < rect.width && space < target) {
    overlay.style.maxWidth = `${Math.min(tile.width, area.right - area.left)}px`;
    rect = overlay.getBoundingClientRect();
    // Use the space immediately below a status if the next poster has no
    // disk badge. Hit testing also sees targets behind the current label.
    const x = (Math.max(icon.left, area.left) + Math.min(icon.right, area.right)) / 2;
    const neighbor = document
      .elementsFromPoint(x, icon.bottom + target / 2)
      .find((node) => node.matches("[data-poster-badge=disk]"));
    const below = neighbor?.getBoundingClientRect().bottom ?? icon.bottom;
    const above = icon.top - target - rect.height;
    const fitsBelow = below + rect.height <= area.bottom;
    if (fitsBelow || above >= area.top) {
      const top = fitsBelow ? below : above;
      const left = Math.max(area.left, Math.min(tile.left, area.right - rect.width));
      return moveTo(overlay, rect, left, top);
    }
  }
  if (space < rect.width) {
    overlay.style.maxWidth = `${Math.max(0, space)}px`;
    rect = overlay.getBoundingClientRect();
  }
  const top = Math.max(area.top, Math.min(icon.top, area.bottom - rect.height));
  moveTo(overlay, rect, useRight ? icon.right : rect.left, top);
}

// CSS anchors the labels to the artwork. Adjust only when there are
// two labels or a cropped poster leaves too little space at the anchor.
export function positionPosterLabels(
  overlay: HTMLElement,
  link: HTMLAnchorElement,
  trigger: HTMLElement | undefined,
  keyboard: boolean,
  dismiss: () => void,
) {
  const art = overlay.parentElement ?? link;
  // Both keyboard labels move together. Crossing one on the way to
  // the other must not switch the anchor to an offscreen icon.
  function visibleIcon(area: Area) {
    if (!trigger) return;
    const icons = keyboard ? link.querySelectorAll("[data-poster-badge]") : [trigger];
    for (const node of icons) {
      const rect = node.getBoundingClientRect();
      if (intersects(rect, area)) return rect;
    }
  }

  function position() {
    const tile = art.getBoundingClientRect();
    if (!tile.width) return;
    const area = visibleArea();
    const icon = visibleIcon(area);
    if (!keyboard && !icon) {
      dismiss();
      return;
    }

    overlay.removeAttribute("data-beside");
    overlay.style.maxWidth = "";
    overlay.style.translate = "";
    const first = overlay.firstElementChild;
    if (first instanceof HTMLElement) first.style.transform = "";
    // Use whole CSS pixels so rounding a translation at fractional zoom
    // cannot put the right edge outside the visual viewport.
    const width = Math.floor(area.right - area.left);
    if (tile.width > width) overlay.style.maxWidth = `${width}px`;
    const rect = overlay.getBoundingClientRect();
    if (icon && (rect.top < area.top || rect.bottom > area.bottom)) {
      overlay.style.maxWidth = "";
      overlay.toggleAttribute("data-beside", true);
      return besideIcon(overlay, icon, tile, area);
    }
    const drive = keyboard && link.querySelector("[data-poster-badge=disk]");
    if (drive && first instanceof HTMLElement) {
      // Move the disk label up toward its icon without overlapping
      // either the status label or the top of the viewport.
      const lift = Math.max(0, rect.top - Math.max(drive.getBoundingClientRect().bottom, area.top));
      first.style.transform = lift ? `translateY(-${lift}px)` : "";
    }
    if (icon || (tile.width > width && intersects(tile, area))) {
      const left = Math.max(area.left, Math.min(rect.left, area.left + width - rect.width));
      moveTo(overlay, rect, left, rect.top);
    }
  }

  const stop = watchViewport([overlay, art], position, position);
  return {
    reposition: position,
    destroy() {
      stop();
      overlay.removeAttribute("data-beside");
      overlay.style.maxWidth = "";
      overlay.style.translate = "";
      if (overlay.firstElementChild instanceof HTMLElement)
        overlay.firstElementChild.style.transform = "";
    },
  };
}
