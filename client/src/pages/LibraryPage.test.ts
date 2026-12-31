// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import type { Conditional } from "../lib/api/http";
import type { PageRequest, Torrent, TorrentPage, TorrentQuery } from "../lib/backend";
import { backendContext } from "../lib/context";
import { engine } from "../lib/engine.svelte";
import { i18n } from "../lib/i18n/index.svelte";
import { location, navigate } from "../lib/navigation.svelte";
import { fakeBackend, torrent } from "../testing";
import LibraryPage from "./LibraryPage.svelte";

function page(items: Torrent[], next?: string): TorrentPage {
  return {
    items,
    total_count: items.length,
    facets: {
      total_count: items.length,
      uncategorized_count: items.length,
      categories: [],
      genres: [{ name: "Comedy", torrent_count: 1 }],
      listing_version: "lv-1",
    },
    links: { self: "/api/v1/torrents", ...(next ? { next } : {}) },
  };
}

/** A backend that answers listings with `answer` and records the calls. */
function backend(
  answer: (
    query: TorrentQuery,
    page: PageRequest,
  ) => Conditional<TorrentPage> | Promise<Conditional<TorrentPage>>,
) {
  const calls: [TorrentQuery, PageRequest][] = [];
  const fake = fakeBackend({
    async listTorrents(query, request) {
      calls.push([query, request]);
      return answer(query, request);
    },
    playbackGrant: async () => ({
      token: "tpk_test",
      expiresAt: new Date(Date.now() + 86_400_000),
    }),
  });
  return { fake, calls };
}

beforeEach(() => {
  navigate("/library");
});

afterEach(() => {
  vi.useRealTimers();
});

it("lists the library's torrents with their posters and loads more", async () => {
  const first = [
    torrent(1, { poster: { media_type: "image/png", size_bytes: 1, updated_at: "" } }),
  ];
  const { fake, calls } = backend((_, request) =>
    request.cursor === "c2"
      ? { unchanged: false, data: page([torrent(2)]), etag: '"2"' }
      : { unchanged: false, data: page(first, "/api/v1/torrents?cursor=c2"), etag: '"1"' },
  );
  const { container } = render(LibraryPage, { context: backendContext(fake) });
  await waitFor(() =>
    expect(container.querySelector("img")?.getAttribute("src")).toBe(
      `${first[0]?.links.poster}?v=&token=tpk_test`,
    ),
  );
  expect(screen.getByText("Title 1")).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("button", { name: "Show more" }));
  expect(await screen.findByText("Title 2")).toBeInTheDocument();
  expect(calls.at(-1)?.[1].cursor).toBe("c2");
});

it("updates a search result that appears on two pages without duplicating it", async () => {
  navigate("/library?q=harbor");
  const original = torrent(1, { title: "Harbor" });
  const renamed = { ...original, title: "East Harborline" };
  const { fake, calls } = backend((_, request) => ({
    unchanged: false,
    etag: '"search"',
    data:
      request.cursor === "second"
        ? page([torrent(2, { title: "Harborside" }), renamed], "/api/v1/torrents?cursor=third")
        : request.cursor === "third"
          ? page([torrent(3, { title: "South Harborline" })])
          : page([original], "/api/v1/torrents?cursor=second"),
  }));
  const { container } = render(LibraryPage, { context: backendContext(fake) });
  expect(await screen.findByText("Harbor")).toBeInTheDocument();

  await fireEvent.click(screen.getByRole("button", { name: "Show more" }));

  expect(await screen.findByText("East Harborline")).toBeInTheDocument();
  expect(screen.getByText("Harborside")).toBeInTheDocument();
  expect(screen.queryByText("Harbor")).not.toBeInTheDocument();
  expect(container.querySelectorAll(`a[href="/titles/${original.id}"]`)).toHaveLength(1);

  await fireEvent.click(screen.getByRole("button", { name: "Show more" }));
  expect(await screen.findByText("South Harborline")).toBeInTheDocument();
  expect(calls.at(-1)?.[1].cursor).toBe("third");
});

it("keeps filters in the page's query and searches after a pause", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const { fake, calls } = backend(() => ({ unchanged: false, data: page([]), etag: '"e"' }));
  render(LibraryPage, { context: backendContext(fake) });
  expect(await screen.findByText("The library is empty.")).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("button", { name: "Series" }));
  expect(location.search).toBe("?kind=series");
  await fireEvent.input(screen.getByRole("searchbox"), { target: { value: "show" } });
  expect(location.search).toBe("?kind=series");
  await vi.advanceTimersByTimeAsync(300);
  expect(location.search).toBe("?q=show&kind=series");
  await waitFor(() => expect(calls.at(-1)?.[0]).toEqual({ kind: "series", search: "show" }));
  expect(await screen.findByText("Nothing matches.")).toBeInTheDocument();
});

it("ignores a late refresh for the previous filters", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const saved = { unchanged: false, data: page([torrent(1)]), etag: '"saved"' } as const;
  let finishRefresh: (response: Conditional<TorrentPage>) => void = () => {};
  const pending = new Promise<Conditional<TorrentPage>>((resolve) => {
    finishRefresh = resolve;
  });
  const { fake, calls } = backend((query, request) => {
    if (request.etag === saved.etag) return pending;
    if (query.kind === "series") {
      return { unchanged: false, data: page([torrent(2)]), etag: '"series"' };
    }
    return saved;
  });
  render(LibraryPage, { context: backendContext(fake) });
  await screen.findByText("Title 1");
  await vi.advanceTimersByTimeAsync(5000);
  expect(calls.at(-1)?.[1].etag).toBe(saved.etag);
  await fireEvent.click(screen.getByRole("button", { name: "Series" }));
  await screen.findByText("Title 2");

  finishRefresh(saved);
  await vi.advanceTimersByTimeAsync(0);

  expect(screen.queryByText("Title 1")).not.toBeInTheDocument();
  expect(calls.at(-1)?.[0].kind).toBe("series");
});

it("labels every known poster state and omits unknown states", async () => {
  const states = [
    ["idle", "Idle", "moon"],
    ["downloading", "Downloading", "download"],
    ["retrieving_metadata", "Finding files", "search"],
    ["paused", "Paused", "pause"],
    ["in_grace", "In grace", "clock"],
    ["failed", "Failed", "warning"],
  ] as const;
  const { fake } = backend(() => ({
    unchanged: false,
    data: page([
      torrent(1, { observed_state: "future" as Torrent["observed_state"] }),
      ...states.map(([state], index) => torrent(index + 2, { observed_state: state })),
    ]),
    etag: '"test"',
  }));
  render(LibraryPage, { context: backendContext(fake) });
  await screen.findByText("Title 1");
  const card = (index: number) =>
    within(screen.getByRole("link", { name: new RegExp(`Title ${index}\\b`) }));
  expect(card(1).queryByRole("img")).not.toBeInTheDocument();
  for (const [index, [, label, name]] of states.entries()) {
    const poster = card(index + 2);
    expect(poster.queryByText(label)).not.toBeInTheDocument();
    const glyph = poster.getByRole("img", { name: label }).querySelector("svg");
    expect(glyph).toHaveAttribute("data-icon", name);
  }
});

it("labels disk posters independently of playback state", async () => {
  const disk = torrent(2, { storage_mode: "disk", observed_state: "paused" });
  const { fake } = backend(() => ({
    unchanged: false,
    data: page([
      disk,
      torrent(3, { storage_mode: "disk", observed_state: "future" as Torrent["observed_state"] }),
    ]),
    etag: '"test"',
  }));
  render(LibraryPage, { context: backendContext(fake) });
  const paused = within(await screen.findByRole("link", { name: /Title 2/ }));
  expect(paused.getByRole("img", { name: "On disk" })).toBeInTheDocument();
  expect(paused.getByRole("img", { name: "Paused" })).toBeInTheDocument();
  const standalone = within(screen.getByRole("link", { name: /Title 3/ }));
  expect(standalone.getAllByRole("img")).toHaveLength(1);
  const drive = standalone.getByRole("img", { name: "On disk" });
  expect(drive.querySelector('svg[data-icon="drive"]')).toBeInTheDocument();
  await fireEvent.pointerEnter(drive, { pointerType: "mouse" });
  expect(standalone.getByText("On disk")).toBeInTheDocument();
});

it("narrows what it holds at once, then shows what the server finds", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const harbor = torrent(1, { title: "Harbor" });
  const salt = torrent(2, { title: "Salt" });
  const typo = torrent(3, { title: "Harbour" });
  const { fake } = backend((query) => ({
    unchanged: false,
    data: page(query.search ? [harbor, typo] : [harbor, salt]),
    etag: `"${query.search ?? ""}"`,
  }));
  render(LibraryPage, { context: backendContext(fake) });
  expect(await screen.findByText("Salt")).toBeInTheDocument();

  await fireEvent.input(screen.getByRole("searchbox"), { target: { value: "harbor" } });
  expect(screen.getByText("Harbor")).toBeInTheDocument();
  expect(screen.queryByText("Salt")).not.toBeInTheDocument();
  expect(screen.queryByText("Harbour")).not.toBeInTheDocument();

  await vi.advanceTimersByTimeAsync(300);
  expect(await screen.findByText("Harbour")).toBeInTheDocument();
});

it("says nothing matches only once the server has answered", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const { fake } = backend((query) => ({
    unchanged: false,
    data: page(query.search ? [] : [torrent(1)]),
    etag: `"${query.search ?? ""}"`,
  }));
  render(LibraryPage, { context: backendContext(fake) });
  expect(await screen.findByText("Title 1")).toBeInTheDocument();

  await fireEvent.input(screen.getByRole("searchbox"), { target: { value: "nothing" } });
  expect(screen.getByText("Title 1")).toBeInTheDocument();
  expect(screen.queryByText("Nothing matches.")).not.toBeInTheDocument();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();

  await vi.advanceTimersByTimeAsync(300);
  expect(await screen.findByText("Nothing matches.")).toBeInTheDocument();
  expect(screen.queryByText("Title 1")).not.toBeInTheDocument();
});

it("keeps a typo's matches on screen while the search goes on", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const { fake } = backend(() => ({
    unchanged: false,
    data: page([torrent(1, { title: "Harbor" })]),
    etag: '"e"',
  }));
  render(LibraryPage, { context: backendContext(fake) });
  await fireEvent.input(await screen.findByRole("searchbox"), { target: { value: "harbr" } });
  await vi.advanceTimersByTimeAsync(300);
  expect(await screen.findByText("Harbor")).toBeInTheDocument();

  await fireEvent.input(screen.getByRole("searchbox"), { target: { value: "harbro" } });
  expect(screen.getByText("Harbor")).toBeInTheDocument();
});

it("does not offer more of an earlier search", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const { fake } = backend((query) => {
    if (query.search) throw new Error("offline");
    return {
      unchanged: false,
      data: page([torrent(1)], "/api/v1/torrents?cursor=c2"),
      etag: '"e"',
    };
  });
  render(LibraryPage, { context: backendContext(fake) });
  expect(await screen.findByRole("button", { name: "Show more" })).toBeInTheDocument();

  await fireEvent.input(screen.getByRole("searchbox"), { target: { value: "title" } });
  await vi.advanceTimersByTimeAsync(300);
  expect(await screen.findByRole("alert")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Show more" })).not.toBeInTheDocument();
});

it("stops loading when the server cannot answer a search", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const { fake } = backend((query) => {
    if (query.search) throw new Error("offline");
    return { unchanged: false, data: page([torrent(1)]), etag: '"e"' };
  });
  render(LibraryPage, { context: backendContext(fake) });
  expect(await screen.findByText("Title 1")).toBeInTheDocument();

  await fireEvent.input(screen.getByRole("searchbox"), { target: { value: "title" } });
  await vi.advanceTimersByTimeAsync(300);
  expect(await screen.findByRole("alert")).toBeInTheDocument();
  expect(screen.getByText("Title 1")).toBeInTheDocument();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
});

it("reports a failure and tries again", async () => {
  let fail = true;
  const { fake } = backend(() => {
    if (fail) throw new Error("offline");
    return { unchanged: false, data: page([torrent(3)]), etag: '"3"' };
  });
  render(LibraryPage, { context: backendContext(fake) });
  expect(await screen.findByRole("alert")).toHaveTextContent("TorrPlay could not be reached.");
  fail = false;
  await fireEvent.click(screen.getByRole("button", { name: "Try again" }));
  expect(await screen.findByText("Title 3")).toBeInTheDocument();
});

it("reads again by itself after a first read the banner reports", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  engine.status = "unreachable";
  let down = true;
  const { fake } = backend(() => {
    if (down) throw new TypeError("offline");
    return { unchanged: false, data: page([torrent(5)]), etag: '"5"' };
  });
  render(LibraryPage, { context: backendContext(fake) });
  await vi.advanceTimersByTimeAsync(0);
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();

  down = false;
  engine.status = "ready";
  await vi.advanceTimersByTimeAsync(5000);

  expect(await screen.findByText("Title 5")).toBeInTheDocument();
});

it("says nothing new while it reads again by itself", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  engine.status = "unreachable";
  const { fake } = backend(() => {
    throw new TypeError("offline");
  });
  render(LibraryPage, { context: backendContext(fake) });
  await vi.advanceTimersByTimeAsync(0);

  fake.listTorrents = vi.fn(() => new Promise<never>(() => {}));
  await vi.advanceTimersByTimeAsync(5000);

  expect(fake.listTorrents).toHaveBeenCalledOnce();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  engine.status = "ready";
});

it("formats every library filter count in the current locale", async () => {
  const data = page([torrent(1)]);
  data.facets = {
    ...data.facets,
    total_count: 34567,
    uncategorized_count: 12345,
    categories: [{ name: "Drama", torrent_count: 22222 }],
    genres: [{ name: "Comedy", torrent_count: 23456 }],
  };
  const { fake } = backend(() => ({ unchanged: false, data, etag: '"1"' }));
  render(LibraryPage, { context: backendContext(fake) });
  const category = await screen.findByRole("combobox", { name: "Category" });
  expect(category).toHaveTextContent("All (34,567)");
  try {
    i18n.locale = "ru";
    await screen.findByText("Все (34 567)");
    await fireEvent.click(category);
    await screen.findByText("Drama (22 222)");
    await screen.findByText("Без категории (12 345)");
    await fireEvent.click(screen.getByRole("combobox", { name: "Жанр" }));
    await screen.findByText("Comedy (23 456)");
  } finally {
    i18n.locale = "en-US";
  }
});

it("translates a failed next page without fetching it again", async () => {
  const { fake, calls } = backend((_, request) => {
    if (request.cursor) throw new TypeError("offline");
    return {
      unchanged: false,
      data: page([torrent(1)], "/api/v1/torrents?cursor=c2"),
      etag: '"1"',
    };
  });
  render(LibraryPage, { context: backendContext(fake) });
  await fireEvent.click(await screen.findByRole("button", { name: "Show more" }));
  await screen.findByRole("alert");
  try {
    i18n.locale = "ru";
    await screen.findByText("Не удалось подключиться к TorrPlay.");
    expect(calls.filter(([, request]) => request.cursor === "c2")).toHaveLength(1);
  } finally {
    i18n.locale = "en-US";
  }
});
