// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { SvelteSet } from "svelte/reactivity";

import { readStored, removeStored, writeStored } from "../storage";

const key = "torrplay.android.promotions";
const completeKey = key + ".complete";
// One batch shares the bridge with interactive requests. Match the native
// journal's 64-entry capacity and bound the input before parsing it.
const capacity = 64;
const batchSize = 8;
const maxLength = capacity * 160;

export class AndroidPromotions {
  #pending = new Map<string, string>();
  #attempts = new Map<string, Promise<void>>();
  #failed = new SvelteSet<string>();
  #complete = false;
  #revision = 0;
  #turn = 0;
  #notify: (id: string, hash: string, uncertain: boolean) => Promise<boolean>;

  constructor(
    enabled: boolean,
    notify: (id: string, hash: string, uncertain: boolean) => Promise<boolean>,
  ) {
    this.#notify = notify;
    if (enabled) this.#load();
  }

  #load() {
    this.#complete = readStored(completeKey) === "1";
    try {
      const raw = readStored(key) ?? "[]";
      if (raw.length > maxLength) return this.#invalidate();
      const saved: unknown = JSON.parse(raw);
      if (!Array.isArray(saved)) return this.#invalidate();
      for (const pair of saved) {
        if (
          !Array.isArray(pair) ||
          pair.length !== 2 ||
          !pair.every((value) => typeof value === "string" && /^[\w-]{1,64}$/.test(value)) ||
          this.#pending.size >= capacity
        )
          return this.#invalidate();
        this.#pending.set(pair[0], pair[1]);
        this.#failed.add(pair[0]);
      }
    } catch {
      this.#invalidate();
    }
  }

  get failed() {
    return this.#failed.size > 0;
  }
  get pending() {
    return this.#pending.size > 0;
  }
  get revision() {
    return this.#revision;
  }

  guard() {
    return {
      pendingPromotions: this.pending
        ? Object.fromEntries(Array.from(this.#pending.values(), (hash) => [hash, true]))
        : undefined,
      uncertainPromotions: !this.#complete || undefined,
    };
  }

  // Removing a positive marker works even at quota. On reload native can
  // still guard conflicting journal entries without trusting a partial list.
  #invalidate() {
    this.#complete = false;
    removeStored(completeKey);
    this.#failed.add("");
  }

  journalClear(revision: number) {
    if (revision !== this.#revision || this.pending || this.#attempts.size) return;
    removeStored(key);
    if (readStored(key) !== undefined) return;
    writeStored(completeKey, "1");
    this.#complete = readStored(completeKey) === "1";
    if (this.#complete) this.#failed.delete("");
  }

  #store() {
    const value = this.pending ? JSON.stringify([...this.#pending]) : undefined;
    if (value) writeStored(key, value);
    else removeStored(key);
    if (readStored(key) !== value) this.#invalidate();
  }

  async promoted(id: string, hash: string) {
    this.#revision++;
    if (!this.#pending.has(id)) {
      if (this.#pending.size >= capacity) {
        this.#invalidate();
        // A full retry journal must not undo a successful library change.
        if (this.#attempts.size < batchSize) await this.#attempt(id, hash);
        return;
      }
      this.#pending.set(id, hash);
      this.#store();
    }
    if (this.#attempts.size < batchSize) await this.#attempt(id, hash);
    else this.#failed.add(id);
  }

  #attempt(id: string, hash: string) {
    const current = this.#attempts.get(id);
    if (current) return current;
    // A newer registration must not claim the older one's temporary
    // checkpoints while a previous notification is still outstanding.
    for (const [earlier, value] of this.#pending) {
      if (earlier === id) break;
      if (value === hash) {
        if (this.#pending.has(id)) this.#failed.add(id);
        return Promise.resolve();
      }
    }
    const attempt = this.#notify(id, hash, !this.#complete).then((ok) => {
      this.#attempts.delete(id);
      if (!this.#pending.has(id)) return;
      if (!ok) {
        this.#failed.add(id);
        return;
      }
      this.#pending.delete(id);
      this.#failed.delete(id);
      this.#store();
    });
    this.#attempts.set(id, attempt);
    return attempt;
  }

  async retry() {
    const work: Promise<void>[] = [];
    // Rotate the retry cursor, preserving insertion order across failures.
    const entries = [...this.#pending];
    for (let i = 0; i < entries.length && work.length < batchSize; i++) {
      const next = entries[this.#turn % entries.length];
      if (!next) break;
      const [id, hash] = next;
      this.#turn = (this.#turn + 1) % entries.length;
      if (this.#attempts.size < batchSize || this.#attempts.has(id))
        work.push(this.#attempt(id, hash));
    }
    await Promise.all(work);
  }
}
