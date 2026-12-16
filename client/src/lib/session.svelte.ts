// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { createHttp } from "./api/http";
import { demo } from "./routes";
import { readStored, removeStored, writeStored } from "./storage";

const KEY = "torrplay.access-token";
const REVOKE_WAIT_MS = 3000;
interface Credential {
  secret: string;
  id: string;
}
let generation = 0;

function loadCredential(): Credential | undefined {
  const value = !demo && readStored(KEY);
  if (!value) return;
  try {
    const token = JSON.parse(value) as Partial<Credential> | null;
    if (
      typeof token?.secret === "string" &&
      token.secret &&
      typeof token.id === "string" &&
      token.id
    )
      return { secret: token.secret, id: token.id };
  } catch {
    // A damaged record cannot identify the credential to revoke.
  }
  removeStored(KEY);
  return;
}

const initial = loadCredential();

export function beginSignIn() {
  session.signingOut = false;
  const attempt = ++generation;
  return {
    cancel() {
      if (generation === attempt) generation++;
    },
    accept(token: Credential) {
      if (attempt === generation) {
        signIn(token);
        return true;
      }
      // Issuance may have committed already. Only use the abandoned credential.
      if (!demo && token.secret !== session.token) void revoke(token);
      return false;
    },
  };
}

// A 401 belongs to this revocation. The normal unauthorized handler would
// sign out a second time and erase the independent playback warning.
async function revoke({ secret, id }: Credential): Promise<boolean> {
  const http = createHttp({
    baseUrl: window.location.origin,
    token: () => secret,
    unauthorized: () => {},
  });
  const controller = new AbortController();
  const deadline = setTimeout(() => controller.abort(), REVOKE_WAIT_MS);
  try {
    const { response } = await http.DELETE("/api/v1/access-tokens/{access_token_id}", {
      params: { path: { access_token_id: id } },
      signal: controller.signal,
    });
    return response.status === 204;
  } catch {
    return false;
  } finally {
    clearTimeout(deadline);
  }
}

export function beginSignOut(remote: boolean) {
  // Native invalidation may outlive the sign-in that requested it.
  const current = ++generation;
  session.signingOut = true;
  const { token: secret, tokenId: id } = session;
  return async (playbackUnconfirmed: boolean) => {
    if (generation !== current) return false;
    const revocationUnconfirmed = !!secret && !demo && (!id || !(await revoke({ secret, id })));
    if (generation !== current) return false;
    signOut(remote ? { revocationUnconfirmed, playbackUnconfirmed } : undefined);
    return true;
  };
}

interface SignOutWarnings {
  revocationUnconfirmed: boolean;
  playbackUnconfirmed: boolean;
}

/** The signed-in access token, if any. Without a password the API needs
 * none, so a session without one is normal. */
export const session = $state<{
  token: string | undefined;
  tokenId: string | undefined;
  signingOut: boolean;
  signOutWarnings: SignOutWarnings | undefined;
}>({
  token: initial?.secret,
  tokenId: initial?.id,
  signingOut: false,
  signOutWarnings: undefined,
});

/** Keeps an access token, by its secret and ID, for this device. */
export function signIn(token: Credential): void {
  generation++;
  session.signingOut = false;
  session.signOutWarnings = undefined;
  session.token = token.secret;
  session.tokenId = token.id;
  if (demo) return;
  writeStored(KEY, JSON.stringify({ secret: token.secret, id: token.id }));
}

/** Forgets the access token, as when the API no longer accepts it. */
export function signOut(warnings?: SignOutWarnings): void {
  generation++;
  session.signingOut = false;
  forgetCredential(warnings);
}

// A poll can see a revoked token before the DELETE reply arrives. Forget it
// immediately while letting that sign-out finish reporting both outcomes.
export function rejectCredential(): void {
  if (!session.signingOut) generation++;
  forgetCredential();
}

function forgetCredential(warnings?: SignOutWarnings): void {
  // Another tab can replace the shared login while this tab waits for a reply.
  const departing = session.token;
  const id = session.tokenId;
  session.token = undefined;
  session.tokenId = undefined;
  session.signOutWarnings = warnings;
  if (demo || !departing) return;
  const stored = loadCredential();
  if (stored?.secret === departing && stored.id === id) removeStored(KEY);
}
