// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, it } from "vitest";

import { placeTooltip } from "./tooltip-geometry";

function rect(left: number, top: number, width: number, height: number) {
  return { left, top, width, height, right: left + width, bottom: top + height };
}

function label(width: number, height: number) {
  return (available: number) => ({
    width: Math.min(width, available),
    height: height * Math.ceil(width / available),
  });
}

it("keeps hints inside a panned viewport and confines the bridge to the shared edge", () => {
  const area = rect(40, 20, 320, 200);
  for (const x of [40, 67, 178, 316]) {
    for (const y of [20, 53, 54, 130, 176]) {
      const button = rect(x, y, 44, 44);
      const hint = placeTooltip(button, area, [], label(150, 24));
      expect(hint.x).toBeGreaterThanOrEqual(area.left);
      expect(hint.x + hint.box.width).toBeLessThanOrEqual(area.right);
      expect(hint.y).toBeGreaterThanOrEqual(area.top);
      expect(hint.y + hint.box.height).toBeLessThanOrEqual(area.bottom);
      expect(hint.y >= button.bottom || hint.y + hint.box.height <= button.top).toBe(true);
      const start = hint.x + hint.bridgeStart;
      expect(start).toBe(Math.max(button.left, hint.x));
      expect(start + hint.bridgeSize).toBe(Math.min(button.right, hint.x + hint.box.width));
    }
  }
});

it("keeps wrapped neighbors separate regardless of focus order", () => {
  const row = rect(0, 0, 320, 260);
  const left = rect(28, 90, 44, 44);
  const right = rect(248, 90, 44, 44);
  const options = { controls: [rect(24, 12, 66, 66)], boundary: 200 };
  const measure = label(194, 30);
  const a = placeTooltip(left, row, [right], measure, options);
  const b = placeTooltip(right, row, [left], measure, options);
  expect(a.x + a.box.width).toBeLessThanOrEqual(b.x);
  expect(a.side).toBe("below");
  expect(a.y).toBeGreaterThanOrEqual(left.bottom);
  expect(a.y + a.box.height).toBeLessThanOrEqual(options.boundary);
  expect(b.side).toBe("above");
  expect(b.y + b.box.height).toBeLessThanOrEqual(right.top);
});

it("preserves diagonal travel without extending a hit target over an enlarged control", () => {
  const button = rect(28, 90, 44, 44);
  const back = rect(24, 12, 66, 66);
  const hint = placeTooltip(button, rect(0, 0, 320, 260), [], label(194, 36), { controls: [back] });
  expect(hint.x).toBeGreaterThanOrEqual(back.right);
  expect(hint.bridgeSize).toBe(0);
  expect(hint.path.left).toBe(button.left);
  expect(hint.path.right).toBe(hint.x + hint.box.width);
});

it("uses the outside edges of stacked buttons and wraps beside a blocked edge", () => {
  const first = rect(252, 12, 44, 44);
  const last = rect(252, 96, 44, 44);
  const measure = label(270, 24);
  for (const height of [148, 320]) {
    const area = rect(0, 0, 320, height);
    const top = placeTooltip(first, area, [last], measure);
    const bottom = placeTooltip(last, area, [first], measure);
    expect(top.side).toBe("beside");
    expect(top.x + top.box.width).toBeLessThanOrEqual(first.left);
    expect(top.y + top.box.height).toBeLessThanOrEqual(bottom.y);
    expect(bottom.side).toBe(height === 148 ? "beside" : "below");
    expect(bottom.y + bottom.box.height).toBeLessThanOrEqual(height);
  }
});

it("avoids inactive buttons above and below without moving a hint that fits", () => {
  const viewport = rect(0, 0, 350, 900);
  const button = rect(265, 420, 55, 55);
  const previous = rect(265, 315, 55, 55);
  const next = rect(265, 525, 55, 55);
  const fit = placeTooltip(button, viewport, [], label(250, 25), { adjacent: [previous, next] });
  expect(fit.side).toBe("above");
  const wrapped = label(340, 25);
  const lower = placeTooltip(button, viewport, [], wrapped, { adjacent: [previous] });
  expect(lower.y).toBeGreaterThanOrEqual(button.bottom);
  const middle = placeTooltip(button, viewport, [], wrapped, { adjacent: [previous, next] });
  expect(middle.x + middle.box.width).toBeLessThanOrEqual(button.left);
  expect(middle.bridgeSize).toBeGreaterThan(0);
});
