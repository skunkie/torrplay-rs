// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

let guard: ((path: string) => boolean) | undefined;

export function hasUnsavedEdits() {
  return guard !== undefined;
}

export function mayLeaveWithoutPrompt(path: string) {
  return !guard || guard(path);
}

/** Protects unsaved edits when following links, moving through client history,
 * or opening a dropped file, until the returned function is called. */
export function guardNavigation(staysInForm: (path: string) => boolean = () => false): () => void {
  guard = staysInForm;
  return () => {
    if (guard === staysInForm) guard = undefined;
  };
}
