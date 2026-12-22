// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { afterEach, beforeEach, expect, it, vi } from "vitest";

beforeEach(() => {
  vi.resetModules();
});

afterEach(() => {
  vi.unstubAllGlobals();
  localStorage.clear();
});

it.each(["broken", "null", '{"secret":"secret"}', '{"id":"id"}', '{"id":"","secret":"secret"}'])(
  "ignores an incomplete stored credential %s",
  async (value) => {
    localStorage.setItem("torrplay.access-token", value);
    const { session } = await import("./session.svelte");
    expect(session.token).toBeUndefined();
    expect(session.tokenId).toBeUndefined();
    expect(localStorage.getItem("torrplay.access-token")).toBeNull();
  },
);

it("loads both fields from the same credential after reload", async () => {
  const { signIn } = await import("./session.svelte");
  signIn({ secret: "first", id: "one" });
  vi.resetModules();
  const { session } = await import("./session.svelte");
  expect(session.token).toBe("first");
  expect(session.tokenId).toBe("one");
});

it.each(["late 401", "delayed sign-out", "401 during sign-out"])(
  "preserves another tab's newer credential after a %s",
  async (scenario) => {
    const first = await import("./session.svelte");
    first.signIn({ secret: "first", id: "one" });
    vi.resetModules();
    const second = await import("./session.svelte");
    let finish!: (response: Response) => void;
    const reply = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    vi.stubGlobal("fetch", () => reply);
    const leaving = scenario === "late 401" ? undefined : first.beginSignOut(false)(false);
    if (scenario === "401 during sign-out") first.rejectCredential();
    second.signIn({ secret: "second", id: "two" });
    if (scenario === "late 401") first.rejectCredential();
    finish(new Response(null, { status: 204 }));
    await leaving;
    expect(first.session.token).toBeUndefined();
    vi.resetModules();
    const reloaded = await import("./session.svelte");
    expect(reloaded.session.token).toBe("second");
    expect(reloaded.session.tokenId).toBe("two");
  },
);

it("does not clear a newer login when an old revocation completes", async () => {
  const { session, signIn, beginSignOut } = await import("./session.svelte");
  signIn({ secret: "first", id: "one" });
  vi.stubGlobal("fetch", async () => new Response(null, { status: 204 }));
  const old = beginSignOut(true)(false);
  signIn({ secret: "second", id: "two" });
  expect(await old).toBe(false);
  expect(session.token).toBe("second");
  expect(session.tokenId).toBe("two");
});

it.each([true, false])(
  "preserves a shutdown warning across a 401 before DELETE completes (before request %s)",
  async (before) => {
    const { session, signIn, beginSignOut, rejectCredential } = await import("./session.svelte");
    signIn({ secret: "first", id: "one" });
    let resolve!: (response: Response) => void;
    const reply = new Promise<Response>((done) => {
      resolve = done;
    });
    vi.stubGlobal("fetch", () => reply);
    const finish = beginSignOut(true);
    if (before) rejectCredential();
    const result = finish(true);
    if (!before) rejectCredential();
    expect(session.token).toBeUndefined();
    resolve(new Response(null, { status: 204 }));
    expect(await result).toBe(true);
    expect(session.signOutWarnings).toEqual({
      playbackUnconfirmed: true,
      revocationUnconfirmed: false,
    });
  },
);

it("preserves a sign-in that started while native sign-out was waiting", async () => {
  const { beginSignOut, beginSignIn, signIn, signOut, session } = await import("./session.svelte");
  signIn({ secret: "first", id: "one" });
  const remove = vi.fn(async () => {});
  vi.stubGlobal("fetch", remove);
  const finish = beginSignOut(true);
  signOut();
  const next = beginSignIn();
  expect(await finish(true)).toBe(false);
  expect(remove).not.toHaveBeenCalled();
  expect(next.accept({ secret: "second", id: "two" })).toBe(true);
  expect(session.token).toBe("second");
});
