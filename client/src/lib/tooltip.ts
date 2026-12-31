// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { type Bounds, placeTooltip, type TooltipConstraints } from "./tooltip-geometry";

export function measureLabel(label: HTMLElement) {
  return (width: number) => {
    label.style.maxWidth = `${width}px`;
    return label.getBoundingClientRect();
  };
}

export function positionTooltip(
  label: HTMLElement,
  anchor: DOMRect,
  area: Bounds,
  neighbors: DOMRect[],
  constraints?: TooltipConstraints,
) {
  const { x, y, side, path, bridgeStart, bridgeSize } = placeTooltip(
    anchor,
    area,
    neighbors,
    measureLabel(label),
    constraints,
  );
  for (const direction of ["above", "below", "beside"])
    label.toggleAttribute("data-" + direction, side === direction);
  label.style.left = `${x}px`;
  label.style.top = `${y}px`;
  label.style.setProperty("--bridge-start", `${bridgeStart}px`);
  label.style.setProperty("--bridge-size", `${bridgeSize}px`);
  return path;
}

// A keyed row can move without resizing or leaving the viewport. Narrow
// the observer to its current bounds and re-arm it after a displacement.
export function watchAnchor(node: HTMLElement, position: () => void, dismiss: () => void) {
  let observer: IntersectionObserver;
  function observe() {
    const rect = node.getBoundingClientRect();
    const margin = [
      -Math.floor(rect.top),
      Math.ceil(rect.right) - document.documentElement.clientWidth,
      Math.ceil(rect.bottom) - document.documentElement.clientHeight,
      -Math.floor(rect.left),
    ];
    observer = new IntersectionObserver(
      ([entry], source) => {
        if (!entry || source !== observer) return;
        const current = node.getBoundingClientRect();
        if (
          current.x !== rect.x ||
          current.y !== rect.y ||
          current.width !== rect.width ||
          current.height !== rect.height
        ) {
          observer.disconnect();
          position();
          if (node.isConnected && current.width && current.height) observe();
        } else if (!entry.isIntersecting) dismiss();
      },
      { rootMargin: margin.map((v) => v + "px").join(" "), threshold: [0, 1] },
    );
    observer.observe(node);
  }
  observe();
  return () => {
    observer.disconnect();
    observer.takeRecords();
  };
}
