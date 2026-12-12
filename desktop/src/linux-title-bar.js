// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

(() => {
  const root = document.documentElement;
  if (!root || globalThis.torrplayTitleBarTheme) return;
  globalThis.torrplayTitleBarTheme = true;

  const system = matchMedia("(prefers-color-scheme: light)");
  let previous;
  function update() {
    const theme = root.dataset.theme;
    const light = theme === "light" || (theme !== "dark" && system.matches);
    if (light === previous) return;
    previous = light;
    const message = light ? "torrplayTitleBarLight" : "torrplayTitleBarDark";
    window.webkit.messageHandlers[message].postMessage(null);
  }

  new MutationObserver(update).observe(root, { attributeFilter: ["data-theme"] });
  system.addEventListener("change", update);
  window.addEventListener("pageshow", (event) => {
    if (!event.persisted) return;
    // Another document may have changed the native header while this one was cached.
    previous = undefined;
    update();
  });
  update();
})();
