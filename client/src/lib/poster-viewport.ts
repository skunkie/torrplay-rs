// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { on } from "svelte/events";

// Client rectangles use layout viewport coordinates. On mobile the visible
// viewport can be smaller and can pan independently of document scrolling.
export function visibleArea() {
  const viewport = window.visualViewport;
  const top = viewport?.offsetTop ?? 0;
  const left = viewport?.offsetLeft ?? 0;
  const bottom = top + (viewport?.height ?? window.innerHeight);
  const bar = document.querySelector("[data-bottom-nav]")?.getBoundingClientRect();
  return {
    top,
    bottom: bar?.height ? Math.min(bottom, bar.top) : bottom,
    left,
    right: left + (viewport?.width ?? window.innerWidth),
  };
}

export function intersects(rect: DOMRect, area: ReturnType<typeof visibleArea>) {
  return (
    rect.bottom > area.top &&
    rect.top < area.bottom &&
    rect.right > area.left &&
    rect.left < area.right
  );
}

export function visiblePosterRect(link: HTMLElement) {
  const card = link.getBoundingClientRect();
  return intersects(card, visibleArea()) ? card : undefined;
}

export function watchViewport(nodes: HTMLElement[], resize: () => void, scroll: () => void) {
  const observer = new ResizeObserver(resize);
  for (const node of nodes) observer.observe(node);
  // Safe-area changes can resize only the bar's padding.
  const bar = document.querySelector("[data-bottom-nav]");
  if (bar) observer.observe(bar, { box: "border-box" });
  const offResize = on(window, "resize", resize);
  const offScroll = on(window, "scroll", scroll, { capture: true });
  const viewport = window.visualViewport;
  viewport?.addEventListener("resize", resize);
  viewport?.addEventListener("scroll", scroll);
  return () => {
    observer.disconnect();
    offResize();
    offScroll();
    viewport?.removeEventListener("resize", resize);
    viewport?.removeEventListener("scroll", scroll);
  };
}

// The document's capture handler has already moved focus if it found
// another target. At a row end a native pan can outlast the next key.
export function stopRowPan(event: KeyboardEvent) {
  if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
  if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey)
    return;
  const view = window.visualViewport;
  if (!view || view.scale <= 1 || !(event.target instanceof HTMLAnchorElement)) return;
  const rect = visiblePosterRect(event.target);
  // The visual viewport offset can round to a whole CSS pixel.
  if (
    rect &&
    rect.width <= view.width &&
    rect.left >= view.offsetLeft - 1 &&
    rect.right <= view.offsetLeft + view.width + 1
  )
    event.preventDefault();
}

export function revealPosterStatus(link: HTMLElement) {
  let card = link.getBoundingClientRect();
  let area = visibleArea();
  const fits = card.height <= area.bottom - area.top;
  const wide = card.width > area.right - area.left;
  const clippedX = card.left < area.left || card.right > area.right;
  // A wider grid can move a tall card up a row. Align its details at the
  // bottom even when the artwork and most of the card are above the viewport.
  const clippedY = !fits || card.bottom > area.bottom || card.top < area.top;
  // At the end of a document only native scrolling can pan the zoomed
  // viewport. Align oversized cards to the edge with the status icon.
  if (clippedX || (clippedY && (window.visualViewport?.scale ?? 1) > 1)) {
    link.scrollIntoView({
      inline: wide ? "end" : clippedX ? "center" : "nearest",
      block: fits ? "nearest" : "end",
      behavior: "instant",
    });
    card = link.getBoundingClientRect();
    area = visibleArea();
  }
  // Keep the single-line title within the same visible strip as the
  // status icon. Pinch zoom can leave fractional pixels at either edge.
  if (wide) {
    const start = Math.max(0, Math.ceil(area.left - card.left));
    const end = Math.max(0, Math.ceil(card.right - area.right));
    link.style.setProperty("--poster-title-margin", `${start}px ${end}px`);
  } else {
    link.style.removeProperty("--poster-title-margin");
  }
  // Native focus doesn't account for fixed navigation. On short screens
  // prioritize the title, status and labels at the bottom of the card.
  const delta =
    !fits || card.bottom > area.bottom
      ? Math.ceil(card.bottom - area.bottom)
      : card.top < area.top
        ? Math.floor(card.top - area.top)
        : 0;
  if (delta) window.scrollBy(0, delta);
}

export function followPosterFocus(link: HTMLAnchorElement) {
  let follow = true;
  function reveal() {
    if (link !== document.activeElement) return;
    if (follow) revealPosterStatus(link);
    else link.style.removeProperty("--poster-title-margin");
  }
  reveal();
  // Remember a deliberate scroll away before a resize changes the layout.
  const stop = watchViewport([link], reveal, () => {
    follow = !!visiblePosterRect(link);
  });
  return () => {
    stop();
    link.style.removeProperty("--poster-title-margin");
  };
}
