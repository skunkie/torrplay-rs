// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { tick } from "svelte";
import { expect, it, vi } from "vitest";

import { connect } from "./android-test-bridge";

vi.hoisted(() => vi.resetModules());

it("refreshes mounted artwork after a generation change without reloading a dirty editor", async () => {
  const { adapter, messages, reply } = await connect();
  const { guardNavigation } = await import("./navigation-guard");
  const release = guardNavigation();
  const create = vi
    .fn()
    .mockReturnValueOnce("blob:old")
    .mockReturnValueOnce("blob:new")
    .mockReturnValueOnce("blob:avatar");
  const revoke = vi.fn();
  vi.stubGlobal(
    "URL",
    class extends URL {
      static override createObjectURL = create;
      static override revokeObjectURL = revoke;
    },
  );
  let poster: string | undefined;
  let avatar: string | undefined;
  const dispose = $effect.root(() => {
    $effect(() => {
      poster = adapter.androidImage("/api/v1/torrents/test/poster", "same", undefined);
      avatar = adapter.androidImage("/api/v1/profiles/test/avatar", "same", undefined);
    });
  });
  const image = { status: 200, headers: { "content-type": "image/png" }, body: "YQ==" };
  try {
    await tick();
    reply({ id: 1, ...image });
    await vi.waitFor(() => expect(poster).toBe("blob:old"));
    reply({ id: 2, status: 410 });
    await vi.waitFor(() => expect(messages()[2]?.action).toBe("bind"));
    expect(poster).toBeUndefined();
    expect(revoke).toHaveBeenCalledWith("blob:old");
    expect(window.location.reload).not.toHaveBeenCalled();
    reply({ id: 3, status: 200, generation: "backend-b" });
    await vi.waitFor(() =>
      expect(
        messages()
          .slice(3)
          .map((m) => m.generation),
      ).toEqual(["backend-b", "backend-b"]),
    );
    reply({ id: 4, ...image });
    reply({ id: 5, ...image });
    await vi.waitFor(() => expect([poster, avatar]).toEqual(["blob:new", "blob:avatar"]));
  } finally {
    dispose();
    release();
    await tick();
    vi.unstubAllGlobals();
  }
});
