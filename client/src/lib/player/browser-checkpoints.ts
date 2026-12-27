// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { ApiError } from "../api/http";
import { CHECKPOINT_TIMEOUT_MS } from "../api/timeouts";
import type { Backend, Progress } from "../backend";
import type { Sample } from "./progress";

const MAX_OUTSTANDING = 64;
const REMOVAL_CHECKS = 4;

function removed(cause: unknown) {
  return cause instanceof ApiError && cause.confirms(404, "not-found");
}

// Match the server's integer millisecond comparison at exactly 90%.
function reachedEnd(sample: Sample) {
  return Math.round(sample.position * 1000) * 10 >= Math.round(sample.duration * 1000) * 9;
}

interface Save extends Sample {
  keepalive: boolean;
}

interface Entry {
  profile: string;
  torrent: string;
  hash: string;
  file: string;
  temporary: boolean;
  revision: string;
  viewed: boolean;
  queue: Save[];
  outstanding?: { sample: Save; id: string };
  active?: Promise<void>;
}

interface Writer {
  progress: Progress | null;
  suspended: boolean;
  close(): void;
  save(sample: Sample, keepalive: boolean, replay?: boolean): void;
}

// One journal per app, independent of watch routes. Browser shutdown is
// best effort. Never persist credentials or evict an uncertain receipt.
export class BrowserCheckpoints {
  #entries = new Set<Entry>();
  // A live writer can be promoted even between saves, when it has
  // nothing in the journal. Closing it leaves pending receipts intact.
  #live = new Set<Entry>();
  #reads = new Set<Map<Entry, Progress>>();
  #cleanup: Promise<void> | undefined;

  // A deleted profile or persisted registration cannot be reopened to retry
  // its receipt. Check each identity once, sharing a sweep across callers.
  async #releaseRemoved(backend: Backend) {
    const signal = AbortSignal.timeout(CHECKPOINT_TIMEOUT_MS);
    const profiles = new Set<string>();
    const torrents = new Set<string>();
    const pending = [...this.#entries].filter((entry) => !entry.active);
    for (const entry of pending) {
      profiles.add(entry.profile);
      if (!entry.temporary) torrents.add(entry.torrent);
    }
    const probes = [
      ...[...profiles].map((id) => async () => {
        if (await backend.getProfile?.(id, signal).then(() => false, removed)) {
          for (const entry of pending)
            if (!entry.active && entry.profile === id) this.#entries.delete(entry);
        }
      }),
      ...[...torrents].map((id) => async () => {
        if (await backend.getTorrent(id, undefined, signal).then(() => false, removed)) {
          for (const entry of pending)
            if (!entry.active && entry.torrent === id && !entry.temporary)
              this.#entries.delete(entry);
        }
      }),
    ].values();
    const check = async () => {
      for (const probe of probes) {
        if (signal.aborted || this.#entries.size < MAX_OUTSTANDING) return;
        await probe();
      }
    };
    await Promise.all(Array.from({ length: REMOVAL_CHECKS }, check));
  }

  promoted(torrent: string, hash: string) {
    for (const entry of [...this.#entries, ...this.#live]) {
      if (entry.temporary && entry.hash === hash) {
        entry.torrent = torrent;
        entry.temporary = false;
      }
    }
  }

  async #submit(
    backend: Backend,
    entry: Entry,
    sample: Save,
    id: string,
    retry: boolean,
  ): Promise<Progress | undefined> {
    try {
      const saved = await backend.setProgress(
        entry.profile,
        entry.torrent,
        entry.file,
        {
          position_seconds: sample.position,
          duration_seconds: sample.duration,
          viewed: entry.viewed,
        },
        {
          checkpoint: { expected_revision: entry.revision, checkpoint_id: id },
          keepalive: sample.keepalive,
        },
      );
      if (!saved.revision) throw new Error("Missing checkpoint revision");
      return saved;
    } catch (error) {
      if (error instanceof ApiError && error.confirms(409, "stale-progress-save")) {
        this.#entries.delete(entry);
      } else if (error instanceof ApiError && error.status === 404) {
        // A missing temporary registration may return under another ID.
        if (
          (await backend.getProfile?.(entry.profile).then(() => false, removed)) ||
          (!entry.temporary &&
            (await backend
              .getTorrent(entry.torrent, undefined, AbortSignal.timeout(CHECKPOINT_TIMEOUT_MS))
              .then(() => false, removed)))
        )
          this.#entries.delete(entry);
      } else if (retry && (!(error instanceof ApiError) || error.status >= 500)) {
        return this.#submit(backend, entry, sample, id, false);
      }
      return undefined;
    }
  }

  // The live player and the next watch use the same drain. A failed
  // request stays ahead of its queued samples until its outcome is known.
  async #drain(backend: Backend, entry: Entry, stop: () => void) {
    try {
      while (entry.outstanding || entry.queue.length) {
        if (!entry.outstanding) {
          const sample = entry.queue.shift();
          if (!sample) break;
          const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) =>
            b.toString(16).padStart(2, "0"),
          ).join("");
          entry.outstanding = { sample, id };
        }
        const { sample, id } = entry.outstanding;
        const saved = await this.#submit(backend, entry, sample, id, true);
        if (!saved?.revision) return stop();
        for (const read of this.#reads) read.set(entry, saved);
        entry.revision = saved.revision;
        entry.viewed = saved.viewed;
        delete entry.outstanding;
      }
      this.#entries.delete(entry);
    } finally {
      delete entry.active;
    }
  }

  async open(
    backend: Backend,
    profile: string,
    torrent: string,
    file: string,
    hash: string,
    retire: () => void,
  ): Promise<Writer> {
    const getSnapshot = backend.progressSnapshot?.bind(backend);
    if (!getSnapshot) throw new Error("Missing snapshot operation");
    const matches = (entry: Entry) =>
      entry.profile === profile &&
      entry.file === file &&
      (entry.torrent === torrent ||
        (snapshot.temporary && entry.temporary && hash && entry.hash === hash));
    // Track receipts only while a snapshot is in flight. A previous
    // episode finishing in the meantime cannot invalidate this file.
    const receipts = new Map<Entry, Progress>();
    this.#reads.add(receipts);
    let snapshot: Awaited<ReturnType<typeof getSnapshot>>;
    const held = () => [...this.#entries].find(matches);
    const raced = () => [...receipts.keys()].some(matches);
    const stopped = (progress = snapshot.progress) => ({
      progress,
      suspended: true,
      save: () => undefined,
      close: () => undefined,
    });
    const read = async () => {
      const result = await getSnapshot(profile, torrent, file);
      // Only the same registration changing retention proves promotion.
      // The observation applies across files and profiles before any retry.
      if (
        !result.temporary &&
        hash &&
        [...this.#entries, ...this.#live, ...receipts.keys()].some(
          (entry) => entry.temporary && entry.torrent === torrent && entry.hash === hash,
        )
      )
        this.promoted(torrent, hash);
      return result;
    };
    try {
      snapshot = await read();
      if (this.#entries.size >= MAX_OUTSTANDING && !held()) {
        this.#cleanup ??= this.#releaseRemoved(backend).finally(() => {
          this.#cleanup = undefined;
        });
        await this.#cleanup;
      }
      const previous = held();
      if (previous || raced()) {
        // A delayed snapshot may have been read before an outgoing save
        // committed, even if the receipt has already cleared its entry.
        if (previous?.active) await previous.active;
        const pending = held();
        if (pending && !pending.active) {
          pending.torrent = torrent;
          if (!snapshot.temporary) pending.temporary = false;
          pending.active = this.#drain(backend, pending, () => undefined);
          await pending.active;
        }
        // A prefix of the queue can commit while its final PUT is still
        // uncertain. Resume at that receipt without authorizing more saves.
        const uncertain = held();
        if (uncertain) return stopped(receipts.get(uncertain));
        receipts.clear();
        snapshot = await read();
        if (held() || raced()) return stopped();
      }
    } finally {
      this.#reads.delete(receipts);
    }
    const entry: Entry = {
      profile,
      torrent,
      file,
      hash,
      temporary: snapshot.temporary,
      revision: snapshot.revision,
      viewed: snapshot.progress?.viewed ?? false,
      queue: [],
    };
    let retired = false;
    let ended = false;
    if (entry.temporary) this.#live.add(entry);
    const close = () => {
      this.#live.delete(entry);
    };
    const stop = () => {
      close();
      retired = true;
      retire();
    };
    return {
      progress: snapshot.progress,
      suspended: false,
      close,
      save: (sample, keepalive, replay = false) => {
        if (retired || (ended && keepalive && sample.position === 0 && !replay)) return;
        // An acknowledgement empties the queue but does not restart playback.
        ended = sample.position === sample.duration;
        if (!entry.active) {
          if (held() || this.#entries.size >= MAX_OUTSTANDING) return stop();
          this.#entries.add(entry);
        }
        // Keep the latest completion ahead of a backward seek. A later
        // completion supersedes both the prior completion and any seek.
        const first = entry.queue[0];
        const preserve = first && reachedEnd(first) && !reachedEnd(sample);
        entry.queue.splice(preserve ? 1 : 0, 2, { ...sample, keepalive });
        entry.active ??= this.#drain(backend, entry, stop);
      },
    };
  }
}
