// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { ApiError } from "./api/http";
import { errorsOf } from "./backend";
import { failureMessage, localizedDetail, t } from "./i18n/index.svelte";

/** Resolve the current labels at render time. Corrected fields stay clear
 * when the language changes, without repeating the failed submission. */
export class FormErrors {
  #labels: () => Record<string, { label: string }>;
  #refusal = $state.raw<{ cause: unknown }>();
  #cleared = $state.raw<string[]>([]);

  constructor(labels: () => Record<string, { label: string }>) {
    this.#labels = labels;
  }

  report(cause: unknown, alreadyEdited: string[] = []) {
    this.#refusal = { cause };
    this.#cleared = alreadyEdited;
  }

  clear(key?: string) {
    if (key === undefined) {
      this.#refusal = undefined;
      this.#cleared = [];
    } else if (this.fields[key]) {
      this.#cleared = [...this.#cleared, key];
    }
  }

  #messages = $derived.by(() => {
    const fields: Record<string, string> = {};
    let general: string | undefined;
    if (this.#refusal) {
      const { cause } = this.#refusal;
      const errors = cause instanceof ApiError ? errorsOf(cause) : [];
      if (!errors.length) general = failureMessage(cause);
      const labels = this.#labels();
      for (const { pointer, detail } of errors) {
        // A pointer can also identify a list item, such as /categories/1.
        const key = pointer?.split("/")[1];
        const field = key && Object.hasOwn(labels, key) ? labels[key] : undefined;
        if (!key || !field) general ??= localizedDetail(detail, t().common.invalidForm);
        else if (!this.#cleared.includes(key))
          fields[key] ??= localizedDetail(detail, t().common.invalidField(field.label));
      }
    }
    return { fields, general };
  });

  get fields() {
    return this.#messages.fields;
  }
  get general() {
    return this.#messages.general;
  }
}
