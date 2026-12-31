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
