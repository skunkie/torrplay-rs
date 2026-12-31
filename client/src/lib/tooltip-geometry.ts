// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

export const tooltipGap = 6;
export const tooltipInset = 8;
export const tooltipTopInset = 4;

export type Bounds = Pick<DOMRect, "left" | "right" | "top" | "bottom">;
type Rect = Bounds & Pick<DOMRect, "width" | "height">;
type Measure = (width: number) => Pick<DOMRect, "width" | "height">;
export interface TooltipConstraints {
  controls?: readonly Rect[];
  adjacent?: readonly Rect[];
  boundary?: number | undefined;
}

// Top-row controls may span an entire trigger at enlarged text sizes.
// Use the wider free interval and remeasure after wrapping.
export function measureAbove(
  measure: Measure,
  anchor: Rect,
  area: { left: number; right: number },
  controls: readonly Rect[],
) {
  let left = area.left;
  let right = area.right;
  let box = measure(Math.max(0, right - left));
  for (const rect of controls) {
    if (
      !rect.width ||
      rect.top >= anchor.top ||
      rect.bottom <= anchor.top - box.height - tooltipGap
    )
      continue;
    if (rect.right <= left || rect.left >= right) continue;
    if (rect.left - left < right - rect.right) left = rect.right;
    else right = rect.left;
    if (box.width > right - left) box = measure(Math.max(0, right - left));
  }
  return { left, right, box };
}

function availableArea(anchor: Rect, viewport: Bounds, neighbors: readonly Rect[]) {
  const area = {
    left: viewport.left,
    right: viewport.right,
    top: viewport.top,
    bottom: viewport.bottom,
  };
  // Split horizontal space between neighbors. For stacked buttons,
  // prefer the outside edges so neither hint takes the shared gap.
  let stackedAbove = false;
  let stackedBelow = false;
  for (const rect of neighbors) {
    if (rect.left < anchor.right && rect.right > anchor.left) {
      if (anchor.bottom <= rect.top) stackedAbove = true;
      if (rect.bottom <= anchor.top) stackedBelow = true;
    }
    if (rect.bottom <= anchor.top || rect.top >= anchor.bottom) continue;
    if (rect.left >= anchor.right)
      area.right = Math.min(area.right, (anchor.right + rect.left) / 2);
    if (rect.right <= anchor.left) area.left = Math.max(area.left, (rect.right + anchor.left) / 2);
  }
  return { area, stackedAbove, stackedBelow };
}

function pointerPath(
  anchor: Rect,
  x: number,
  y: number,
  box: Pick<Rect, "width" | "height">,
  beside: boolean,
) {
  // Pointer travel can span both rectangles. Only the shared edge of
  // the gap should intercept events, leaving adjacent controls usable.
  const path = {
    left: Math.min(anchor.left, x),
    top: Math.min(anchor.top, y),
    right: Math.max(anchor.right, x + box.width),
    bottom: Math.max(anchor.bottom, y + box.height),
  };
  const start = Math.max(0, beside ? anchor.top - y : anchor.left - x);
  const end = beside
    ? Math.min(box.height, anchor.bottom - y)
    : Math.min(box.width, anchor.right - x);
  return {
    path,
    bridgeStart: start,
    bridgeSize: Math.max(0, end - start),
  };
}

export function placeTooltip(
  anchor: Rect,
  viewport: Bounds,
  neighbors: readonly Rect[],
  measure: Measure,
  { controls = [], adjacent = [], boundary }: TooltipConstraints = {},
) {
  const { area, stackedAbove, stackedBelow } = availableArea(anchor, viewport, neighbors);
  const bounds = { left: area.left + tooltipInset, right: area.right - tooltipInset };
  let { left: leftEdge, right: rightEdge, box } = measureAbove(measure, anchor, bounds, controls);
  // A wrapped hint may no longer fit above a scrolled button. Use
  // the full width of its lane below, stopping at the seek bar.
  const above = anchor.top - box.height - tooltipGap;
  const fitsAbove =
    above >= area.top + tooltipTopInset &&
    !adjacent.some((rect) => rect.bottom <= anchor.top && rect.bottom > above);
  if (!fitsAbove && boundary !== undefined && boundary >= anchor.bottom) {
    area.bottom = Math.min(area.bottom, boundary);
    leftEdge = bounds.left;
    rightEdge = bounds.right;
    box = measure(Math.max(0, rightEdge - leftEdge));
  }
  const below = anchor.bottom + tooltipGap;
  const fitsBelow =
    below + box.height <= area.bottom &&
    !adjacent.some((rect) => rect.top >= anchor.bottom && rect.top < below + box.height);
  // The Remove buttons are on the right. Either hint can wrap to the
  // left if its outside edge is blocked by the viewport or navigation.
  const sideWidth = anchor.left - area.left - tooltipInset - tooltipGap;
  const blocked =
    (stackedAbove && !fitsAbove) ||
    (stackedBelow && !fitsBelow) ||
    (!fitsAbove && !fitsBelow && adjacent.length > 0);
  const beside = blocked && sideWidth >= anchor.width;
  if (beside) box = measure(sideWidth);
  const useAbove = !beside && fitsAbove && !(stackedBelow && fitsBelow);
  const left = beside
    ? anchor.left - box.width - tooltipGap
    : anchor.left + (anchor.width - box.width) / 2;
  const top = beside ? anchor.top + (anchor.height - box.height) / 2 : useAbove ? above : below;
  const x = Math.max(leftEdge, Math.min(left, rightEdge - box.width));
  const y = Math.max(area.top, Math.min(top, area.bottom - box.height));

  return {
    x,
    y,
    box,
    side: beside ? "beside" : useAbove ? "above" : "below",
    ...pointerPath(anchor, x, y, box, beside),
  };
}
