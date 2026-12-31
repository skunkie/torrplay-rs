// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render } from "@testing-library/svelte";
import { beforeEach, expect, it, vi } from "vitest";

import PosterGrid from "../components/PosterGrid.svelte";
import { makeTorrent } from "./demo/fixtures";
import { startPosterPressGuard } from "./poster-press";

beforeEach(() => startPosterPressGuard());

function grid() {
  const first = makeTorrent(1, { title: "First", kind: "movie", storage_mode: "disk" });
  const second = makeTorrent(2, { title: "Second" });
  const { getByRole, getByText, rerender } = render(PosterGrid, {
    torrents: [first],
    poster: () => undefined,
  });
  const link = getByRole("link", { name: /First/ });
  const artwork = link.querySelector<HTMLElement>("[data-poster-tile]");
  if (!artwork) throw new Error("Missing artwork");
  return {
    link,
    targets: {
      artwork,
      title: getByText("First"),
      type: getByText("Movie"),
      status: getByRole("img", { name: "Downloading" }),
      disk: getByRole("img", { name: "On disk" }),
    },
    changeState: () => rerender({ torrents: [{ ...first, observed_state: "paused" }] }),
    move: () => rerender({ torrents: [second, first] }),
  };
}

const pointer = { pointerId: 4, button: 0 };

for (const part of ["artwork", "title", "type", "status", "disk"] as const) {
  it(`cancels a press on the ${part} when the same poster changes list position`, async () => {
    const { targets, move } = grid();
    const target = targets[part];
    await fireEvent.pointerDown(target, pointer);
    await move();
    expect(target.isConnected).toBe(true);
    await fireEvent.pointerUp(target, pointer);
    const reached = vi.fn();
    target.addEventListener("click", reached);
    await fireEvent.click(target, { detail: 1 });
    expect(reached).not.toHaveBeenCalled();
  });
}

it("keeps a disk press but cancels a concurrent status press when the status changes", async () => {
  const { targets, link, changeState } = grid();
  const mouse = { pointerId: 1, button: 0 };
  await fireEvent.pointerDown(targets.status, pointer);
  await fireEvent.pointerDown(targets.disk, mouse);
  await changeState();
  await fireEvent.pointerUp(targets.disk, mouse);
  await fireEvent.click(targets.disk, { detail: 1 });
  const label = () => link.querySelector("[data-poster-tooltip]");
  expect(label()).toHaveTextContent("On disk");
  await fireEvent.pointerUp(targets.status, pointer);
  await fireEvent.click(targets.status, { detail: 1 });
  expect(label()).toHaveTextContent("On disk");
});

it("leaves keyboard activation and a later, unrelated click alone after cancellation", async () => {
  const { targets, move } = grid();
  await fireEvent.pointerDown(targets.status, pointer);
  await move();
  const other = document.createElement("button");
  document.body.append(other);
  try {
    expect(await fireEvent.click(other, { detail: 0 })).toBe(true);
    await fireEvent.pointerCancel(targets.status, pointer);
    await fireEvent.pointerUp(other, pointer);
    expect(await fireEvent.click(other, { detail: 1 })).toBe(true);
  } finally {
    other.remove();
  }
});
