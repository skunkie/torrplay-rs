// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, type Locator, type Page, test } from "@playwright/test";

import { fixtures, torrentId } from "../src/lib/demo/fixtures";

function episodePath(number: number) {
  const series = fixtures().find(({ torrent }) => torrent.id === torrentId(1));
  const file = series?.files.find(
    ({ episode }) => episode?.season === 1 && episode.number === number,
  );
  if (!series || !file) throw new Error(`Missing demo episode ${number}`);
  return `/demo/watch/${series.torrent.id}/${file.id}`;
}

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
});

test("the Home hint supports mouse travel, keyboard focus and dismissal", async ({ page }) => {
  await page.clock.install();
  await page.goto("/demo");
  const button = page.getByRole("button", { name: /^Remove .* from up next/ }).first();
  const label = page.locator("[data-tooltip-label]");
  await button.hover();
  await expect(button).not.toHaveAttribute("title");
  await expect(label).toHaveText("Remove from up next");
  const anchor = await button.boundingBox();
  const hint = await label.boundingBox();
  if (!anchor || !hint) throw new Error("Missing Home button or hint");
  const gap = (anchor.y + hint.y + hint.height) / 2;
  await page.mouse.move(anchor.x + anchor.width / 2, gap);
  await page.clock.fastForward(500);
  await expect(label).toBeVisible();
  await label.hover();
  await expect(label).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(label).toHaveCount(0);
  await page.mouse.move(0, 0);
  await button.focus();
  await expect(label).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(button).toBeFocused();
  await expect(label).toHaveCount(0);
  await page.keyboard.press("Enter");
  await expect(label).toHaveCount(0);
});

test("a focused Home hint follows a reordered row without a resize", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto("/demo");
  const buttons = page.getByRole("button", { name: /^Remove .* from up next/ });
  await buttons.nth(2).waitFor();
  await page.evaluate(() => document.fonts.ready);
  await buttons.nth(1).evaluate((node) => node.scrollIntoView({ block: "center" }));
  await page.keyboard.press("Tab");
  await buttons.nth(1).focus();
  const label = page.locator("[data-tooltip-label]");
  await expect(label).toBeVisible();
  const focused = page.locator("button[data-tooltip]:focus");
  const original = await focused.boundingBox();
  if (!original) throw new Error("Missing focused Remove button");
  // Move its sibling, as in a keyed list update that leaves focus intact.
  await focused.evaluate((node) => {
    const row = node.closest("li");
    if (!row?.nextElementSibling) throw new Error("Missing next row");
    row.before(row.nextElementSibling);
  });
  const moved = await focused.boundingBox();
  if (!moved) throw new Error("Lost focus after reordering");
  expect(moved.x).not.toBe(original.x);
  await expect
    .poll(
      async () => {
        const hint = await label.boundingBox();
        return hint && Math.abs(hint.x + hint.width / 2 - moved.x - moved.width / 2);
      },
      { timeout: 1500 },
    )
    .toBeLessThan(1);
});

test("a wrapped Home hint leaves the previous row's inactive Remove button clickable", async ({
  page,
}) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 350, height: 900 });
  await page.goto("/demo");
  await page.locator("html").evaluate((html) => (html.style.fontSize = "125%"));
  const buttons = page.getByRole("button", { name: /^Убрать «/ });
  const previous = buttons.nth(1);
  const current = buttons.nth(2);
  await current.waitFor();
  await page.evaluate(() => document.fonts.ready);
  await current.evaluate((node) => node.scrollIntoView({ block: "center" }));
  const name = await previous.getAttribute("aria-label");
  const target = await previous.boundingBox();
  if (!target || !name) throw new Error("Missing previous Remove button");
  await current.hover();
  const hint = page.locator("[data-tooltip-label]");
  await expect(hint).toHaveCount(1);
  await expect(hint).toBeInViewport({ ratio: 1 });
  await page.mouse.click(target.x + target.width / 2, target.y + target.height - 4);
  await expect(page.getByRole("button", { name, exact: true })).toHaveCount(0, { timeout: 1500 });
});

test("dismissed hints stay closed while crossing the button icon", async ({ page }) => {
  await page.goto("/demo");
  const button = page.getByRole("button", { name: /^Remove .* from up next/ }).first();
  const label = page.locator("[data-tooltip-label]");
  await button.hover({ position: { x: 4, y: 4 } });
  await expect(label).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(label).toHaveCount(0);
  await button.hover();
  await expect(label).toHaveCount(0);
  await page.mouse.move(0, 0);
  await button.hover();
  await expect(label).toBeVisible();
});

for (const viewport of [
  { width: 680, height: 900 },
  { width: 390, height: 440 },
  { width: 390, height: 200 },
  { width: 320, height: 200 },
  { width: 320, height: 190 },
]) {
  test(`adjacent Russian hints stay separate at ${viewport.width}×${viewport.height} on Home`, async ({
    page,
  }) => {
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await page.setViewportSize(viewport);
    await page.goto("/demo");
    const buttons = page.getByRole("button", { name: /^Убрать «/ });
    const hints = page.locator("[data-tooltip-label]");
    await buttons.nth(2).waitFor();
    await page.evaluate(() => document.fonts.ready);
    for (const [focus, hover] of [
      [1, 2],
      [2, 1],
    ] as const) {
      await page.mouse.move(0, 0);
      await page.keyboard.press("Tab");
      if (viewport.width < 680) {
        // Leave no room above the first button. In the shortest window the
        // second button also extends behind the bottom navigation.
        const offset = viewport.height === 190 ? 30 : 15;
        await buttons
          .nth(1)
          .evaluate((node, y) => window.scrollBy(0, node.getBoundingClientRect().top - y), offset);
      }
      await buttons.nth(focus).focus();
      await buttons.nth(hover).hover();
      await expect(hints).toHaveCount(2);
      await expect(hints.first()).toBeInViewport({ ratio: 1 });
      await expect(hints.last()).toBeInViewport({ ratio: 1 });
      await expect
        .poll(() =>
          hints.evaluateAll((nodes) => {
            const [a, b] = nodes.map((node) => node.getBoundingClientRect());
            if (!a || !b) return false;
            return a.right <= b.left || b.right <= a.left || a.bottom <= b.top || b.bottom <= a.top;
          }),
        )
        .toBe(true);
      if (viewport.height <= 200) {
        const lower = await buttons.nth(2).boundingBox();
        const nav = await page.locator("[data-bottom-nav]").boundingBox();
        if (!lower || !nav) throw new Error("Missing stacked button or navigation");
        const side = hints.nth(focus === 2 ? 0 : 1);
        const box = await side.boundingBox();
        if (!box) throw new Error("Missing lower hint");
        expect(box.x + box.width).toBeLessThanOrEqual(lower.x);
        expect(box.y + box.height).toBeLessThanOrEqual(nav.y);
        if (hover === 2) {
          await page.mouse.move(lower.x - 3, Math.min(lower.y + lower.height / 2, nav.y - 4));
          await expect(hints).toHaveCount(2);
          await side.hover();
          await expect(hints).toHaveCount(2);
        }
      }
      await page.keyboard.press("Escape");
      await expect(hints).toHaveCount(0);
    }
  });
}

async function travelToHint(page: Page, button: Locator, hint: Locator) {
  await button.hover();
  await expect(hint).toBeVisible();
  const anchor = await button.boundingBox();
  const box = await hint.boundingBox();
  if (!anchor || !box) throw new Error("Missing button or hint");
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2, { steps: 20 });
  await expect(hint).toBeVisible({ timeout: 1000 });
  await page.mouse.move(anchor.x + anchor.width / 2, anchor.y + anchor.height / 2, { steps: 20 });
  await expect(hint).toBeVisible();
}

test("diagonal travel reaches wide Home hints below and above Remove", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto("/demo");
  const buttons = page.getByRole("button", { name: /^Убрать «/ });
  await buttons.nth(2).waitFor();
  await page.evaluate(() => document.fonts.ready);
  await buttons
    .nth(1)
    .evaluate((node) => window.scrollBy(0, node.getBoundingClientRect().top - 15));
  for (const i of [1, 2]) {
    await travelToHint(page, buttons.nth(i), page.locator("[data-tooltip-label]"));
    await page.keyboard.press("Escape");
  }
});

async function playEpisode(page: Page) {
  await page.goto(`/demo/titles/${torrentId(1)}`);
  await page.getByRole("link", { name: /^(Resume|Play|Продолжить|Смотреть)/ }).click();
  await page.getByRole("button", { name: /^(Play now|Смотреть сейчас)$/ }).click();
  await page.locator("video").waitFor();
}

test("diagonal travel keeps both episode hints visible", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 320, height: 300 });
  await playEpisode(page);
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("ArrowRight");
  await expect(page.getByRole("button", { name: "Следующая серия" })).toBeFocused();
  const hints = page.locator("[data-tooltip-label]");
  await travelToHint(
    page,
    page.getByRole("button", { name: "Предыдущая серия" }),
    hints.filter({ hasText: "Предыдущая серия" }),
  );
  await expect(hints).toHaveCount(2);
});

for (const [name, fraction] of [
  ["Предыдущая серия", 0.2],
  ["Следующая серия", 0.8],
] as const) {
  test(`scrolled player controls leave the seek bar clickable under ${name}`, async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await page.setViewportSize({ width: 390, height: 150 });
    await playEpisode(page);
    const controls = page.locator("media-controls");
    await expect(controls).toHaveAttribute("data-overflow");
    await controls.evaluate((node) => (node.scrollTop = node.scrollHeight));
    await page.getByRole("button", { name }).hover();
    await expect
      .poll(() =>
        controls.evaluate(
          (node) =>
            node.scrollTop > 0 &&
            Math.abs(node.scrollHeight - node.clientHeight - node.scrollTop) < 1,
        ),
      )
      .toBe(true);
    const label = page.locator("[data-tooltip-label]");
    await expect(label).toHaveText(name);
    await expect(label).toBeInViewport({ ratio: 1 });
    const slider = await page.locator("media-time-slider").boundingBox();
    const hint = await label.boundingBox();
    if (!slider || !hint) throw new Error("Missing seek bar or episode hint");
    expect(
      hint.y + hint.height <= slider.y ||
        hint.y >= slider.y + slider.height ||
        hint.x + hint.width <= slider.x ||
        hint.x >= slider.x + slider.width,
    ).toBe(true);
    await page.mouse.click(slider.x + slider.width * fraction, slider.y + slider.height / 2);
    await expect
      .poll(() =>
        page
          .locator("video")
          .evaluate(
            (video: HTMLVideoElement, target) =>
              Math.abs(video.currentTime / video.duration - target),
            fraction,
          ),
      )
      .toBeLessThan(0.05);
  });
}

test("scrolled episode hints share the space above the slider and release it on resize", async ({
  page,
}) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 320, height: 150 });
  await playEpisode(page);
  const controls = page.locator("media-controls");
  await expect(controls).toHaveAttribute("data-overflow");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("ArrowRight");
  await expect(page.getByRole("button", { name: "Следующая серия" })).toBeFocused();
  await controls.evaluate((node) => (node.scrollTop = node.scrollHeight));
  await page.getByRole("button", { name: "Предыдущая серия" }).hover();
  const labels = page.locator("[data-tooltip-label]");
  await expect(labels).toHaveCount(2);
  const slider = await page.locator("media-time-slider").boundingBox();
  const left = await labels.last().boundingBox();
  const right = await labels.first().boundingBox();
  if (!slider || !left || !right) throw new Error("Missing seek bar or episode hints");
  expect(left.x + left.width).toBeLessThanOrEqual(right.x);
  expect(Math.max(left.y + left.height, right.y + right.height)).toBeLessThanOrEqual(slider.y);
  await page.setViewportSize({ width: 320, height: 205 });
  await expect(controls).not.toHaveAttribute("data-overflow");
  await expect.poll(() => controls.evaluate((node) => node.scrollTop)).toBe(0);
});

for (const [width, height, action] of [
  [390, 210, "Pause"],
  [320, 260, "Back"],
] as const) {
  test(`at 150% text the episode hint leaves ${action} clickable`, async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await page.setViewportSize({ width, height });
    await playEpisode(page);
    await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
    const controls = page.locator("media-controls");
    if (action === "Pause") await expect(controls).toHaveAttribute("data-overflow");
    await controls.evaluate((node) => (node.scrollTop = node.scrollHeight));
    const previous = page.getByRole("button", { name: "Предыдущая серия" });
    const hint = page.locator("[data-tooltip-label]");
    // Locator.hover() can scroll the transport back to the middle.
    const anchor = await previous.boundingBox();
    if (!anchor) throw new Error("Missing episode button");
    await page.mouse.move(anchor.x + anchor.width / 2, anchor.y + anchor.height / 2);
    if (action === "Pause")
      await expect.poll(() => controls.evaluate((node) => node.scrollTop)).toBeGreaterThan(0);
    await expect(page.locator("video")).toHaveJSProperty("paused", false);
    await expect(hint).toHaveText("Предыдущая серия");
    await expect(hint).toBeInViewport({ ratio: 1 });
    const target =
      action === "Pause"
        ? page.locator("media-play-button")
        : page.getByRole("link", { name: "Назад", exact: true });
    const rect = await target.boundingBox();
    if (!rect) throw new Error("Missing player control");
    await page.mouse.click(
      rect.x + rect.width / 2,
      rect.y + rect.height * (action === "Pause" ? 0.5 : 2 / 3),
    );
    if (action === "Pause")
      await expect(page.locator("video")).toHaveJSProperty("paused", true, { timeout: 1500 });
    else await expect(page).toHaveURL(`/demo/titles/${torrentId(1)}`, { timeout: 1500 });
  });
}

test("at 150% text both episode hints clear the transport and seek bar", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 320, height: 260 });
  await playEpisode(page);
  await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
  for (const key of ["ArrowUp", "ArrowRight", "ArrowRight"]) await page.keyboard.press(key);
  await page.getByRole("button", { name: "Предыдущая серия" }).hover();
  const hints = page.locator("[data-tooltip-label]");
  await expect(hints).toHaveCount(2);
  for (const hint of await hints.all()) {
    await expect(hint).toBeInViewport({ ratio: 1 });
    expect(
      await hint.evaluate((node) => {
        const r = node.getBoundingClientRect();
        return [
          ...document.querySelectorAll(
            "media-controls :is(a,button,[role=button],media-time-slider)",
          ),
        ]
          .filter((e) => {
            const b = e.getBoundingClientRect();
            return (
              b.width &&
              b.left < r.right &&
              b.right > r.left &&
              b.top < r.bottom &&
              b.bottom > r.top
            );
          })
          .map((e) => e.ariaLabel || e.tagName);
      }),
    ).toEqual([]);
  }
});

test("a keyboard-to-mouse click keeps Next episode stationary through release", async ({
  page,
}) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 320, height: 260 });
  await playEpisode(page);
  await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
  const next = page.getByRole("button", { name: "Следующая серия" });
  for (const key of ["ArrowUp", "ArrowRight", "ArrowRight"]) await page.keyboard.press(key);
  await expect(next).toBeFocused();
  const controls = page.locator("media-controls");
  await expect(controls).toHaveAttribute("data-overflow");
  await controls.evaluate((node) => (node.scrollTop = node.scrollHeight));
  const box = await next.boundingBox();
  if (!box) throw new Error("Missing Next episode");
  await expect(page).toHaveURL(episodePath(4));
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
  );
  const pressed = await next.boundingBox();
  await page.mouse.up();
  expect(pressed).toEqual(box);
  await expect(page).toHaveURL(episodePath(5));
});

test("the hint bridge leaves the top edge of Pause clickable", async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 190 });
  await playEpisode(page);
  const video = page.locator("video");
  await expect(video).toHaveJSProperty("paused", false);
  await page.getByRole("button", { name: "Previous episode" }).hover();
  await expect(page.locator("[data-tooltip-label]")).toBeVisible();
  const pause = await page.getByRole("button", { name: "Pause", exact: true }).boundingBox();
  if (!pause) throw new Error("Missing Pause button");
  await page.mouse.click(pause.x + pause.width / 2, pause.y + 4);
  await expect(video).toHaveJSProperty("paused", true, { timeout: 1500 });
});

for (const width of [320, 390]) {
  test(`Previous episode leaves Back clickable at ${width}×190`, async ({ page }) => {
    await page.setViewportSize({ width, height: 190 });
    await playEpisode(page);
    const previous = page.getByRole("button", { name: "Previous episode" });
    const back = page.getByRole("link", { name: "Back", exact: true });
    const hint = page.locator("[data-tooltip-label]");
    await previous.hover();
    await expect(hint).toHaveText("Previous episode");
    const anchor = await previous.boundingBox();
    const target = await back.boundingBox();
    const box = await hint.boundingBox();
    if (!anchor || !target || !box) throw new Error("Missing player controls or hint");
    expect(box.x).toBeGreaterThanOrEqual(target.x + target.width);
    const x =
      (Math.max(anchor.x, box.x) + Math.min(anchor.x + anchor.width, box.x + box.width)) / 2;
    await page.mouse.move(x, anchor.y - 3);
    await expect(hint).toBeVisible();
    await hint.hover();
    await expect(hint).toBeVisible();
    await travelToHint(page, previous, hint);
    await page.mouse.click(target.x + target.width / 2, target.y + (target.height * 2) / 3);
    await expect(page).toHaveURL(`/demo/titles/${torrentId(1)}`);
  });
}

test("the player keeps controls visible while reading an episode hint", async ({ page }) => {
  await page.clock.install();
  await playEpisode(page);
  const controls = page.locator("media-controls");
  const label = page.locator("[data-tooltip-label]");
  await page.getByRole("button", { name: "Next episode" }).hover();
  await expect(label).toHaveText("Next episode");
  await expect(controls).toHaveCSS("opacity", "1");
  await label.hover({ timeout: 2000 });
  await page.clock.fastForward(3000);
  await expect(label).toBeVisible();
  await expect(controls).toHaveCSS("opacity", "1");
  await page.mouse.move(50, 150);
  await page.clock.fastForward(3000);
  await expect(controls).toHaveCSS("opacity", "0");
  await expect(label).toHaveCount(0);
});

test("an episode hint cannot cover a track in the open Audio menu", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 190 });
  await playEpisode(page);
  const next = page.getByRole("button", { name: "Next episode" });
  const hint = page.locator("[data-tooltip-label]");
  await page.getByRole("button", { name: "Audio" }).click();
  const track = page.getByRole("menuitemradio", { name: /^English/ });
  await expect(track).toBeVisible();
  await next.hover();
  await expect(hint).toHaveCount(0);
  // The upper-right corner of this row lies directly above the episode button.
  const box = await track.boundingBox();
  if (!box) throw new Error("Missing audio track");
  await page.mouse.click(box.x + box.width - 12, box.y + 5);
  await expect(track).toBeHidden();
  await next.hover();
  await expect(hint).toHaveText("Next episode");
});

test("clicking an episode hint does not pause the video", async ({ page }) => {
  await page.clock.install();
  await playEpisode(page);
  const video = page.locator("video");
  const url = page.url();
  await expect(video).toHaveJSProperty("paused", false);
  await page.getByRole("button", { name: "Next episode" }).hover();
  await page.locator("[data-tooltip-label]").click();
  await page.clock.fastForward(600);
  await expect(video).toHaveJSProperty("paused", false);
  await expect(page).toHaveURL(url);
});

test("episode hints respect remote Back and keep the player active", async ({ page }) => {
  await playEpisode(page);
  await expect(page).toHaveURL(episodePath(4));
  const next = page.getByRole("button", { name: "Next episode" });
  const label = page.locator("[data-tooltip-label]");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("ArrowRight");
  await expect(next).toBeFocused();
  await expect(next).not.toHaveAttribute("title");
  await expect(label).toHaveText("Next episode");
  await next.dispatchEvent("keydown", { key: "BrowserBack", bubbles: true, cancelable: true });
  await expect(label).toHaveCount(0);
  await expect(page).toHaveURL(episodePath(4));
  await expect(next).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(episodePath(5));
});

for (const key of ["Escape", "BrowserBack"]) {
  test(`${key} dismisses the hint and restarts the player focus timeout`, async ({ page }) => {
    await page.clock.install();
    await playEpisode(page);
    await expect(page.locator("video")).toHaveJSProperty("paused", false);
    const next = page.getByRole("button", { name: "Next episode" });
    const label = page.locator("[data-tooltip-label]");
    await page.keyboard.press("ArrowUp");
    await page.keyboard.press("ArrowRight");
    await page.keyboard.press("ArrowRight");
    await expect(next).toBeFocused();
    await page.clock.fastForward(4000);
    await expect(label).toHaveText("Next episode");
    if (key === "Escape") await page.keyboard.press(key);
    else await next.dispatchEvent("keydown", { key, bubbles: true, cancelable: true });
    await expect(label).toHaveCount(0);
    await page.clock.fastForward(1500);
    await expect(next).toBeFocused();
    await page.keyboard.press("ArrowLeft");
    await expect(page.getByRole("button", { name: "Seek forward 10 seconds" })).toBeFocused();
    await page.clock.fastForward(5100);
    await expect(page.locator("media-controls")).not.toHaveAttribute("data-held");
  });
}

test("pointer travel preserves the keyboard hint until explicit dismissal", async ({ page }) => {
  await playEpisode(page);
  const next = page.getByRole("button", { name: "Next episode" });
  const previous = page.getByRole("button", { name: "Previous episode" });
  const hints = page.locator("[data-tooltip-label]");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("ArrowRight");
  await expect(next).toBeFocused();
  await previous.hover();
  await expect(hints).toHaveText(["Next episode", "Previous episode"]);
  await page.mouse.move(50, 150);
  await expect(hints).toHaveText(["Next episode"]);
  await page.keyboard.press("Escape");
  await expect(hints).toHaveCount(0);
  await expect(next).toBeFocused();
  await previous.hover();
  await page.mouse.move(50, 150);
  await expect(hints).toHaveCount(0);
});

test("log targets wrap without requiring hover or a tab stop", async ({ page }) => {
  await page.goto("/demo/settings/system");
  const target = page.getByText("torrplay_engine::storage", { exact: true }).first();
  for (const width of [1280, 540]) {
    await page.setViewportSize({ width, height: 720 });
    await target.hover();
    await expect(target).not.toHaveAttribute("title");
    expect(await target.evaluate((el) => el.tabIndex)).toBe(-1);
    expect(await target.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    await expect(target).toHaveCSS("white-space", "normal");
    await expect(page.locator("[data-tooltip-label]")).toHaveCount(0);
  }
});

async function hold(page: Page, button: Locator, text: string, throughIdle = false) {
  const label = page.locator("[data-tooltip-label]");
  const box = await button.boundingBox();
  if (!box) throw new Error("Missing button");
  const session = await page.context().newCDPSession(page);
  try {
    await session.send("Input.dispatchTouchEvent", {
      type: "touchStart",
      touchPoints: [{ x: box.x + box.width / 2, y: box.y + box.height / 2 }],
    });
    await expect(label).toHaveText(text);
    if (throughIdle) {
      await page.clock.fastForward(3000);
      await expect(page.locator("media-controls")).toHaveCSS("opacity", "1");
      await expect(label).toBeVisible();
    }
    await session.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    await expect(label).toBeInViewport({ ratio: 1 });
  } finally {
    await session.detach();
  }
}

test.describe("touch", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 800 } });
  test("holding disabled Previous episode still lets the keyboard move the hint", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 300 });
    await page.goto(episodePath(1));
    await page.locator("video").waitFor();
    const previous = page.getByRole("button", { name: "Previous episode" });
    const next = page.getByRole("button", { name: "Next episode" });
    const hint = page.locator("[data-tooltip-label]");
    await expect(previous).toBeDisabled();
    await hold(page, previous, "Previous episode");
    for (const key of ["ArrowUp", "ArrowRight", "ArrowRight"]) await page.keyboard.press(key);
    await expect(next).toBeFocused();
    await expect(hint).toHaveText("Next episode", { timeout: 1500 });
    await page.keyboard.press("Tab");
    await expect(next).not.toBeFocused();
    await expect(hint).toHaveCount(0);
    await expect(page).toHaveURL(episodePath(1));
  });

  test("mouse hover replaces a released touch hint", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 210 });
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await playEpisode(page);
    await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
    const controls = page.locator("media-controls");
    await expect(controls).toHaveAttribute("data-overflow");
    await controls.evaluate((node) => (node.scrollTop = node.scrollHeight));
    await hold(page, page.getByRole("button", { name: "Предыдущая серия" }), "Предыдущая серия");
    const next = await page.getByRole("button", { name: "Следующая серия" }).boundingBox();
    if (!next) throw new Error("Missing Next episode");
    await page.mouse.move(next.x + next.width / 2, next.y + next.height / 2);
    await expect(page.locator("[data-tooltip-label]")).toHaveText(["Следующая серия"], {
      timeout: 1200,
    });
  });

  test("wide touch screens wrap the log target", async ({ page }) => {
    await page.setViewportSize({ width: 1024, height: 768 });
    await page.goto("/demo/settings/system");
    const target = page.getByText("torrplay_engine::storage", { exact: true }).first();
    await expect(target).toBeVisible();
    expect(await target.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    await expect(target).toHaveCSS("white-space", "normal");
  });

  test("holding Remove only shows its hint and the next tap still removes", async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await page.goto("/demo");
    const button = page.getByRole("button", { name: /^Убрать «/ }).first();
    const name = await button.getAttribute("aria-label");
    if (!name) throw new Error("Missing accessible name");
    const label = page.locator("[data-tooltip-label]");
    await hold(page, button, "Убрать из раздела «Продолжить просмотр»");
    const original = page.getByRole("button", { name, exact: true });
    await expect(original).toBeVisible();
    await original.tap();
    await expect(original).toHaveCount(0);
    await expect(label).toHaveCount(0);
  });

  test("the touch hint closes with the player controls after release", async ({ page }) => {
    await page.clock.install();
    await playEpisode(page);
    await hold(page, page.getByRole("button", { name: "Next episode" }), "Next episode", true);
    await page.clock.fastForward(3000);
    await expect(page.locator("media-controls")).toHaveCSS("opacity", "0");
    await expect(page.locator("[data-tooltip-label]")).toHaveCount(0);
  });

  test("holding an episode button keeps the hint after release without switching", async ({
    page,
  }) => {
    await playEpisode(page);
    const url = page.url();
    const next = page.getByRole("button", { name: "Next episode" });
    await hold(page, next, "Next episode");
    await expect(page).toHaveURL(url);
    await next.tap();
    await expect(page).toHaveURL(episodePath(5));
    await expect(page.locator("[data-tooltip-label]")).toHaveCount(0);
  });
});
