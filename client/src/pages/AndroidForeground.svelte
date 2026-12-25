<!--
SPDX-FileCopyrightText: 2026 TorrPlay
SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { onMount } from "svelte";

  import SettingSwitch from "../components/SettingSwitch.svelte";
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

<div class="flex items-center gap-4 border-t border-empty py-3.5 md:gap-6">
  <div class="flex min-w-0 grow flex-col gap-0.5">
    <label for="android-foreground" class="font-semibold">{words.label}</label>
    <p id="android-foreground-hint" class="text-meta text-text-muted">
      {owner && !active ? words.paused : words.hint}
    </p>
    {#if failed}<p role="alert" class="text-arriving-text">{words.failed}</p>{/if}
  </div>
  <SettingSwitch
    id="android-foreground"
    label={words.label}
    hintId="android-foreground-hint"
    on={!!owner}
    disabled={!ready || busy}
    onclick={toggle}
  />
</div>
