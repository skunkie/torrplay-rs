<!--
SPDX-FileCopyrightText: 2026 TorrPlay
SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { onMount } from "svelte";

  import BackgroundSwitch from "../components/BackgroundSwitch.svelte";
  import InlineError from "../components/InlineError.svelte";
  import RetryAlert from "../components/RetryAlert.svelte";
  import { androidForeground, type AndroidLan } from "../lib/android";
  import { copyText } from "../lib/clipboard";
  import { useBackend } from "../lib/context";
  import { t } from "../lib/i18n/index.svelte";
  import { recheckPasswordRemoval, session } from "../lib/session.svelte";

  let {
    onorigin,
    ondirty,
  }: { onorigin?: (origin: string | undefined) => void; ondirty?: (dirty: boolean) => void } =
    $props();
  const backend = useBackend();
  let owner = $state<string>();
  let busy = $state(false);
  let ready = $state(false);
  let active = $state(false);
  let failed = $state(false);
  let lan = $state<AndroidLan>();
  let port = $state<number | undefined>();
  let network = $state("");
  const selected = $derived(
    lan?.addresses?.find((item) => item.network === network) ??
      (lan?.network === network ? lan : undefined),
  );
  let hosts = $state("");
  const changed = $derived(
    lan && (network !== (lan.network ?? "") || port !== lan.port || hosts.trim() !== lan.hosts),
  );
  $effect(() => {
    ondirty?.(!!changed);
    return () => ondirty?.(false);
  });
  let copied = $state<boolean>();
  let readFailed = $state(false);
  const resetRequired = $derived(lan?.reason === "reset_required");
  const stopRequired = $derived(lan?.reason === "stop_required");
  let lanFailed = $state(false);
  const valid = $derived(Number.isInteger(port) && !!port && port > 0 && port <= 65535);
  function update(result: Awaited<ReturnType<typeof androidForeground>>, resetDraft = false) {
    owner = result.owner;
    active = !!result.active;
    if (lan?.origin !== result.lan?.origin) {
      copied = undefined;
      onorigin?.(result.lan?.origin);
    }
    readFailed = false;
    const next = result.lan;
    if (next) {
      // Compare each field with the previous binding before advancing the baseline.
      const base = resetDraft ? undefined : lan;
      if (
        !base ||
        network === base.network ||
        !next.addresses?.some((item) => item.network === network)
      )
        network = next.network ?? "";
      if (!base || port === base.port) port = next.port;
      if (!base || hosts.trim() === base.hosts) hosts = next.hosts;
    }
    lan = next;
  }
  let revision = 0;
  let reading = false;

  async function refresh() {
    if (reading || busy || document.hidden) return;
    reading = true;
    const ticket = revision;
    try {
      const result = await androidForeground("status");
      if (ticket !== revision) return;
      if (result.status !== 200 || (onorigin && !result.lan)) throw new Error();
      update(result);
      ready = true;
    } catch {
      if (ticket === revision) {
        ready = false;
        readFailed = true;
        if (lan?.origin) {
          onorigin?.(undefined);
          delete lan.origin;
        }
        copied = undefined;
      }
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
        update(result);
      } else if (result.status !== 499) failed = true;
    } catch {
      failed = true;
    } finally {
      busy = false;
    }
  }
  async function changeLan(stop: boolean) {
    if (!lan || (!stop && (!selected?.network || !valid || !port))) return;
    busy = true;
    const ticket = ++revision;
    lanFailed = false;
    try {
      if (!stop) {
        if (session.token) await recheckPasswordRemoval(backend);
        else await backend.getPassword();
        if (revision !== ticket || document.hidden) return;
      }
      const result = stop
        ? await androidForeground("lanStop", owner)
        : await androidForeground("start", owner, session.token, {
            network,
            port: port ?? 0,
            hosts: hosts.trim(),
          });
      if (ticket !== revision) return;
      if (result.status === 200) {
        update(result, true);
      } else if (result.status !== 499) lanFailed = true;
    } catch {
      if (ticket === revision) lanFailed = true;
    } finally {
      if (ticket === revision) {
        busy = false;
        if (lanFailed) void refresh();
      }
    }
  }

  const words = $derived(t().settings.foregroundService);
</script>

{#if readFailed}
  <RetryAlert
    message={onorigin ? words.statusFailed : words.serviceStatusFailed}
    onretry={refresh}
  />
{:else if !onorigin}
  <BackgroundSwitch
    id="android-foreground"
    label={words.label}
    hint={stopRequired ? words.stopFailed : owner && !active ? words.paused : words.hint}
    error={failed && !stopRequired ? words.failed : undefined}
    on={!!owner}
    disabled={!ready || busy}
    onclick={toggle}
  />
{:else if lan}
  <BackgroundSwitch
    id="android-lan"
    label={words.lan}
    hint={lan.reason
      ? words[lan.reason]
      : (lan.origin ??
        (lan.enabled
          ? words.waiting
          : !lan.host
            ? words.unavailable
            : lan.savedHost
              ? words.confirmAgain
              : words.lanHint))}
    error={lanFailed && !resetRequired && !stopRequired ? words.lanFailed : undefined}
    on={lan.enabled}
    disabled={busy ||
      !ready ||
      resetRequired ||
      stopRequired ||
      (!lan.enabled && (!selected?.network || !valid))}
    onclick={() => changeLan(!!lan?.enabled)}
  >
    {#snippet hintAction()}
      {#if lan?.origin}
        {@const origin = lan.origin}
        <button
          type="button"
          class="btn shrink-0 px-2 text-meta text-arriving-text"
          onclick={async () => {
            const success = await copyText(origin, undefined);
            if (lan?.origin === origin) copied = success;
          }}
        >
          {copied ? t().common.copied : t().common.copy}
        </button>
      {/if}
    {/snippet}
  </BackgroundSwitch>
  {#if copied === false}
    <InlineError message={words.copyFailed} />
  {/if}
  {#if lan.savedHost}
    <dl class="grid min-w-0 gap-1 pb-4 text-meta">
      <dt class="text-text-muted">{words.savedAddress}</dt>
      <dd class="break-all">{lan.savedHost}:{lan.port}</dd>
      {#if lan.hosts}
        <dt class="text-text-muted">{words.savedHosts}</dt>
        <dd class="break-all">{lan.hosts}</dd>
      {/if}
    </dl>
  {/if}
  {#if resetRequired}
    <button type="button" class="btn self-start" disabled={busy} onclick={() => changeLan(true)}
      >{words.reset}</button
    >
  {:else if !stopRequired && selected?.host}
    <div class="grid gap-3 pb-4 sm:grid-cols-[7rem_minmax(0,1fr)]">
      {#if lan.addresses && lan.addresses.length > 1}
        <label class="flex min-w-0 flex-col gap-1 text-meta sm:col-span-2"
          >{words.address}
          <select class="field w-full" bind:value={network} disabled={busy}>
            {#each lan.addresses as item (item.network)}
              <option value={item.network}>{item.host}</option>
            {/each}
          </select>
        </label>
      {/if}
      <label class="flex flex-col gap-1 text-meta"
        >{words.port}
        <input
          class="field w-full"
          type="number"
          min="1"
          max="65535"
          step="1"
          required
          bind:value={port}
          disabled={busy}
        />
      </label>
      <label class="flex flex-col gap-1 text-meta"
        >{words.hosts}
        <input
          class="field w-full"
          type="text"
          maxlength="1024"
          placeholder="tv.example, *.home.example"
          bind:value={hosts}
          disabled={busy}
        />
      </label>
      {#if !lan.enabled || changed}
        <div class="flex flex-wrap items-center justify-between gap-2 sm:col-span-2">
          <span class="text-meta break-all text-text-muted"
            >{valid
              ? words.proposed + " http://" + selected.host + ":" + port
              : words.invalidPort}</span
          >
          {#if lan.enabled}
            <button
              type="button"
              class="btn"
              disabled={busy || !valid || !ready}
              onclick={() => changeLan(false)}>{words.applyLan}</button
            >
          {/if}
        </div>
      {/if}
    </div>
  {/if}
{/if}
