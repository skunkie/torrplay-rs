<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import InlineError from "../components/InlineError.svelte";
  import { android } from "../lib/android";
  import { ApiError } from "../lib/api/http";
  import { type Backend, memberErrors, type Settings, type System } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { failureMessage, t } from "../lib/i18n/index.svelte";
  import { guardNavigation } from "../lib/navigation.svelte";
  import { pagePath } from "../lib/routes";
  import { androidServer } from "../lib/server-platform";
  import {
    draftOf,
    isSettingSection,
    patchOf,
    problemsOf,
    type SettingKey,
    type SettingsDraft,
    type SettingSection,
  } from "../lib/settings";
  import AndroidForeground from "./AndroidForeground.svelte";
  import SettingsView from "./SettingsView.svelte";

  interface Props {
    /** The section shown, or `undefined` on the page of sections. */
    section: SettingSection | undefined;
  }

  let { section }: Props = $props();

  const backend = useBackend();

  let settings = $state.raw<Settings>();
  let etag: string | undefined;
  let draft = $state<SettingsDraft>({});
  let lanDirty = $state(false);
  let loadError = $state<string>();
  let saveError = $state<string>();
  let fieldErrors = $state<Partial<Record<SettingKey, string>>>({});
  let stale = $state(false);
  let saved = $state(false);
  let busy = $state(false);
  let refreshing = $state(false);
  // Keep the baseline through failed refreshes so Retry can still merge unsaved edits.
  let refreshBase = $state.raw<SettingsDraft>();

  const changes = $derived.by(() => {
    const base = refreshBase;
    if (base) {
      return (Object.keys(draft) as SettingKey[]).filter((key) => draft[key] !== base[key]).length;
    }
    return settings ? Object.keys(patchOf(settings, draft)).length : 0;
  });
  const problems = $derived(settings ? problemsOf(settings, draft) : {});

  async function load(bypassCache = false): Promise<void> {
    loadError = undefined;
    refreshing = true;
    try {
      const read = await backend.getSettings({ bypassCache });
      applyRead(read, refreshBase);
    } catch (failure) {
      loadError =
        failure instanceof ApiError && failure.status >= 400
          ? failureMessage(failure)
          : t().settings.loadFailed;
    } finally {
      refreshing = false;
    }
  }

  function applyRead(read: Awaited<ReturnType<Backend["getSettings"]>>, base?: SettingsDraft) {
    const overrides = read.data?.overrides;
    if (
      !overrides ||
      typeof overrides !== "object" ||
      Array.isArray(overrides) ||
      !Array.isArray(read.data.additional_trackers) ||
      read.data.additional_trackers.some((tracker) => typeof tracker !== "string")
    ) {
      throw new TypeError("Invalid Settings response");
    }
    const fresh = draftOf(read.data);
    if (base) {
      for (const key of Object.keys(fresh) as SettingKey[]) {
        const value = draft[key];
        if (value !== undefined && value !== base[key]) fresh[key] = value;
      }
    }
    draft = fresh;
    settings = read.data;
    etag = read.etag;
    refreshBase = undefined;
  }

  /** Whether `path`, a link's, shows this form, which keeps what was typed. */
  function staysInForm(path: string): boolean {
    const [, page, name, ...rest] = pagePath(path).replace(/\/$/, "").split("/");
    return (
      page === "settings" && rest.length === 0 && (name === undefined || isSettingSection(name))
    );
  }

  $effect(() => {
    void load();
  });

  $effect(() => {
    // Until the save settles, an edit can match the old settings and still differ from the submission.
    // External access is applied separately and its inputs belong to Network.
    if (lanDirty) return guardNavigation((path) => pagePath(path) === "/settings/network");
    if (!busy && changes === 0) return;
    // Moving between the sections of this form keeps what was typed.
    return guardNavigation(staysInForm);
  });

  let origin = $state<string>();
  const dlnaPrerequisite = $derived.by(() => {
    if ((!android && !androidServer) || settings?.dlna_enabled) return;
    const words = t().settings.discovery;
    if (!origin) return android ? words.lan_inactive : words.unknown;
    // The approved origin always uses a numeric address, even when a
    // browser reaches it by an allowed host name.
    if (!/^http:\/\/(?:10|192\.168|172\.(?:1[6-9]|2\d|3[01]))\./.test(origin))
      return words.no_eligible_ipv4;
  });

  const STATUS_POLL_MS = 5000;
  const STATUS_TIMEOUT_MS = 10000;
  let retryError = $state<string>();
  let observed = $state.raw<System["dlna"]>();
  let refresh = $state(0);
  $effect(() => {
    if (section !== "network") {
      origin = undefined;
      observed = undefined;
      retryError = undefined;
      return;
    }
    void refresh;
    if (busy || refreshing || loadError) return;
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    async function observe() {
      try {
        const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(STATUS_TIMEOUT_MS)]);
        const system = await backend.getSystem(signal);
        signal.throwIfAborted();
        // Runtime state never changes the settings ETag. Read the new
        // baseline only if another client changed the saved switch.
        if (settings && settings.dlna_enabled !== (system.dlna.status !== "disabled")) {
          const read = await backend.getSettings({ bypassCache: true, signal });
          signal.throwIfAborted();
          applyRead(read, draftOf(settings));
          if (changes > 0) stale = true;
          if (read.data.dlna_enabled !== (system.dlna.status !== "disabled")) return;
        }
        observed = system.dlna;
        if (observed.status !== "failed") retryError = undefined;
        if (androidServer) origin = system.urls[0];
      } catch {
        if (!controller.signal.aborted) {
          observed = undefined;
          if (androidServer) origin = undefined;
        }
      } finally {
        if (!controller.signal.aborted && !document.hidden)
          timer = setTimeout(() => void observe(), STATUS_POLL_MS);
      }
    }
    function changed() {
      refresh++;
    }
    document.addEventListener("visibilitychange", changed);
    if (!document.hidden) void observe();
    return () => {
      controller.abort();
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", changed);
    };
  });

  async function save(retry = false): Promise<void> {
    if (!settings || !etag || Object.keys(problems).length > 0) return;
    busy = true;
    saved = false;
    retryError = undefined;
    stale = false;
    saveError = undefined;
    fieldErrors = {};
    const submitted = $state.snapshot(draft);
    const patch = retry ? { dlna_enabled: true } : patchOf(settings, submitted);
    try {
      await backend.updateSettings(patch, etag);
      // Anything typed since then is still to save.
      refreshBase = retry ? draftOf(settings) : submitted;
      await load();
      saved = true;
    } catch (failure) {
      if (failure instanceof ApiError && failure.status === 412) {
        // Someone else's change comes in under what was typed here.
        stale = true;
        refreshBase = draftOf(settings);
        await load();
      } else if (
        patch.dlna_enabled &&
        failure instanceof ApiError &&
        failure.status === 409 &&
        failure.type === "lifecycle-conflict"
      ) {
        if (retry) retryError = t().settings.discovery.requiresLan;
        else saveError = t().settings.discovery.requiresLan;
      } else if (retry) {
        retryError = failureMessage(failure);
      } else {
        const { members, other } =
          failure instanceof ApiError ? memberErrors(failure) : { members: {}, other: undefined };
        fieldErrors = members;
        if (other) saveError = other;
        else if (Object.keys(members).length === 0) saveError = failureMessage(failure);
      }
    } finally {
      refresh++;
      busy = false;
    }
  }
</script>

<SettingsView
  {section}
  {dlnaPrerequisite}
  {draft}
  loaded={settings !== undefined}
  dhtOverridden={settings?.overrides.dht_enabled !== undefined}
  trackersOverridden={settings?.overrides.additional_trackers === true}
  {changes}
  {problems}
  {fieldErrors}
  {loadError}
  {saveError}
  {stale}
  {saved}
  busy={busy || refreshing}
  onretry={() => load(true)}
  onchange={(key, value) => {
    saved = false;
    draft[key] = value;
    const { [key]: _forgotten, ...others } = fieldErrors;
    fieldErrors = others;
  }}
  onsave={() => save()}
  ondiscard={() => {
    if (refreshBase) draft = { ...refreshBase };
    else if (settings) draft = draftOf(settings);
    fieldErrors = {};
    saveError = undefined;
    stale = false;
  }}
>
  {#snippet foreground()}
    {#if android}<AndroidForeground />{/if}
  {/snippet}
  {#snippet network()}
    {#if android}<AndroidForeground
        ondirty={(dirty) => (lanDirty = dirty)}
        onorigin={(next) => {
          origin = next;
          refresh++;
        }}
      />{/if}
  {/snippet}
  {#snippet discovery()}
    {@const words = t().settings.discovery}
    <p role="status" class="text-meta text-text-muted">
      {words[observed?.reason ?? observed?.status ?? "unknown"]}
    </p>
    {#if observed?.status === "failed"}
      {#if android || androidServer}
        {#if retryError}<InlineError message={retryError} />{/if}
        <button
          type="button"
          class="btn self-start"
          disabled={busy || refreshing || !settings?.dlna_enabled || changes > 0}
          onclick={() => save(true)}>{t().common.retry}</button
        >
      {:else}
        <p class="text-meta text-text-muted">{words.automatic}</p>
      {/if}
    {/if}
  {/snippet}
</SettingsView>
