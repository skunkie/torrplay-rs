// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { CheckpointRejected } from "../android";
import { PRELOAD_SECONDS } from "../backend";
import type { PlaybackPreload } from "./preload.svelte";

interface WriterSaves {
  latest?: Promise<boolean>;
  pending: number;
  rejected: boolean;
  needsFinal: boolean;
}

/** One owner for the app, including trips through the library. Native saves
 * and preload deletion can outlive the entire watch route. */
export class AndroidPlaybackSession {
  #pending = new Set<Promise<void>>();
  // Native owns durable receipts. Keep only the outgoing file for prompt
  // recovery. If another file displaces it, consult native on later launches.
  #unconfirmed: { path: string; outgoing: boolean } | undefined;
  #checkDestination = false;
  #warning = false;
  #recovering = false;
  #writers = new Map<string, WriterSaves>();
  #releases = new Map<PlaybackPreload, number>();
  #visibility = 0;
  #attachment = 0;

  get visibility() {
    return this.#visibility;
  }

  #pause: (() => void) | undefined;

  // WatchSession loads lazily. Home must invalidate a pending Play even
  // when no player has mounted yet to observe the transition.
  trackVisibility(clearIntent: () => void) {
    const changed = () => {
      if (!document.hidden) return;
      this.#visibility++;
      clearIntent();
      this.#pause?.();
    };
    document.addEventListener("visibilitychange", changed);
    changed();
    return () => document.removeEventListener("visibilitychange", changed);
  }

  observe(pause: () => void) {
    this.#pause = pause;
    if (document.hidden) pause();
    return () => {
      if (this.#pause === pause) this.#pause = undefined;
    };
  }

  current(epoch: number) {
    return epoch === this.#visibility && !document.hidden;
  }

  // An Android snapshot only supplies a writer after replaying the journal
  // for that exact profile and file. A different episode cannot clear it.
  writer(
    path: string,
    save: (
      position: number,
      duration: number,
      final: boolean,
      journalOnly?: boolean,
      replay?: boolean,
    ) => Promise<boolean>,
    suspend: () => void,
  ) {
    this.#writers.delete(path);
    if (this.#unconfirmed?.path === path) this.#unconfirmed = undefined;
    const writer: WriterSaves = { pending: 0, rejected: false, needsFinal: false };
    let state: "active" | "journal" | "unknown" | "stopped" = "active";
    const write = (position: number, duration: number, final: boolean, replay = false) => {
      // A skipped periodic sample while suspended still needs journaling on close.
      writer.needsFinal = !final && state !== "stopped";
      if (state === "stopped" || (state !== "active" && !final)) return;
      // A missing receipt may mean native never suspended this writer.
      // Keep accepting final samples without restarting remote writes.
      const work = replay
        ? save(position, duration, final, state === "unknown", true)
        : state === "unknown"
          ? save(position, duration, true, true)
          : save(position, duration, final);
      this.#track(writer, work, path, (reason) => {
        state = reason;
        suspend();
      });
    };
    return Object.assign(write, { needsFinalSave: () => writer.needsFinal && state !== "stopped" });
  }

  // A failed DELETE may have reached the server. Keep the original ID for
  // retry only until a full preload lifetime has passed since the failure.
  #expireReleases() {
    const now = performance.now();
    for (const [preload, until] of this.#releases) {
      if (now >= until) this.#releases.delete(preload);
    }
  }

  reattached() {
    this.#attachment++;
    this.#expireReleases();
    for (const preload of this.#releases.keys()) this.release(preload);
  }

  release(preload: PlaybackPreload) {
    const attachment = this.#attachment;
    this.#expireReleases();
    const pending = preload
      .release()
      .then(
        () => {
          this.#releases.delete(preload);
        },
        () => {
          if (!this.#releases.has(preload))
            this.#releases.set(preload, performance.now() + PRELOAD_SECONDS * 1000);
          // The old bridge can reject a DELETE after the new one is ready.
          if (attachment !== this.#attachment) this.release(preload);
        },
      )
      .finally(() => this.#pending.delete(pending));
    this.#pending.add(pending);
  }

  #track(
    writer: WriterSaves,
    work: Promise<boolean>,
    path: string,
    suspend: (reason: "journal" | "unknown" | "stopped") => void,
  ) {
    this.#writers.set(path, writer);
    writer.latest = work;
    writer.pending++;
    const current = () => this.#writers.get(path) === writer && !writer.rejected;
    const failed = (journaled: boolean, rejected = false) => {
      // Rejection ends the writer, including any newer sample already
      // queued behind this PUT. A new snapshot has its own writer.
      if (!current() || (!rejected && writer.latest !== work)) return;
      // A lost final receipt still needs a journal-only retry on close.
      if (!journaled && !rejected) writer.needsFinal = true;
      writer.rejected = rejected;
      if (rejected) {
        this.#warning = true;
        if (this.#unconfirmed?.path === path) this.#unconfirmed = undefined;
      } else {
        const previous = this.#unconfirmed;
        if (previous && previous.path !== path) {
          this.#warning ||= previous.outgoing;
          this.#checkDestination = true;
        }
        this.#unconfirmed = { path, outgoing: true };
      }
      suspend(rejected ? "stopped" : journaled ? "journal" : "unknown");
    };
    const pending = work
      .then(
        (confirmed) => {
          if (!confirmed) failed(true);
          else if (current() && writer.latest === work) {
            writer.needsFinal = false;
            if (this.#unconfirmed?.path === path) this.#unconfirmed = undefined;
          }
        },
        (error: unknown) => failed(false, error instanceof CheckpointRejected),
      )
      .finally(() => {
        writer.pending--;
        if (!writer.pending && this.#writers.get(path) === writer) this.#writers.delete(path);
        this.#pending.delete(pending);
      });
    this.#pending.add(pending);
  }

  // Cancel this launch. Only an explicit later launch may use the result.
  // A rejected journal write has no receipt to recover this way.
  async recover(replay: (path: string) => Promise<boolean>) {
    const entry = this.#unconfirmed;
    if (!entry || this.#recovering) return;
    this.#recovering = true;
    try {
      if ((await replay(entry.path)) && this.#unconfirmed === entry) this.#unconfirmed = undefined;
    } finally {
      this.#recovering = false;
    }
  }

  async settled(
    handoff = false,
    destination?: string | null,
    onProgressBlocked?: () => void,
    verify?: (path: string) => Promise<boolean>,
  ) {
    while (this.#pending.size) await Promise.all(this.#pending);
    this.#expireReleases();
    if (handoff && this.#releases.size) {
      for (const preload of this.#releases.keys()) this.release(preload);
      while (this.#pending.size) await Promise.all(this.#pending);
    }
    const entry = this.#unconfirmed;
    const blocked =
      this.#warning ||
      (entry &&
        (!handoff || entry.outgoing || destination === undefined || entry.path === destination));
    if (handoff) {
      this.#warning = false;
      if (entry) entry.outgoing = false;
    }
    if (
      blocked ||
      (handoff && destination && this.#checkDestination && !(await verify?.(destination)))
    ) {
      onProgressBlocked?.();
      return false;
    }
    return this.#releases.size === 0;
  }
}
