<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { android } from "../lib/android";
  import { ApiError } from "../lib/api/http";
  import { memberErrors, type Settings } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { failureMessage, t } from "../lib/i18n/index.svelte";
  import { guardNavigation } from "../lib/navigation.svelte";
  import { pagePath } from "../lib/routes";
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
      if (refreshBase) {
        for (const key of Object.keys(fresh) as SettingKey[]) {
          const value = draft[key];
          if (value !== undefined && value !== refreshBase[key]) fresh[key] = value;
        }
      }
      draft = fresh;
      settings = read.data;
      etag = read.etag;
      refreshBase = undefined;
    } catch (failure) {
      loadError =
        failure instanceof ApiError && failure.status >= 400
          ? failureMessage(failure)
          : t().settings.loadFailed;
    } finally {
      refreshing = false;
    }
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
    if (!busy && changes === 0) return;
    // Moving between the sections of this form keeps what was typed.
    return guardNavigation(staysInForm);
  });

  async function save(): Promise<void> {
    if (!settings || !etag || Object.keys(problems).length > 0) return;
    busy = true;
    saved = false;
    stale = false;
    saveError = undefined;
    fieldErrors = {};
    const submitted = $state.snapshot(draft);
    try {
      await backend.updateSettings(patchOf(settings, submitted), etag);
      // Anything typed since then is still to save.
      refreshBase = submitted;
      await load();
      saved = true;
    } catch (failure) {
      if (failure instanceof ApiError && failure.status === 412) {
        // Someone else's change comes in under what was typed here.
        stale = true;
        refreshBase = draftOf(settings);
        await load();
      } else {
        const { members, other } =
          failure instanceof ApiError ? memberErrors(failure) : { members: {}, other: undefined };
        fieldErrors = members;
        if (other) saveError = other;
        else if (Object.keys(members).length === 0) saveError = failureMessage(failure);
      }
    } finally {
      busy = false;
    }
  }
</script>

<SettingsView
  {section}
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
  onsave={save}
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
</SettingsView>
