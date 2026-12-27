<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { onDestroy } from "svelte";

  import { Actions } from "../lib/action.svelte";
  import { android, canRecoverPassword } from "../lib/android";
  import type { AccessToken, Password } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { deferredFailure, t } from "../lib/i18n/index.svelte";
  import { changePlaybackIdentity } from "../lib/player/choice.svelte";
  import { resetProfiles } from "../lib/profile.svelte";
  import { beginSignIn, readPassword, removePassword, session } from "../lib/session.svelte";
  import SecurityView, { type SecurityFailure } from "./SecurityView.svelte";

  const backend = useBackend();
  let pendingLogin: ReturnType<typeof beginSignIn> | undefined;
  const lifetime = new AbortController();
  onDestroy(() => {
    lifetime.abort();
    pendingLogin?.cancel();
  });

  let recoveryAvailable = $state<boolean | undefined>(android ? undefined : true);
  $effect(() => {
    if (!android) return;
    let revision = 0;
    async function checkRecovery() {
      const current = ++revision;
      const available = await canRecoverPassword().catch(() => false);
      if (current === revision) recoveryAvailable = available;
    }
    void checkRecovery();
    document.addEventListener("torrplay-android-ready", checkRecovery);
    return () => {
      revision++;
      document.removeEventListener("torrplay-android-ready", checkRecovery);
    };
  });

  let password = $state.raw<Password>();
  let tokens = $state.raw<AccessToken[]>();
  let loadError = $state<() => string>();
  /** A failure's place is the part of the page that shows it. */
  const actions = new Actions<SecurityFailure["place"]>(load);
  let secret = $state<string>();

  async function load(): Promise<void> {
    loadError = undefined;
    try {
      const current = await readPassword(backend);
      // Without a password there are no tokens, and no need to ask.
      tokens = current ? await backend.listAccessTokens() : [];
      password = current;
    } catch (error) {
      loadError = deferredFailure(error);
    }
  }

  $effect(() => {
    void load();
  });
</script>

<SecurityView
  {android}
  {recoveryAvailable}
  {password}
  {tokens}
  ownToken={session.tokenId}
  loadError={loadError?.()}
  failure={actions.failure}
  busy={actions.busy || session.signingOut}
  {secret}
  onretry={load}
  onsetpassword={(entry) =>
    actions.run("password", async () => {
      const setPassword = () => {
        lifetime.signal.throwIfAborted();
        return backend.setPassword(
          {
            password: entry.password,
            revoke_access_tokens: entry.revoke,
            ...(entry.current === undefined ? {} : { current_password: entry.current }),
          },
          lifetime.signal,
        );
      };
      // This device now needs a token, or lost the one it had, and already
      // knows the password, so asking for it again would help no one.
      if (entry.current === undefined || entry.revoke) {
        const attempt = beginSignIn();
        pendingLogin = attempt;
        await changePlaybackIdentity(setPassword);
        if (lifetime.signal.aborted) return;
        // A delayed token response must not keep menu sign-out queued.
        try {
          const token = await backend.signIn(
            entry.password,
            android ? t().signIn.androidTokenName : t().signIn.tokenName,
          );
          if (attempt.accept(token)) resetProfiles();
        } catch {
          // The password is saved. Reloading will ask for a valid sign-in.
        }
      } else {
        await setPassword();
      }
    })}
  onremovepassword={() =>
    void actions.run("password", () =>
      changePlaybackIdentity(async () => {
        if (await removePassword(backend)) resetProfiles();
      }),
    )}
  oncreate={(creation) =>
    actions.run("token", async () => {
      secret = (await backend.createAccessToken(creation)).secret;
    })}
  onrevoke={(token) =>
    void actions.run("token", () => {
      const revoke = () => backend.deleteAccessToken(token.id);
      return token.id === session.tokenId ? changePlaybackIdentity(revoke) : revoke();
    })}
  ondismiss={() => (secret = undefined)}
/>
