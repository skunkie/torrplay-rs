// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { tick, untrack } from "svelte";

import { finishConfirmation, requestConfirmation } from "./confirmation.svelte";
import { t } from "./i18n/index.svelte";
import { mayLeaveWithoutPrompt } from "./navigation-guard";
import { demo, homePath, isDemoPath, libraryPath, match, pagePath, returnPath } from "./routes";

/** The page's location, which the history API changes without reloading:
 * its path, and its query, which pages keep their state in. */
export const location = $state({
  path: window.location.pathname,
  search: window.location.search,
  visit: 0,
});

/** The newest history entry made, whose number the next one passes. */
let newest = 0;

/** Tells this history entry from others, across the back and forward buttons. */
let entry = entryOf(window.history.state) ?? newEntry();

/** The entry's position in this history, so cancel can return without pushing. */
let historyIndex = historyIndexOf(window.history.state) ?? 0;

/** The list recorded for the current torrent's history entry. */
let listOrigin: string | undefined;

/** Where each history entry this page has left was scrolled to. */
// Bookkeeping that no page reads.
// eslint-disable-next-line svelte/prefer-svelte-reactivity
const positions = new Map<number, number>();

/** Stops putting an entry back where it was, if that is under way. */
let stopRestoring: (() => void) | undefined;

/** Track repeated links within their group. A title can become the Home
 * hero during playback and gain a new link before the original poster. */
// Bookkeeping that no page reads.
// eslint-disable-next-line svelte/prefer-svelte-reactivity
const linksFollowed = new Map<string, { href: string; group: string | undefined; index: number }>();

/** Stops putting focus back on a link, if that is under way. */
let stopFocusing: (() => void) | undefined;

/** Whether the last thing the viewer did was press a key, rather than point. */
let usingKeys = false;

/** Whether the last thing the viewer did was press a key, rather than point. */
export function lastInputWasKey(): boolean {
  return usingKeys;
}

/** How long an entry's content may take to grow tall enough to scroll back into. */
const RESTORE_MS = 3000;

function entryOf(state: unknown): number | undefined {
  const held = (state as { entry?: unknown } | null)?.entry;
  return typeof held === "number" ? held : undefined;
}

function historyIndexOf(state: unknown): number | undefined {
  const held = (state as { historyIndex?: unknown } | null)?.historyIndex;
  return typeof held === "number" && Number.isSafeInteger(held) ? held : undefined;
}

function newEntry(): number {
  newest = Math.max(Date.now(), newest + 1);
  return newest;
}

/** Calls `done` each frame until it is true, the time for a page's content to arrive
 * has passed, or the viewer does something. Pages read their content after they
 * appear, later than a browser's own restoring would look. Returns what stops it. */
function retryEachFrame(done: () => boolean, stopped: () => void): () => void {
  const started = performance.now();
  let frame = 0;
  const inputs = ["wheel", "touchstart", "keydown", "pointerdown"];
  const stop = () => {
    cancelAnimationFrame(frame);
    for (const input of inputs) window.removeEventListener(input, stop);
    stopped();
  };
  const step = () => {
    if (done() || performance.now() - started > RESTORE_MS) stop();
    else frame = requestAnimationFrame(step);
  };
  for (const input of inputs) window.addEventListener(input, stop, { passive: true });
  frame = requestAnimationFrame(step);
  return stop;
}

/** Scrolls to `top` as soon as the page is tall enough. */
function restoreScroll(top: number): void {
  stopRestoring?.();
  stopRestoring = retryEachFrame(
    () => {
      window.scrollTo(0, top);
      return Math.abs(window.scrollY - top) < 1;
    },
    () => (stopRestoring = undefined),
  );
}

function routeAt(target = location.path) {
  const [path = ""] = target.split(/[?#]/, 1);
  return match(pagePath(path));
}

function pageName() {
  return routeAt()?.name;
}

function isListPage(name: ReturnType<typeof pageName>): boolean {
  return name === "home" || name === "library" || name === "temporaryTorrents";
}

function listUrl(target: unknown): string | undefined {
  return typeof target === "string" && isListPage(routeAt(target)?.name) ? target : undefined;
}

/** The links in the page's content to `href`, in the page's order. */
function linksTo(href: string, group: string | undefined): HTMLElement[] {
  return [...document.querySelectorAll<HTMLElement>("main a[href]")].filter(
    (link) => link.getAttribute("href") === href && link.dataset.focusGroup === group,
  );
}

/** Notes the link followed within the content of the page being left, by the page's
 * path and query, for a remote to come back to. Not from the player, whose links are
 * ways out of it and would take focus from what starts playback. */
function noteLinkFollowed(): void {
  const link = document.activeElement?.closest<HTMLElement>("main a[href]");
  const href = pageName() === "watch" ? null : link?.getAttribute("href");
  if (link && href) {
    const group = link.dataset.focusGroup;
    linksFollowed.set(here(), { href, group, index: linksTo(href, group).indexOf(link) });
  } else {
    linksFollowed.delete(here());
  }
}

/** Puts focus back on the link last followed from this page, once it is there, for
 * someone moving around by keys. */
function restoreFocus(): void {
  stopFocusing?.();
  const followed = usingKeys ? linksFollowed.get(here()) : undefined;
  if (!followed) return;
  stopFocusing = retryEachFrame(
    () => {
      const link = linksTo(followed.href, followed.group)[followed.index];
      if (!link) return false;
      link.focus();
      // After a grid reflow the saved offset may be unreachable. Retrying
      // it would scroll the restored poster out of view on the next frame.
      if (followed.group === "posters" && document.activeElement === link) stopRestoring?.();
      return true;
    },
    () => (stopFocusing = undefined),
  );
}

/** The list a title was last reached from, which its back arrow returns to:
 * Home, Temporary torrents, or the Library with its filters. */
export const listPath = $state({ value: homePath });

function follow(): void {
  const path = window.location.pathname;
  if (location.path !== path) location.visit++;
  location.path = path;
  location.search = window.location.search;
  const route = routeAt();
  const name = route?.name;
  const state = window.history.state as { listOrigin?: unknown } | null;
  listOrigin = route?.params.torrent_id
    ? (listUrl(state?.listOrigin) ?? listUrl(cameFrom()))
    : undefined;
  if (isListPage(name)) {
    listPath.value = here();
  } else if (name === "title") {
    if (listOrigin) listPath.value = listOrigin;
    else if (cameFrom() === undefined) listPath.value = homePath;
  }
}

/** Shows `target`, a path with an optional query, adding it to the history. */
export function navigate(target: string): void {
  if (target !== location.path + location.search) {
    // A title's back arrow returns to its list, as the back button does.
    const returning = pageName() === "title" && target === listPath.value;
    const from = here();
    const torrentId = routeAt(target)?.params.torrent_id;
    const origin = torrentId
      ? (listUrl(from) ?? (routeAt()?.params.torrent_id === torrentId ? listOrigin : undefined))
      : undefined;
    positions.set(entry, window.scrollY);
    noteLinkFollowed();
    entry = newEntry();
    // A browser traversal can move ahead of the displayed page during confirmation.
    historyIndex = (historyIndexOf(window.history.state) ?? historyIndex) + 1;
    window.history.pushState({ entry, historyIndex, from, listOrigin: origin }, "", target);
    follow();
    stopRestoring?.();
    // A new page starts at its top; the history's own moves restore theirs.
    window.scrollTo(0, 0);
    if (returning) restoreFocus();
    else stopFocusing?.();
  }
}

/** Replace the password form so Back cannot reopen it after sign-in. */
export function leaveSignIn(destination?: string): void {
  if (pageName() !== "signIn") return;
  const next = destination ?? returnPath(location.search);
  window.history.replaceState(
    window.history.state,
    "",
    routeAt(next)?.name === "signIn" ? homePath : next,
  );
  follow();
}

let playbackVisit: number | undefined;

/** Takes explicit playback intent into a single navigation, without saving it in history. */
export function navigatePlayback(target: string): void {
  const previous = location.visit;
  navigate(target);
  if (location.visit !== previous) playbackVisit = location.visit;
}

/** Keep one history entry across an Android external player's episodes.
 * Retain the original caller, but never inherit the previous fallback
 * or treat a countdown as permission to launch another app. */
export function replaceAndroidEpisode(target: string, intent: "play" | "countdown"): void {
  window.history.replaceState({ ...window.history.state, androidHandoff: false }, "", target);
  follow();
  if (intent === "play") playbackVisit = location.visit;
}

export function clearPlaybackIntent() {
  playbackVisit = undefined;
}

export function hasPlaybackIntent(visit: number): boolean {
  return playbackVisit === visit;
}

/** Where this history entry was reached from within the client, if it was. */
function cameFrom(): string | undefined {
  const from = (window.history.state as { from?: unknown } | null)?.from;
  return typeof from === "string" ? from : undefined;
}

/** Goes back through the history, which a new entry for `fallback` would only add a
 * way back from. Goes to `fallback` where the previous entry is not the client's. */
export function goBack(fallback: string): void {
  if (cameFrom() === undefined) navigate(fallback);
  else window.history.back();
}

/** A completed handoff can return to a list or title. An earlier watch
 * would offer playback again, and Add has already released its preview. */
export function finishAndroidHandoff(title: string): void {
  const from = cameFrom();
  const previous = from && routeAt(from)?.name;
  const state = { ...window.history.state, androidHandoff: false };
  if (!previous || previous === "watch" || previous === "add") {
    window.history.replaceState(state, "", title);
    follow();
    window.scrollTo(0, 0);
    return;
  }
  window.history.replaceState(state, "");
  window.history.back();
}

/** Shows `target`, going back through the history if that is where this page was
 * reached from, so a remote's back key does not then return here. */
export function returnTo(target: string): void {
  if (cameFrom() === target) window.history.back();
  else navigate(target);
}

/** Returns to the list that opened a deleted torrent, or to the Library. */
export function returnAfterDelete(temporary: boolean): void {
  if (listOrigin && (routeAt(listOrigin)?.name !== "home" || temporary)) {
    returnTo(listOrigin);
    return;
  }
  navigate(libraryPath);
}

/** Replaces the current page's query with `query`, without adding to the
 * history, as a filter or search a page keeps in its URL changes. */
export function replaceQuery(query: URLSearchParams): void {
  // Not `query.size`, which TV browsers may not have yet.
  const text = query.toString();
  const search = text ? `?${text}` : "";
  if (search !== location.search) {
    window.history.replaceState({ ...window.history.state, entry }, "", location.path + search);
    follow();
  }
}

/** The current page, with its query, to come back to after signing in. */
export function here(): string {
  return location.path + location.search;
}

/** Which destinations keep the current form's unsaved edits. */
export { guardNavigation } from "./navigation-guard";

/** Follows an unguarded action immediately to preserve the triggering click. */
export function leaveFor(path: string, proceed: () => void, cancel?: () => void): void {
  if (mayLeaveWithoutPrompt(path)) {
    proceed();
    return;
  }
  const visit = location.visit;
  void confirmLeaving().then((accepted) => {
    if (accepted && location.visit === visit) proceed();
    else cancel?.();
  });
}

function confirmLeaving(): Promise<boolean> {
  return requestConfirmation(t().common.leave, t().common.leaveWithoutSaving);
}

/** Follows the back and forward buttons, and turns clicks on links within
 * the client into navigations. Returns what stops it. */
export function startNavigation(
  onPlayback?: (path: string, useSelection: boolean) => boolean,
): () => void {
  let confirmingTraversal = false;
  let stopped = false;
  const followTraversal = () => {
    positions.set(entry, window.scrollY);
    noteLinkFollowed();
    entry = entryOf(window.history.state) ?? newEntry();
    historyIndex = historyIndexOf(window.history.state) ?? 0;
    follow();
    restoreScroll(positions.get(entry) ?? 0);
    restoreFocus();
  };
  const popped = () => {
    const destination = () => window.location.pathname + window.location.search;
    const atCurrentEntry = () =>
      entryOf(window.history.state) === entry && destination() === here();
    if (atCurrentEntry()) {
      if (confirmingTraversal) finishConfirmation(false);
      return;
    }
    // Keep one question open. Back and Forward can keep moving the browser
    // while the form stays on screen, so use its position when the user answers.
    if (confirmingTraversal) return;
    if (mayLeaveWithoutPrompt(window.location.pathname)) {
      followTraversal();
      return;
    }
    confirmingTraversal = true;
    const source = entry;
    void confirmLeaving().then((accepted) => {
      confirmingTraversal = false;
      if (stopped || entry !== source || atCurrentEntry()) return;
      if (accepted) {
        followTraversal();
        return;
      }
      const targetIndex = historyIndexOf(window.history.state);
      if (targetIndex !== undefined && targetIndex !== historyIndex) {
        window.history.go(historyIndex - targetIndex);
      } else {
        // A history entry outside the client has no relative position.
        window.history.pushState(
          { entry, historyIndex, from: destination(), listOrigin },
          "",
          here(),
        );
      }
    });
  };
  const pressed = () => (usingKeys = true);
  const pointed = () => (usingKeys = false);
  const clicked = (event: MouseEvent) => {
    const link = (event.target as Element | null)?.closest("a");
    if (
      !link ||
      event.defaultPrevented ||
      event.button !== 0 ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey ||
      (link.target && link.target !== "_self") ||
      link.hasAttribute("download")
    ) {
      return;
    }
    // The API's own pages, such as its reference, are not the client's.
    if (link.origin !== window.location.origin || link.pathname.startsWith("/api/")) {
      return;
    }
    const popover = link.closest<HTMLElement>("[popover][id]");
    const invoker =
      popover && document.querySelector<HTMLElement>(`[popovertarget="${CSS.escape(popover.id)}"]`);
    const visit = location.visit;
    const restoreInvoker =
      popover && invoker
        ? () => {
            // Opening the modal can hide the link before the dialog restores focus.
            void tick().then(() => {
              const focused = document.activeElement;
              if (
                location.visit === visit &&
                !popover.matches(":popover-open") &&
                (focused === document.body ||
                  popover.contains(focused) ||
                  focused?.closest("dialog:not([open])"))
              ) {
                invoker.focus({ preventScroll: true });
              }
            });
          }
        : undefined;
    // Between the demo and the client, the page loads again for its backend.
    if (isDemoPath(link.pathname) !== demo) {
      event.preventDefault();
      const target = link.href;
      leaveFor(link.pathname, () => window.location.assign(target), restoreInvoker);
      return;
    }
    event.preventDefault();
    const target = link.pathname + link.search + link.hash;
    leaveFor(
      link.pathname,
      () => {
        if (link.hasAttribute("data-playback")) {
          if (!onPlayback?.(target, link.hasAttribute("data-playback-choice")))
            navigatePlayback(target);
          return;
        }
        // Links that lead back to where a page was reached from say so.
        if (link.hasAttribute("data-returns")) returnTo(target);
        else navigate(target);
      },
      restoreInvoker,
    );
  };
  // The page the client opened on may be the list a title goes back to. Untracked:
  // starting from an effect must not make every navigation start this again.
  untrack(follow);
  // Pages fill in after they appear, so this client restores them itself.
  window.history.scrollRestoration = "manual";
  // The page the client opened on is an entry to come back to as well.
  window.history.replaceState({ ...window.history.state, entry, historyIndex }, "");
  window.addEventListener("popstate", popped);
  document.addEventListener("click", clicked);
  window.addEventListener("keydown", pressed, { capture: true });
  window.addEventListener("pointerdown", pointed, { capture: true });
  return () => {
    stopped = true;
    stopRestoring?.();
    stopFocusing?.();
    window.removeEventListener("popstate", popped);
    document.removeEventListener("click", clicked);
    window.removeEventListener("keydown", pressed, { capture: true });
    window.removeEventListener("pointerdown", pointed, { capture: true });
  };
}
