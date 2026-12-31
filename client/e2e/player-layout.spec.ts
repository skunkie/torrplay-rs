// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, type Page, test } from "@playwright/test";

import { en } from "../src/lib/i18n/en";
import { ru } from "../src/lib/i18n/ru";

const messages = { "en-US": en, ru };

async function openDemoPlayer(page: Page, locale: keyof typeof messages = "en-US") {
  await page.addInitScript((language) => localStorage.setItem("torrplay.locale", language), locale);
  await page.goto("/demo/watch/trr_aaaaaaaaaaaaaaaaaaaaaaaaa1/fil_aaaaaaaaaaaaaaaaaaaaaa1003");
  await page.getByRole("button", { name: messages[locale].player.playNow }).click();
}

async function setCutout(page: Page, insets: [number, number, number, number]) {
  await page.evaluate((edges) => {
    document.dispatchEvent(
      new CustomEvent("torrplay-player-cutout", {
        detail: edges.map((edge) => edge * devicePixelRatio),
      }),
    );
  }, insets);
}

// The demo has no native progress writer. Exercise the real stack with
// the same translated messages as the application.
async function showPlaybackWarning(page: Page, locale?: keyof typeof messages, modal = false) {
  const stack = page.locator(
    modal
      ? "dialog[open] .player-alerts"
      : "media-container:fullscreen .player-warning-panel .player-alerts",
  );
  const text = messages[locale ?? "en-US"];
  await stack.evaluate(
    (container, { message, dismiss, audio }) => {
      const warning = document.createElement("p");
      warning.className = "playback-notice";
      warning.textContent = message;
      container.append(warning);
      if (dismiss) {
        const button = document.createElement("button");
        button.className = "btn";
        button.textContent = dismiss;
        button.onclick = () => warning.remove();
        warning.append(button);
        const failure = document.createElement("p");
        failure.textContent = audio;
        container.append(failure);
      }
    },
    {
      message: locale
        ? text.playerChoice.previousProgressFailed
        : text.playerChoice.progressUnconfirmed,
      dismiss: locale ? text.demo.dismiss : undefined,
      audio: text.audio.failed,
    },
  );
  return stack.locator(".playback-notice");
}

test("keeps the seek bar in place when the elapsed timestamp gains a digit", async ({ page }) => {
  await openDemoPlayer(page);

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

test("Android cutouts move fullscreen controls and WebVTT cues without shrinking the picture", async ({
  page,
}) => {
  await page.setViewportSize({ width: 860, height: 390 });
  await openDemoPlayer(page);
  const video = page.locator("video");
  await expect
    .poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime))
    .toBeGreaterThan(0);
  await video.evaluate((v: HTMLVideoElement) => {
    v.pause();
    const track = v.addTextTrack("subtitles", "Geometry");
    track.mode = "showing";
    track.addCue(new VTTCue(0, 120, "A wide subtitle ".repeat(6)));
  });
  await page.keyboard.press("f");
  await expect(page.locator("media-container:fullscreen")).toBeVisible();

  // The browser paints WebVTT in a closed shadow tree. Measure the actual
  // rendered cue, including the effect of the WebView-specific CSS.
  const session = await page.context().newCDPSession(page);
  await session.send("DOM.enable");
  const cueBounds = async () => {
    const { nodes } = await session.send("DOM.getFlattenedDocument", { depth: -1, pierce: true });
    const cue = nodes.find((node) => node.attributes?.includes("-webkit-media-text-track-display"));
    if (!cue) return undefined;
    const { model } = await session.send("DOM.getBoxModel", { nodeId: cue.nodeId });
    return model.content;
  };

  const controls = page.locator("media-controls");
  const warning = await showPlaybackWarning(page);
  for (const [left, top, right, bottom] of [
    [40, 0, 0, 0],
    [0, 0, 40, 0],
    [0, 32, 0, 28],
    [0, 0, 0, 0],
    [40, 0, 0, 0],
  ] as const) {
    await setCutout(page, [left, top, right, bottom]);
    expect(await video.boundingBox()).toEqual({ x: 0, y: 0, width: 860, height: 390 });
    await expect(video).toHaveCSS("object-fit", "contain");
    expect(await controls.boundingBox()).toEqual({
      x: left,
      y: top,
      width: 860 - left - right,
      height: 390 - top - bottom,
    });
    if (bottom) {
      await expect(controls).toHaveCSS("opacity", "1");
      const slider = await page.locator("media-time-slider").boundingBox();
      if (!slider) throw new Error("Missing seek bar");
      const cueBottom = async () => (await cueBounds())?.[5];
      await expect.poll(cueBottom).toBeLessThanOrEqual(slider.y);
      const notice = await warning.boundingBox();
      if (!notice) throw new Error("Missing playback warning");
      expect(notice.y).toBeGreaterThanOrEqual(top);
      await expect
        .poll(async () => (await cueBounds())?.[1])
        .toBeGreaterThanOrEqual(notice.y + notice.height);
      // Once the bars disappear the cue can use that space, but it must
      // still clear the bottom cutout.
      await controls.evaluate((element) => {
        element.removeAttribute("data-visible");
        element.removeAttribute("data-held");
      });
      await expect(controls).toHaveCSS("opacity", "0");
      await expect.poll(cueBottom).toBeGreaterThan(slider.y + slider.height);
    }
    await expect
      .poll(async () => {
        const box = await cueBounds();
        return (
          box?.length === 8 &&
          box.every((value, index) =>
            index % 2 === 0
              ? value >= left && value <= 860 - right
              : value >= top && value <= 390 - bottom,
          )
        );
      })
      .toBe(true);
  }
  await session.detach();
  await page.evaluate(() => document.exitFullscreen());
  // The browser can leave fullscreen before the native inset update arrives.
  expect(await controls.boundingBox()).toEqual(await video.boundingBox());
});

test("a long fullscreen track menu scrolls inside the cutout-safe controls", async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 720 });
  await openDemoPlayer(page);
  await page.locator("video").evaluate((video: HTMLVideoElement) => video.pause());
  await page.keyboard.press("f");
  await expect(page.locator("media-container:fullscreen")).toBeVisible();
  const menu = page.locator("#audio-menu");
  // Exercise the real popup and positioning code without a large media fixture.
  await menu.locator("media-menu-radio-group").evaluate((group) => {
    const first = group.querySelector("media-menu-radio-item");
    if (!first) throw new Error("Missing demo audio tracks");
    for (let i = group.childElementCount; i < 24; i++) {
      const row = first.cloneNode(true) as HTMLElement;
      row.setAttribute("value", String(i));
      row.textContent = "Track " + (i + 1);
      group.append(row);
    }
  });
  await setCutout(page, [0, 40, 0, 0]);
  await page.locator('button[commandfor="audio-menu"]').click();
  await expect(menu).toBeVisible();
  for (const [left, top, right] of [
    [0, 40, 0],
    [40, 0, 0],
    [0, 0, 40],
  ] as const) {
    await setCutout(page, [left, top, right, 0]);
    await expect
      .poll(async () => {
        const box = await menu.boundingBox();
        return (
          box &&
          box.y >= top &&
          box.x >= left &&
          box.x + box.width <= 360 - right &&
          box.y + box.height <= 720 &&
          box.height >= 44
        );
      })
      .toBe(true);
  }
  const last = menu.locator("media-menu-radio-item").last();
  await expect(last).not.toBeInViewport();
  await menu.evaluate((popup) => {
    popup.scrollTop = popup.scrollHeight;
  });
  await expect(last).toBeInViewport({ ratio: 1 });
});

for (const locale of ["en-US", "ru"] as const) {
  test(`simultaneous playback warnings keep controls usable in ${locale}`, async ({ page }) => {
    await page.setViewportSize({ width: 860, height: 390 });
    await openDemoPlayer(page, locale);
    await page.locator("video").evaluate((video: HTMLVideoElement) => video.pause());
    await page.keyboard.press("f");
    const player = page.locator("media-container:fullscreen");
    await expect(player).toBeVisible();
    const notice = await showPlaybackWarning(page, locale);
    const audio = player.getByText(messages[locale].audio.failed);
    const dismiss = notice.getByRole("button", { name: messages[locale].demo.dismiss });
    const play = player.locator("media-play-button");
    for (const [width, height, left, right, bottom] of [
      [860, 390, 0, 0, 0],
      [860, 390, 0, 40, 0],
      [860, 390, 40, 0, 28],
      [360, 720, 40, 0, 0],
      [360, 720, 0, 40, 0],
    ] as const) {
      await page.setViewportSize({ width, height });
      await setCutout(page, [left, 0, right, bottom]);
      const box = await notice.boundingBox();
      const failure = await audio.boundingBox();
      const button = await dismiss.boundingBox();
      const transport = await player.locator(".player-transport").boundingBox();
      if (!box || !failure || !button || !transport) throw new Error("Missing player geometry");
      for (const row of [box, failure]) {
        expect(row.x).toBeGreaterThanOrEqual(left);
        expect(row.x + row.width).toBeLessThanOrEqual(width - right);
      }
      expect(box.y + box.height).toBeLessThan(failure.y);
      expect(failure.y + failure.height).toBeLessThanOrEqual(transport.y);
      expect(box.x + box.width - (button.x + button.width)).toBeLessThanOrEqual(16);
      await expect(audio).toBeInViewport({ ratio: 1 });
      await player.locator("media-fullscreen-button").click({ trial: true });
      await dismiss.click({ trial: true });
      await play.click({ trial: true });
    }
  });
}

test("warning dialog keeps keyboard and remote input away from playback", async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 240 });
  await openDemoPlayer(page);
  const video = page.locator("video");
  await video.evaluate((v: HTMLVideoElement) => v.pause());
  await page.keyboard.press("f");
  await setCutout(page, [0, 0, 0, 32]);
  await showPlaybackWarning(page, "en-US");
  const summary = page.getByRole("button", { name: en.player.warnings });
  await summary.focus();
  await page.keyboard.press("Enter");
  const dialog = page.getByRole("dialog", { name: en.player.warnings });
  const close = dialog.getByRole("button", { name: en.player.closeWarnings });
  await expect(close).toBeFocused();
  const notice = await showPlaybackWarning(page, "en-US", true);
  const stack = dialog.locator(".player-alerts");
  await stack.evaluate((list) => {
    const row = list.lastElementChild;
    if (!row) throw new Error("Missing warning");
    for (let i = 0; i < 6; i++) list.append(row.cloneNode(true));
  });
  const position = await video.evaluate((v: HTMLVideoElement) => v.currentTime);
  for (const key of ["ArrowRight", "k", "m", "f"]) await page.keyboard.press(key);
  await expect(video).toHaveJSProperty("paused", true);
  await expect(video).toHaveJSProperty("currentTime", position);
  await expect(video).toHaveJSProperty("muted", false);
  await expect(page.locator("media-container:fullscreen")).toBeVisible();

  for (const key of ["Tab", "Tab", "Tab", "Shift+Tab", "Shift+Tab"]) {
    await page.keyboard.press(key);
    expect(
      await dialog.evaluate(
        (d) => d.contains(document.activeElement) || document.activeElement === document.body,
      ),
    ).toBe(true);
  }
  const dismiss = notice.getByRole("button");
  const readAllWarnings = async () => {
    const scrollTop = () => stack.evaluate((list) => list.scrollTop);
    const bottom = await stack.evaluate((list) => list.scrollHeight - list.clientHeight);
    expect(bottom).toBeGreaterThan(80);
    for (let step = 0; step < 12 && (await scrollTop()) < bottom - 1; step++) {
      await page.keyboard.press("ArrowDown");
    }
    await expect.poll(scrollTop).toBeGreaterThanOrEqual(bottom - 1);
    // Repeating Down at the end must not jump to Close or activate a hidden action.
    await page.keyboard.press("ArrowDown");
    await expect(stack).toBeFocused();
    expect(await scrollTop()).toBeGreaterThanOrEqual(bottom - 1);
    for (let step = 0; step < 12 && (await scrollTop()) > 0; step++) {
      await page.keyboard.press("ArrowUp");
      await expect(close).not.toBeFocused();
    }
    await expect.poll(scrollTop).toBe(0);
  };

  await close.focus();
  await page.keyboard.press("ArrowDown");
  await expect(dismiss).toBeFocused();
  await readAllWarnings();
  await expect(dismiss).toBeFocused();
  await page.keyboard.press("ArrowUp");
  await expect(close).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(notice).toHaveCount(0);
  await expect(stack).toBeFocused();
  await readAllWarnings();
  await expect(stack).toBeFocused();
  await page.keyboard.press("ArrowUp");
  await expect(close).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(dialog).toHaveCount(0);
  await expect(summary).toBeFocused();
  await page.keyboard.press("k");
  await expect(video).toHaveJSProperty("paused", false);
});

for (const throughDialog of [false, true]) {
  for (const dismissible of [true, false]) {
    const target = dismissible ? "Dismiss" : "Play";
    const source = throughDialog ? "dialog" : "summary";
    test(`rotation from the warning ${source} transfers remote focus to ${target}`, async ({
      page,
    }) => {
      const landscape = { width: 320, height: 240 };
      const portrait = { width: 360, height: 720 };
      await page.setViewportSize(landscape);
      await openDemoPlayer(page);
      const video = page.locator("video");
      await video.evaluate((v: HTMLVideoElement) => v.pause());
      await page.keyboard.press("f");
      const inline = await showPlaybackWarning(page, "en-US");
      const dismiss = inline.getByRole("button");
      if (!dismissible) await inline.locator("button").evaluate((button) => button.remove());
      const summary = page.getByRole("button", { name: en.player.warnings });
      const play = page.locator("media-play-button");
      await expect(summary).toBeVisible();
      await page.keyboard.press("ArrowUp");
      await expect(play).toBeFocused();
      await page.keyboard.press("ArrowUp");
      await expect(summary).toBeFocused();
      if (throughDialog) {
        await page.keyboard.press("Enter");
        const expanded = await showPlaybackWarning(page, "en-US", true);
        if (!dismissible) await expanded.locator("button").evaluate((button) => button.remove());
      }
      await page.setViewportSize(portrait);
      if (throughDialog) {
        await expect(page.getByRole("button", { name: en.player.closeWarnings })).toBeFocused();
        await page.keyboard.press("Enter");
      }
      await expect(summary).toHaveCount(0);
      await expect(inline).toBeVisible();
      await expect(dismissible ? dismiss : play).toBeFocused();
      const position = await video.evaluate((v: HTMLVideoElement) => v.currentTime);
      for (const key of ["ArrowLeft", "ArrowRight"]) {
        if (dismissible) await dismiss.focus();
        await page.keyboard.press(key);
        await expect(video).toHaveJSProperty("currentTime", position);
        await expect(video).toHaveJSProperty("paused", true);
      }

      // Rotating back should only transfer focus owned by the warnings.
      await (dismissible ? dismiss : play).focus();
      await page.setViewportSize(landscape);
      await expect(summary).toBeVisible();
      await expect(dismissible ? summary : play).toBeFocused();
      await page.setViewportSize(portrait);
      await expect(dismissible ? dismiss : play).toBeFocused();
      if (dismissible) {
        await page.keyboard.press("Enter");
        await expect(inline).toHaveCount(0);
        await expect(video).toHaveJSProperty("paused", true);
      } else {
        await play.blur();
      }
      // Once focus leaves the controls, arrows must seek again.
      await page.keyboard.press("ArrowLeft");
      await expect
        .poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime))
        .toBeCloseTo(position - 10);
    });
  }
}

for (const layout of ["inline", "compact", "modal"]) {
  test(`end of episode with ${layout} warnings keeps remote access`, async ({ page }) => {
    await page.setViewportSize(
      layout === "inline" ? { width: 360, height: 720 } : { width: 320, height: 240 },
    );
    await openDemoPlayer(page);
    const video = page.locator("video");
    await video.evaluate((v: HTMLVideoElement) => v.pause());
    await page.keyboard.press("f");
    const inline = await showPlaybackWarning(page, "en-US");
    const summary = page.getByRole("button", { name: en.player.warnings });
    if (layout === "inline") {
      await inline.getByRole("button").focus();
    } else {
      await summary.focus();
      if (layout === "modal") {
        await page.keyboard.press("Enter");
        await showPlaybackWarning(page, "en-US", true);
      }
    }
    await video.dispatchEvent("ended");
    await expect(page.locator("#after-episode")).toBeVisible();
    if (layout === "modal") {
      await expect(page.getByRole("button", { name: en.player.closeWarnings })).toBeFocused();
      await page.keyboard.press("Enter");
    }
    await expect(summary).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await expect(page.locator('section[aria-labelledby="after-episode"] :focus')).toHaveCount(1);
    await expect(video).toHaveJSProperty("paused", true);
  });
}

test.describe("compact playback warnings", () => {
  test.use({ hasTouch: true });

  for (const action of ["summary", "inline Dismiss", "Play"]) {
    test(`touch dismissal to ${action} releases focus for remote navigation`, async ({ page }) => {
      await page.clock.install();
      await page.setViewportSize({ width: 320, height: 240 });
      await openDemoPlayer(page);
      const video = page.locator("video");
      await expect(video).toHaveJSProperty("paused", false);
      await page.keyboard.press("f");
      const inline = await showPlaybackWarning(page, "en-US");
      const summary = page.getByRole("button", { name: en.player.warnings });
      if (action === "Play") await inline.locator("button").evaluate((button) => button.remove());
      await summary.tap();
      const expanded = await showPlaybackWarning(page, "en-US", true);
      if (action === "Play") await expanded.locator("button").evaluate((button) => button.remove());
      if (action !== "summary") await page.setViewportSize({ width: 360, height: 720 });
      await page.getByRole("button", { name: en.player.closeWarnings }).tap();
      const play = page.locator("media-play-button");
      const restored =
        action === "summary" ? summary : action === "Play" ? play : inline.getByRole("button");
      await expect(restored).toBeFocused();
      const controls = page.locator("media-controls");
      await expect(controls).toHaveCSS("opacity", "1");
      await page.clock.runFor(6000);
      await expect(restored).not.toBeFocused();
      await expect(controls).toHaveCSS("opacity", "0");
      await expect(video).toHaveJSProperty("paused", false);

      // Switching to the remote should move focus, not seek the video.
      const position = await video.evaluate((v: HTMLVideoElement) => v.currentTime);
      await page.keyboard.press("ArrowUp");
      await expect(play).toBeFocused();
      await page.keyboard.press("ArrowLeft");
      await expect(page.locator("media-seek-button").first()).toBeFocused();
      expect(await video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThanOrEqual(
        position,
      );
    });
  }

  for (const [width, right, locale] of [
    [480, 40, "ru"],
    [360, 40, "ru"],
    [320, 0, "ru"],
    [320, 0, "en-US"],
  ] as const) {
    test(`touch controls stay clear of the summary at ${width}×240 in ${locale}`, async ({
      page,
    }) => {
      await page.setViewportSize({ width, height: 240 });
      await openDemoPlayer(page, locale);
      await page.locator("video").evaluate((video: HTMLVideoElement) => video.pause());
      await page.keyboard.press("f");
      const player = page.locator("media-container:fullscreen");
      await expect(player).toBeVisible();
      await setCutout(page, [0, 0, right, 0]);
      const notice = await showPlaybackWarning(page, locale);
      const labels = messages[locale];
      const summary = player.getByRole("button", { name: labels.player.warnings });
      const inline = player.locator(".player-warning-panel .player-alerts");
      const episodes = player.locator(".player-transport button");
      await expect(episodes).toHaveCount(2);
      const verifyControls = async () => {
        await expect(summary).toBeVisible();
        await expect(inline).toBeHidden();
        const icon = await summary.boundingBox();
        const transport = await player.locator(".player-transport").boundingBox();
        if (!icon || !transport) throw new Error("Missing summary or transport");
        expect(icon.y + icon.height).toBeLessThanOrEqual(transport.y);
        expect(icon.x + icon.width).toBeLessThanOrEqual(width - right);
        for (const target of [
          episodes.first(),
          player.locator("media-play-button"),
          episodes.last(),
        ]) {
          await target.tap({ trial: true });
        }
      };
      await verifyControls();
      await expect(summary).toHaveText("2");
      await summary.tap();
      const panel = player.getByRole("dialog", { name: labels.player.warnings });
      const stack = panel.locator(".player-alerts");
      const expanded = await showPlaybackWarning(page, locale, true);
      await expect(expanded).toBeVisible();
      await expect(stack.getByText(labels.audio.failed)).toBeVisible();
      await expanded.getByRole("button", { name: labels.demo.dismiss }).tap({ trial: true });
      const bounds = await panel.boundingBox();
      if (!bounds) throw new Error("Missing expanded warnings");
      expect(bounds.x).toBeGreaterThanOrEqual(0);
      expect(bounds.x + bounds.width).toBeLessThanOrEqual(width - right);

      // More warnings can arrive while the list is open. Swipe the real list.
      for (const list of [inline, stack])
        await list.evaluate(
          (element, text) => {
            for (const message of text) {
              const row = document.createElement("p");
              row.textContent = message;
              element.append(row);
            }
          },
          [
            labels.playerChoice.progressSuspended,
            labels.playerChoice.progressStopped,
            labels.subtitles.failed,
          ],
        );
      const last = stack.getByText(labels.subtitles.failed);
      await expect(last).not.toBeInViewport({ ratio: 1 });
      const area = await stack.boundingBox();
      if (!area) throw new Error("Missing scrollable stack");
      await stack.evaluate((list) => {
        list.addEventListener("scrollend", () => list.setAttribute("data-scrolled", ""), {
          once: true,
        });
      });
      const session = await page.context().newCDPSession(page);
      for (let step = 0; step <= 8; step++) {
        await session.send("Input.dispatchTouchEvent", {
          type: step === 0 ? "touchStart" : "touchMove",
          touchPoints: [
            { x: area.x + area.width / 2, y: area.y + area.height * (0.9 - step / 10) },
          ],
        });
      }
      await session.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
      await session.detach();
      await expect(stack).toHaveAttribute("data-scrolled", "");
      await expect.poll(() => stack.evaluate((list) => list.scrollTop)).toBeGreaterThan(0);
      await player.getByRole("button", { name: labels.player.closeWarnings }).tap();
      await verifyControls();
      await expect(summary).toBeFocused();
      await expect(summary).toHaveText("5");
      // As the extra failures clear, the two original rows fit after rotation.
      await inline.evaluate((list) => {
        for (const row of Array.from(list.children).slice(2)) row.remove();
      });
      await expect(summary).toHaveText("2");
      await page.setViewportSize({ width: 360, height: 720 });
      await setCutout(page, [0, 0, 0, 0]);
      await expect(summary).toHaveCount(0);
      await expect(notice).toBeVisible();

      // The end screen replaces the transport with Up Next.
      await page.setViewportSize({ width, height: 240 });
      await setCutout(page, [0, 0, right, 0]);
      await verifyControls();
      await page.locator("video").dispatchEvent("ended");
      await expect(player.locator("#after-episode")).toBeVisible();
      await expect(inline).toBeHidden();
      await expect(summary).toHaveText("2");
      // Autofocus can scroll the player. Check before a tap scrolls it back.
      const card = player.locator('section[aria-labelledby="after-episode"]');
      const targets = [
        player.getByRole("link", { name: labels.common.back }),
        summary,
        card.getByRole("heading"),
        card.getByRole("status"),
        card.getByRole("link"),
        card.getByRole("button"),
      ];
      for (const target of targets) {
        const box = await target.boundingBox();
        if (!box) throw new Error("Missing Up Next content");
        expect(box.x).toBeGreaterThanOrEqual(0);
        expect(box.y).toBeGreaterThanOrEqual(0);
        expect(box.x + box.width).toBeLessThanOrEqual(width - right);
        expect(box.y + box.height).toBeLessThanOrEqual(240);
      }
      await summary.tap({ trial: true });
      await card.getByRole("link").tap({ trial: true });
      await card.getByRole("button").tap({ trial: true });
    });
  }
});
