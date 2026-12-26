<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { Snippet } from "svelte";

  import BackgroundSwitch from "../components/BackgroundSwitch.svelte";
  import ConfirmDialog from "../components/ConfirmDialog.svelte";
  import InlineError from "../components/InlineError.svelte";
  import PlayerSettings from "../components/PlayerSettings.svelte";
  import RetryAlert from "../components/RetryAlert.svelte";
  import SettingsShell from "../components/SettingsShell.svelte";
  import SettingSwitch from "../components/SettingSwitch.svelte";
  import { android } from "../lib/android";
  import { t } from "../lib/i18n/index.svelte";
  import {
    sectionOf,
    SETTING_SECTIONS,
    type SettingField,
    type SettingKey,
    type SettingProblem,
    type SettingsDraft,
    type SettingSection,
  } from "../lib/settings";

  interface Props {
    foreground?: Snippet;
    network?: Snippet;
    discovery?: Snippet;
    dlnaPrerequisite?: string | undefined;
    /** The section shown, or `undefined` on the page of sections, which a
     * phone shows as a list and a wider window as the first section. */
    section: SettingSection | undefined;
    draft: SettingsDraft;
    loaded: boolean;
    /** Whether a command-line option keeps the DHT off for this run. */
    dhtOverridden: boolean;
    trackersOverridden: boolean;
    /** How many settings differ from those stored. */
    changes: number;
    /** What is wrong with what was typed, which holds back saving. */
    problems: Partial<Record<SettingKey, SettingProblem>>;
    /** What the server refused, by setting. */
    fieldErrors: Partial<Record<SettingKey, string>>;
    loadError: string | undefined;
    saveError: string | undefined;
    /** Whether the settings changed elsewhere before this save. */
    stale: boolean;
    saved: boolean;
    busy: boolean;
    onretry: () => void;
    onchange: (key: SettingKey, value: string | boolean) => void;
    onsave: () => void;
    ondiscard: () => void;
  }

  let {
    foreground,
    network,
    discovery,
    dlnaPrerequisite,
    section,
    draft,
    loaded,
    dhtOverridden,
    trackersOverridden,
    changes,
    problems,
    fieldErrors,
    loadError,
    saveError,
    stale,
    saved,
    busy,
    onretry,
    onchange,
    onsave,
    ondiscard,
  }: Props = $props();

  let confirmingDlna = $state(false);
  const current = $derived<SettingSection>(section ?? "playback");
  const groups = $derived(
    Object.entries(SETTING_SECTIONS[current]) as [string, readonly SettingField[]][],
  );
  const invalid = $derived(Object.keys(problems).length > 0);
  /** A problem or a refusal may be on a section not shown, where saving would
   * seem to do nothing, so the sections that have one are marked. */
  const marked = $derived(
    new Set<SettingSection | undefined>(
      [...Object.keys(problems), ...Object.keys(fieldErrors)].map((key) =>
        sectionOf(key as SettingKey),
      ),
    ),
  );

  function groupName(name: string): string {
    if (android && name === "memory") return t().settings.foregroundService.cache;
    return t().settings.groups[name as keyof ReturnType<typeof t>["settings"]["groups"]];
  }

  function unitOf(field: SettingField): string | undefined {
    return "unit" in field && field.unit ? t().settings.units[field.unit] : undefined;
  }

  function problemText(problem: SettingProblem): string {
    if (problem.kind === "trackers") return t().settings.invalidTrackers;
    return problem.kind === "range"
      ? t().settings.range(problem.min, problem.max)
      : t().common.nameRequired;
  }
</script>

{#snippet row(field: SettingField)}
  {@const label = t().settings.fields[field.key]}
  {@const hintId = `setting-${field.key}-hint`}
  {@const errorId = `setting-${field.key}-error`}
  {@const problem = problems[field.key]}
  {@const refused = fieldErrors[field.key]}
  {@const overridden = field.key === "dht_enabled" && dhtOverridden}
  {#if field.kind === "trackers"}
    {@const value = String(draft[field.key] ?? "")}
    {@const trackerField =
      "col-start-1 row-start-1 field h-auto min-w-0 w-full py-3 whitespace-pre-wrap wrap-anywhere"}
    <div class="flex flex-col gap-2 border-t border-empty py-3.5">
      <div class="flex flex-col gap-0.5">
        <label for="setting-{field.key}" class="font-semibold">{label.label}</label>
        <p id={hintId} class="text-meta text-text-muted">
          {label.hint}
          {#if trackersOverridden}
            <span class="block text-arriving-text">{t().settings.trackersOverride}</span>
          {:else}
            <span class="block">{t().settings.trackersApply}</span>
          {/if}
        </p>
        {#if problem}
          <InlineError id={errorId} message={problemText(problem)} />
        {:else if refused}
          <InlineError id={errorId} message={refused} />
        {/if}
      </div>
      <div class="grid grid-cols-1">
        <!-- The hidden copy sizes the grid row and counts a trailing empty line. -->
        <div aria-hidden="true" class="{trackerField} invisible">{value + "\u200b"}</div>
        <textarea
          id="setting-{field.key}"
          rows="3"
          spellcheck={false}
          autocapitalize="off"
          aria-describedby={problem || refused ? `${hintId} ${errorId}` : hintId}
          aria-invalid={problem !== undefined || refused !== undefined}
          {value}
          class="{trackerField} resize-none overflow-hidden"
          oninput={(event) => onchange(field.key, event.currentTarget.value)}></textarea>
      </div>
    </div>
  {:else}
    <div class="flex items-center gap-4 border-t border-empty py-3.5 md:gap-6">
      <div class="flex min-w-0 grow flex-col gap-0.5">
        <label for="setting-{field.key}" class="font-semibold">{label.label}</label>
        <p id={hintId} class="text-meta text-text-muted">
          {label.hint}
          {#if field.key === "dlna_enabled" && dlnaPrerequisite}
            <span class="block text-arriving-text">{dlnaPrerequisite}</span>
          {/if}
          {#if overridden}
            <span class="block text-arriving-text">{t().settings.dhtOverride}</span>
          {/if}
        </p>
        {#if problem}
          <InlineError id={errorId} message={problemText(problem)} />
        {:else if refused}
          <InlineError id={errorId} message={refused} />
        {/if}
      </div>
      <div class="flex shrink-0 items-center gap-2">
        {#if field.kind === "toggle"}
          <!-- An override states what is in effect, not what is stored. -->
          {@const on = !overridden && draft[field.key] === true}
          <SettingSwitch
            id="setting-{field.key}"
            label={label.label}
            {hintId}
            {on}
            disabled={overridden || (field.key === "dlna_enabled" && !on && !!dlnaPrerequisite)}
            onclick={() => {
              if (field.key === "dlna_enabled" && !on) confirmingDlna = true;
              else onchange(field.key, !on);
            }}
          />
        {:else}
          {@const unit = unitOf(field)}
          <!-- One width and one right edge for every field, whatever its unit. -->
          <div
            class="flex field w-27 items-center gap-1.5 outline-focus focus-within:outline-3 focus-within:outline-offset-2 md:w-37"
          >
            <input
              id="setting-{field.key}"
              type="text"
              inputmode={field.kind === "number" ? "numeric" : "text"}
              maxlength={field.kind === "text" ? field.maxLength : undefined}
              aria-describedby={[hintId, unit && `${hintId}-unit`, (problem || refused) && errorId]
                .filter(Boolean)
                .join(" ")}
              aria-invalid={problem !== undefined || refused !== undefined}
              value={draft[field.key]}
              class="w-full min-w-0 grow bg-transparent text-right outline-none"
              oninput={(event) => onchange(field.key, event.currentTarget.value)}
            />
            {#if unit}
              <span id="{hintId}-unit" class="shrink-0 text-meta text-text-muted">{unit}</span>
            {/if}
          </div>
        {/if}
      </div>
    </div>
  {/if}
{/snippet}

<SettingsShell {section} {current} {marked}>
  {#if current === "playback"}
    <PlayerSettings />
    {#if android}
      {@const words = t().settings.foregroundService}
      <section class="flex flex-col" aria-labelledby="settings-group-background">
        <h2 id="settings-group-background" class="mb-2.5 text-lg font-bold">{words.heading}</h2>
        {@render foreground?.()}
        {#if loaded && !loadError}
          {@const on = draft.background_downloads_enabled === true}
          <BackgroundSwitch
            id="setting-background_downloads_enabled"
            label={words.idle}
            hint={words.idleHint}
            error={fieldErrors.background_downloads_enabled}
            {on}
            onclick={() => onchange("background_downloads_enabled", !on)}
          />
        {/if}
      </section>
    {/if}
  {/if}
  {#if current === "network" && android}
    <section class="flex flex-col" aria-labelledby="settings-group-external">
      <h2 id="settings-group-external" class="mb-2.5 text-lg font-bold">
        {t().settings.foregroundService.external}
      </h2>
      {@render network?.()}
    </section>
  {/if}
  {#if loadError}
    <RetryAlert message={loadError} {onretry} />
  {:else if !loaded}
    <p role="status" class="text-text-muted">{t().common.loading}</p>
  {:else}
    <!-- Enter saves, through the Save button that belongs to this form. -->
    <form
      id="settings-form"
      class="flex flex-col gap-7"
      novalidate
      onsubmit={(event) => {
        event.preventDefault();
        if (changes > 0 && !invalid && !busy) onsave();
      }}
    >
      {#each groups as [name, fields] (name)}
        <section class="flex flex-col" aria-labelledby="settings-group-{name}">
          <h2 id="settings-group-{name}" class="mb-2.5 text-lg font-bold">{groupName(name)}</h2>
          {#if name === "dlna"}{@render discovery?.()}{/if}
          {#each fields as field (field.key)}
            {#if !android || field.key !== "background_downloads_enabled"}
              {@render row(field)}
            {/if}
          {/each}
        </section>
      {/each}
    </form>
  {/if}
</SettingsShell>

<ConfirmDialog
  open={confirmingDlna}
  title={t().settings.dlnaConfirmation.title}
  confirm={t().settings.dlnaConfirmation.confirm}
  cancel={t().common.cancel}
  busy={false}
  oncancel={() => (confirmingDlna = false)}
  onconfirm={() => {
    confirmingDlna = false;
    if (!dlnaPrerequisite) onchange("dlna_enabled", true);
  }}
>
  <p class="text-sm text-text-muted">{t().settings.dlnaConfirmation.body}</p>
</ConfirmDialog>

{#if changes > 0 || saved || saveError || stale}
  <div class="pointer-events-none fixed inset-x-4 bottom-4 z-20 flex justify-center">
    <div
      role="status"
      class="pointer-events-auto flex max-w-full flex-wrap items-center gap-x-4 gap-y-1 rounded-panel bg-raised py-2 pr-2 pl-5 text-sm shadow-lg"
    >
      {#if saveError}
        <span class="text-arriving-text">{saveError}</span>
      {:else if stale}
        <span>{t().settings.changedElsewhere}</span>
      {:else if marked.size > 0}
        <span class="text-arriving-text">{t().settings.fixFirst}</span>
      {:else if changes > 0}
        <span>{t().settings.changes(changes)}</span>
      {:else}
        <span>{t().settings.saved}</span>
      {/if}
      {#if changes > 0}
        <span class="flex gap-1">
          <button type="button" class="btn" disabled={busy} onclick={ondiscard}>
            {t().settings.discard}
          </button>
          <button
            type="submit"
            form="settings-form"
            class="btn btn-primary"
            disabled={busy || invalid || Boolean(loadError)}
          >
            {t().common.save}
          </button>
        </span>
      {:else}
        <span class="h-11"></span>
      {/if}
    </div>
  </div>
{/if}
