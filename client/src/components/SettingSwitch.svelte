<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  interface Props {
    id: string;
    label: string;
    hintId: string;
    on: boolean;
    disabled: boolean;
    onclick: () => void;
  }
  let { id, label, hintId, on, disabled, onclick }: Props = $props();
</script>

<button
  {id}
  type="button"
  role="switch"
  aria-label={label}
  aria-checked={on}
  aria-describedby={hintId}
  {disabled}
  class="relative h-7 w-11 shrink-0 cursor-pointer rounded-full disabled:cursor-default disabled:opacity-50 {on
    ? 'bg-accent'
    : 'bg-empty'}"
  {onclick}
>
  <span
    class="absolute top-0.75 size-5.5 rounded-full {on
      ? 'left-4.75 bg-on-accent'
      : 'left-0.75 bg-text'}"
  ></span>
</button>
