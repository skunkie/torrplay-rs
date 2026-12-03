// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, test } from "@playwright/test";

const lighthouse = "/demo/titles/trr_aaaaaaaaaaaaaaaaaaaaaaaaa1";

test("keeps a long reader filename visible in the desktop column", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "en-US"));
  await page.setViewportSize({ width: 1024, height: 800 });
  await page.goto(lighthouse);
  await page.getByRole("button", { name: /show all pieces$/ }).click();

  const name = page.getByRole("list", { name: "Readers" }).getByText("S01E04");
  // The demo's own filename fits in the desktop column.
  const longName = `${"The.Lighthouse.Keepers.".repeat(5)}S01E04.1080p.mkv`;
  const clipped = await name.evaluate((element, filename) => {
    element.textContent = filename;
    return element.scrollWidth > element.clientWidth;
  }, longName);
  expect(clipped, "the end of the name identifies the episode").toBe(false);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(1024);
});

for (const { locale, title, pause, resume, reading, stopped, showPieces, allPieces } of [
  {
    locale: "en-US",
    title: "Download",
    pause: "Pause",
    resume: "Resume",
    reading: "1 active, 0 idle",
    stopped: "0 active, 0 idle",
    showPieces: /show all pieces$/,
    allPieces: "All pieces",
  },
  {
    locale: "ru",
    title: "Загрузка",
    pause: "Приостановить",
    resume: "Продолжить",
    reading: /активных:\s*1, простаивают:\s*0/,
    stopped: /активных:\s*0, простаивают:\s*0/,
    showPieces: /показать все части$/,
    allPieces: "Все части",
  },
]) {
  for (const width of [320, 375, 1280]) {
    test(`keeps the download panel in place through pause and resume (${locale}, ${width}px)`, async ({
      page,
    }) => {
      await page.addInitScript((value) => localStorage.setItem("torrplay.locale", value), locale);
      await page.setViewportSize({ width, height: 800 });
      await page.goto(lighthouse);

      const panel = page.getByRole("region", { name: title, exact: true });
      const pauseButton = panel.getByRole("button", { name: pause, exact: true });
      const resumeButton = panel.getByRole("button", { name: resume, exact: true });
      await expect(panel.getByText(reading, { exact: true })).toBeVisible();
      await expect(pauseButton).toBeEnabled();
      await page.evaluate(() => document.fonts.ready);

      // Read positions relative to the page so scrolling to the button is harmless.
      const layout = () =>
        panel.evaluate((element) =>
          [element, ...element.querySelectorAll("dl, button")].map((item) => {
            const { x, y, width, height } = item.getBoundingClientRect();
            return { x: x + window.scrollX, y: y + window.scrollY, width, height };
          }),
        );
      for (const expanded of [false, true]) {
        if (expanded) {
          await panel.getByRole("button", { name: showPieces }).click();
          const map = page.getByRole("region", { name: allPieces, exact: true });
          await expect(map.locator("canvas")).toBeVisible();
        }
        const started = await layout();
        const context = expanded ? "expanded map" : "compact map";

        await pauseButton.click();
        await expect(resumeButton).toBeEnabled();
        await expect(panel.getByText(stopped, { exact: true })).toBeVisible();
        expect(await layout(), context).toEqual(started);

        await resumeButton.press("Enter");
        await expect(pauseButton).toBeEnabled();
        await expect(panel.getByText(reading, { exact: true })).toBeVisible();
        expect(await layout(), context).toEqual(started);
      }
    });
  }
}
