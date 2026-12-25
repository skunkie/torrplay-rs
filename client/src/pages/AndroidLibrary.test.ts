// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { render } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, assert, expect, it, vi } from "vitest";

import { torrent } from "../testing";
import LibraryView from "./LibraryView.svelte";

vi.mock("../lib/android", () => ({ android: true }));

afterEach(() => vi.unstubAllGlobals());

function library() {
  type Entry = Pick<IntersectionObserverEntry, "isIntersecting" | "time">;
  const callbacks: ((entries: Entry[]) => void)[] = [];
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      constructor(callback: (entries: Entry[]) => void) {
        callbacks.push(callback);
      }
      observe = vi.fn();
      disconnect = vi.fn();
    },
  );
  const items = [torrent(1)];
  const view = render(LibraryView, {
    torrents: items,
    facets: undefined,
    total: 1,
    query: {},
    loading: false,
    error: undefined,
    hasMore: false,
    poster: () => "blob:poster",
    onsearch: vi.fn(),
    onfilter: vi.fn(),
    onloadmore: vi.fn(),
    onretry: vi.fn(),
  });
  return { ...view, callbacks, items };
}

it("uses the latest Android poster visibility in each scroll batch", async () => {
  const { container, callbacks } = library();
  const [notify] = callbacks;
  assert(notify);
  notify([
    { time: 1, isIntersecting: false },
    { time: 2, isIntersecting: true },
    { time: 1.5, isIntersecting: false },
  ]);
  await tick();
  expect(container.querySelector("img")).toHaveAttribute("src", "blob:poster");
  notify([
    { time: 3, isIntersecting: true },
    { time: 3, isIntersecting: false },
  ]);
  await tick();
  expect(container.querySelector("img")).toBeNull();
});

it("ignores a disconnected observer when a title returns to the grid", async () => {
  const { container, callbacks, items, rerender } = library();
  await rerender({ torrents: [] });
  await rerender({ torrents: items });
  const [old, current] = callbacks;
  assert(old && current);
  current([{ time: 3, isIntersecting: true }]);
  await tick();
  old([{ time: 2, isIntersecting: false }]);
  await tick();
  expect(container.querySelector("img")).toHaveAttribute("src", "blob:poster");
});
