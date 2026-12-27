<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { onDestroy, onMount } from "svelte";

  import { android } from "../lib/android";
  import { useBackend } from "../lib/context";
  import { deferredFailure, t } from "../lib/i18n/index.svelte";
  import { leaveSignIn } from "../lib/navigation.svelte";
  import { resetProfiles } from "../lib/profile.svelte";
  import { beginSignIn, session } from "../lib/session.svelte";
  import SignInView from "./SignInView.svelte";

  const backend = useBackend();
  // Back can revisit the sign-in route with a live session. Changing
  // credentials must go through the menu's sign-out and revocation flow.
  onMount(() => {
    if (session.token) leaveSignIn();
  });
  let attempt: ReturnType<typeof beginSignIn> | undefined;
  onDestroy(() => attempt?.cancel());
  let busy = $state(false);
  let error = $state<() => string>();

  async function submit(password: string): Promise<void> {
    if (session.token || busy) return;
    busy = true;
    error = undefined;
    try {
      // The name the access token is listed under in the settings.
      attempt = beginSignIn();
      if (
        !attempt.accept(
          await backend.signIn(
            password,
            android ? t().signIn.androidTokenName : t().signIn.tokenName,
          ),
        )
      )
        return;
      // A read refused before signing in is not to stand now.
      resetProfiles();
      leaveSignIn();
    } catch (failure) {
      error = deferredFailure(failure);
    } finally {
      busy = false;
    }
  }
</script>

<SignInView {busy} error={error?.()} onsubmit={submit} />
