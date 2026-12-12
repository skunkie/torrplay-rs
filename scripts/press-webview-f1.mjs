// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

// Exercise the installed client's WebView2 through its test debugger.
import { execFile } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { withServiceTorrent } from "./windows-service-playback-fixture.mjs";

const [port, origin, mode, fixture, clientPid] = process.argv.slice(2);
const endpoint = new URL(`http://127.0.0.1:${port}/json/list`);
let stage = "discovering the WebView debugger";
let timer;
const deadline = new Promise((_, reject) => {
  timer = setTimeout(() => reject(new Error(`Timed out ${stage}.`)), fixture ? 115_000 : 60_000);
});
// Each wait races against this deadline. Handle expiration during fixture
// setup too, when no WebView command is waiting yet.
deadline.catch(() => {});
const bound = (operation) => Promise.race([operation, deadline]);

let socket;
try {
  let page;
  while (!page) {
    const response = await bound(fetch(endpoint, { signal: AbortSignal.timeout(1500) }).catch(() => null));
    if (response?.ok) {
      const pages = await response.json();
      page = pages.find(
        ({ type, url }) => type === "page" && URL.canParse(url) && new URL(url).origin === origin,
      );
      if (!page) stage = `waiting for ${origin} among ${pages.map(({ url }) => url).join(", ")}`;
    }
    if (!page) await bound(delay(250));
  }

  const address = new URL(page.webSocketDebuggerUrl);
  if (
    !["127.0.0.1", "localhost", "[::1]"].includes(address.hostname) ||
    address.port !== endpoint.port ||
    address.protocol !== "ws:"
  ) {
    throw new Error("Expected a loopback WebView debugger at the test port.");
  }
  address.hostname = endpoint.hostname;
  stage = "connecting to the WebView debugger";
  socket = new WebSocket(address);
  await bound(new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", () => reject(new Error("Could not connect to the WebView.")), {
      once: true,
    });
  }));

  let lastId = 0;
  async function call(method, params) {
    const id = ++lastId;
    const reply = new Promise((resolve, reject) => {
      function receive(event) {
        const message = JSON.parse(event.data);
        if (message.id !== id) return;
        socket.removeEventListener("message", receive);
        if (message.error) reject(new Error(`${method}: ${message.error.message}`));
        else resolve(message.result);
      }
      socket.addEventListener("message", receive);
    });
    socket.send(JSON.stringify({ id, method, params }));
    return bound(reply);
  }
  async function evaluate(expression) {
    const { result, exceptionDetails } = await call("Runtime.evaluate", {
      expression, returnByValue: true, awaitPromise: true,
    });
    if (exceptionDetails) throw new Error(`WebView script failed while ${stage}.`);
    return result.value;
  }
  async function waitFor(description, test, milliseconds = 20_000) {
    stage = description;
    const until = Date.now() + milliseconds;
    do {
      if (await test()) return;
      await bound(delay(250));
    } while (Date.now() < until);
    throw new Error(`Timed out ${stage}.`);
  }
  async function click(expression) {
    const point = await evaluate(`(() => {
      const button = ${expression};
      if (!button || button.disabled) return;
      const { x, y, width, height } = button.getBoundingClientRect();
      if (width && height) return { x: x + width / 2, y: y + height / 2 };
    })()`);
    if (!point) return false;
    const mouse = { ...point, button: "left", clickCount: 1 };
    await call("Input.dispatchMouseEvent", { ...mouse, type: "mousePressed" });
    await call("Input.dispatchMouseEvent", { ...mouse, type: "mouseReleased" });
    return true;
  }

  stage = "waiting for the service page to finish loading";
  while (true) {
    const { result } = await call("Runtime.evaluate", {
      expression: `location.origin === ${JSON.stringify(origin)} && document.readyState === "complete"`,
      returnByValue: true,
    });
    if (result.value === true) break;
    await bound(delay(250));
  }
  stage = "checking the installed client's player options";
  const options = await evaluate('window.__TORRPLAY_PLAYER_CHOICE__?.({action: "options"})');
  if (options?.torrplay !== (mode === "--expect-torrplayer")) {
    throw new Error("Installed TorrPlay Client reported incorrect player availability.");
  }
  if (fixture) {
    if (!/^[1-9][0-9]*$/.test(clientPid)) throw new Error("Expected the installed client's process ID.");
    stage = "creating an authenticated local playback fixture";
    await withServiceTorrent(origin, fixture, async ({ password, watch, readProgress }) => {
      await call("Page.navigate", { url: new URL(`/sign-in?next=${encodeURIComponent(watch)}`, origin).href });
      await waitFor("finding the service sign-in form", () => evaluate("!!document.querySelector('form input[type=password]')"));
      await evaluate(`(() => {
        const input = document.querySelector("form input[type=password]");
        input.value = ${JSON.stringify(password)};
        input.dispatchEvent(new Event("input", { bubbles: true }));
        input.form.requestSubmit();
      })()`);
      await waitFor("opening the Watch player chooser", () => click(
        `location.pathname === ${JSON.stringify(watch)} && document.querySelector("main button[popovertarget]")`,
      ));
      await waitFor("choosing TorrPlayer on Watch", () => click(
        `document.querySelector('[data-player-option="torrplay"]')`,
      ));
      await waitFor("starting playback from Watch", () => click(
        `document.querySelector("main button[popovertarget]")?.parentElement.parentElement
          .querySelector(":scope > button:not(:disabled)")`,
      ));
      const nativePlayback = () => evaluate(
        "window.__TORRPLAY_PLAYER_CHOICE__({action: 'options'})",
      );
      await waitFor("waiting for the native playback handoff", async () => {
        const { torrplay_active, torrplay_starting } = await nativePlayback();
        return torrplay_active && !torrplay_starting;
      }, 30_000);
      stage = "checking the installed player process";
      await bound(promisify(execFile)("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command",
        `for ($i = 0; $i -lt 10; $i++) {
          if (Get-CimInstance Win32_Process -Filter "ParentProcessId=${clientPid} AND Name='torrplayer.exe'") { exit 0 }
          Start-Sleep -Seconds 1
        }
        exit 1`,
      ], { timeout: 15_000 }));
      // The service resets the resume position when the short clip finishes.
      const saved = (progress) => progress && (progress.position_seconds > 0 || progress.viewed);
      let lastPlayback;
      await waitFor("waiting for native playback progress in the service", async () => {
        const progress = await readProgress();
        if (saved(progress)) return true;
        const { torrplay_active, torrplay_starting, unconfirmed } = await nativePlayback();
        lastPlayback = { torrplay_active, torrplay_starting, unconfirmed, progress };
        return false;
      }, 30_000).catch((error) => {
        if (lastPlayback) console.error("Native playback state:", lastPlayback);
        throw error;
      });
      stage = "stopping the native player and checking its saved progress";
      await evaluate("window.__TORRPLAY_PLAYER_CHOICE__({action: 'stop', stopped_installed: false})");
      if (!saved(await readProgress())) {
        throw new Error("File progress was missing after closing TorrPlayer.");
      }
      console.log("Verified playback from Watch and saved progress in the installed Service Client.");
    });
    await call("Page.navigate", { url: new URL("/", origin).href });
    await waitFor("returning to the service home page", () => evaluate(
      "location.pathname === '/' && document.readyState === 'complete'",
    ));
  }
  stage = "sending the key event to the client WebView";
  const key = { key: "F1", code: "F1", windowsVirtualKeyCode: 112 };
  await call("Input.dispatchKeyEvent", { ...key, type: "rawKeyDown" });
  await call("Input.dispatchKeyEvent", { ...key, type: "keyUp" });
} finally {
  socket?.close();
  clearTimeout(timer);
}
