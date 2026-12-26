// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { untrack } from "svelte";

import { add, onAddPage } from "./addition.svelte";
import { androidImport } from "./android";
import type { Locale } from "./i18n/index.svelte";
import { parseMagnet } from "./magnet";

/** A file supplied through the native picker, a drop, or application launch, or a
 * magnet URI supplied at launch. The desktop reads torrent files and hands their
 * contents to the page in Base64. */
type DesktopItem =
  | {
      kind: "file";
      name: string;
      contents: string;
      /** `false` for a dropped file not named as a torrent file, which the application
       * does not read: only the add page shows it, to say it cannot be added. */
      torrent?: boolean;
    }
  | { kind: "androidFile"; handle: string }
  | { kind: "magnet"; uri: string };

declare global {
  interface Window {
    /** What the desktop application has handed over and the page has not opened, which
     * waits there until the page has loaded and is signed in. */
    torrplayInbox?: DesktopItem[];
    __TORRPLAY_SET_LANGUAGE__?: (locale: Locale) => void;
    __TORRPLAY_PICK_TORRENT__?: (
      filterName: string,
    ) => Promise<Extract<DesktopItem, { kind: "file" }> | null>;
  }
}

/** Says the inbox has something new. */
const ARRIVED = "torrplay-inbox";
/** Says whether a torrent file is being dragged over the window, in `detail`: the
 * application's own drop handling leaves the page no drag events. */
const DRAGGING = "torrplay-dragging";

export function fileOf(name: string, contents: string): File {
  const bytes = Uint8Array.from(atob(contents), (character) => character.charCodeAt(0));
  return new File([bytes], name, { type: "application/x-bittorrent" });
}

/** Opens the newest item in the inbox on the add page, which shows one at a time. */
function openInbox(): void {
  const item = window.torrplayInbox?.at(-1);
  window.torrplayInbox = [];
  if (item?.kind === "file") {
    if (item.torrent === false && !onAddPage()) return;
    add({ kind: "file", file: fileOf(item.name, item.contents) });
  } else if (item?.kind === "androidFile") {
    add({ kind: "file", file: androidImport(item.handle) });
  } else if (item?.kind === "magnet") {
    const magnet = parseMagnet(item.uri);
    add(magnet ? { kind: "magnet", magnet } : { kind: "invalidMagnet" });
  }
}

/** Follows the desktop application until the returned function is called, starting
 * with what already waits. In a browser, nothing ever arrives. */
export function followDesktop(dragging: (active: boolean) => void): () => void {
  const dragged = (event: Event) => dragging((event as CustomEvent<boolean>).detail);
  window.addEventListener(ARRIVED, openInbox);
  window.addEventListener(DRAGGING, dragged);
  // What it opens is no part of a caller's effect.
  untrack(openInbox);
  return () => {
    window.removeEventListener(ARRIVED, openInbox);
    window.removeEventListener(DRAGGING, dragged);
  };
}
