// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { expect, vi } from "vitest";

export const origin = "https://tauri.localhost";

export async function connect(address = origin, bind = true) {
  const bridge: NonNullable<Window["TorrPlayAndroid"]> = {
    postMessage: vi.fn(),
    onmessage: null,
  };
  vi.stubGlobal("window", {
    location: { origin: address, pathname: "/", reload: vi.fn() },
    TorrPlayAndroid: bridge,
  });
  const adapter = await import("./android");
  const messages = () =>
    vi
      .mocked(bridge.postMessage)
      .mock.calls.map(([text]) => JSON.parse(text) as Record<string, unknown>);
  const reply = (data: object) =>
    bridge.onmessage?.(new MessageEvent("message", { data: JSON.stringify(data) }));
  if (adapter.android && bind) {
    const pending = adapter.androidFetch(origin + "/readyz");
    reply({ id: 1, status: 200, generation: "backend-a" });
    await vi.waitFor(() => expect(messages()).toHaveLength(2));
    reply({ id: 2, status: 204 });
    await pending;
    vi.mocked(bridge.postMessage).mockClear();
  }
  return {
    bridge,
    adapter,
    messages,
    reply: (data: {
      id: number;
      status: number;
      generation?: string;
      url?: string;
      body?: string;
      writer?: string;
      transferred?: number;
      uncertain?: boolean;
      interruption?: "network" | "background";
      capacity?: string;
      conflict?: "foreground";
      session?: string;
      active?: boolean;
      headers?: Record<string, string>;
    }) => reply({ ...data, id: data.id + (bind ? 2 : 0) }),
  };
}
