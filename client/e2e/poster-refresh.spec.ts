// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, type Page } from "@playwright/test";

import { makeTorrent, torrentId } from "../src/lib/demo/fixtures";
import { test } from "./test";

const idleAndPollMs = 1_805_000;
test.use({ viewport: { width: 390, height: 800 } });
test.beforeEach(async ({ page }) => {
  await page.clock.install();
});

async function openLibrary(page: Page, readItems: () => ReturnType<typeof makeTorrent>[]) {
  await page.route("**/api/v1/torrents?*", (route) => {
    const items = readItems();
    const version = items[0]?.id;
    return route.fulfill({
      headers: { etag: `"${version}"` },
      json: {
        items,
        total_count: items.length,
        facets: {
          total_count: items.length,
          uncategorized_count: items.length,
          categories: [],
          genres: [],
          listing_version: version,
        },
        links: { self: "/api/v1/torrents" },
      },
    });
  });
  await page.goto("/library");
}

async function pressAcrossUpdate(
  page: Page,
  input: "tap" | "click",
  box: { x: number; y: number; width: number; height: number },
  update: () => Promise<void>,
) {
  const x = box.x + box.width / 2;
  const y = box.y + box.height / 2;
  if (input === "click") {
    await page.mouse.move(x, y);
    await page.mouse.down();
    try {
      await update();
    } finally {
      await page.mouse.up();
    }
    return;
  }
  const session = await page.context().newCDPSession(page);
  try {
    await session.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y }] });
    await update();
    await session.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  } finally {
    await session.detach();
  }
}

for (const { name, path, mobile, before, after } of [
  {
    name: "rotating the Library",
    path: "/demo/library",
    mobile: true,
    before: { width: 390, height: 800 },
    after: { width: 800, height: 390 },
  },
  {
    name: "rotating Home",
    path: "/demo",
    mobile: true,
    before: { width: 390, height: 800 },
    after: { width: 800, height: 390 },
  },
  {
    name: "shortening a desktop window on Home",
    path: "/demo",
    mobile: false,
    before: { width: 1280, height: 600 },
    after: { width: 1280, height: 390 },
  },
]) {
  test.describe(name, () => {
    test.use({ hasTouch: mobile, isMobile: mobile, viewport: before });
    for (const idle of [false, true]) {
      test(`preserves manual scrolling ${idle ? "after" : "without"} an idle transition`, async ({
        page,
      }) => {
        await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
        await page.goto(path);
        const card = page.locator(".poster-grid").getByRole("link", { name: /Salt & Copper/ });
        await card.waitFor();
        // Keep the entire card below the fold in both Library layouts.
        if (path === "/demo/library")
          await page.locator("html").evaluate((html) => (html.style.fontSize = "200%"));
        await page.evaluate(() => document.fonts.ready);
        await card.focus();
        const label = card.locator("[data-poster-tooltip]");
        await expect(label).toHaveText("Downloading");
        await expect(label).toBeInViewport();
        await page.evaluate(() => window.scrollTo(0, 0));
        await expect(card).not.toBeInViewport();
        if (idle) await page.clock.fastForward(idleAndPollMs);
        const state = idle ? "Idle" : "Downloading";
        await expect(label).toHaveText(state);
        for (const size of [after, before]) {
          await page.setViewportSize(size);
          await page.evaluate(
            () =>
              new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
          );
          await expect(card).toBeFocused();
          await expect(card).not.toBeInViewport();
          await expect(label).toHaveText(state);
          await expect(label).not.toBeInViewport();
          // Mobile Chrome can shift scrollY on rotation to keep the same
          // content in view as the Library filters reflow.
          if (path === "/demo/library") await expect(page.getByRole("searchbox")).toBeInViewport();
          else expect(await page.evaluate(() => window.scrollY)).toBe(0);
        }
      });
    }
  });
}

async function clearGlassHarborSearch(page: Page, query: string) {
  await page.goto(`/demo/library?q=${query}`);
  const card = page.getByRole("link", { name: /Glass Harbor/ });
  await card.waitFor();
  await page.evaluate(() => document.fonts.ready);
  // Leave time to interact with the old results before the debounce expires.
  await page.clock.pauseAt(new Date(await page.evaluate(() => Date.now() + 60_000)));
  await page.getByRole("searchbox").fill("");
  return card;
}

// A single result stays mounted while siblings are inserted around it.
// With several results, the focused link itself moves in the DOM.
for (const [query, change] of [
  ["glass", "sibling insertion"],
  ["g", "a keyed move"],
] as const) {
  test(`restoring the full library keeps the focused card above navigation after ${change}`, async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 533 });
    const card = await clearGlassHarborSearch(page, query);
    for (let i = 0; i < 3; i++) await page.keyboard.press("ArrowDown");
    const labels = card.locator("[data-poster-tooltip]");
    await expect(card).toBeFocused();
    await expect(labels).toHaveText(["On disk", "Downloading"]);
    await page.clock.fastForward(300);
    await expect(page.locator(".poster-grid a").nth(4)).toBeFocused();
    await expect(card).toBeFocused();
    await expect(labels).toHaveText(["On disk", "Downloading"]);
    const bar = await page.locator("[data-bottom-nav]").boundingBox();
    if (!bar) throw new Error("Missing bottom navigation");
    for (const item of [card, labels.first(), labels.last()]) {
      const box = await item.boundingBox();
      if (!box) throw new Error("Missing focused poster or label");
      expect(box.y).toBeGreaterThanOrEqual(0);
      expect(box.y + box.height).toBeLessThanOrEqual(bar.y);
    }
  });
}

for (const hover of [false, true]) {
  test(`a keyed move keeps the caption visible after Escape${hover ? " and hover" : ""}`, async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 533 });
    const card = await clearGlassHarborSearch(page, "g");
    for (let i = 0; i < 3; i++) await page.keyboard.press("ArrowDown");
    const labels = card.locator("[data-poster-tooltip]");
    await expect(labels).toHaveCount(2);
    await page.keyboard.press("Escape");
    await expect(labels).toHaveCount(0);
    if (hover) {
      await card.getByRole("img", { name: "On disk" }).hover();
      await expect(labels).toHaveText("On disk");
    }
    await page.clock.fastForward(300);
    await expect(page.locator(".poster-grid a").nth(4)).toBeFocused();
    await expect(card).toBeFocused();
    await expect(labels).toHaveCount(0);
    const box = await card.getByText("Glass Harbor", { exact: true }).boundingBox();
    const bar = await page.locator("[data-bottom-nav]").boundingBox();
    if (!box || !bar) throw new Error("Missing caption or navigation");
    expect(box.y + box.height).toBeLessThanOrEqual(bar.y);
  });
}

test("a keyed move preserves manual scrolling and the offscreen focus", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 360 });
  const card = await clearGlassHarborSearch(page, "g");
  await page.locator("html").evaluate((node) => (node.style.fontSize = "150%"));
  await card.focus();
  const labels = card.locator("[data-poster-tooltip]");
  await expect(labels).toHaveCount(2);
  await page.evaluate(() => window.scrollTo(0, 0));
  await expect(card).not.toBeInViewport();
  await page.clock.runFor(100);
  await page.clock.fastForward(300);
  await expect(page.locator(".poster-grid a").nth(4)).toBeFocused();
  await expect(card).toBeFocused();
  await expect(labels).toHaveCount(2);
  await expect(card).not.toBeInViewport();
  expect(await page.evaluate(() => window.scrollY)).toBe(0);
});

test("reordering a card scrolled out of view does not bring it back", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 533 });
  let items = Array.from({ length: 16 }, (_, i) => makeTorrent(i + 1, { title: `Item ${i + 1}` }));
  await openLibrary(page, () => items);
  const grid = page.locator(".poster-grid");
  const card = grid.getByRole("link", { name: /Item 15/ });
  await card.focus();
  await expect(card.locator("[data-poster-tooltip]")).toBeInViewport();
  await page.evaluate(() => window.scrollTo(0, 0));
  await expect(card).not.toBeInViewport();
  items = items.slice(3);
  await page.clock.fastForward(5000);
  await expect(grid.getByRole("link").first()).toHaveText(/Item 4/);
  await expect(card).toBeFocused();
  await expect(card).not.toBeInViewport();
  expect(await page.evaluate(() => window.scrollY)).toBe(0);
});

test("Back ignores a label fully covered by the connection warning", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 360 });
  await page.route("**/readyz", (route) => route.fulfill({ status: 502 }));
  const items = Array.from({ length: 7 }, (_, i) =>
    makeTorrent(i + 1, { title: `Item ${i + 1}`, observed_state: "paused" }),
  );
  await openLibrary(page, () => items);
  const warning = page.getByText("TorrPlay could not be reached. Trying again…");
  await expect(warning).toBeVisible();
  await page.evaluate(() => document.fonts.ready);
  const banner = await warning.boundingBox();
  if (!banner) throw new Error("Missing connection warning");
  const card = page.getByRole("link", { name: /Item 5/ });
  await card.focus();
  const label = card.locator("[data-poster-tooltip]");
  await expect(label).toHaveText("Paused");
  const align = (top: number) =>
    label.evaluate((node, y) => window.scrollBy(0, node.getBoundingClientRect().top - y), top);
  const back = () =>
    card.evaluate((link) =>
      link.dispatchEvent(
        new KeyboardEvent("keydown", { key: "BrowserBack", bubbles: true, cancelable: true }),
      ),
    );
  await align(banner.y + 8);
  const box = await label.boundingBox();
  if (!box) throw new Error("Missing poster label");
  expect(box.x).toBeGreaterThan(banner.x);
  expect(box.x + box.width).toBeLessThan(banner.x + banner.width);
  expect(box.y).toBeGreaterThan(banner.y);
  expect(box.y + box.height).toBeLessThan(banner.y + banner.height);
  expect(await back()).toBe(true);
  await align(banner.y - box.height / 2);
  expect(await back()).toBe(false);
  await expect(label).toHaveCount(0);
});

for (const target of ["icon", "label"] as const) {
  test(`reordering a hovered ${target} clears the old hover and leaves Back available`, async ({
    page,
  }) => {
    const first = makeTorrent(2, { title: "Orchard Road", observed_state: "paused" });
    const other = makeTorrent(1, { title: "Glass Harbor", observed_state: "idle" });
    let items = [first, other];
    await openLibrary(page, () => items);
    const grid = page.locator(".poster-grid");
    const card = grid.getByRole("link", { name: /Orchard Road/ });
    const icon = card.getByRole("img", { name: "Paused" });
    await icon.hover();
    const label = card.locator("[data-poster-tooltip]");
    await expect(label).toHaveText("Paused");
    if (target === "label") await label.hover();
    items = [other, first];
    await page.clock.fastForward(5000);
    await expect(grid.getByRole("link").first()).toHaveText(/Glass Harbor/);
    await page.mouse.move(0, 0);
    await page.clock.fastForward(500);
    await expect(grid.locator("[data-poster-tooltip]")).toHaveCount(0);
    expect(
      await page.evaluate(() =>
        window.dispatchEvent(
          new KeyboardEvent("keydown", { key: "BrowserBack", cancelable: true }),
        ),
      ),
    ).toBe(true);
  });
}

test.describe("poster labels during refresh", () => {
  test.use({ hasTouch: true, isMobile: true });
  test("restoring the full library releases a pin when the card moves", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 588 });
    const card = await clearGlassHarborSearch(page, "g");
    const icon = card.getByRole("img", { name: "On disk" });
    const label = card.locator("[data-poster-tooltip]");
    await icon.tap();
    await expect(label).toHaveText("On disk");
    await page.clock.fastForward(300);
    await expect(page.locator(".poster-grid a").nth(4)).toHaveText(/Glass Harbor/);
    await expect(label).toHaveCount(0);
    await icon.tap();
    await expect(label).toHaveText("On disk");
    const box = await label.boundingBox();
    const bar = await page.locator("[data-bottom-nav]").boundingBox();
    if (!box || !bar) throw new Error("Missing disk label or navigation");
    expect(box.y + box.height).toBeLessThanOrEqual(bar.y);
    await expect(page).toHaveURL("/demo/library");
  });

  test("a held badge tap cannot start playback across keyboard navigation", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    await card.focus();
    await page.evaluate(async () => {
      await document.fonts.ready;
      window.scrollBy(0, 164);
    });
    const box = await card.getByRole("img", { name: "Failed" }).boundingBox();
    if (!box) throw new Error("Missing badge");
    const play = page.getByRole("link", { name: "Play", exact: true });
    await pressAcrossUpdate(page, "tap", box, async () => {
      await page.keyboard.press("Enter");
      await expect(play).toBeVisible();
      expect(
        await play.evaluate(
          (link, b) =>
            link.contains(document.elementFromPoint(b.x + b.width / 2, b.y + b.height / 2)),
          box,
        ),
      ).toBe(true);
    });
    await page.clock.fastForward(500);
    await expect(page).toHaveURL(`/demo/titles/${torrentId(7)}`);
    await play.tap();
    await expect(page).toHaveURL(/\/demo\/watch\//);
  });

  test("a shrinking library cannot redirect a badge tap to the header", async ({ page }) => {
    let items = Array.from({ length: 7 }, (_, i) =>
      makeTorrent(i + 1, {
        title: `Item ${i + 1}`,
        year: 2020,
        kind: "movie",
        storage_mode: "disk",
      }),
    );
    await openLibrary(page, () => items);
    const card = page.getByRole("link", { name: /Item 1/ });
    const drive = card.getByRole("img", { name: "On disk" }).locator("svg");
    await drive.waitFor();
    await page.evaluate(() => document.fonts.ready);
    await drive.evaluate((node) => window.scrollBy(0, node.getBoundingClientRect().top - 13));
    const box = await drive.boundingBox();
    if (!box) throw new Error("Missing drive icon");
    await pressAcrossUpdate(page, "tap", box, async () => {
      items = items.slice(1);
      await page.clock.fastForward(5000);
      await expect(card).toHaveCount(0);
      expect(
        await page.evaluate(
          ({ x, y, width, height }) =>
            document
              .elementFromPoint(x + width / 2, y + height / 2)
              ?.closest("a")
              ?.getAttribute("href"),
          box,
        ),
      ).toBe("/");
    });
    await expect(page).toHaveURL("/library");
    await page.getByRole("link", { name: "TorrPlay", exact: true }).tap();
    await expect(page).toHaveURL("/");
  });

  test("Home keeps a stationary pin when a temporary torrent expires above it", async ({
    page,
  }) => {
    await page.addInitScript(() => localStorage.setItem("torrplay.demo.intro-seen", "1"));
    await page.goto("/demo");
    const card = page.locator(".poster-grid").getByRole("link", { name: /Glass Harbor/ });
    const temporary = page.getByRole("link", { name: /Northbound Signal/ });
    await expect(temporary).toBeVisible();
    await page.clock.fastForward(605_000);
    const icon = card.getByRole("img", { name: "Downloading" });
    await icon.tap();
    const label = card.locator("[data-poster-tooltip]");
    await expect(label).toHaveText("Downloading");
    const before = await icon.boundingBox();
    await page.clock.fastForward(idleAndPollMs);
    await expect(temporary).toHaveCount(0);
    await page.evaluate(
      () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
    );
    expect(await icon.boundingBox()).toEqual(before);
    await expect(label).toHaveText("Downloading");
    await page.mouse.wheel(0, -120);
    await expect(label).toHaveCount(0);
  });
  test("a status refresh preserves manual scrolling through resize", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 360 });
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Salt & Copper/ });
    await card.focus();
    const label = card.locator("[data-poster-tooltip]");
    await expect(label).toBeInViewport();
    await page.evaluate(() => window.scrollTo(0, 0));
    await expect(label).not.toBeInViewport();
    await page.clock.fastForward(idleAndPollMs);
    await expect(label).toHaveText("Idle");
    await page.setViewportSize({ width: 390, height: 320 });
    await page.evaluate(
      () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
    );
    await expect(card).toBeFocused();
    await expect(label).not.toBeInViewport();
    expect(await page.evaluate(() => window.scrollY)).toBe(0);
  });

  test("overlapping touch and mouse presses keep their own badge targets", async ({ page }) => {
    await page.goto("/demo/library");
    const card = page.getByRole("link", { name: /Orchard Road/ });
    const status = card.getByRole("img", { name: "Failed" });
    const disk = card.getByRole("img", { name: "On disk" });
    const label = card.locator("[data-poster-tooltip]");
    const box = await status.boundingBox();
    if (!box) throw new Error("Missing status badge");
    await pressAcrossUpdate(page, "tap", box, async () => {
      await disk.click();
      await expect(label).toHaveText("On disk");
    });
    await expect(page).toHaveURL("/demo/library");
    await expect(label).toHaveText("Failed");
    await status.tap();
    await expect(label).toHaveCount(0);
  });

  for (const trigger of ["tap", "hover"] as const) {
    test(`a poster label opened by ${trigger} survives another torrent going idle`, async ({
      page,
    }) => {
      await page.goto("/demo/library");
      const card = page.getByRole("link", { name: /The Lighthouse Keepers/ });
      const icon = card.getByRole("img", { name: "Downloading" });
      const other = page.getByRole("link", { name: /Salt & Copper/ });
      await expect(other.getByRole("img", { name: "Downloading" })).toBeVisible();
      await icon[trigger]();
      const label = card.locator("[data-poster-tooltip]");
      await expect(label).toHaveText("Downloading");
      await page.clock.fastForward(idleAndPollMs);
      await expect(other.getByRole("img", { name: "Idle" })).toBeVisible();
      await expect(icon).toBeVisible();
      await expect(label).toHaveText("Downloading");
    });
  }
  for (const trigger of ["tap", "hover", "hover label", "focus"] as const) {
    test(`a torrent goes idle with a label opened by ${trigger}`, async ({ page }) => {
      await page.goto("/demo/library");
      const card = page.getByRole("link", { name: /Salt & Copper/ });
      const icon = card.getByRole("img", { name: "Downloading" });
      const label = card.locator("[data-poster-tooltip]");
      if (trigger === "focus") await card.focus();
      else if (trigger === "hover label") {
        await icon.hover();
        const box = await label.boundingBox();
        if (!box) throw new Error("Missing hover label");
        // Keep the mouse inside both the long and the short label.
        await page.mouse.move(box.x + box.width - 10, box.y + box.height / 2);
        await page.clock.fastForward(500);
        expect(await label.evaluate((node) => node.matches(":hover"))).toBe(true);
      } else await icon[trigger]();
      await expect(label).toHaveText("Downloading");
      await page.clock.fastForward(idleAndPollMs);
      await expect(card).toHaveAccessibleName("Salt & Copper 2022 · Movie Idle");
      await expect(icon).toHaveCount(0);
      if (trigger === "tap") await expect(label).toHaveCount(0);
      else await expect(label).toHaveText("Idle");
      if (trigger === "hover label")
        expect(await label.evaluate((node) => node.matches(":hover"))).toBe(true);
      if (trigger === "focus") await expect(card).toBeFocused();
      await expect(page).toHaveURL("/demo/library");
    });
  }
});

for (const input of ["tap", "click"] as const) {
  test.describe(`poster refresh during a ${input}`, () => {
    test.use({ hasTouch: input === "tap", isMobile: input === "tap" });
    const labelPosition = input === "tap" ? "label beside the badge" : "label";
    for (const target of ["badge", labelPosition] as const) {
      test(`going idle on a poster ${target} cannot redirect it`, async ({ page }) => {
        if (target === "label beside the badge")
          await page.setViewportSize({ width: 390, height: 360 });
        await page.goto("/demo/library");
        const card = page.getByRole("link", { name: /Salt & Copper/ });
        const icon = card.getByRole("img", { name: "Downloading" });
        if (target === "label beside the badge") {
          await icon.evaluate((node) => window.scrollBy(0, node.getBoundingClientRect().top - 36));
        }
        const badge = await icon.boundingBox();
        if (!badge) throw new Error("Missing download badge");
        let box = badge;
        if (target !== "badge") {
          await icon[input]();
          const label = await card.locator("[data-poster-tooltip]").boundingBox();
          if (!label) throw new Error("Missing download label");
          if (target === "label beside the badge")
            expect(label.x + label.width).toBeLessThanOrEqual(badge.x);
          else expect(label.y + label.height).toBeLessThanOrEqual(badge.y);
          box = label;
        }
        await pressAcrossUpdate(page, input, box, async () => {
          await page.clock.fastForward(idleAndPollMs);
          await expect(card.getByRole("img", { name: "Idle" })).toBeVisible();
        });
        await expect(page).toHaveURL("/demo/library");
        await expect(card.locator("[data-poster-tooltip]")).toHaveCount(0);
        await card.locator("[data-poster-tile]")[input]();
        await expect(page).toHaveURL(`/demo/titles/${torrentId(4)}`);
      });
    }

    // Exercise actual browser retargeting here. Unit tests vary the part
    // of a stable link being pressed while the list moves around it.
    for (const [change, part] of [
      ["remove", "badge"],
      ["reorder", input === "tap" ? "label" : "title"],
    ] as const) {
      test(`${change} a poster pressed on its ${part} without activating its replacement`, async ({
        page,
      }) => {
        const first = makeTorrent(2, {
          title: "Orchard Road",
          kind: "movie",
          observed_state: "paused",
        });
        const next = makeTorrent(1, {
          title: "Glass Harbor",
          kind: "movie",
          observed_state: "idle",
        });
        let items = [first, next];
        await openLibrary(page, () => items);
        const grid = page.locator(".poster-grid");
        const card = grid.getByRole("link", { name: /Orchard Road/ });
        const replacement = grid.getByRole("link", { name: /Glass Harbor/ });
        const icon = card.getByRole("img", { name: "Paused" });
        await icon.waitFor();
        await page.evaluate(() => document.fonts.ready);
        const target = {
          badge: icon,
          label: card.locator("[data-poster-tooltip]"),
          title: card.getByText("Orchard Road", { exact: true }),
        }[part];
        if (part === "label") {
          await icon[input]();
          await expect(target).toHaveText("Paused");
        }
        const box = await target.boundingBox();
        if (!box) throw new Error("Missing poster target");
        await pressAcrossUpdate(page, input, box, async () => {
          items = change === "remove" ? [next] : [next, first];
          await page.clock.fastForward(5000);
          await expect(grid.getByRole("link").first()).toHaveText(/Glass Harbor/);
          await expect(grid.getByRole("link")).toHaveCount(items.length);
          expect(
            await replacement.evaluate(
              (link, rect) =>
                link.contains(
                  document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2),
                ),
              box,
            ),
          ).toBe(true);
        });
        await expect(page).toHaveURL("/library");
        if (input === "click") {
          // A mouse can now hover the replacement. Moving away must leave
          // neither a stale hover label nor a pinned replacement label.
          await page.mouse.move(0, 0);
          await page.clock.fastForward(500);
        }
        await expect(grid.locator("[data-poster-tooltip]")).toHaveCount(0);
        expect(
          await grid.evaluate((node) =>
            node.dispatchEvent(
              new KeyboardEvent("keydown", {
                key: "BrowserBack",
                bubbles: true,
                cancelable: true,
              }),
            ),
          ),
        ).toBe(true);
        await replacement.getByRole("img", { name: "Idle" })[input]();
        await expect(replacement.locator("[data-poster-tooltip]")).toHaveText("Idle");
        await expect(page).toHaveURL("/library");
      });
    }
  });
}
