// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, type Locator, type Page } from "@playwright/test";

import { torrentId } from "../src/lib/demo/fixtures";
import { test } from "./test";

const saltAndCopper = `/demo/titles/${torrentId(4)}`;
const smallEngines = `/demo/titles/${torrentId(6)}`;
const orchardRoad = `/demo/titles/${torrentId(7)}`;

test("Recently added shows the same badges and title links as the Library", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
  await page.goto("/demo");
  const recent = page.getByRole("region", { name: "Recently added" });
  const card = recent.getByRole("link", { name: /Orchard Road/ });
  await expect(card).toHaveAccessibleName("Orchard Road 2018 · Movie Failed On disk");
  await expect(recent.getByRole("link", { name: /Долгая зима/ })).toHaveAccessibleName(
    "Долгая зима 2020 · Movie Idle",
  );
  const label = card.locator("[data-poster-tooltip]");
  await card.getByRole("img", { name: "Failed" }).hover();
  await expect(label).toHaveText("Failed");
  await card.getByRole("img", { name: "On disk" }).click();
  await expect(page).toHaveURL("/demo");
  await expect(label).toHaveText("On disk");
  await page.keyboard.press("Escape");
  await expect(label).toHaveCount(0);
  await card.getByText("Orchard Road").click();
  await expect(page).toHaveURL(orchardRoad);
});

test("shows Idle on the poster and title page", async ({ page }) => {
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Долгая зима/ });
  for (const width of [390, 1280]) {
    await page.setViewportSize({ width, height: 800 });
    await expect(card).toHaveAccessibleName("Долгая зима 2020 · Movie Idle");
    const idle = card.getByRole("img", { name: "Idle" });
    await idle.locator('svg[data-icon="moon"]').hover();
    await expect(card.locator("[data-poster-tooltip]")).toHaveText("Idle");
    await page.keyboard.press("Escape");
  }
  await card.locator("[data-poster-tile]").click();
  await expect(page).toHaveURL(`/demo/titles/${torrentId(5)}`);
  const hero = page.getByRole("region", { name: "Долгая зима" });
  await expect(hero.getByText("Idle", { exact: true })).toBeVisible();
});

for (const locale of ["en", "ru"]) {
  test(`keeps poster titles and badge placement consistent in ${locale}`, async ({ page }) => {
    await page.addInitScript(
      (language) => localStorage.setItem("torrplay.locale", language),
      locale,
    );
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /The Lighthouse Keepers/ });
    const movie = page.getByRole("link", { name: /Glass Harbor/ });
    await expect(card).toBeVisible();
    await page.evaluate(() => document.fonts.ready);
    for (const width of [344, 360, 390, 1280]) {
      await page.setViewportSize({ width, height: 800 });
      const title = card.getByText("The Lighthouse Keepers", { exact: true });
      const lines = await title.evaluate(
        (node) => node.clientHeight / parseFloat(getComputedStyle(node).lineHeight),
      );
      expect(lines).toBeCloseTo(1);
      const status = card.getByRole("img", {
        name: locale === "ru" ? "Загружается" : "Downloading",
      });
      const year = await card.getByText("2024").boundingBox();
      const kind = await card
        .getByText(locale === "ru" ? "Сериал" : "Series", { exact: true })
        .boundingBox();
      const icon = await status.locator("svg").boundingBox();
      if (!year || !kind || !icon) throw new Error("Missing year, type or status");
      expect(year.y).toBeCloseTo(kind.y);
      expect(kind.x + kind.width).toBeLessThan(icon.x);
      expect(Math.abs(kind.y + kind.height / 2 - icon.y - icon.height / 2)).toBeLessThan(2);
      const disk = movie.getByRole("img", { name: locale === "ru" ? "На диске" : "On disk" });
      const drive = await disk.locator("svg").boundingBox();
      const art = await movie.locator("[data-poster-tile]").boundingBox();
      if (!drive || !art) throw new Error("Missing disk icon or poster");
      expect(drive.y).toBeGreaterThanOrEqual(art.y);
      expect(drive.y - art.y).toBeLessThan(16);
      const rightInset = art.x + art.width - drive.x - drive.width;
      expect(rightInset).toBeGreaterThanOrEqual(0);
      expect(rightInset).toBeLessThan(16);
    }
  });
}

test("keeps the status target inside Russian poster cards with wide year digits", async ({
  page,
}) => {
  await page.addInitScript(() => {
    localStorage.setItem("torrplay.locale", "ru");
    localStorage.setItem("torrplay.demo.intro-seen", "1");
  });
  await page.goto(`/demo/titles/${torrentId(1)}/edit`);
  await page.getByLabel("Год", { exact: true }).fill("2000");
  await page.getByRole("button", { name: "Сохранить" }).click();
  await page.getByRole("heading", { name: "The Lighthouse Keepers", level: 1 }).waitFor();

  for (const [link, path] of [
    ["Назад", "/demo"],
    ["Библиотека", "/demo/library"],
  ] as const) {
    await page.getByRole("link", { name: link, exact: true }).click();
    await expect(page).toHaveURL(path);
    const card = page.locator(".poster-grid").getByRole("link", { name: /The Lighthouse Keepers/ });
    await expect(card.getByText("2000", { exact: true })).toBeVisible();
    await page.evaluate(() => document.fonts.ready);
    const status = card.getByRole("img", { name: "Загружается" });
    for (const width of [356, 392, 404, 640]) {
      await page.setViewportSize({ width, height: 800 });
      const poster = await card.boundingBox();
      const target = await status.boundingBox();
      if (!poster || !target) throw new Error("Missing poster or status target");
      expect(target.x + target.width, `${path} at ${width}px`).toBeLessThanOrEqual(
        poster.x + poster.width,
      );
    }
  }
});

async function expectHittable(target: Locator) {
  expect(
    await target.evaluate((node) => {
      const box = node.getBoundingClientRect();
      return node.contains(
        document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2),
      );
    }),
  ).toBe(true);
}

test("shows poster tooltips on mouse hover without changing the title link", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const failed = card.getByRole("img", { name: "Failed" });
  const disk = card.getByRole("img", { name: "On disk" });
  const tooltip = card.locator("[data-poster-tooltip]");
  await expect(tooltip).toHaveCount(0);
  await expect(failed).not.toHaveAttribute("title");
  await failed.locator("svg").hover();
  await expect(tooltip).toHaveText("Failed");
  await expect(tooltip).toBeInViewport({ ratio: 1 });
  await expectHittable(tooltip);
  await tooltip.hover();
  await expect(tooltip).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(tooltip).toHaveCount(0);
  await disk.hover();
  await expect(tooltip).toHaveText("On disk");
  await card.getByText("Orchard Road").hover();
  await expect(tooltip).toHaveCount(0);
  await card.locator("[data-poster-tile]").click();
  await expect(page).toHaveURL(orchardRoad);
});

test("mouse clicks toggle poster badges without opening the title", async ({ page }) => {
  await page.clock.install();
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const tooltip = card.locator("[data-poster-tooltip]");
  for (const name of ["Failed", "On disk"]) {
    const icon = card.getByRole("img", { name }).locator("svg");
    await icon.hover();
    await expect(tooltip).toHaveText(name);
    await icon.click();
    await expect(page).toHaveURL("/demo/library");
    await page.mouse.move(0, 0);
    await page.clock.fastForward(500);
    await expect(tooltip).toHaveText(name);
    await icon.click();
    await expect(tooltip).toHaveCount(0);
  }
  await card.getByText("Orchard Road").click();
  await expect(page).toHaveURL(orchardRoad);
});

test("a pin survives hovering the other icon until it is activated", async ({ page }) => {
  await page.clock.install();
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const status = card.getByRole("img", { name: "Failed" });
  const disk = card.getByRole("img", { name: "On disk" });
  const label = card.locator("[data-poster-tooltip]");
  await status.click();
  await expect(label).toHaveText("Failed");
  await disk.hover();
  await expect(label).toHaveText("Failed");
  await page.mouse.move(0, 0);
  await page.clock.fastForward(500);
  await expect(label).toHaveText("Failed");
  await disk.click();
  await expect(label).toHaveText("On disk");
  await status.hover();
  await disk.click();
  await expect(label).toHaveCount(0);
  await expect(page).toHaveURL("/demo/library");
});

test("middle-click opens the poster link only outside the icons", async ({ page, context }) => {
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  for (const name of ["Failed", "On disk"]) {
    const icon = card.getByRole("img", { name }).locator("svg");
    await icon.click({ button: "middle" });
    await expect(card.locator("[data-poster-tooltip]")).toHaveText(name);
  }
  // Wait for a deliberate new tab before counting all the opened pages.
  const opened = context.waitForEvent("page");
  await card.locator("[data-poster-tooltip]").click({ button: "middle" });
  const tab = await opened;
  await expect(tab).toHaveURL(orchardRoad);
  expect(context.pages()).toHaveLength(2);
  await expect(page).toHaveURL("/demo/library");
});

test("keyboard focus describes poster icons without adding tab stops", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const next = page.getByRole("link", { name: /Small Engines/ });
  const tooltip = card.locator("[data-poster-tooltip]");
  await next.focus();
  await page.keyboard.press("Shift+Tab");
  await expect(card).toBeFocused();
  await expect(tooltip).toHaveText(["On disk", "Failed"]);
  await page.keyboard.press("Escape");
  await expect(tooltip).toBeHidden();
  await expect(card).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(next).toBeFocused();
  await expect(next.locator("[data-poster-tooltip]")).toHaveText("Paused");
  await page.keyboard.press("ArrowLeft");
  await expect(card).toBeFocused();
  await expect(next.locator("[data-poster-tooltip]")).toBeHidden();
  await expect(tooltip).toHaveText(["On disk", "Failed"]);
  const drive = await card.getByRole("img", { name: "On disk" }).boundingBox();
  const disk = await tooltip.first().boundingBox();
  const status = await tooltip.last().boundingBox();
  const art = await card.locator("[data-poster-tile]").boundingBox();
  if (!drive || !disk || !status || !art) throw new Error("Missing focused labels or artwork");
  expect(disk.y).toBeGreaterThanOrEqual(drive.y + drive.height);
  expect(disk.y - drive.y - drive.height).toBeLessThan(8);
  expect(disk.y + disk.height).toBeLessThan(status.y);
  expect(status.y + status.height).toBeCloseTo(art.y + art.height);
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(orchardRoad);
});

for (const [width, name] of [
  [390, "On disk"],
  [1280, "Failed"],
] as const) {
  test(`clicking the keyboard label ${name} opens the title at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 800 });
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    await page.getByRole("link", { name: /Small Engines/ }).focus();
    await page.keyboard.press("Shift+Tab");
    await expect(card).toBeFocused();
    const box = await card.locator("[data-poster-tooltip]").filter({ hasText: name }).boundingBox();
    if (!box) throw new Error("Missing keyboard label");
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    await expect(page).toHaveURL(orchardRoad);
  });
}

test("poster labels persist across mouse hover while the link has keyboard focus", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  await page.getByRole("link", { name: /Small Engines/ }).focus();
  await page.keyboard.press("Shift+Tab");
  const tooltip = card.locator("[data-poster-tooltip]");
  await expect(tooltip).toHaveText(["On disk", "Failed"]);
  await card.getByRole("img", { name: "Failed" }).hover();
  await expect(tooltip).toHaveText(["On disk", "Failed"]);
  await card.getByText("Orchard Road").hover();
  await expect(card).toBeFocused();
  await expect(tooltip).toHaveText(["On disk", "Failed"]);
  await expect(card).toHaveAccessibleName("Orchard Road 2018 · Movie Failed On disk");
  await expect(card.getByRole("tooltip", { includeHidden: true })).toHaveCount(0);
});

function sendBack(card: Locator, key: { key: string } | { keyCode: number }) {
  return card.evaluate(
    (link, init) =>
      link.dispatchEvent(
        new KeyboardEvent("keydown", { ...init, bubbles: true, cancelable: true }),
      ),
    key,
  );
}

test("remote Back dismisses visible poster labels before navigation", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Small Engines/ });
  const tooltip = card.locator("[data-poster-tooltip]");
  for (const key of [
    { key: "BrowserBack" },
    { key: "GoBack" },
    { keyCode: 461 },
    { keyCode: 10009 },
  ]) {
    await page.getByRole("link", { name: /Orchard Road/ }).focus();
    await page.keyboard.press("Tab");
    await expect(tooltip).toBeVisible();
    expect(await sendBack(card, key)).toBe(false);
    await expect(tooltip).toBeHidden();
    await expect(card).toBeFocused();
    expect(await sendBack(card, key)).toBe(true);
  }
  await page.setViewportSize({ width: 390, height: 360 });
  await page.getByRole("link", { name: /Orchard Road/ }).focus();
  await page.keyboard.press("Tab");
  await expect(tooltip).toBeInViewport();
  await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
  await expect(tooltip).not.toBeInViewport();
  await expect(card).toBeFocused();
  expect(await sendBack(card, { key: "BrowserBack" })).toBe(true);

  await page.setViewportSize({ width: 1280, height: 800 });
  await page.getByRole("link", { name: /Orchard Road/ }).focus();
  await page.keyboard.press("Tab");
  await expect(tooltip).toHaveText("Paused");
  expect(await sendBack(card, { key: "BrowserBack" })).toBe(false);
  await expect(tooltip).toBeHidden();
  expect(await sendBack(card, { key: "BrowserBack" })).toBe(true);
});

test("arrow navigation keeps focused poster labels above phone navigation", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /The Lighthouse Keepers/ });
  await expect(card).toBeVisible();
  await page.evaluate(() => document.fonts.ready);
  for (let i = 0; i < 3; i++) await page.keyboard.press("ArrowDown");
  await expect(card).toBeFocused();
  const label = await card.locator("[data-poster-tooltip]").boundingBox();
  const bar = await page.getByRole("navigation", { name: "Main" }).boundingBox();
  if (!bar || !label) throw new Error("Missing phone navigation or label");
  expect(label.y).toBeGreaterThanOrEqual(0);
  expect(label.y + label.height).toBeLessThanOrEqual(bar.y);
  const art = await card.locator("[data-poster-tile]").boundingBox();
  if (!art) throw new Error("Missing poster");
  expect(label.y + label.height).toBeLessThanOrEqual(art.y + art.height);
});

test("large text in landscape keeps the focused poster status and labels visible", async ({
  page,
}) => {
  await page.setViewportSize({ width: 640, height: 390 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  await expect(card).toBeVisible();
  await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
  await page.evaluate(() => document.fonts.ready);
  await page.keyboard.press("ArrowDown");
  await expect(card).toBeFocused();
  await expect(card.locator("[data-poster-tooltip]")).toHaveText(["On disk", "Failed"]);
  await expectFocusedDetails(card, "Orchard Road", "Failed");
  await page.keyboard.press("ArrowDown");
  await expect(page.getByRole("link", { name: /Salt & Copper/ })).toBeFocused();
});

test("Escape over a poster label cannot trigger the next row's disk badge", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Small Engines/ });
  const disk = page
    .getByRole("link", { name: /Glass Harbor/ })
    .getByRole("img", { name: "On disk" });
  await card.getByRole("img", { name: "Paused" }).hover();
  const label = card.locator("[data-poster-tooltip]");
  await expect(label).toHaveText("Paused");
  const box = await label.boundingBox();
  const target = await disk.boundingBox();
  if (!box || !target) throw new Error("Missing label or disk target");
  await page.mouse.move(box.x + box.width - 12, box.y + box.height - 8);
  await page.keyboard.press("Escape");
  await page.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
  );
  await expect(page.locator("[data-poster-tooltip]")).toHaveCount(0);
  expect(box.y + box.height).toBeLessThanOrEqual(target.y);
});

test("Back ignores an obscured poster label behind phone navigation", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 360 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Small Engines/ });
  await card.focus();
  const bar = await page.getByRole("navigation", { name: "Main" }).boundingBox();
  if (!bar) throw new Error("Missing phone navigation");
  const tooltip = card.locator("[data-poster-tooltip]");
  await tooltip.evaluate(
    (label, top) => window.scrollBy(0, label.getBoundingClientRect().top - top),
    bar.y + 4,
  );
  const label = await tooltip.boundingBox();
  if (!label) throw new Error("Missing label");
  expect(label.y).toBeGreaterThanOrEqual(bar.y);
  expect(label.y).toBeLessThan(bar.y + bar.height);
  const unhandled = await card.evaluate((link) =>
    link.dispatchEvent(
      new KeyboardEvent("keydown", { keyCode: 461, bubbles: true, cancelable: true }),
    ),
  );
  expect(unhandled).toBe(true);
});

const hybridTest = test.extend({
  viewport: { width: 390, height: 800 },
  launchOptions: async ({ launchOptions }, use) => {
    await use({
      ...launchOptions,
      args: [
        ...(launchOptions.args ?? []),
        "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=6",
      ],
    });
  },
});

hybridTest("poster badges keep roomy touch targets alongside a primary mouse", async ({ page }) => {
  await page.goto("/demo/library");
  expect(
    await page.evaluate(() => matchMedia("(pointer: fine) and (any-pointer: coarse)").matches),
  ).toBe(true);
  const card = page.getByRole("link", { name: /Orchard Road/ });
  // Playwright's hasTouch switches Chrome's primary pointer to coarse.
  // Dispatch physical taps while keeping the hybrid media queries active.
  const session = await page.context().newCDPSession(page);
  async function tap(node: Locator, offset?: { x: number; y: number }) {
    const box = await node.boundingBox();
    if (!box) throw new Error("Missing hybrid tap target");
    const x = box.x + (offset?.x ?? box.width / 2);
    const y = box.y + (offset?.y ?? box.height / 2);
    await session.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y }] });
    await session.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  }
  try {
    for (const name of ["Failed", "On disk"]) {
      const icon = card.getByRole("img", { name });
      await expect(icon).toBeVisible();
      expect(await icon.boundingBox()).toMatchObject({ width: 48, height: 48 });
      await tap(icon, { x: 4, y: 42 });
      await expect(card.locator("[data-poster-tooltip]")).toHaveText(name);
      await expect(page).toHaveURL("/demo/library");
    }
    await tap(card.getByText("Movie", { exact: true }));
    await expect(page).toHaveURL(orchardRoad);
  } finally {
    await session.detach();
  }
});

test("one Back dismisses a focused poster and a hovered Home hint together", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 1500 });
  await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
  await page.goto("/demo");
  const card = page
    .getByRole("region", { name: "Recently added" })
    .getByRole("link", { name: /Orchard Road/ });
  const remove = page.getByRole("button", { name: /^Remove .* from up next/ }).first();
  const labels = card.locator("[data-poster-tooltip]");
  const hint = page.locator("[data-tooltip-label]");
  for (const key of ["Escape", "BrowserBack"]) {
    await page.mouse.move(0, 0);
    await page.keyboard.press("Tab");
    await card.focus();
    await remove.hover();
    await expect(labels).toHaveText(["On disk", "Failed"]);
    await expect(hint).toHaveText("Remove from up next");
    expect(await sendBack(card, { key })).toBe(false);
    await expect(hint).toHaveCount(0);
    await expect(labels).toHaveCount(0);
    await expect(card).toBeFocused();
    expect(await sendBack(card, { key })).toBe(true);
  }
});

test("one Back dismisses poster labels across focused and hovered cards", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const next = page.getByRole("link", { name: /Small Engines/ });
  await next.focus();
  await page.keyboard.press("Shift+Tab");
  await next.getByRole("img", { name: "Paused" }).hover();
  await expect(page.locator("[data-poster-tooltip]")).toHaveCount(3);
  expect(await sendBack(card, { keyCode: 461 })).toBe(false);
  await expect(page.locator("[data-poster-tooltip]")).toHaveCount(0);
  await expect(card).toBeFocused();
  expect(await sendBack(card, { keyCode: 461 })).toBe(true);
});

test("poster labels restore an active hover after keyboard focus moves on", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const next = page.getByRole("link", { name: /Small Engines/ });
  await next.focus();
  const icon = card.getByRole("img", { name: "Failed" });
  await icon.hover();
  await expect(card.locator("[data-poster-tooltip]")).toHaveText("Failed");
  await page.keyboard.press("Shift+Tab");
  await expect(card.locator("[data-poster-tooltip]")).toHaveText(["On disk", "Failed"]);
  await page.keyboard.press("Tab");
  await expect(next).toBeFocused();
  expect(await icon.evaluate((el) => el.matches(":hover"))).toBe(true);
  await expect(card.locator("[data-poster-tooltip]")).toHaveText("Failed");
});

for (const [name, point, height] of [
  ["Failed", "top edge", 800],
  ["On disk", "bottom edge", 800],
  ["On disk", "bottom edge", 360],
] as const) {
  test(`hovering the ${point} of ${name} survives Tab at ${height}px height`, async ({ page }) => {
    await page.clock.install();
    await page.setViewportSize({ width: 390, height });
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    const next = page.getByRole("link", { name: /Small Engines/ });
    await next.focus();
    await page.evaluate(() => document.fonts.ready);
    if (height === 360) {
      // There is just enough room for this poster above the bar.
      await card.evaluate((node) => {
        const bar = document.querySelector("[data-bottom-nav]")?.getBoundingClientRect();
        if (!bar) throw new Error("Missing phone navigation");
        window.scrollBy(0, node.getBoundingClientRect().bottom - bar.top + 3);
      });
    }
    const label = card.locator("[data-poster-tooltip]").filter({ hasText: name });
    await card.getByRole("img", { name }).hover();
    const text = label.locator("span");
    const box = await text.boundingBox();
    if (!box) throw new Error("Missing badge label");
    const offset = point === "top edge" ? 5 : box.height - 3;
    await page.mouse.move(box.x + box.width / 2, box.y + offset);
    expect(await text.evaluate((node) => node.matches(":hover"))).toBe(true);
    await page.keyboard.press("Shift+Tab");
    await expect(card).toBeFocused();
    await expect(card.locator("[data-poster-tooltip]")).toHaveText(["On disk", "Failed"]);
    await page.clock.fastForward(500);
    expect(await text.evaluate((node) => node.matches(":hover"))).toBe(true);
    await page.keyboard.press("Tab");
    await expect(next).toBeFocused();
    await page.clock.fastForward(500);
    await expect(card.locator("[data-poster-tooltip]")).toHaveText(name);
    expect(await text.evaluate((node) => node.matches(":hover"))).toBe(true);
    await page.mouse.move(0, 0);
    await page.clock.fastForward(500);
    await expect(label).toHaveCount(0);
  });
}

test("hover reveals a cropped keyboard label without scrolling the page", async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 360 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Small Engines/ });
  await page.getByRole("link", { name: /Orchard Road/ }).focus();
  await page.keyboard.press("ArrowRight");
  await expect(card).toBeFocused();
  const icon = card.getByRole("img", { name: "Paused" });
  await icon.evaluate((node) => window.scrollBy(0, node.getBoundingClientRect().top - 4));
  const top = await page.evaluate(() => scrollY);
  await icon.hover();
  await expectInView(card.locator("[data-poster-tooltip=status]"));
  expect(await page.evaluate(() => scrollY)).toBe(top);
  await expect(card).toBeFocused();
});

test("moving across both cropped labels keeps the pointed title under the mouse", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 360 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const icon = card.getByRole("img", { name: "Failed" });
  await icon.waitFor();
  await page.evaluate(() => document.fonts.ready);
  await page.keyboard.press("ArrowDown");
  await expect(card).toBeFocused();
  await icon.evaluate((node) => window.scrollBy(0, node.getBoundingClientRect().top - 8));
  const trigger = await icon.boundingBox();
  if (!trigger) throw new Error("Missing status icon");
  await page.mouse.move(trigger.x + trigger.width / 2, trigger.y + trigger.height / 2);
  const label = card.locator("[data-poster-tooltip=status] span");
  await expectInView(label);
  const box = await label.boundingBox();
  if (!box) throw new Error("Missing status label");
  // The diagonal crosses the disk label even though its icon is above the viewport.
  const x = box.x + 7;
  const y = box.y + box.height / 2;
  await page.mouse.move(x, y, { steps: 12 });
  expect(await label.evaluate((node) => node.matches(":hover"))).toBe(true);
  await page.mouse.click(x, y);
  await expect(page).toHaveURL(orchardRoad);
});

test("Tab closes the hover when the disk icon is already above the viewport", async ({ page }) => {
  await page.clock.install();
  await page.setViewportSize({ width: 640, height: 360 });
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const next = page.getByRole("link", { name: /Small Engines/ });
  await next.waitFor();
  await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
  await page.evaluate(() => document.fonts.ready);
  await next.focus();
  await page.keyboard.press("ArrowLeft");
  await expectFocusedDetails(card, "Orchard Road", "Ошибка");
  await expect(card.getByRole("img", { name: "На диске" })).not.toBeInViewport();
  const disk = card.locator("[data-poster-tooltip=disk]");
  const box = await disk.boundingBox();
  if (!box) throw new Error("Missing disk label");
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  expect(await disk.evaluate((label) => label.matches(":hover"))).toBe(true);
  await page.keyboard.press("Tab");
  await page.clock.fastForward(500);
  await expect(card.locator("[data-poster-tooltip]")).toHaveCount(0);
  await expectFocusedDetails(next, "Small Engines", "Приостановлен");
});

test("the profile menu takes Escape before an obscured hover label", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Glass Harbor/ });
  const icon = card.getByRole("img", { name: "Downloading" });
  await icon.waitFor();
  await page.evaluate(() => document.fonts.ready);
  await page.locator("[popovertarget=app-menu]").click();
  const menu = page.locator("#app-menu");
  await expect(menu).toBeVisible();
  const rect = await menu.boundingBox();
  if (!rect) throw new Error("Missing profile menu");
  await icon.evaluate(
    (node, y) => window.scrollBy(0, node.getBoundingClientRect().top - y),
    rect.y + rect.height + 6,
  );
  await icon.hover();
  await expect(card.locator("[data-poster-tooltip]")).toHaveText("Downloading");
  const label = await card.locator("[data-poster-tooltip]").boundingBox();
  if (!label) throw new Error("Missing hover label");
  expect(label.x).toBeGreaterThan(rect.x);
  expect(label.x + label.width).toBeLessThan(rect.x + rect.width);
  expect(label.y).toBeGreaterThan(rect.y);
  expect(label.y + label.height).toBeLessThan(rect.y + rect.height);
  expect(await sendBack(menu, { key: "BrowserBack" })).toBe(true);
  await page.keyboard.press("Escape");
  await expect(menu).toBeHidden();
  await expect(card.locator("[data-poster-tooltip]")).toHaveText("Downloading");
  await page.keyboard.press("Escape");
  await expect(card.locator("[data-poster-tooltip]")).toHaveCount(0);
});

test("a hovered label scrolls away with its poster", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 360 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  const status = card.getByRole("img", { name: "Failed" });
  await expect(status).toBeVisible();
  await page.evaluate(() => document.fonts.ready);
  await status.evaluate((icon) => window.scrollBy(0, icon.getBoundingClientRect().top - 8));
  await status.hover();
  const label = card.locator("[data-poster-tooltip]");
  await label.hover();
  const box = await label.boundingBox();
  if (!box) throw new Error("Missing hover label");
  await page.mouse.wheel(0, 220);
  await expect(card).not.toBeInViewport();
  await expect(label).toHaveCount(0);
  await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  await expect(page).toHaveURL(saltAndCopper);
});

for (const [title, name] of [
  ["Small Engines", "Приостановлен"],
  ["Orchard Road", "На диске"],
] as const) {
  test(`a diagonal mouse path keeps the ${name} label reachable`, async ({ page }) => {
    await page.clock.install();
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await page.setViewportSize({ width: 360, height: 800 });
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: new RegExp(title) });
    const icon = card.getByRole("img", { name });
    await icon.waitFor();
    const accessibleName =
      title === "Small Engines"
        ? "Small Engines 2019 · Другое Приостановлен"
        : "Orchard Road 2018 · Фильм Ошибка На диске";
    await expect(card).toHaveAccessibleName(accessibleName);
    await icon.hover();
    const caption = card.locator("[data-poster-tooltip]");
    const box = await caption.boundingBox();
    if (!box) throw new Error("Missing hover caption");
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2, { steps: 35 });
    await page.clock.fastForward(500);
    await expect(caption).toBeVisible();
    await expect(card).toHaveAccessibleName(accessibleName);
    await page.mouse.move(0, 0);
    await expect(caption).toHaveCount(0);
  });
}

async function expectFocusedDetails(
  card: Locator,
  title: string,
  status: string,
  dismissed = false,
) {
  await expect(card).toBeFocused();
  const labels = card.locator("[data-poster-tooltip]");
  await expect(labels).toHaveCount(dismissed ? 0 : await card.getByRole("img").count());
  for (const item of [
    ...(await labels.all()),
    card.getByText(title, { exact: true }),
    card.getByRole("img", { name: status }).locator("svg"),
  ])
    await expectInView(item);
}

async function expectInView(item: Locator) {
  await expect
    .poll(() =>
      item.evaluate((node) => {
        const viewport = window.visualViewport;
        if (!viewport) throw new Error("Missing visual viewport");
        const bar = document.querySelector("[data-bottom-nav]")?.getBoundingClientRect();
        const bottom = viewport.offsetTop + viewport.height;
        const rect = node.getBoundingClientRect();
        return (
          rect.width > 0 &&
          rect.height > 0 &&
          rect.left >= viewport.offsetLeft &&
          rect.right <= viewport.offsetLeft + viewport.width &&
          rect.top >= viewport.offsetTop &&
          rect.bottom <= (bar?.height ? Math.min(bar.top, bottom) : bottom)
        );
      }),
    )
    .toBe(true);
}

for (const path of ["/demo/library", "/demo"]) {
  test(`history and page Back restore poster focus and both labels on ${path}`, async ({
    page,
  }) => {
    await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
    await page.goto(path);
    const grid = page.locator(".poster-grid");
    const card = grid.getByRole("link", { name: /Orchard Road/ });
    await grid.getByRole("link", { name: /Small Engines/ }).focus();
    await page.keyboard.press("Shift+Tab");
    await expect(card).toBeFocused();
    for (const back of ["history", "link"]) {
      await page.keyboard.press("Enter");
      await expect(page).toHaveURL(orchardRoad);
      if (back === "history") await page.goBack();
      else {
        await page.getByRole("link", { name: "Back", exact: true }).focus();
        await page.keyboard.press("Enter");
      }
      await expect(page).toHaveURL(path);
      await expectFocusedDetails(card, "Orchard Road", "Failed");
      const label = card.locator("[data-poster-tooltip]");
      await expect(label).toHaveText(["On disk", "Failed"]);
    }
  });
}

for (const input of ["click", "tap"] as const) {
  test.describe(`disk label ${input}`, () => {
    test.use({ hasTouch: input === "tap", viewport: { width: 390, height: 800 } });
    test("opens the owning title", async ({ page }) => {
      await page.goto("/demo/library");
      const card = page.getByRole("link", { name: /Orchard Road/ });
      await card.getByRole("img", { name: "On disk" })[input]();
      const label = card.locator("[data-poster-tooltip]");
      await expect(label).toHaveText("On disk");
      await label[input]();
      await expect(page).toHaveURL(orchardRoad);
    });
  });
}

for (const path of ["/demo/library", "/demo"]) {
  test.describe(`resizing with keyboard focus on ${path}`, () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 800 } });
    for (const locale of ["en", "ru"]) {
      test(`keeps focused poster details visible after rotation in ${locale}`, async ({ page }) => {
        await page.addInitScript((language) => {
          localStorage.setItem("torrplay.locale", language);
          localStorage.setItem("torrplay.demo.intro-seen", "1");
        }, locale);
        await page.goto(path);
        const grid = page.locator(".poster-grid");
        const card = grid.getByRole("link", { name: /Orchard Road/ });
        await card.waitFor();
        await page.evaluate(() => document.fonts.ready);
        await grid.getByRole("link", { name: /Small Engines/ }).focus();
        await page.keyboard.press("Shift+Tab");
        const status = locale === "ru" ? "Ошибка" : "Failed";
        await expectFocusedDetails(card, "Orchard Road", status);
        await page.setViewportSize({ width: 800, height: 390 });
        await expectFocusedDetails(card, "Orchard Road", status);
        await page.setViewportSize({ width: 390, height: 800 });
        await expectFocusedDetails(card, "Orchard Road", status);
      });
    }
  });
}

test("Back restores the Recently added poster when playback makes it the hero", async ({
  page,
}) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
  await page.goto("/demo");
  const poster = page.locator(".poster-grid").getByRole("link", { name: /Glass Harbor/ });
  await poster.focus();
  await page.keyboard.press("Enter");
  await page.getByRole("link", { name: "Resume", exact: true }).focus();
  await page.keyboard.press("Enter");
  const time = () => page.locator("video").evaluate((video: HTMLVideoElement) => video.currentTime);
  await expect.poll(time).toBeGreaterThan(0);
  await expect.poll(time).toBeGreaterThan((await time()) + 2);
  await page.keyboard.press("Escape");
  await page.getByRole("link", { name: "Back", exact: true }).focus();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("link", { name: "Details", exact: true })).toHaveAttribute(
    "href",
    `/demo/titles/${torrentId(3)}`,
  );
  await expectFocusedDetails(poster, "Glass Harbor", "Downloading");
});

test("text resizing keeps the focused details visible without a window resize", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Glass Harbor/ });
  await card.focus();
  await expectFocusedDetails(card, "Glass Harbor", "Downloading");
  await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
  await expectFocusedDetails(card, "Glass Harbor", "Downloading");
});

test("shortening a desktop window keeps focused poster details visible", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Orchard Road/ });
  await page.getByRole("link", { name: /Small Engines/ }).focus();
  await page.keyboard.press("Shift+Tab");
  await expectFocusedDetails(card, "Orchard Road", "Failed");
  await page.setViewportSize({ width: 1280, height: 390 });
  await expectFocusedDetails(card, "Orchard Road", "Failed");
});

test("resizing after scrolling away leaves the focused poster offscreen", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 360 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /The Lighthouse Keepers/ });
  await card.focus();
  const label = card.locator("[data-poster-tooltip]");
  await expect(label).toBeInViewport();
  await page.evaluate(() => window.scrollTo(0, 0));
  await expect(label).not.toBeInViewport();
  await page.setViewportSize({ width: 390, height: 320 });
  await page.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
  );
  await expect(card).toBeFocused();
  await expect(label).not.toBeInViewport();
  expect(await page.evaluate(() => window.scrollY)).toBe(0);
});

test("a wrapped mouse label clears the padded disk target in the next row", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 360, height: 360 });
  await page.goto("/demo/library");
  const card = page.getByRole("link", { name: /Small Engines/ });
  const pause = card.getByRole("img", { name: "Приостановлен" }).locator("svg");
  await pause.waitFor();
  await page.evaluate(() => document.fonts.ready);
  await pause.evaluate((icon) => window.scrollBy(0, icon.getBoundingClientRect().top - 1));
  const glyph = await pause.boundingBox();
  if (!glyph) throw new Error("Missing pause icon");
  await page.mouse.click(glyph.x + glyph.width / 2, glyph.y + glyph.height / 2);
  const label = card.locator("[data-poster-tooltip]");
  await expect(label).toBeInViewport({ ratio: 1 });
  const next = page.getByRole("link", { name: /Glass Harbor/ });
  const drive = await next.getByRole("img", { name: "На диске" }).boundingBox();
  const box = await label.boundingBox();
  if (!box || !drive) throw new Error("Missing label or disk target");
  expect(box.y + box.height).toBeGreaterThan(drive.y);
  expect(box.x + box.width).toBeLessThanOrEqual(drive.x);
  await page.mouse.click(drive.x + 1, drive.y + 7);
  await expect(page).toHaveURL("/demo/library");
  await expect(next.locator("[data-poster-tooltip]")).toHaveText("На диске");
});

test.describe("touchscreen poster badges", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 800 } });

  async function openPosters(page: Page, path: string) {
    await page.addInitScript(() => {
      localStorage.setItem("torrplay.locale", "ru");
      localStorage.setItem("torrplay.demo.intro-seen", "1");
    });
    await page.goto(path);
    const grid = page.locator(".poster-grid");
    const first = grid.getByRole("link", { name: /Orchard Road/ });
    await first.waitFor();
    await page.evaluate(() => document.fonts.ready);
    return {
      first,
      second: grid.getByRole("link", { name: /Small Engines/ }),
      third: grid.getByRole("link", { name: /Долгая зима/ }),
    };
  }

  async function withPinchZoom(page: Page, check: () => Promise<void>, scale = 2) {
    const session = await page.context().newCDPSession(page);
    try {
      await session.send("Emulation.setPageScaleFactor", { pageScaleFactor: scale });
      await expect.poll(() => page.evaluate(() => window.visualViewport?.scale)).toBe(scale);
      await check();
    } finally {
      await session.detach();
    }
  }

  test("Back keeps the focused poster visible after rotating on the title page", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 320, height: 568 });
    await openPosters(page, "/demo/library");
    const card = page.locator(".poster-grid").getByRole("link", { name: /Glass Harbor/ });
    for (let i = 0; i < 3; i++) await page.keyboard.press("ArrowDown");
    await expectFocusedDetails(card, "Glass Harbor", "Загружается");
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(`/demo/titles/${torrentId(3)}`);
    await page.setViewportSize({ width: 844, height: 390 });
    await page.goBack();
    await expect(card).toBeFocused();
    // A later scroll restoration frame can undo the initial focus scroll.
    await page.evaluate(
      () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
    );
    await expectFocusedDetails(card, "Glass Harbor", "Загружается");
  });

  test("resetting zoom offscreen restores the title width without moving focus", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 320, height: 800 });
    await openPosters(page, "/demo/library");
    await page.locator("html").evaluate((html) => (html.style.fontSize = "150%"));
    const card = page.getByRole("link", { name: /Paper Moons/ });
    const title = card.getByText("Paper Moons", { exact: true });
    await card.focus();
    await withPinchZoom(
      page,
      async () => {
        await expectInView(title);
        await page.evaluate(() => window.scrollTo(0, 0));
        await expect(card).not.toBeInViewport();
      },
      3,
    );
    await withPinchZoom(
      page,
      async () => {
        await page.setViewportSize({ width: 390, height: 800 });
        await page.evaluate(
          () =>
            new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
        );
        expect(await page.evaluate(() => window.scrollY)).toBe(0);
        await card.evaluate((link) => link.scrollIntoView({ block: "center" }));
        await expect(card).toBeFocused();
        await expectInView(title);
        expect(await title.evaluate((node) => node.clientWidth)).toBe(
          await card.evaluate((node) => node.clientWidth),
        );
      },
      1,
    );
  });

  for (const path of ["/demo/library", "/demo"]) {
    for (const [textSize, scale] of [
      ["150%", 2],
      ["150%", 3],
      ["100%", 3],
    ] as const) {
      test(`wide poster keeps the title and badges in view at ${textSize} text and ${scale}× zoom on ${path}`, async ({
        page,
      }) => {
        await page.setViewportSize({ width: 320, height: 800 });
        const { first, second } = await openPosters(page, path);
        await page.locator("html").evaluate((html, size) => (html.style.fontSize = size), textSize);
        await first.focus();
        await expectFocusedDetails(first, "Orchard Road", "Ошибка");
        await withPinchZoom(
          page,
          async () => {
            await expectFocusedDetails(first, "Orchard Road", "Ошибка");
            await page.keyboard.press("Tab");
            await expectFocusedDetails(second, "Small Engines", "Приостановлен");
            await page.keyboard.press("Shift+Tab");
            await expectFocusedDetails(first, "Orchard Road", "Ошибка");
          },
          scale,
        );
      });
    }

    test(`pinch zoom reveals a focused last row at the document limit on ${path}`, async ({
      page,
    }) => {
      const { first } = await openPosters(page, path);
      await first.focus();
      await page.keyboard.press("ArrowDown");
      await page.keyboard.press("ArrowDown");
      const last = page
        .locator(".poster-grid")
        .getByRole("link", { name: /The Lighthouse Keepers/ });
      await expectFocusedDetails(last, "The Lighthouse Keepers", "Загружается");
      await withPinchZoom(page, () =>
        expectFocusedDetails(last, "The Lighthouse Keepers", "Загружается"),
      );
    });

    test(`focus survives rotation after Escape without reopening labels on ${path}`, async ({
      page,
    }) => {
      const { first, second } = await openPosters(page, path);
      await second.focus();
      await page.keyboard.press("Shift+Tab");
      await expectFocusedDetails(first, "Orchard Road", "Ошибка");
      await page.keyboard.press("Escape");
      await page.setViewportSize({ width: 800, height: 390 });
      await expectFocusedDetails(first, "Orchard Road", "Ошибка", true);
    });

    test(`rotation keeps the details of a tall poster that moves up a row on ${path}`, async ({
      page,
    }) => {
      const { first, second } = await openPosters(page, path);
      await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
      await page.evaluate(() => document.fonts.ready);
      await first.focus();
      await page.keyboard.press("ArrowDown");
      await expectFocusedDetails(second, "Small Engines", "Приостановлен");
      await page.setViewportSize({ width: 800, height: 390 });
      await expectFocusedDetails(second, "Small Engines", "Приостановлен");
    });

    test(`pinch zoom keeps poster details visible moving both directions on ${path}`, async ({
      page,
    }) => {
      const { first, second, third } = await openPosters(page, path);
      await first.focus();
      await expectFocusedDetails(first, "Orchard Road", "Ошибка");
      await withPinchZoom(page, async () => {
        await page.keyboard.press("ArrowRight");
        await expectFocusedDetails(second, "Small Engines", "Приостановлен");
        await page.keyboard.press("ArrowRight");
        await expectFocusedDetails(third, "Долгая зима", "В ожидании");
        await page.keyboard.press("ArrowLeft");
        await expectFocusedDetails(second, "Small Engines", "Приостановлен");
        await page.keyboard.press("ArrowLeft");
        await expectFocusedDetails(first, "Orchard Road", "Ошибка");
      });
    });

    test(`pinch zoom keeps focus visible when reversing at both row ends on ${path}`, async ({
      page,
    }) => {
      await page.setViewportSize({ width: 320, height: 800 });
      const { first, second } = await openPosters(page, path);
      await second.focus();
      await expectFocusedDetails(second, "Small Engines", "Приостановлен");
      // Reversing direction during a native pan can leave the next card
      // clipped even if it was visible when it received focus.
      async function pressAtRowEdge(key: "ArrowLeft" | "ArrowRight") {
        const before = await page.evaluate(() => window.visualViewport?.offsetLeft);
        await page.keyboard.press(key);
        const after = await page.evaluate(async () => {
          for (let i = 0; i < 4; i++) await new Promise(requestAnimationFrame);
          return window.visualViewport?.offsetLeft;
        });
        expect(after).toBe(before);
      }
      await withPinchZoom(page, async () => {
        await expectFocusedDetails(second, "Small Engines", "Приостановлен");
        await pressAtRowEdge("ArrowRight");
        await page.keyboard.press("ArrowLeft");
        await expectFocusedDetails(first, "Orchard Road", "Ошибка");
        await pressAtRowEdge("ArrowLeft");
        await page.keyboard.press("ArrowRight");
        await expectFocusedDetails(second, "Small Engines", "Приостановлен");
        // Also reverse immediately, then check after any native pan.
        await page.keyboard.press("ArrowRight");
        await page.keyboard.press("ArrowLeft");
        await page.evaluate(async () => {
          for (let i = 0; i < 12; i++) await new Promise(requestAnimationFrame);
        });
        await expectFocusedDetails(first, "Orchard Road", "Ошибка");
      });
    });
  }

  async function withCroppedStatus(
    page: Page,
    height: number,
    fontSize: string,
    title: string,
    state: string,
    check: (glyph: Locator, label: Locator, x: number, y: number) => Promise<void>,
  ) {
    await page.setViewportSize({ width: 320, height });
    await openPosters(page, "/demo/library");
    await page.locator("html").evaluate((html, size) => (html.style.fontSize = size), fontSize);
    const card = page.getByRole("link", { name: new RegExp(title) });
    const glyph = card.getByRole("img", { name: state }).locator("svg");
    await withPinchZoom(page, async () => {
      await glyph.evaluate((node) => node.scrollIntoView({ inline: "center", block: "start" }));
      await expectInView(glyph);
      const box = await glyph.boundingBox();
      if (!box) throw new Error("Missing status icon");
      await check(
        glyph,
        card.locator("[data-poster-tooltip]"),
        box.x + box.width / 2,
        box.y + box.height / 2,
      );
    });
  }

  for (const [fontSize, height, title, state] of [
    ["100%", 568, "Долгая зима", "В ожидании"],
    ["200%", 568, "Small Engines", "Приостановлен"],
    ["200%", 740, "Salt & Copper", "Загружается"],
    ["200%", 568, "Salt & Copper", "Загружается"],
  ] as const) {
    test(`${title} stays tappable between narrow margins at 320×${height} and ${fontSize}`, async ({
      page,
    }) => {
      await withCroppedStatus(page, height, fontSize, title, state, async (glyph, label, x, y) => {
        await page.touchscreen.tap(x, y);
        await expect(label).toHaveText(state);
        await expectHittable(glyph);
        if (title === "Salt & Copper") {
          const next = page.getByRole("link", { name: /Glass Harbor/ });
          const disk = next.getByRole("img", { name: "На диске" });
          await expectInView(disk);
          await expectHittable(disk);
        }
        // When the two targets leave only 20px above the bar, both
        // must still work even though the full label cannot fit.
        if (title !== "Salt & Copper" || height > 568) await expectInView(label);
        else await expect(label).toBeInViewport();
        await page.touchscreen.tap(x, y);
        await expect(label).toHaveCount(0);
        await expect(page).toHaveURL("/demo/library");
      });
    });
  }

  for (const action of ["hover", "pin"] as const) {
    test(`crossing a disk badge keeps the original status label clickable after ${action}`, async ({
      page,
    }) => {
      await withCroppedStatus(
        page,
        740,
        "150%",
        "Salt & Copper",
        "Загружается",
        async (_, label, x, y) => {
          if (action === "pin") await page.mouse.click(x, y);
          else await page.mouse.move(x, y);
          await expectInView(label);
          const box = await label.boundingBox();
          if (!box) throw new Error("Missing status label");
          const targetX = box.x + box.width / 2;
          const targetY = box.y + box.height / 2;
          await page.mouse.move(targetX, targetY, { steps: 12 });
          await expectHittable(label);
          await page.mouse.click(targetX, targetY);
          await expect(page).toHaveURL(saltAndCopper);
        },
      );
    });
  }

  for (const cropped of [false, true]) {
    test(`tapping a badge at the zoomed left edge shows the entire ${cropped ? "side" : "artwork"} label`, async ({
      page,
    }) => {
      const { first, second } = await openPosters(page, "/demo/library");
      await second.focus();
      await withPinchZoom(page, async () => {
        await expectFocusedDetails(second, "Small Engines", "Приостановлен");
        const glyph = first.getByRole("img", { name: "Ошибка" }).locator("svg");
        if (cropped)
          await glyph.evaluate((node) =>
            window.scrollBy(
              0,
              node.getBoundingClientRect().top - (window.visualViewport?.offsetTop ?? 0) - 24,
            ),
          );
        await expectInView(glyph);
        const box = await glyph.boundingBox();
        if (!box) throw new Error("Missing status icon");
        await page.touchscreen.tap(box.x + box.width / 2, box.y + box.height / 2);
        const label = first.locator("[data-poster-tooltip]");
        await expect(label).toHaveText("Ошибка");
        await expectInView(label);
        await page.touchscreen.tap(box.x + box.width / 2, box.y + box.height / 2);
        await expect(label).toHaveCount(0);
        await expect(page).toHaveURL("/demo/library");
      });
    });
  }

  test("pinch zoom after focusing the middle card reveals it without refocusing", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 393, height: 852 });
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Small Engines/ });
    await card.focus();
    await expectFocusedDetails(card, "Small Engines", "Paused");
    await withPinchZoom(page, async () => {
      await expectFocusedDetails(card, "Small Engines", "Paused");
    });
  });

  test("keyboard focus keeps poster details inside the visual viewport", async ({ page }) => {
    await page.setViewportSize({ width: 780, height: 390 });
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    await expect(card).toBeVisible();
    await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
    await page.evaluate(() => document.fonts.ready);
    for (let i = 0; i < 8; i++) {
      await page.keyboard.press("ArrowDown");
      if (await card.evaluate((link) => link.matches(":focus"))) break;
    }
    await expectFocusedDetails(card, "Orchard Road", "Ошибка");
  });

  test("enlarging text after focus keeps both labels clear of landscape navigation", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 568, height: 320 });
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    await card.focus();
    await expectFocusedDetails(card, "Orchard Road", "Failed");
    await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
    await expectFocusedDetails(card, "Orchard Road", "Failed");
  });

  test("Down enters the first poster row from the filters before fixed navigation", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 568, height: 320 });
    await page.goto("/demo/library");
    const first = page.getByRole("link", { name: /Orchard Road/ });
    await first.waitFor();
    await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
    await page.evaluate(() => document.fonts.ready);
    const genre = page.getByRole("combobox", { name: "Genre" });
    await genre.focus();
    await page.keyboard.press("ArrowDown");
    await expectFocusedDetails(first, "Orchard Road", "Failed");
    await page.keyboard.press("ArrowDown");
    await expect(page.getByRole("link", { name: /Долгая зима/ })).toBeFocused();
  });

  for (const [width, height, bottom] of [
    [360, 640, 0],
    [320, 568, 48],
    [390, 800, 0],
  ] as const) {
    test(`rotation at 200% from ${width} × ${height} retains both labels and the title`, async ({
      page,
    }) => {
      await page.setViewportSize({ width, height });
      await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
      const session = await page.context().newCDPSession(page);
      try {
        await session.send("Emulation.setSafeAreaInsetsOverride", { insets: { bottom } });
        await page.goto("/demo/library");
        const card = page.getByRole("link", { name: /Orchard Road/ });
        await card.waitFor();
        await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
        await page.evaluate(() => document.fonts.ready);
        expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(width);
        await page.locator("#library-genre").focus();
        await page.keyboard.press("ArrowDown");
        await expectFocusedDetails(card, "Orchard Road", "Ошибка");
        await page.setViewportSize({ width: height, height: width });
        await expect(card.locator("[data-poster-tooltip]")).toHaveText(["На диске", "Ошибка"]);
        await expectFocusedDetails(card, "Orchard Road", "Ошибка");
        await page.keyboard.press("ArrowDown");
        const next = page.getByRole("link", { name: /Долгая зима/ });
        await expectFocusedDetails(next, "Долгая зима", "В ожидании");
      } finally {
        await session.detach();
      }
    });
  }

  test("a growing bottom safe area keeps the focused status visible without a resize", async ({
    page,
  }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /The Lighthouse Keepers/ });
    await card.waitFor();
    await page.evaluate(() => document.fonts.ready);
    await card.focus();
    await expectFocusedDetails(card, "The Lighthouse Keepers", "Downloading");
    const session = await page.context().newCDPSession(page);
    try {
      await session.send("Emulation.setSafeAreaInsetsOverride", { insets: { bottom: 48 } });
      await expect(page.locator("[data-bottom-nav]")).toHaveCSS("padding-bottom", "48px");
      await expectFocusedDetails(card, "The Lighthouse Keepers", "Downloading");
    } finally {
      await session.detach();
    }
  });

  for (const bottom of [34, 48]) {
    test(`landscape labels fit above a ${bottom}px safe area at 200% text size`, async ({
      page,
    }) => {
      await page.setViewportSize({ width: 568, height: 320 });
      await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
      const session = await page.context().newCDPSession(page);
      try {
        await session.send("Emulation.setSafeAreaInsetsOverride", { insets: { bottom } });
        await page.goto("/demo/library");
        const card = page.getByRole("link", { name: /Orchard Road/ });
        await card.waitFor();
        await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
        await page.evaluate(() => document.fonts.ready);
        await expect(page.locator("[data-bottom-nav]")).toHaveCSS("padding-bottom", `${bottom}px`);
        await page.getByRole("link", { name: /Small Engines/ }).focus();
        await page.keyboard.press("ArrowLeft");
        await expectFocusedDetails(card, "Orchard Road", "Ошибка");
        const labels = card.locator("[data-poster-tooltip]");
        await expect(labels).toHaveText(["На диске", "Ошибка"]);
        const disk = await labels.first().boundingBox();
        const status = await labels.last().boundingBox();
        const title = await card.getByText("Orchard Road", { exact: true }).boundingBox();
        if (!disk || !status || !title) throw new Error("Missing keyboard labels or title");
        expect(disk.y + disk.height).toBeLessThan(status.y);
        expect(status.y + status.height).toBeLessThan(title.y);
      } finally {
        await session.detach();
      }
    });
  }

  for (const path of ["/demo/library", "/demo"]) {
    test(`separate keyboard labels and D-pad navigation fit in landscape at 200% on ${path}`, async ({
      page,
    }) => {
      await page.setViewportSize({ width: 568, height: 320 });
      await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
      await page.goto(path);
      const grid = page.locator(".poster-grid");
      const card = grid.getByRole("link", { name: /Orchard Road/ });
      await card.waitFor();
      await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
      await page.evaluate(() => document.fonts.ready);
      await grid.getByRole("link", { name: /Small Engines/ }).focus();
      await page.keyboard.press("ArrowLeft");
      const label = card.locator("[data-poster-tooltip]");
      await expect(label).toHaveText(["On disk", "Failed"]);
      await expectFocusedDetails(card, "Orchard Road", "Failed");
      const disk = await label.first().boundingBox();
      const status = await label.last().boundingBox();
      if (!disk || !status) throw new Error("Missing keyboard labels");
      expect(disk.y + disk.height).toBeLessThan(status.y);
      await page.keyboard.press("ArrowDown");
      await expect(grid.getByRole("link", { name: /Долгая зима/ })).toBeFocused();
    });
  }

  test("a wrapped label beside a cropped poster clears the next disk target", async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
    await page.setViewportSize({ width: 360, height: 360 });
    await page.goto("/demo/library");
    const paused = page.getByRole("img", { name: "Приостановлен" });
    await expect(paused).toBeVisible();
    await page.evaluate(() => document.fonts.ready);
    await paused.evaluate((icon) => window.scrollBy(0, icon.getBoundingClientRect().top + 14));
    const glyph = await paused.locator("svg").boundingBox();
    if (!glyph) throw new Error("Missing pause icon");
    await page.touchscreen.tap(glyph.x + glyph.width / 2, glyph.y + glyph.height / 2);
    await expect(
      page.getByRole("link", { name: /Small Engines/ }).locator("[data-poster-tooltip]"),
    ).toBeInViewport({ ratio: 1 });
    const next = page.getByRole("link", { name: /Glass Harbor/ });
    const drive = await next.getByRole("img", { name: "На диске" }).boundingBox();
    if (!drive) throw new Error("Missing disk target");
    const box = await page.locator("[data-poster-tooltip]").boundingBox();
    if (!box) throw new Error("Missing pause label");
    expect(box.x + box.width).toBeLessThanOrEqual(drive.x);
    await page.touchscreen.tap(drive.x + 8, drive.y + 8);
    await expect(page).toHaveURL("/demo/library");
    await expect(next.locator("[data-poster-tooltip]")).toHaveText("На диске");
  });

  test("a pinned status leaves the next poster's disk badge tappable", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Small Engines/ });
    const next = page.getByRole("link", { name: /Glass Harbor/ });
    await card.getByRole("img", { name: "Paused" }).tap();
    await expect(card.locator("[data-poster-tooltip]")).toHaveText("Paused");
    const disk = await next.locator('[data-icon="drive"]').boundingBox();
    if (!disk) throw new Error("Missing disk icon");
    await page.touchscreen.tap(disk.x + disk.width / 2, disk.y + disk.height / 2);
    await expect(page).toHaveURL("/demo/library");
    await expect(next.locator("[data-poster-tooltip]")).toHaveText("On disk");
  });

  for (const trigger of ["tap", "hover", "focus"] as const) {
    test(`the bottom poster label clears phone navigation on ${trigger}`, async ({ page }) => {
      await page.goto("/demo/library");
      await page.evaluate(() => document.fonts.ready);
      const card = page.getByRole("link", { name: /Salt & Copper/ });
      const icon = card.getByRole("img", { name: "Downloading" });
      const bar = page.getByRole("navigation", { name: "Main" });
      const glyph = await icon.locator("svg").boundingBox();
      const nav = await bar.boundingBox();
      if (!glyph || !nav) throw new Error("Missing icon or phone navigation");
      expect(glyph.y + glyph.height).toBeLessThan(nav.y);
      // Locator actions can scroll the poster and hide the overlap.
      const x = glyph.x + glyph.width / 2;
      const y = glyph.y + glyph.height / 2;
      if (trigger === "tap") await page.touchscreen.tap(x, y);
      else if (trigger === "hover") await page.mouse.move(x, y);
      else await card.evaluate((link: HTMLElement) => link.focus({ preventScroll: true }));
      const label = card.locator("[data-poster-tooltip]");
      await expect(label).toHaveText("Downloading");
      await expect(label).toBeInViewport({ ratio: 1 });
      const box = await label.boundingBox();
      if (!box) throw new Error("Missing label");
      expect(box.y + box.height).toBeLessThanOrEqual(nav.y);
      if (trigger === "hover") {
        await label.hover();
        await page.keyboard.press("Escape");
        await expect(label).toHaveCount(0);
      } else {
        const center = { x: box.x + box.width / 2, y: box.y + box.height / 2 };
        if (trigger === "tap") await page.touchscreen.tap(center.x, center.y);
        else await page.mouse.click(center.x, center.y);
        await expect(page).toHaveURL(saltAndCopper);
      }
    });
  }

  test("remote Back dismisses a tapped label only once", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    await card.getByRole("img", { name: "Failed" }).tap();
    const label = page.locator("[data-poster-tooltip]");
    await expect(label).toHaveText("Failed");
    expect(await sendBack(card, { keyCode: 461 })).toBe(false);
    await expect(label).toHaveCount(0);
    expect(await sendBack(card, { keyCode: 461 })).toBe(true);
    await expect(page).toHaveURL("/demo/library");
  });

  test("Escape after a tap keeps the focused poster in view on rotation", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    await card.getByRole("img", { name: "Failed" }).tap();
    await expect(card.locator("[data-poster-tooltip]")).toHaveText("Failed");
    await page.keyboard.press("Escape");
    await expectFocusedDetails(card, "Orchard Road", "Failed", true);
    await page.setViewportSize({ width: 800, height: 390 });
    await expectFocusedDetails(card, "Orchard Road", "Failed", true);
  });

  test("mouse and touch toggle the same poster labels once per press", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    const status = card.getByRole("img", { name: "Failed" });
    const disk = card.getByRole("img", { name: "On disk" });
    const label = page.locator("[data-poster-tooltip]");
    await status.click();
    await expect(label).toHaveText("Failed");
    await status.tap();
    await expect(label).toHaveCount(0);
    await disk.tap();
    await expect(label).toHaveText("On disk");
    await disk.click();
    await expect(label).toHaveCount(0);
    await status.tap();
    await expect(label).toHaveText("Failed");
    await disk.click();
    await expect(label).toHaveText("On disk");
    await status.tap();
    await expect(label).toHaveText("Failed");
    await expect(page).toHaveURL("/demo/library");
  });

  for (const trigger of ["tap", "hover"] as const) {
    test(`tapping a poster label opened by ${trigger} opens the title`, async ({ page }) => {
      await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
      await page.setViewportSize({ width: 360, height: 800 });
      await page.goto("/demo/library");
      const card = page.getByRole("link", { name: /Small Engines/ });
      const icon = card.getByRole("img", { name: "Приостановлен" });
      await icon[trigger]();
      const box = await card.locator("[data-poster-tooltip]").boundingBox();
      if (!box) throw new Error("Missing poster label");
      await page.touchscreen.tap(box.x + box.width / 2, box.y + box.height / 2);
      await expect(page).toHaveURL(smallEngines);
    });
  }

  test("a swipe starting on a poster badge scrolls without opening the title", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 360 });
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    const badge = card.getByRole("img", { name: "Failed" });
    await badge.evaluate((node) => window.scrollBy(0, node.getBoundingClientRect().top - 195));
    await badge.tap();
    await expect(card.locator("[data-poster-tooltip]")).toBeVisible();
    const box = await badge.boundingBox();
    if (!box) throw new Error("The badge must be visible before the swipe");
    const { x, y } = box;
    const session = await page.context().newCDPSession(page);
    try {
      // Two short swipes avoid relying on the browser's fling velocity.
      for (const start of [y + 16, 250]) {
        for (const offset of [0, 50, 100, 150, 200]) {
          await session.send("Input.dispatchTouchEvent", {
            type: offset === 0 ? "touchStart" : "touchMove",
            touchPoints: [{ x: x + 16, y: start - offset }],
          });
        }
        await session.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
        await expect
          .poll(() => badge.evaluate((node) => node.getBoundingClientRect().y))
          .toBeLessThan(y - 60);
        if (await card.evaluate((node) => node.getBoundingClientRect().bottom <= 0)) break;
      }
      await expect(card).not.toBeInViewport();
      await expect(page.locator("[data-poster-tooltip]")).toHaveCount(0);
      await expect(page).toHaveURL("/demo/library");
      const next = page.getByRole("link", { name: /Glass Harbor/ });
      await next.getByRole("img", { name: "On disk" }).tap();
      await expect(next.locator("[data-poster-tooltip]")).toHaveText("On disk");
      await expect(page).toHaveURL("/demo/library");
    } finally {
      await session.detach();
    }
  });

  test("moving keyboard focus clears a tapped poster label", async ({ page }) => {
    await page.goto("/demo/library");
    const first = page.getByRole("link", { name: /Orchard Road/ });
    const next = page.getByRole("link", { name: /Small Engines/ });
    await first.getByRole("img", { name: "Failed" }).tap();
    await expect(first.locator("[data-poster-tooltip]")).toBeVisible();
    await page.keyboard.press("Tab");
    await expect(next).toBeFocused();
    await expect(page.locator("[data-poster-tooltip]")).toHaveText("Paused");
  });

  for (const path of ["/demo/library", "/demo"]) {
    test(`tapping the media type opens the title on narrow screens at ${path}`, async ({
      page,
    }) => {
      await page.addInitScript(() => {
        localStorage.setItem("torrplay.locale", "ru");
        localStorage.setItem("torrplay.demo.intro-seen", "1");
      });
      await page.setViewportSize({ width: 360, height: 800 });
      await page.goto(path);
      const card = page.locator(".poster-grid").getByRole("link", { name: /Small Engines/ });
      await card.scrollIntoViewIfNeeded();
      await page.evaluate(() => document.fonts.ready);
      const type = card.getByText("Другое", { exact: true });
      const point = await type.evaluate((node) => {
        const text = document.createRange();
        text.selectNodeContents(node);
        const box = text.getBoundingClientRect();
        return { x: box.x + box.width * 0.8, y: box.y + box.height / 2 };
      });
      await page.touchscreen.tap(point.x, point.y);
      await expect(page).toHaveURL(smallEngines);
    });
  }

  test("keeps both poster targets separate even on the narrowest tiles", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    const failed = card.getByRole("img", { name: "Failed" });
    const disk = card.getByRole("img", { name: "On disk" });
    for (const width of [344, 360, 390]) {
      await page.setViewportSize({ width, height: 800 });
      const statusBox = await failed.boundingBox();
      const diskBox = await disk.boundingBox();
      expect(diskBox).toMatchObject({ width: 48, height: 48 });
      if (!statusBox || !diskBox) throw new Error("Both badge targets must be visible");
      const type = await card.getByText("Movie", { exact: true }).boundingBox();
      if (!type) throw new Error("Missing media type");
      expect(statusBox.height).toBe(48);
      expect(statusBox.width).toBeGreaterThanOrEqual(24);
      expect(statusBox.x).toBeGreaterThanOrEqual(type.x + type.width);
      expect(diskBox.y + diskBox.height).toBeLessThanOrEqual(statusBox.y);
      await failed.tap({ position: { x: statusBox.width - 4, y: 42 } });
      await expect(card.locator("[data-poster-tooltip]")).toHaveText("Failed");
      await disk.tap({ position: { x: 4, y: 42 } });
      await expect(card.locator("[data-poster-tooltip]")).toHaveText("On disk");
      await disk.tap();
    }
  });

  test("taps toggle the tooltip while the rest of the poster opens the title", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    const failed = card.getByRole("img", { name: "Failed" });
    const disk = card.getByRole("img", { name: "On disk" });
    const tooltip = page.locator("[data-poster-tooltip]");
    await failed.tap();
    await expect(tooltip).toHaveText("Failed");
    await failed.tap();
    await expect(tooltip).toHaveCount(0);
    await disk.tap();
    await expect(tooltip).toHaveText("On disk");
    await failed.tap();
    await expect(tooltip).toHaveText("Failed");
    await page.getByRole("heading", { name: "Library", exact: true }).tap();
    await expect(tooltip).toHaveCount(0);
    await expect(page).toHaveURL("/demo/library");
    await failed.tap();
    await expect(tooltip).toHaveText("Failed");
    await card.locator("[data-poster-tile]").tap();
    await expect(page).toHaveURL(orchardRoad);
  });
});

test("keeps Russian library filters and poster badges readable on phones", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("torrplay.locale", "ru"));
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto("/demo/library");
  await page.evaluate(() => document.fonts.ready);

  const filters = page.getByRole("group", { name: "Тип" });
  const options = filters.getByRole("button");
  await expect(options).toHaveCount(4);
  for (const filter of await options.all()) {
    await expect(filter).toBeInViewport({ ratio: 1 });
  }
  await filters.getByRole("button", { name: "Другое" }).click();
  await expect(filters.getByRole("button", { name: "Другое" })).toHaveAttribute(
    "aria-pressed",
    "true",
  );

  const badge = page.getByText("Приостановлен", { exact: true });
  const card = page.getByRole("link", { name: /Small Engines/ });
  const icon = card.getByRole("img", { name: "Приостановлен" });
  const lines = (label: Locator) =>
    label.evaluate((element) => {
      const text = document.createRange();
      text.selectNodeContents(element);
      return text.getClientRects().length;
    });
  for (const width of [360, 390, 1280]) {
    await page.setViewportSize({ width, height: 800 });
    await expect(icon.locator("svg")).toBeVisible();
    const target = await icon.boundingBox();
    const poster = await card.boundingBox();
    if (!target || !poster) throw new Error("Missing status target or poster");
    expect(target.x + target.width).toBeLessThanOrEqual(poster.x + poster.width);
    await expect(badge).toBeHidden();
    await icon.hover();
    const tooltip = card.locator("[data-poster-tooltip] span");
    await expect(tooltip).toHaveText("Приостановлен");
    expect(await lines(tooltip)).toBe(1);
    await page.mouse.move(0, 0);
    await expect(tooltip).toHaveCount(0);
  }
});

test("shows the title and metadata below a torrent tile without a poster", async ({ page }) => {
  for (const [width, height] of [
    [360, 800],
    [1280, 800],
  ] as const) {
    await page.setViewportSize({ width, height });
    for (const path of ["/demo/library", "/demo"]) {
      await page.goto(path);
      const grid = path === "/demo" ? page.getByRole("region", { name: "Recently added" }) : page;
      const fallback = grid.getByRole("link", { name: /Orchard Road/ });
      const tile = fallback.locator("[data-poster-tile]");
      await expect(tile.locator('[data-icon="film"]')).toBeVisible();
      const tileBox = await tile.boundingBox();
      const title = await fallback.getByText("Orchard Road", { exact: true }).boundingBox();
      const metadata = await fallback
        .getByText("2018", { exact: true })
        .locator("..")
        .boundingBox();
      if (!tileBox || !title || !metadata)
        throw new Error("The fallback tile, title, and metadata must be visible");
      expect(title.y).toBeGreaterThanOrEqual(tileBox.y + tileBox.height);
      expect(metadata.y).toBeGreaterThanOrEqual(title.y + title.height);

      const illustrated = grid.getByRole("link", { name: /Paper Moons/ });
      await expect(illustrated.locator("[data-poster-tile] [data-icon]")).toHaveCount(0);
      const poster = illustrated.locator('img[src^="/demo-media/posters/paper-moons.webp"]');
      await expect
        .poll(() => poster.evaluate((image: HTMLImageElement) => image.naturalWidth))
        .toBeGreaterThan(0);
      const posterBox = await poster.boundingBox();
      const caption = await illustrated.getByText("2023", { exact: true }).boundingBox();
      if (!posterBox || !caption) throw new Error("The poster and metadata must be visible");
      expect(caption.y).toBeGreaterThanOrEqual(posterBox.y + posterBox.height);
    }
  }
});

for (const locale of ["en", "ru"]) {
  test(`ellipsizes a long library title below a tile without a poster in ${locale}`, async ({
    page,
  }) => {
    const ru = locale === "ru";
    await page.addInitScript(
      (language) => localStorage.setItem("torrplay.locale", language),
      locale,
    );
    await page.setViewportSize({ width: 360, height: 800 });
    await page.goto(`${orchardRoad}/edit`);
    const title = "The Last Night Train to the Village Beyond the Mountains";
    await page.getByLabel(ru ? /^Название/ : /^Title/).fill(title);
    await page.getByRole("button", { name: ru ? "Сохранить" : "Save" }).click();
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(title);
    await page.getByRole("link", { name: ru ? "Назад" : "Back", exact: true }).click();
    await page
      .getByRole("link", { name: ru ? "Библиотека" : "Library", exact: true })
      .first()
      .click();

    const card = page.getByRole("link", { name: /The Last Night Train/ });
    const name = ru
      ? `${title} 2018 · Фильм Ошибка На диске`
      : `${title} 2018 · Movie Failed On disk`;
    await expect(card).toHaveAccessibleName(name);
    await page.getByRole("link", { name: /Small Engines/ }).focus();
    await page.keyboard.press("Shift+Tab");
    await expect(card).toBeFocused();
    await expect(card.locator("[data-poster-tooltip]")).toHaveCount(2);
    await expect(card).toHaveAccessibleName(name);
    const caption = card.getByText(title, { exact: true });
    await expect(caption).toBeVisible();
    const lines = await caption.evaluate(async (element) => {
      await document.fonts.ready;
      return element.clientHeight / Number.parseFloat(getComputedStyle(element).lineHeight);
    });
    expect(lines).toBeCloseTo(1);
    await expect(caption).toHaveCSS("text-overflow", "ellipsis");
    expect(await caption.evaluate((element) => element.scrollWidth > element.clientWidth)).toBe(
      true,
    );
  });
}
