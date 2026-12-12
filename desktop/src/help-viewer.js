// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

document.addEventListener("DOMContentLoaded", () => {
  const themePicker = document.querySelector(".theme-picker");
  if (themePicker && CSS.supports("(color: light-dark(white, black)) and selector(:has(*))")) {
    // The Linux title bar follows the same theme as the guide.
    const syncTheme = () => {
      const choice = themePicker.querySelector('input[name="help-theme"]:checked')?.id;
      const root = document.documentElement;
      if (choice === "help-theme-light" || choice === "help-theme-dark") {
        root.dataset.theme = choice === "help-theme-light" ? "light" : "dark";
      } else {
        delete root.dataset.theme;
      }
    };
    themePicker.addEventListener("change", syncTheme);
    window.addEventListener("pageshow", syncTheme);
    syncTheme();
  }

  const form = document.querySelector(".help-find");
  const tools = document.querySelector(".help-tools");
  const languageLink = document.querySelector(".help-language");
  const guide = document.querySelector("main");
  if (!form || !tools || !languageLink || !guide) return;

  const russian = document.documentElement.lang === "ru";
  const numbers = new Intl.NumberFormat(document.documentElement.lang);
  const search = form.querySelector("input");
  const status = form.querySelector('[role="status"]');
  tools.append(languageLink);
  tools.hidden = false;
  let initialized = false;
  new ResizeObserver(() => {
    const height = tools.getBoundingClientRect().height;
    document.documentElement.style.setProperty("--help-tools-height", `${height}px`);
    if (!initialized) {
      initialized = true;
      if (location.hash) document.getElementById(location.hash.slice(1))?.scrollIntoView();
    }
  }).observe(tools);

  // Search the guide text only. Browser find can match the search input itself.
  const nodes = [];
  const walker = document.createTreeWalker(guide, NodeFilter.SHOW_TEXT);
  let text = "";
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const start = text.length;
    text += node.data;
    nodes.push({ node, start, end: text.length });
  }
  const highlights = window.CSS?.highlights;
  let query = "";
  let matches = [];
  let current = -1;
  function find(backward = false) {
    const value = search.value.trim();
    if (query !== value) {
      query = value;
      const pattern = query.replace(/[.*+?^${}()|[\]\\]/g, "\\$&").replace(/\s+/g, "\\s+");
      matches = query ? Array.from(text.matchAll(new RegExp(pattern, "giu"))) : [];
      current = -1;
    }
    if (!matches.length) {
      status.textContent = query ? (russian ? "Ничего не найдено" : "No matches") : "";
      return;
    }
    const step = backward ? -1 : 1;
    current = current < 0 && backward
      ? matches.length - 1
      : (current + step + matches.length) % matches.length;
    const match = matches[current];
    const end = match.index + match[0].length;
    const from = nodes.find((chunk) => chunk.end > match.index);
    const to = nodes.find((chunk) => chunk.end >= end);
    const range = new Range();
    range.setStart(from.node, match.index - from.start);
    range.setEnd(to.node, end - to.start);
    if (highlights && typeof Highlight === "function") {
      highlights.set("help-match", new Highlight(range));
    } else {
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
    }
    const center = (tools.getBoundingClientRect().bottom + window.innerHeight) / 2;
    window.scrollBy(0, range.getBoundingClientRect().top - center);
    status.textContent = `${numbers.format(current + 1)} / ${numbers.format(matches.length)}`;
  }
  search.addEventListener("input", () => {
    highlights?.delete("help-match");
    current = -1;
    status.textContent = "";
  });
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    find();
  });
  const focusFind = () => {
    search.focus();
    search.select();
  };
  document.addEventListener("torrplay-find-help", focusFind);
  document.addEventListener("keydown", (event) => {
    if ((event.metaKey || event.ctrlKey) && !event.altKey &&
        (event.code === "KeyF" || event.key.toLowerCase() === "f")) {
      event.preventDefault();
      focusFind();
    } else if (form.contains(event.target) && event.key === "Enter" && event.shiftKey) {
      event.preventDefault();
      find(true);
    }
  });

  languageLink.addEventListener("click", () => {
    const visibleTop = Math.max(0, tools.getBoundingClientRect().bottom);
    const anchor = document.getElementById(location.hash.slice(1));
    if (anchor && guide.contains(anchor)) {
      const { top, bottom } = anchor.getBoundingClientRect();
      if (top < window.innerHeight && bottom >= visibleTop) {
        languageLink.hash = location.hash;
        return;
      }
    }
    const headings = document.querySelectorAll("main h2[id]");
    const section = Array.from(headings).findLast((heading) => heading.getBoundingClientRect().top <= visibleTop + 16);
    languageLink.hash = section?.id ?? "";
  });
});
