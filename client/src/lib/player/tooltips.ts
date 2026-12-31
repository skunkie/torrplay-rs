// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { measureLabel } from "../tooltip";
import { measureAbove, tooltipGap, tooltipTopInset } from "../tooltip-geometry";

export function playerConstraints(element: HTMLElement) {
  const slider = element.querySelector("media-time-slider")?.getBoundingClientRect();
  return { controls: upperControls(element), boundary: slider?.width ? slider.top : undefined };
}

export function watchControlsHidden(element: HTMLElement, dismiss: () => void) {
  const observer = new MutationObserver(() => {
    if (!element.matches("[data-visible], [data-held]")) dismiss();
  });
  observer.observe(element, { attributeFilter: ["data-visible", "data-held"] });
  return () => observer.disconnect();
}

function upperControls(container: HTMLElement) {
  return Array.from(
    container.querySelectorAll("[data-player-top] :is(a[href], button, [role=button])"),
    (control) => control.getBoundingClientRect(),
  );
}

// Reserve clearance before hover so an incoming hint cannot move its trigger.
// Measure at the bottom of the scroll range, excluding any previous reservation.
export function reserveTooltipSpace(element: HTMLElement, hints: HTMLElement | undefined) {
  const button = element.querySelector("[data-tooltip]");
  const boundary = element.querySelector("media-time-slider");
  if (!hints || !button || !boundary) {
    element.style.removeProperty("--hint-space");
    return;
  }
  const bounds = button.getBoundingClientRect();
  const limit = boundary.getBoundingClientRect();
  const height = hints.getBoundingClientRect().height;
  const reserved = parseFloat(element.style.getPropertyValue("--hint-space")) || 0;
  const remaining = element.scrollHeight - element.clientHeight - element.scrollTop;
  const roomAbove = bounds.top - element.getBoundingClientRect().top - remaining + reserved;
  const obstacles = upperControls(element);
  let aboveHeight = height;
  for (const label of hints.querySelectorAll<HTMLElement>("span")) {
    const area = label.getBoundingClientRect();
    const { box } = measureAbove(measureLabel(label), bounds, area, obstacles);
    aboveHeight = Math.max(aboveHeight, box.height);
    label.style.removeProperty("max-width");
  }
  const roomBelow = limit.top - bounds.bottom - reserved;
  const space =
    roomAbove < aboveHeight + tooltipGap + tooltipTopInset
      ? Math.max(0, height + tooltipGap - roomBelow)
      : 0;
  if (reserved !== space) element.style.setProperty("--hint-space", `${space}px`);
}
