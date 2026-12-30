// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, within } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import App from "../App.svelte";
import { ApiError, type Conditional } from "../lib/api/http";
import type {
  Backend,
  Profile,
  Torrent,
  TorrentPage,
  UpNextEntry,
  UpNextPage,
} from "../lib/backend";
import { location, navigate } from "../lib/navigation.svelte";
import { loadProfiles, resetProfiles } from "../lib/profile.svelte";
import { titlePath } from "../lib/routes";
import { chooseOption, fakeBackend, profile, torrent, upNext } from "../testing";

const ana = profile(1, "Ana");
const ben = profile(2, "Ben");
const devices = profile(3, "Devices", "device");

function upNextPage(items: UpNextEntry[]): Conditional<UpNextPage> {
  return { unchanged: false, data: { items, links: { self: "" } }, etag: '"u"' };
}

function torrentPage(item?: Torrent): Extract<Conditional<TorrentPage>, { unchanged: false }> {
  const items = item ? [item] : [];
  const version = item?.id ?? "empty";
  return {
    unchanged: false,
    data: {
      items,
      total_count: items.length,
      facets: {
        total_count: items.length,
        uncategorized_count: items.length,
        categories: [],
        genres: [],
        listing_version: `lv-${version}`,
      },
      links: { self: "" },
    },
    etag: `"${version}"`,
  };
}

/** A backend with `people` and each profile's up next from `upNextOf`. */
function backend(
  people: Profile[],
  upNextOf: (profileId: string) => UpNextEntry[] = () => [],
): Backend {
  return fakeBackend({
    listProfiles: vi.fn(async () => people),
    listUpNext: vi.fn(async (profileId: string) => upNextPage(upNextOf(profileId))),
    listTorrents: vi.fn(async (query) =>
      torrentPage(query.retention === "temporary" ? undefined : torrent(7)),
    ),
  });
}

beforeEach(() => {
  resetProfiles();
  localStorage.clear();
  navigate("/");
});

afterEach(() => vi.useRealTimers());

it("shows up next and recently added for the only person profile", async () => {
  const series = torrent(1, { kind: "series" });
  const fake = backend([ana, devices], () => [
    upNext(series, null, { season: 1, number: 3 }),
    upNext(torrent(2, { kind: "movie" }), 0.25),
  ]);
  render(App, { backend: fake });
  const banner = within(await screen.findByRole("region", { name: "Title 1" }));
  expect(banner.getByRole("heading", { level: 1, name: "Title 1" })).toBeInTheDocument();
  expect(banner.getByText("S1 E3")).toBeInTheDocument();
  expect(banner.getByText("Next episode")).toBeInTheDocument();
  expect(banner.getByRole("link", { name: "Play" })).toHaveAttribute(
    "href",
    expect.stringMatching(/^\/watch\//),
  );
  expect(banner.getByRole("link", { name: "Episodes" })).toHaveAttribute(
    "href",
    titlePath(series.id),
  );
  const upNextList = within(screen.getByRole("region", { name: "Up next" }));
  const row = upNextList.getByRole("link", { name: /Title 2/ });
  expect(row.querySelector("[data-icon]")).toHaveAttribute("data-icon", "film");
  expect(upNextList.getByText("45 min left")).toBeInTheDocument();
  expect(await screen.findByText("Title 7")).toBeInTheDocument();
  expect(screen.queryByRole("region", { name: "Temporary torrents" })).not.toBeInTheDocument();
  expect(fake.listUpNext).toHaveBeenCalledWith(ana.id, expect.anything());
  expect(screen.queryByRole("combobox", { name: "Profile", hidden: true })).not.toBeInTheDocument();
});

it("fills Recently added across short pages and revalidates the whole listing", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const fake = backend([ana]);
  const pages = vi.fn<Backend["listTorrents"]>(async (_, { cursor, etag }) => {
    if (etag === '"listing"') return { unchanged: true };
    const page = torrentPage();
    const ids =
      cursor === "tail" ? [24] : cursor ? [23] : Array.from({ length: 23 }, (_, i) => i + 1);
    page.data.items = ids.map((id) => torrent(id));
    page.data.links.next =
      cursor === "tail" ? "?cursor=beyond" : cursor ? "?cursor=tail" : "?cursor=middle";
    page.etag = cursor ? '"later"' : '"listing"';
    return page;
  });
  fake.listTorrents = (query, request) =>
    query.retention === "temporary" ? Promise.resolve(torrentPage()) : pages(query, request);
  render(App, { backend: fake });
  expect(await screen.findByText("Title 24")).toBeInTheDocument();
  expect(pages).toHaveBeenNthCalledWith(2, {}, { cursor: "middle", pageSize: 1 });
  expect(pages).toHaveBeenNthCalledWith(3, {}, { cursor: "tail", pageSize: 1 });
  await vi.advanceTimersByTimeAsync(5000);
  expect(pages).toHaveBeenCalledTimes(4);
  expect(pages).toHaveBeenLastCalledWith({}, { pageSize: 24, etag: '"listing"' });
});

it("rechecks Recently added when a later page came from another listing version", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const fake = backend([ana]);
  let changed = true;
  fake.listTorrents = vi.fn<Backend["listTorrents"]>(async (query, { cursor, etag }) => {
    if (query.retention === "temporary") return torrentPage();
    if (etag) return { unchanged: true };
    const page = torrentPage(torrent(cursor ? (changed ? 3 : 2) : 1));
    page.data.facets.listing_version = cursor && changed ? "transient" : "original";
    if (!cursor) page.data.links.next = "?cursor=last";
    return page;
  });
  render(App, { backend: fake });
  expect(await screen.findByText("Title 3")).toBeInTheDocument();
  changed = false;
  await vi.advanceTimersByTimeAsync(5000);
  expect(screen.queryByText("Title 3")).not.toBeInTheDocument();
  expect(screen.getByText("Title 2")).toBeInTheDocument();
});

it("fills short Up Next pages and revalidates later pages independently", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const fake = backend([ana]);
  let second = 2;
  fake.listUpNext = vi.fn<Backend["listUpNext"]>(async (_, { cursor, etag }) => {
    if (!cursor && etag === '"first"') return { unchanged: true };
    return {
      unchanged: false,
      etag: cursor ? `"${second}"` : '"first"',
      data: {
        items: [upNext(torrent(cursor ? second : 1), 0.5)],
        links: cursor ? { self: "" } : { self: "", next: "?cursor=second" },
      },
    };
  });
  render(App, { backend: fake });
  expect(await screen.findByText("Title 2")).toBeInTheDocument();
  second = 3;
  await vi.advanceTimersByTimeAsync(5000);
  expect(screen.getByText("Title 3")).toBeInTheDocument();
  expect(screen.queryByText("Title 2")).not.toBeInTheDocument();
  expect(fake.listUpNext).toHaveBeenCalledWith(ana.id, {
    pageSize: 19,
    cursor: "second",
    etag: '"2"',
  });
});

it("counts each Up Next entry once and stops after 20 even with another cursor", async () => {
  const fake = backend([ana]);
  fake.listUpNext = vi.fn<Backend["listUpNext"]>(async (_, { cursor }) => {
    const ids =
      cursor === "tail" ? [20] : cursor ? [19] : Array.from({ length: 19 }, (_, i) => i + 1);
    return {
      unchanged: false,
      etag: undefined,
      data: {
        items: ids.map((id) => upNext(torrent(id), 0.5)),
        links: {
          self: "",
          next: cursor === "tail" ? "?cursor=beyond" : cursor ? "?cursor=tail" : "?cursor=middle",
        },
      },
    };
  });
  render(App, { backend: fake });
  const row = within(await screen.findByRole("region", { name: "Up next" }));
  expect(row.getAllByRole("link")).toHaveLength(19);
  expect(row.getByText("Title 20")).toBeInTheDocument();
  expect(fake.listUpNext).toHaveBeenCalledTimes(3);
});

it("shows temporary torrents between Up next and Recently added until they expire", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const fake = backend([ana], () => [upNext(torrent(1), 0.5), upNext(torrent(2), 0.25)]);
  const temp = torrent(8, { retention: "temporary", observed_state: "retrieving_metadata" });
  const read = fake.listTorrents;
  let expired = false;
  fake.listTorrents = vi.fn(async (query, request) =>
    query.retention === "temporary"
      ? torrentPage(expired ? undefined : temp)
      : read(query, request),
  );
  render(App, { backend: fake });
  const row = await screen.findByRole("region", { name: "Temporary torrents" });
  const upNextSection = await screen.findByRole("region", { name: "Up next" });
  const sections = screen.getAllByRole("region");
  expect(sections.indexOf(row)).toBeGreaterThan(sections.indexOf(upNextSection));
  expect(sections.indexOf(row)).toBeLessThan(
    sections.indexOf(screen.getByRole("region", { name: "Recently added" })),
  );
  expect(within(row).getByRole("link", { name: /Title 8/ })).toHaveAttribute(
    "href",
    titlePath(temp.id),
  );
  expect(within(row).getByText("Finding files")).toBeInTheDocument();
  expect(within(row).queryByRole("link", { name: "See all" })).not.toBeInTheDocument();
  expect(fake.listTorrents).toHaveBeenCalledWith({ retention: "temporary" }, { pageSize: 3 });

  expired = true;
  await vi.advanceTimersByTimeAsync(5000);
  expect(screen.queryByRole("region", { name: "Temporary torrents" })).not.toBeInTheDocument();
  expect(fake.listTorrents).toHaveBeenCalledWith(
    { retention: "temporary" },
    { pageSize: 3, etag: `"${temp.id}"` },
  );
});

it("asks who is watching once, then remembers the choice", async () => {
  const fake = backend([ana, ben, devices], (id) =>
    id === ben.id ? [upNext(torrent(4), 0.5)] : [],
  );
  const first = render(App, { backend: fake });
  await screen.findByRole("heading", { name: "Who is watching?" });
  expect(screen.queryByRole("button", { name: /Devices/ })).not.toBeInTheDocument();
  await fireEvent.click(screen.getByRole("button", { name: /Ben/ }));
  expect(await screen.findByText("Title 4")).toBeInTheDocument();
  first.unmount();

  resetProfiles();
  render(App, { backend: fake });
  expect(await screen.findByText("Title 4")).toBeInTheDocument();
  expect(screen.queryByRole("heading", { name: "Who is watching?" })).not.toBeInTheDocument();
});

it("switches profiles from the header", async () => {
  localStorage.setItem("torrplay.profile", ana.id);
  const fake = backend([ana, ben], (id) => [upNext(torrent(id === ana.id ? 5 : 6), 0.5)]);
  render(App, { backend: fake });
  expect(await screen.findByText("Title 5")).toBeInTheDocument();
  await chooseOption(screen.getByRole("combobox", { name: "Profile", hidden: true }), "Ben");
  expect(await screen.findByText("Title 6")).toBeInTheDocument();
  expect(screen.queryByText("Title 5")).not.toBeInTheDocument();
  expect(localStorage.getItem("torrplay.profile")).toBe(ben.id);
});

it("removes a dismissed entry from up next", async () => {
  const entry = upNext(torrent(8), 0.5);
  let held = [entry];
  const fake = backend([ana], () => held);
  fake.dismissUpNext = vi.fn(async () => {
    held = [];
  });
  render(App, { backend: fake });
  await fireEvent.click(
    await screen.findByRole("button", { name: "Remove “Title 8” from up next" }),
  );
  expect(
    await screen.findByText("Nothing to resume. What you start watching appears here."),
  ).toBeInTheDocument();
  expect(fake.dismissUpNext).toHaveBeenCalledWith(ana.id, entry.id);
});

it("says Resume once on a banner for a file at its end", async () => {
  render(App, { backend: backend([ana], () => [upNext(torrent(1), 1)]) });
  const banner = within(await screen.findByRole("region", { name: "Title 1" }));
  expect(banner.getAllByText("Resume")).toHaveLength(1);
});

it("says a viewed file is viewed on its banner", async () => {
  const entry = upNext(torrent(1), 0.5);
  const viewed = {
    ...entry,
    progress: entry.progress && { ...entry.progress, viewed: true, position_seconds: 0 },
  };
  render(App, { backend: backend([ana], () => [viewed]) });
  const banner = within(await screen.findByRole("region", { name: "Title 1" }));
  expect(banner.getByText("Viewed")).toBeInTheDocument();
});

it("leads with the only entry and lists no row under it", async () => {
  render(App, { backend: backend([ana], () => [upNext(torrent(1), 0.5)]) });
  const banner = within(await screen.findByRole("region", { name: "Title 1" }));
  expect(banner.getAllByText("Resume")).toHaveLength(1);
  expect(banner.getByRole("link", { name: "Resume" })).toBeInTheDocument();
  expect(banner.getByRole("link", { name: "Details" })).toBeInTheDocument();
  expect(banner.getByText("30 min left")).toBeInTheDocument();
  expect(screen.queryByRole("heading", { name: "Up next" })).not.toBeInTheDocument();
});

it("searches the library from the header", async () => {
  render(App, { backend: backend([ana]) });
  const search = await screen.findByRole("searchbox", { name: "Search" });
  await fireEvent.input(search, { target: { value: " harbor " } });
  await fireEvent.submit(search.closest("form") as HTMLFormElement);
  expect(location.path).toBe("/library");
  expect(location.search).toContain("q=harbor");
});

it("chooses again when the chosen profile was deleted elsewhere", async () => {
  localStorage.setItem("torrplay.profile", ben.id);
  let people = [ana, ben];
  const fake = backend(people);
  fake.listProfiles = vi.fn(async () => people);
  fake.listUpNext = vi.fn(async (profileId: string) => {
    if (profileId === ben.id) {
      people = [ana];
      throw new ApiError(404, {
        type: "tag:torrplay,2026:problem/not-found",
        title: "",
        status: 404,
      });
    }
    return upNextPage([upNext(torrent(9), 0.5)]);
  });
  render(App, { backend: fake });
  expect(await screen.findByText("Title 9")).toBeInTheDocument();
  expect(fake.listUpNext).toHaveBeenLastCalledWith(ana.id, expect.anything());
});

it("synchronizes the desktop language on startup and when switching to Russian", async ({
  onTestFinished,
}) => {
  const setLanguage = vi.fn();
  window.__TORRPLAY_SET_LANGUAGE__ = setLanguage;
  onTestFinished(() => {
    delete window.__TORRPLAY_SET_LANGUAGE__;
  });
  const fake = backend([ana], () => [
    upNext(torrent(1, { kind: "series" }), null, { season: 1, number: 2 }),
    upNext(torrent(2), 0.5),
  ]);
  render(App, { backend: fake });
  expect(await screen.findByRole("heading", { name: "Up next" })).toBeInTheDocument();
  await chooseOption(screen.getByRole("combobox", { name: "Language", hidden: true }), "Русский");
  expect(await screen.findByRole("heading", { name: "Продолжить просмотр" })).toBeInTheDocument();
  expect(screen.getByText("С1 Е2")).toBeInTheDocument();
  expect(screen.getByText("Следующая серия")).toBeInTheDocument();
  expect(document.documentElement.lang).toBe("ru");
  expect(localStorage.getItem("torrplay.locale")).toBe("ru");
  expect(setLanguage.mock.calls).toEqual([["en-US"], ["ru"]]);
});

it("does not start polling over when the profiles are read again", async () => {
  const fake = backend([profile(1, "Ana")]);
  render(App, { backend: fake });
  await vi.waitFor(() => expect(fake.listUpNext).toHaveBeenCalled());
  const reads = vi.mocked(fake.listUpNext).mock.calls.length;

  await loadProfiles(fake);
  await new Promise((resolve) => setTimeout(resolve, 20));

  expect(fake.listUpNext).toHaveBeenCalledTimes(reads);
});

it("ignores a dismissal failure after a profile switch", async () => {
  localStorage.setItem("torrplay.profile", ana.id);
  const fake = backend([ana, ben], (id) => [upNext(torrent(id === ana.id ? 5 : 6), 0.5)]);
  let reject!: () => void;
  const pending = new Promise<void>((_, fail) => {
    reject = () => fail(new TypeError());
  });
  fake.dismissUpNext = vi.fn(() => pending);
  render(App, { backend: fake });
  await fireEvent.click(
    await screen.findByRole("button", { name: "Remove “Title 5” from up next" }),
  );
  await chooseOption(screen.getByRole("combobox", { name: "Profile", hidden: true }), "Ben");
  await screen.findByText("Title 6");
  reject();
  await pending.catch(() => undefined);
  await tick();
  expect(screen.queryByRole("alert")).toBeNull();
});
