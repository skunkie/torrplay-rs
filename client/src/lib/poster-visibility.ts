// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { SvelteSet } from "svelte/reactivity";

import { android } from "./android";

export function posterVisibility() {
  // Subscribe only near the viewport. Scrolling releases offscreen blobs.
  const visible = new SvelteSet<string>();
  function observe(node: HTMLElement, id: string) {
    if (!android) return;
    const update = (show: boolean) => {
      if (show) visible.add(id);
      else visible.delete(id);
    };
    let active = true;
    const observer = new IntersectionObserver(
      (entries) => {
        // One observer per tile. Rapid scrolling can queue both entry and exit.
        if (!active || !entries.length) return;
        const latest = entries.reduce((a, b) => (a.time > b.time ? a : b));
        update(latest.isIntersecting);
      },
      { rootMargin: "240px" },
    );
    observer.observe(node);
    return {
      destroy() {
        active = false;
        observer.disconnect();
        update(false);
      },
    };
  }
  return { observe, visible: (id: string) => !android || visible.has(id) };
}
