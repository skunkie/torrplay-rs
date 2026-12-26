// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { CheckpointRejected } from "../android";
import { PRELOAD_SECONDS } from "../backend";
import type { PlaybackPreload } from "./preload.svelte";

interface WriterSaves {
  latest?: Promise<boolean>;
  pending: number;
  rejected: boolean;
}

/** One owner for the app, including trips through the library. Native saves
 * and preload deletion can outlive the entire watch route. */
export class AndroidPlaybackSession {
  #pending = new Set<Promise<void>>();
  #unconfirmed = new Map<string, { rejected: boolean; recovering: boolean; outgoing: boolean }>();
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
    ) => Promise<boolean>,
    suspend: () => void,
  ) {
    this.#writers.delete(path);
    this.#unconfirmed.delete(path);
    const writer: WriterSaves = { pending: 0, rejected: false };
    let state: "active" | "journal" | "unknown" | "stopped" = "active";
    return (position: number, duration: number, final: boolean) => {
      if (state === "stopped" || (state !== "active" && !final)) return;
      // A missing receipt may mean native never suspended this writer.
      // Keep accepting final samples without restarting remote writes.
      const work =
        state === "unknown"
          ? save(position, duration, true, true)
          : save(position, duration, final);
      this.#track(writer, work, path, (reason) => {
        state = reason;
        suspend();
      });
    };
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
      writer.rejected = rejected;
      this.#unconfirmed.set(path, { rejected, recovering: false, outgoing: true });
      suspend(rejected ? "stopped" : journaled ? "journal" : "unknown");
    };
    const pending = work
      .then(
        (confirmed) => {
          if (!confirmed) failed(true);
          else if (current() && writer.latest === work) this.#unconfirmed.delete(path);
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
    for (const [path, entry] of this.#unconfirmed) {
      if (entry.rejected || entry.recovering) continue;
      entry.recovering = true;
      try {
        if ((await replay(path)) && this.#unconfirmed.get(path) === entry)
          this.#unconfirmed.delete(path);
      } finally {
        entry.recovering = false;
      }
    }
  }

  async settled(handoff = false, destination?: string | null, onProgressBlocked?: () => void) {
    while (this.#pending.size) await Promise.all(this.#pending);
    this.#expireReleases();
    if (handoff && this.#releases.size) {
      for (const preload of this.#releases.keys()) this.release(preload);
      while (this.#pending.size) await Promise.all(this.#pending);
    }
    let ready = this.#releases.size === 0;
    for (const [path, entry] of this.#unconfirmed) {
      if (!handoff || entry.outgoing || destination === undefined || path === destination) {
        onProgressBlocked?.();
        ready = false;
      }
      if (!handoff) continue;
      // A rejected write cancels this handoff. There is no receipt to
      // wait on forever, especially after the original profile is deleted.
      // Native snapshots still resolve any lost reply before issuing a writer.
      if (entry.rejected) this.#unconfirmed.delete(path);
      else entry.outgoing = false;
    }
    return ready;
  }
}
