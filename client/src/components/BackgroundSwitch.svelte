<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { Snippet } from "svelte";

  import InlineError from "./InlineError.svelte";
  import SettingSwitch from "./SettingSwitch.svelte";

  interface Props {
    id: string;
    label: string;
    hint: string;
    hintAction?: Snippet;
    error: string | undefined;
    on: boolean;
    disabled?: boolean;
    onclick: () => void;
  }

  let { id, label, hint, hintAction, error, on, disabled = false, onclick }: Props = $props();
</script>

<div
  class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-0.5 border-t border-empty py-3.5 md:gap-x-6"
>
  <label for={id} class="font-semibold">{label}</label>
  <SettingSwitch
    {id}
    {label}
    hintId={error ? `${id}-hint ${id}-error` : `${id}-hint`}
    {on}
    {disabled}
    {onclick}
  />
  <div class="col-span-2 flex flex-col gap-0.5">
    <div class="flex items-center gap-2">
      <p id="{id}-hint" class="min-w-0 text-meta wrap-anywhere text-text-muted select-text">
        {hint}
      </p>
      {@render hintAction?.()}
    </div>
    {#if error}<InlineError id="{id}-error" message={error} />{/if}
  </div>
</div>
