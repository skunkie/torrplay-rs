// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { ApiError } from "../api/http";
import { type Backend, type Preload, PRELOAD_SECONDS } from "../backend";
import { poll } from "../poll";

/** How often the player checks a preload that has yet to finish. */
const POLL_MS = 500;
const PRELOAD_CREATION_MS = 10_000;

/** Where playback that resumes at `seconds` of `duration` seconds reads in a
 * file of `size` bytes, as nearly as its length tells, or `undefined` for
 * playback from the start. */
export function resumeOffset(seconds: number, duration: number, size: number): number | undefined {
  if (
    !Number.isFinite(seconds) ||
    !Number.isFinite(duration) ||
    seconds <= 0 ||
    duration <= 0 ||
    size <= 0
  )
    return undefined;
  return Math.min(Math.floor((seconds / duration) * size), size - 1);
}

/** The preload that plays a file: it runs until the preload is ready or can
 * no longer help, and playback then starts either way, since a player can
 * still read the file without it. */
export class PlaybackPreload {
  /** The preload as last read, or `undefined` before it is created. */
  current = $state<Preload>();
  /** Whether playback may start. */
  settled = $state(false);

  #backend: Backend;
  #torrentId: string;
  #fileId: string;
  #stopPolling: (() => void) | undefined;
  #closed = false;
  #starting: Promise<void>;
  #cancelled: Promise<void> | undefined;
  #uncertainUntil = 0;
  #bounded: boolean;
  #deadline: ReturnType<typeof setTimeout> | undefined;
  #resolveWait!: () => void;
  readonly waiting = new Promise<void>((resolve) => (this.#resolveWait = resolve));

  constructor(
    backend: Backend,
    torrentId: string,
    fileId: string,
    offset: number | Promise<number | undefined> | undefined,
    bounded = false,
  ) {
    this.#backend = backend;
    this.#torrentId = torrentId;
    this.#fileId = fileId;
    this.#bounded = bounded;
    if (bounded) this.#deadline = setTimeout(() => this.#settle(), PRELOAD_CREATION_MS);
    this.#starting = this.#start(offset);
  }

  /** Starts playback without waiting for the rest of the preload, which
   * goes on for the player's benefit. */
  skip(): void {
    this.#settle();
  }

  /** Stops reading progress, and cancels a preload nothing will play. */
  destroy(): void {
    this.#closed = true;
    this.#stopPolling?.();
    if (!this.settled) void this.#cancel().catch(() => {});
  }

  /** Cancels even after skipping or settling, including when creation replies late. */
  abandon(): void {
    this.#closed = true;
    this.#settle();
    void this.#starting.then(() => this.#cancel()).catch(() => {});
  }

  /** A handoff cancels even a settled preload and waits for the release. */
  async release(): Promise<void> {
    this.#closed = true;
    this.#stopPolling?.();
    await this.#starting;
    if (performance.now() < this.#uncertainUntil) throw new Error("Preload creation unconfirmed");
    await this.#cancel();
  }

  #cancel(): Promise<void> {
    if (!this.current) return Promise.resolve();
    this.#cancelled ??= this.#backend
      .deletePreload(this.#torrentId, this.#fileId, this.current.id)
      .catch((error: unknown) => {
        if (error instanceof ApiError && error.status === 404) return;
        // Share concurrent requests, but let a later handoff retry a failed
        // deletion with the original preload ID after reattachment.
        this.#cancelled = undefined;
        throw error;
      });
    return this.#cancelled;
  }

  async #start(offset: number | Promise<number | undefined> | undefined): Promise<void> {
    try {
      const position = typeof offset === "object" ? await offset : offset;
      if (this.#closed) return;
      let created: Preload;
      try {
        created = await this.#backend.createPreload(this.#torrentId, this.#fileId, position);
      } catch (error) {
        // A lost response can hide a committed preload with no ID to delete.
        // A definitive client error means the server declined the operation.
        if (!(
          error instanceof ApiError &&
          error.status >= 400 &&
          error.status < 500 &&
          error.status !== 408
        ))
          this.#uncertainUntil = performance.now() + PRELOAD_SECONDS * 1000;
        this.#settle();
        return;
      }
      this.current = created;
      if (this.#closed) {
        this.destroy();
        return;
      }
      // Playing already, as Play now does: nothing waits for its progress.
      if (this.settled || this.#observe(created)) return;
      if (this.#bounded) {
        clearTimeout(this.#deadline);
        const remaining = Date.parse(created.expires_at) - Date.now();
        if (!(remaining > 0)) {
          this.#settle();
          return;
        }
        this.#deadline = setTimeout(
          () => this.#settle(),
          Math.min(remaining, PRELOAD_SECONDS * 1000),
        );
      }
      this.#stopPolling = poll(() => this.#read(created.id), POLL_MS);
    } catch {
      this.#settle();
    }
  }

  async #read(id: string): Promise<void> {
    try {
      const read = await this.#backend.getPreload(this.#torrentId, this.#fileId, id);
      if (this.#closed || this.settled) return;
      this.current = read;
      this.#observe(read);
    } catch {
      this.#settle();
    }
  }

  /** Settles when `preload` has done all it can; returns whether it has. */
  #observe(preload: Preload): boolean {
    const over = preload.state !== "queued" && preload.state !== "downloading";
    if (over) this.#settle();
    return over;
  }

  #settle(): void {
    clearTimeout(this.#deadline);
    this.settled = true;
    this.#resolveWait();
    this.#stopPolling?.();
  }
}
