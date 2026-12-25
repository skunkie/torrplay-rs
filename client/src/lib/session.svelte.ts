// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { untrack } from "svelte";

import { android, checkStoredAndroidCredential, endAndroidSession } from "./android";
import { createHttp } from "./api/http";
import type { Backend } from "./backend";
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
if (android && initial) {
  checkStoredAndroidCredential(initial.secret, () => {
    if (session.token === initial.secret) rejectCredential();
  });
}

// A timed-out DELETE can still commit after a successful password read.
// In an open library ordinary reads accept a stale token, but Android
// refuses media grants with it. A canceled sign-in changes the attempt
// generation without replacing the credential that needs checking.
let uncertainRemoval: string | undefined;

export async function readPassword(backend: Backend) {
  const id = untrack(() => session.tokenId);
  const password = await backend.getPassword();
  if (android && !password && id && id === session.tokenId) rejectCredential();
  return password;
}

export async function recheckPasswordRemoval(backend: Backend) {
  const id = uncertainRemoval;
  if (!id || id !== session.tokenId) return;
  const password = await backend.getPassword();
  if (id !== session.tokenId) throw new Error("Session changed");
  if (!password) rejectCredential();
}

export async function removePassword(backend: Backend) {
  const id = session.tokenId;
  try {
    await backend.deletePassword();
  } catch (error) {
    if (!android || !id || id !== session.tokenId) throw error;
    uncertainRemoval = id;
    const removed = await backend.getPassword().then(
      (password) => !password,
      () => false,
    );
    if (!removed) throw error;
  }
  if (id !== session.tokenId) return false;
  signOut();
  return true;
}

export function beginSignIn() {
  session.signingOut = false;
  const attempt = ++generation;
  // The generation only orders attempts inside this tab. Another tab may
  // replace the shared credential while the server is issuing this one.
  const previous = demo ? undefined : readStored(KEY);
  return {
    cancel() {
      if (generation === attempt) generation++;
    },
    accept(token: Credential) {
      if (attempt === generation && (demo || previous === readStored(KEY))) {
        signIn(token);
        return true;
      }
      // Issuance may have committed already. Only use the abandoned credential.
      if (!demo && token.secret !== session.token && token.secret !== loadCredential()?.secret) {
        void revoke(token);
      }
      return false;
    },
  };
}

// A 401 belongs to this revocation. The normal unauthorized handler would
// sign out a newer session.
async function revoke({ secret, id }: Credential): Promise<void> {
  const http = createHttp({
    baseUrl: window.location.origin,
    token: () => secret,
    unauthorized: () => {},
  });
  const controller = new AbortController();
  const deadline = setTimeout(() => controller.abort(), REVOKE_WAIT_MS);
  try {
    await http.DELETE("/api/v1/access-tokens/{access_token_id}", {
      params: { path: { access_token_id: id } },
      ...(android ? { headers: { "x-torrplay-sign-out": "1" } } : {}),
      signal: controller.signal,
    });
  } catch {
    // Local sign-out must still complete if the server is unavailable.
  } finally {
    clearTimeout(deadline);
  }
}

export function beginSignOut() {
  // Native invalidation may outlive the sign-in that requested it.
  const current = ++generation;
  session.signingOut = true;
  const { token: secret, tokenId: id } = session;
  return async () => {
    if (generation !== current) return false;
    if (secret && id && !demo) await revoke({ secret, id });
    if (generation !== current) return false;
    signOut();
    return true;
  };
}

/** The signed-in access token, if any. Without a password the API needs
 * none, so a session without one is normal. */
export const session = $state<{
  token: string | undefined;
  tokenId: string | undefined;
  signingOut: boolean;
}>({
  token: initial?.secret,
  tokenId: initial?.id,
  signingOut: false,
});

/** Keeps an access token, by its secret and ID, for this device. */
export function signIn(token: Credential): void {
  uncertainRemoval = undefined;
  generation++;
  session.signingOut = false;
  session.token = token.secret;
  session.tokenId = token.id;
  if (demo) return;
  writeStored(KEY, JSON.stringify({ secret: token.secret, id: token.id }));
}

/** Forgets the access token, as when the API no longer accepts it. */
export function signOut(): void {
  generation++;
  session.signingOut = false;
  forgetCredential();
}

// A poll can see a revoked token before the DELETE reply arrives. Forget it
// immediately while letting that sign-out finish navigating.
export function rejectCredential(): void {
  if (!session.signingOut) generation++;
  forgetCredential();
}

function forgetCredential(): void {
  uncertainRemoval = undefined;
  // Another tab can replace the shared login while this tab waits for a reply.
  const departing = session.token;
  const id = session.tokenId;
  session.token = undefined;
  session.tokenId = undefined;
  if (demo || !departing) return;
  if (android) endAndroidSession(departing);
  const stored = loadCredential();
  if (stored?.secret === departing && stored.id === id) removeStored(KEY);
}
