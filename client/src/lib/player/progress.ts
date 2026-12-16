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

/** Only samples the service can commit may become checkpoint predecessors. */
export function validSample({ position, duration }: Sample): boolean {
  return (
    Number.isFinite(duration) &&
    Math.round(duration * 1000) > 0 &&
    duration <= 1_000_000 &&
    Number.isFinite(position) &&
    position >= 0 &&
    position <= duration
  );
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
 * closes. Nothing is saved until the duration is known or while the
 * position has not moved since the last save. `save` is told whether the
 * page is closing, so its request can outlive the page. */
export class ProgressSaver {
  #save: (sample: Sample, closing: boolean, pagehide?: boolean) => Promise<void> | void;
  #intervalMs: number;
  #now: () => number;
  #saved: number;
  #savedAt: number;
  #pending: Promise<void> | undefined;

  /** `startAt` is the position playback starts from, which needs no save. */
  constructor(
    save: (sample: Sample, closing: boolean, pagehide?: boolean) => Promise<void> | void,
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

  /** Saves `sample` now. Retry an unconfirmed checkpoint on close or handoff. Pagehide
   * also repeats an in-flight save before the document disappears. */
  flush(sample: Sample, closing: boolean, pagehide?: boolean, retryUnconfirmed = false): void {
    const { position, duration } = sample;
    if (
      !Number.isFinite(position) ||
      !validSample({ position: Math.min(position, duration), duration })
    )
      return;
    this.#savedAt = this.#now();
    if (position === this.#saved && !(pagehide && this.#pending) && !retryUnconfirmed) return;
    this.#saved = position;
    // The contract takes positions to the millisecond within the duration.
    const round = (seconds: number) => Math.round(seconds * 1000) / 1000;
    const rounded = { position: round(Math.min(position, duration)), duration: round(duration) };
    const pending = this.#save(rounded, closing, pagehide);
    this.#pending = pending ?? undefined;
    const clear = () => {
      if (this.#pending === pending) this.#pending = undefined;
    };
    void pending?.then(clear, clear);
  }
}
