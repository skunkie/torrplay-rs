// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { afterEach, expect, it, vi } from "vitest";

import { stopRowPan } from "./poster-viewport";

afterEach(() => {
  vi.unstubAllGlobals();
  document.body.replaceChildren();
});

it("prevents sideways panning at a zoomed row end only for a visible poster that fits", () => {
  const grid = document.createElement("ul");
  const link = document.createElement("a");
  grid.append(link);
  document.body.append(grid);
  grid.addEventListener("keydown", stopRowPan);
  function place(left: number, top: number, width = 100) {
    link.getBoundingClientRect = () => new DOMRect(left, top, width, 40);
  }
  function press(key: string) {
    const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
    link.dispatchEvent(event);
    return event;
  }
  const viewport = { scale: 2, offsetLeft: 16, offsetTop: 0, width: 160, height: 400 };
  vi.stubGlobal("visualViewport", viewport);
  place(16, 0, 160);
  expect(press("ArrowLeft").defaultPrevented).toBe(true);
  expect(press("ArrowRight").defaultPrevented).toBe(true);
  expect(press("ArrowDown").defaultPrevented).toBe(false);
  place(16, 0, 161);
  expect(press("ArrowRight").defaultPrevented).toBe(false);
  place(90, 0);
  expect(press("ArrowRight").defaultPrevented).toBe(false);
  place(190, 0);
  expect(press("ArrowRight").defaultPrevented).toBe(false);
  place(16, 410);
  expect(press("ArrowLeft").defaultPrevented).toBe(false);
  place(16, 0);
  viewport.scale = 1;
  expect(press("ArrowLeft").defaultPrevented).toBe(false);
});
