// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { android, discardImport, pickAndroidTorrent } from "./android";
import { type Magnet, parseMagnet } from "./magnet";
import { leaveFor, location, navigate } from "./navigation.svelte";
import { addPath, match, pagePath } from "./routes";

/** What is being added: a torrent file, or a magnet URI. */
export type AdditionSource = { kind: "file"; file: File } | { kind: "magnet"; magnet: Magnet };

/** What the add page is showing. It lives here because a file can be dropped
 * on any page, and a file cannot travel in a URL. */
export const addition = $state<{ source: AdditionSource | undefined; invalidMagnet: boolean }>({
  source: undefined,
  invalidMagnet: false,
});

/** Opens the add page with `source`, if the page shown lets it. */
export function add(item: AdditionSource | { kind: "invalidMagnet" }): void {
  const source = item.kind === "invalidMagnet" ? undefined : item;
  leaveFor(
    addPath,
    () => {
      const prior = addition.source;
      if (prior?.kind === "file" && (source?.kind !== "file" || prior.file !== source.file))
        discardImport(prior.file);
      addition.source = source;
      addition.invalidMagnet = item.kind === "invalidMagnet";
      navigate(addPath);
    },
    () => {
      if (
        source?.kind === "file" &&
        (addition.source?.kind !== "file" || addition.source.file !== source.file)
      )
        discardImport(source.file);
    },
  );
}

/** Whether the add page is the page shown. */
export function onAddPage(): boolean {
  return match(pagePath(location.path))?.name === "add";
}

export function clearAddition(): void {
  if (addition.source?.kind === "file") discardImport(addition.source.file);
  addition.source = undefined;
  addition.invalidMagnet = false;
}

/** Whether `file` could be a torrent file: a download's name and type may say
 * nothing, and the server has the last word, so only a type naming something else,
 * as a screenshot's does, tells it is not. */
function mayBeTorrentFile(file: File): boolean {
  return (
    /\.torrent$/i.test(file.name) ||
    ["", "application/octet-stream", "application/x-bittorrent"].includes(file.type)
  );
}

/** Opens the add page with the torrent file or magnet URI `transfer` holds,
 * as dropping or pasting gives one. Returns whether it held one. No other page is
 * left for a file that cannot be one; the add page takes any, and says why not. */
export function addFromTransfer(transfer: DataTransfer): boolean {
  const files = Array.from(transfer.files);
  const file = onAddPage() ? files[0] : files.find(mayBeTorrentFile);
  if (file) {
    // DataTransfer supplies no content URI. Let Android grant access to
    // the selected document without reading the file into the WebView.
    if (android) void pickAndroidTorrent().catch(() => navigate(addPath));
    else add({ kind: "file", file });
    return true;
  }
  const magnet = parseMagnet(transfer.getData("text/plain"));
  if (magnet) {
    add({ kind: "magnet", magnet });
    return true;
  }
  return false;
}
