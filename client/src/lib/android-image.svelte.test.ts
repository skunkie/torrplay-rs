// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { tick } from "svelte";
import { expect, it } from "vitest";

import { androidImage } from "./android";

it("retries a visible poster when old subscriptions release their slots", async () => {
  const read = (id: number) => androidImage(`/api/v1/torrents/${id}/poster`, "now", undefined);
  const release = $effect.root(() => {
    $effect(() => {
      for (let i = 0; i < 96; i++) read(i);
    });
  });
  let attempts = 0;
  const dispose = $effect.root(() => {
    $effect(() => {
      attempts++;
      read(96);
    });
  });
  await tick();
  expect(attempts).toBe(1);
  release();
  await tick();
  await tick();
  dispose();
  expect(attempts).toBe(2);
});
