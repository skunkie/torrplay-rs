// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { here, location, navigate } from "./navigation.svelte";
import { resetProfiles } from "./profile.svelte";
import { match, pagePath, signInPath } from "./routes";
import { rejectCredential, session } from "./session.svelte";

/** Signs out and asks for the password, coming back here after. */
export function unauthorized(): void {
  if (match(pagePath(location.path))?.name === "signIn" && !session.token) return;
  rejectCredential();
  resetProfiles();
  if (match(pagePath(location.path))?.name !== "signIn") {
    navigate(`${signInPath}?${new URLSearchParams({ next: here() })}`);
  }
}
