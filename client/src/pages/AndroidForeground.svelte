<!--
SPDX-FileCopyrightText: 2026 TorrPlay
SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { onMount } from "svelte";

  import BackgroundSwitch from "../components/BackgroundSwitch.svelte";
  import { androidForeground } from "../lib/android";
  import { t } from "../lib/i18n/index.svelte";
  import { session } from "../lib/session.svelte";

  let owner = $state<string>();
  let busy = $state(false);
  let ready = $state(false);
  let active = $state(false);
  let failed = $state(false);
  let revision = 0;
  let reading = false;

  async function refresh() {
    if (reading || busy || document.hidden) return;
    reading = true;
    const ticket = revision;
    try {
      const result = await androidForeground("status");
      if (ticket !== revision) return;
      if (result.status !== 200) throw new Error();
      owner = result.owner;
      active = !!result.active;
      ready = true;
    } catch {
      if (ticket === revision) ready = false;
    } finally {
      reading = false;
    }
  }

  onMount(() => {
    void refresh();
    const timer = setInterval(refresh, 3000);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      revision++;
      clearInterval(timer);
      document.removeEventListener("visibilitychange", refresh);
    };
  });

  async function toggle() {
    busy = true;
    revision++;
    failed = false;
    try {
      const result = await androidForeground(owner ? "stop" : "start", owner, session.token);
      if (result.status === 200) {
        owner = result.owner;
        active = !!result.active;
      } else if (result.status !== 499) failed = true;
    } catch {
      failed = true;
    } finally {
      busy = false;
    }
  }
  const words = $derived(t().settings.foregroundService);
</script>

<BackgroundSwitch
  id="android-foreground"
  label={words.label}
  hint={owner && !active ? words.paused : words.hint}
  error={failed ? words.failed : undefined}
  on={!!owner}
  disabled={!ready || busy}
  onclick={toggle}
/>
