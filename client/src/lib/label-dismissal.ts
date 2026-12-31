// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { isBackKey } from "./arrows";

// Keyboard focus and pointer hover can show labels from different controls.
// Ask every owner before consuming the key so a second Back can navigate.
const owners = new Set<() => boolean>();

// An open menu or dialog takes priority over background hints. The hints
// themselves use manual popovers and must still be able to coexist.
export function menuOrDialogOpen() {
  return !!document.querySelector("dialog[open], :popover-open:not([data-tooltip-label])");
}

function key(event: KeyboardEvent) {
  if (event.defaultPrevented || !isBackKey(event)) return;
  if (menuOrDialogOpen()) return;
  let dismissed = false;
  for (const dismiss of owners) {
    if (dismiss()) dismissed = true;
  }
  if (!dismissed || (event.key === "Escape" && document.fullscreenElement)) return;
  // Keep the key visible to the player’s inactivity timer.
  event.preventDefault();
}

export function onLabelBack(dismiss: () => boolean) {
  if (!owners.size) window.addEventListener("keydown", key, true);
  owners.add(dismiss);
  return () => {
    owners.delete(dismiss);
    if (!owners.size) window.removeEventListener("keydown", key, true);
  };
}
