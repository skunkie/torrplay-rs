// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, test } from "@playwright/test";

test("keeps the seek bar in place when the elapsed timestamp gains a digit", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "en-US"));
  await page.goto("/demo/watch/trr_aaaaaaaaaaaaaaaaaaaaaaaaa1/fil_aaaaaaaaaaaaaaaaaaaaaa1003");
  await page.getByRole("button", { name: "Play now" }).click();

  const video = page.locator("video");
  const elapsed = page.getByRole("time").first();
  const seek = page.locator("media-time-slider");
  // The demo resumes this episode at 18 seconds. Let that seek finish before
  // replacing the video's time properties for the layout assertions.
  await expect
    .poll(() =>
      video.evaluate(
        (element: HTMLVideoElement) =>
          element.readyState >= element.HAVE_CURRENT_DATA &&
          !element.seeking &&
          element.currentTime >= 18,
      ),
    )
    .toBe(true);
  await page.evaluate(() => document.fonts.ready);

  // Drive the player with a long timeline while reusing the demo's short video.
  const setPosition = (seconds: number) =>
    video.evaluate((element: HTMLVideoElement, position) => {
      element.pause();
      Object.defineProperties(element, {
        duration: { configurable: true, value: 101 * 3600 },
        currentTime: { configurable: true, writable: true, value: position },
      });
      element.dispatchEvent(new Event("durationchange"));
      element.dispatchEvent(new Event("timeupdate"));
    }, seconds);

  for (const width of [360, 1280]) {
    await page.setViewportSize({ width, height: 800 });
    await setPosition(100 * 3600 - 1);
    await expect(elapsed).toHaveText("99:59:59");
    const before = await seek.boundingBox();
    expect(before?.width).toBeGreaterThan(0);

    await setPosition(100 * 3600);
    await expect(elapsed).toHaveText("100:00:00");
    expect(await seek.boundingBox(), `seek bar at ${width}px`).toEqual(before);
  }
});
