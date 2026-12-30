// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { afterEach, expect, it, vi } from "vitest";

import { AndroidPromotions } from "./android-promotions";

afterEach(() => {
  vi.restoreAllMocks();
  localStorage.clear();
});

it("bounds promotion retries and preserves older identities under sustained failure", async () => {
  const notify = vi.fn(async () => false);
  const queue = new AndroidPromotions(true, notify);
  queue.journalClear(queue.revision);
  for (let i = 0; i < 80; i++) await queue.promoted("t" + i, "h" + i);
  const again = new AndroidPromotions(true, notify);
  const guard = again.guard();
  expect(guard.uncertainPromotions).toBe(true);
  expect(Object.keys(guard.pendingPromotions ?? {})).toHaveLength(64);
  expect(guard.pendingPromotions?.h0).toBe(true);
  notify.mockClear();
  const writes = vi.spyOn(Storage.prototype, "setItem");
  await again.retry();
  expect(notify).toHaveBeenCalledTimes(8);
  expect(writes).not.toHaveBeenCalled();
});

it("keeps conflicting saves read-only across quota failure and ignores a stale recovery", async () => {
  const notify = async () => false;
  const queue = new AndroidPromotions(true, notify);
  queue.journalClear(queue.revision);
  expect(queue.guard().uncertainPromotions).toBeUndefined();
  const stale = queue.revision;
  const writes = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
    throw new DOMException("full", "QuotaExceededError");
  });
  await queue.promoted("saved", "hash");
  expect(queue.guard().pendingPromotions).toEqual({ hash: true });
  writes.mockRestore();
  queue.journalClear(stale);
  const again = new AndroidPromotions(true, notify);
  expect(again.guard().uncertainPromotions).toBe(true);
  again.journalClear(again.revision);
  expect(new AndroidPromotions(true, notify).guard().uncertainPromotions).toBeUndefined();
});

it("keeps same-hash promotions ordered across failures and a reload", async () => {
  let available = false;
  const notify = vi.fn<(id: string) => Promise<boolean>>(async () => available);
  const queue = new AndroidPromotions(true, notify);
  queue.journalClear(queue.revision);
  await queue.promoted("first", "hash");
  await queue.promoted("second", "hash");
  await queue.retry();
  expect(notify.mock.calls.map(([id]) => id)).toEqual(["first", "first"]);
  const again = new AndroidPromotions(true, notify);
  available = true;
  await again.retry();
  expect(again.guard().pendingPromotions).toEqual({ hash: true });
  await again.retry();
  expect(notify.mock.calls.map(([id]) => id)).toEqual(["first", "first", "first", "second"]);
  expect(again.pending).toBe(false);
});
