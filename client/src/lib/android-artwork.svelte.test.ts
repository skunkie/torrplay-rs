// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { tick } from "svelte";
import { expect, it, vi } from "vitest";

import { connect } from "./android-test-bridge";

vi.hoisted(() => vi.resetModules());

it("recovers artwork when reattached before or after the last 503 and handles a 401", async () => {
  const { adapter, messages, reply } = await connect();
  const reject = vi.fn();
  const stop = adapter.onAndroidUnauthorized(() => "active", reject);
  vi.useFakeTimers();
  const dispose = $effect.root(() => {
    $effect(() => {
      adapter.androidImage("/api/v1/torrents/test/poster", "now", "active");
    });
  });
  try {
    await tick();
    let id = 0;
    for (const timing of ["before", "after"]) {
      for (const [index, delay] of [0, 150, 500, 1500].entries()) {
        await vi.advanceTimersByTimeAsync(delay);
        id++;
        expect(messages()).toHaveLength(id);
        if (index === 3 && timing === "before")
          document.dispatchEvent(new Event("torrplay-android-ready"));
        reply({ id, status: 503 });
      }
      if (timing === "after") {
        await vi.advanceTimersByTimeAsync(5000);
        expect(messages()).toHaveLength(id);
        document.dispatchEvent(new Event("torrplay-android-ready"));
      }
    }
    await vi.advanceTimersByTimeAsync(0);
    expect(messages()).toHaveLength(9);
    reply({ id: 9, status: 401 });
    await vi.advanceTimersByTimeAsync(0);
    expect(reject).toHaveBeenCalledOnce();
  } finally {
    dispose();
    stop();
    vi.useRealTimers();
    vi.unstubAllGlobals();
    await tick();
  }
});
