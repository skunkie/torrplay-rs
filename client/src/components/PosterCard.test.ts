// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render } from "@testing-library/svelte";
import { tick } from "svelte";
import { expect, it, vi } from "vitest";

import { makeTorrent } from "../lib/demo/fixtures";
import { createPosterBadges } from "../lib/poster-badges";
import PosterCard from "./PosterCard.svelte";
import PosterGrid from "./PosterGrid.svelte";

function cardProps(storageMode: "disk" | "memory" = "disk") {
  return {
    torrent: makeTorrent(1, {
      name: "First.mkv",
      title: "First",
      storage_mode: storageMode,
      size_bytes: 1024,
      file_count: 1,
    }),
    badges: createPosterBadges(),
    url: undefined,
    index: 0,
  };
}

it("switches between badges without letting the previous hover timer close the new label", async () => {
  vi.useFakeTimers();
  try {
    const { container, getByRole } = render(PosterCard, cardProps());
    const status = getByRole("img", { name: "Downloading" });
    await fireEvent.pointerEnter(status, { pointerType: "mouse" });
    expect(container.querySelector("[data-poster-tooltip]")).toHaveTextContent("Downloading");
    await fireEvent.pointerLeave(status, { pointerType: "mouse" });
    await fireEvent.pointerEnter(getByRole("img", { name: "On disk" }), { pointerType: "mouse" });
    await vi.advanceTimersByTimeAsync(500);
    expect(container.querySelector("[data-poster-tooltip]")).toHaveTextContent("On disk");
  } finally {
    vi.useRealTimers();
  }
});

it("reveals a hover that began during keyboard focus when focus leaves", async () => {
  const { container, getByRole } = render(PosterCard, cardProps());
  const link = getByRole("link");
  link.focus();
  await tick();
  const labels = container.querySelectorAll("[data-poster-tooltip]");
  expect(labels).toHaveLength(2);
  await fireEvent.pointerEnter(labels.item(1), { pointerType: "mouse" });
  link.blur();
  await tick();
  expect(container.querySelectorAll("[data-poster-tooltip]")).toHaveLength(1);
  expect(container.querySelector("[data-poster-tooltip]")).toHaveTextContent("Downloading");
});

for (const badge of ["On disk", "Downloading"]) {
  it(`pauses a disk torrent with ${badge} pinned and clears the pin when its badge changes`, async () => {
    const { torrent } = cardProps();
    const { container, getByRole, rerender } = render(PosterGrid, {
      torrents: [torrent],
      poster: () => undefined,
    });
    const icon = getByRole("img", { name: badge });
    const press = { pointerId: 1, pointerType: "touch", button: 0 };
    await fireEvent.pointerDown(icon, press);
    await fireEvent.pointerUp(icon, press);
    await fireEvent.click(icon, { detail: 1 });
    const label = () => container.querySelector("[data-poster-tooltip]");
    expect(label()).toHaveTextContent(badge);

    const paused = { ...torrent, observed_state: "paused" } as const;
    await rerender({ torrents: [paused] });
    expect(getByRole("img", { name: "Paused" })).toBeInTheDocument();
    expect(getByRole("img", { name: "On disk" })).toBeInTheDocument();
    if (badge === "On disk") expect(label()).toHaveTextContent(badge);
    else expect(label()).toBeNull();

    await rerender({ torrents: [{ ...paused, storage_mode: "memory" }] });
    expect(getByRole("img", { name: "Paused" })).toBeInTheDocument();
    expect(label()).toBeNull();
  });
}

it("switches pins when two pointers release different badges in succession", async () => {
  const { torrent } = cardProps();
  const { container, getByRole } = render(PosterGrid, {
    torrents: [torrent],
    poster: () => undefined,
  });
  const status = getByRole("img", { name: "Downloading" });
  const disk = getByRole("img", { name: "On disk" });
  const touch = { pointerId: 2, pointerType: "touch", button: 0 };
  const mouse = { pointerId: 1, pointerType: "mouse", button: 0 };
  await fireEvent.pointerDown(status, touch);
  await fireEvent.pointerDown(disk, mouse);
  await fireEvent.pointerUp(disk, mouse);
  await fireEvent.click(disk, { detail: 1 });
  expect(container.querySelector("[data-poster-tooltip]")).toHaveTextContent("On disk");
  await fireEvent.pointerUp(status, touch);
  await fireEvent.click(status, { detail: 1 });
  expect(container.querySelector("[data-poster-tooltip]")).toHaveTextContent("Downloading");
});

it("keeps a pending hover dismissal when a memory torrent becomes idle", async () => {
  vi.useFakeTimers();
  try {
    const props = cardProps("memory");
    const { container, getByRole, rerender } = render(PosterCard, props);
    const icon = getByRole("img", { name: "Downloading" });
    await fireEvent.pointerEnter(icon, { pointerType: "mouse" });
    await fireEvent.pointerLeave(icon, { pointerType: "mouse" });
    await vi.advanceTimersByTimeAsync(100);
    await rerender({ ...props, torrent: { ...props.torrent, observed_state: "idle" } });
    expect(container.querySelector("[data-poster-tooltip]")).toHaveTextContent("Idle");
    await vi.advanceTimersByTimeAsync(210);
    expect(container.querySelector("[data-poster-tooltip]")).toBeNull();
  } finally {
    vi.useRealTimers();
  }
});

it("forgets a hover if the state icon disappears and later returns", async () => {
  const props = cardProps();
  const { container, getByRole, rerender } = render(PosterCard, props);
  await fireEvent.pointerEnter(getByRole("img", { name: "Downloading" }), { pointerType: "mouse" });
  expect(container.querySelector("[data-poster-tooltip]")).toHaveTextContent("Downloading");
  const unknown = "future" as typeof props.torrent.observed_state;
  await rerender({ torrent: { ...props.torrent, observed_state: unknown } });
  expect(container.querySelector("[data-poster-tooltip]")).toBeNull();
  await rerender({ torrent: props.torrent });
  expect(getByRole("img", { name: "Downloading" })).toBeInTheDocument();
  expect(container.querySelector("[data-poster-tooltip]")).toBeNull();
});
