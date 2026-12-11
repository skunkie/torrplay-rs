// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, test } from "@playwright/test";

test("fits additional trackers without scrolling within the field", async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 780 });
  await page.goto("/demo/settings/network");
  const trackers = page.getByLabel("Additional trackers");
  const initialHeight = await trackers.evaluate((field) => field.clientHeight);
  const urls = Array.from({ length: 7 }, (_, index) => `https://tracker${index}.example/announce`);
  urls.push(`https://tracker7.example/announce/${"segment".repeat(70)}`);

  await trackers.fill(`${urls.join("\n")}\n`);

  await expect
    .poll(() => trackers.evaluate((field) => field.clientHeight))
    .toBeGreaterThan(initialHeight);
  await expect
    .poll(() =>
      trackers.evaluate((field) => [
        field.scrollHeight - field.clientHeight,
        field.scrollWidth - field.clientWidth,
      ]),
    )
    .toEqual([0, 0]);

  await trackers.fill("https://tracker0.example/announce");
  await expect.poll(() => trackers.evaluate((field) => field.clientHeight)).toBe(initialHeight);
});
