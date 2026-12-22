// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import type { Progress } from "../backend";

/** Where playback stands: the position and the file's duration, both in
 * seconds. */
export interface Sample {
  position: number;
  duration: number;
}

/** How often progress is saved while a file plays. */
const SAVE_INTERVAL_MS = 10_000;

/** Where to start playing a file with `progress`: its saved position, or
 * the start when it has none or was viewed to the end. */
export function startPosition(progress: Progress | undefined): number {
  if (!progress || (progress.viewed && progress.position_seconds === 0)) return 0;
  return progress.position_seconds;
}

/** Decides when playback's position is saved: every `intervalMs` while it
 * plays, and at once on `flush`, as when playback pauses, ends, or the page
 * closes. Saves require a known duration. Closing can resubmit an unchanged
 * position if the previous save is still pending. The closing flag lets
 * the request outlive the page. */
export class ProgressSaver {
  #save: (sample: Sample, closing: boolean) => void;
  #intervalMs: number;
  #now: () => number;
  #saved: number;
  #savedAt: number;

  /** `startAt` is the position playback starts from, which needs no save. */
  constructor(
    save: (sample: Sample, closing: boolean) => void,
    startAt: number,
    intervalMs = SAVE_INTERVAL_MS,
    now: () => number = Date.now,
  ) {
    this.#save = save;
    this.#intervalMs = intervalMs;
    this.#now = now;
    this.#saved = startAt;
    this.#savedAt = now();
  }

  /** Playback reached `sample`; saves when the interval has passed. */
  played(sample: Sample): void {
    if (this.#now() - this.#savedAt >= this.#intervalMs) this.flush(sample, false);
  }

  /** Flush a changed position or finalize a pending save on close. */
  flush(sample: Sample, closing: boolean, pending = false): void {
    const { position, duration } = sample;
    if (
      !Number.isFinite(duration) ||
      duration < 0.0005 ||
      duration > 1_000_000 ||
      !Number.isFinite(position) ||
      position < 0
    )
      return;
    this.#savedAt = this.#now();
    // Promote an unconfirmed periodic sample to a durable final save even
    // if no time elapsed between pausing and leaving the page.
    if (position === this.#saved && !(closing && pending)) return;
    this.#saved = position;
    // The contract takes positions to the millisecond within the duration.
    const round = (seconds: number) => Math.round(seconds * 1000) / 1000;
    this.#save(
      { position: round(Math.min(position, duration)), duration: round(duration) },
      closing,
    );
  }
}
