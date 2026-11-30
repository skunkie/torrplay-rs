<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts" generics="Value extends string">
  import { untrack } from "svelte";

  import Icon from "./Icon.svelte";

  interface Props {
    id?: string;
    label: string;
    describedBy?: string;
    value: Value | undefined;
    options: readonly { value: Value; label: string; lang?: string; disabled?: boolean }[];
    disabled?: boolean;
    class?: string;
    onchange: (value: Value) => void;
  }

  let {
    id,
    label,
    describedBy,
    value,
    options,
    disabled = false,
    class: classes = "",
    onchange,
  }: Props = $props();

  const popupId = $props.id();
  let trigger: HTMLButtonElement | undefined = $state();
  let popup: HTMLUListElement | undefined = $state();
  let open = $state(false);
  let highlighted = $state<Value>();
  const active = $derived(
    options.findIndex((option) => option.value === highlighted && !option.disabled),
  );
  const selected = $derived(options.find((option) => option.value === value));
  const enabled = $derived(options.flatMap((option, index) => (option.disabled ? [] : [index])));
  let typed = "";
  let typedAt = 0;

  function optionId(index: number) {
    return `${popupId}-${index}`;
  }

  function highlight(index: number) {
    highlighted = options[index]?.value;
  }

  function position() {
    if (!open || !trigger || !popup) return;
    const gap = 4;
    const edge = 8;
    const viewport = document.documentElement;
    const anchor = trigger.getBoundingClientRect();
    if (anchor.bottom < 0 || anchor.top > viewport.clientHeight) {
      popup.hidePopover();
      return;
    }
    const below = viewport.clientHeight - anchor.bottom - gap - edge;
    const above = anchor.top - gap - edge;
    popup.style.minWidth = `${Math.min(anchor.width, Math.max(0, viewport.clientWidth - edge * 2))}px`;
    const placeAbove = below < popup.scrollHeight && above > below;
    popup.style.maxHeight = `${Math.max(0, placeAbove ? above : below)}px`;
    popup.style.top = `${placeAbove ? anchor.top - gap - popup.offsetHeight : anchor.bottom + gap}px`;
    const rightmost = viewport.clientWidth - popup.offsetWidth - edge;
    popup.style.left = `${Math.max(edge, Math.min(anchor.left, rightmost))}px`;
  }

  function reveal() {
    document.getElementById(optionId(active))?.scrollIntoView?.({ block: "nearest" });
  }

  function toggle(event: ToggleEvent) {
    open = event.newState === "open";
    if (open) {
      const index = options.findIndex((option) => option === selected);
      highlight(enabled.includes(index) ? index : (enabled[0] ?? -1));
      typed = "";
    } else {
      highlighted = undefined;
    }
  }

  $effect(() => {
    if (!open) return;
    if (disabled || !enabled.length) {
      popup?.hidePopover();
      return;
    }
    // Options can refresh while the list is open. Measure after they render.
    untrack(() => {
      position();
      if (open && active < 0) {
        highlight(enabled[0] ?? -1);
        reveal();
      }
    });
  });

  $effect(() => {
    if (!open) return;
    untrack(reveal);
    window.addEventListener("resize", position);
    window.addEventListener("scroll", position, true);
    return () => {
      window.removeEventListener("resize", position);
      window.removeEventListener("scroll", position, true);
    };
  });

  function choose(index: number) {
    const option = options[index];
    if (!option || option.disabled) return;
    popup?.hidePopover();
    trigger?.focus({ preventScroll: true });
    if (option.value !== value) onchange(option.value);
  }

  function keepTriggerFocus(event: MouseEvent) {
    // The trigger owns keyboard focus while the listbox is open.
    event.preventDefault();
  }

  function keydown(event: KeyboardEvent) {
    if (event.isComposing || event.ctrlKey || event.metaKey) return;
    if (event.repeat && (event.key === "Enter" || event.key === " ")) {
      // The first press can close the list and return focus to the trigger.
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    if (!open) return;
    switch (event.key) {
      case "Tab":
        popup?.hidePopover();
        return;
      case "Escape":
        popup?.hidePopover();
        break;
      case "Enter":
      case " ":
        choose(active);
        break;
      case "Home":
        highlight(enabled[0] ?? -1);
        break;
      case "End":
        highlight(enabled.at(-1) ?? -1);
        break;
      case "ArrowUp":
      case "ArrowDown": {
        const step = event.key === "ArrowUp" ? -1 : 1;
        const index = enabled.indexOf(active);
        highlight(enabled[Math.max(0, Math.min(index + step, enabled.length - 1))] ?? -1);
        break;
      }
      default: {
        if (event.key.length !== 1 || event.altKey) return;
        const now = performance.now();
        const letter = event.key.toLocaleLowerCase();
        const continuing = now - typedAt < 600 && typed !== letter;
        typed = continuing ? typed + letter : letter;
        typedAt = now;
        const start = Math.max(0, enabled.indexOf(active) + Number(!continuing));
        const ordered = [...enabled.slice(start), ...enabled.slice(0, start)];
        highlight(
          ordered.find((index) => options[index]?.label.toLocaleLowerCase().startsWith(typed)) ??
            active,
        );
      }
    }
    event.preventDefault();
    event.stopPropagation();
    if (open) reveal();
  }
</script>

<button
  {id}
  type="button"
  role="combobox"
  aria-label={label}
  aria-describedby={describedBy}
  aria-expanded={open}
  aria-controls={popupId}
  aria-activedescendant={active < 0 ? undefined : optionId(active)}
  data-arrows-taken={open || undefined}
  {value}
  disabled={disabled || !enabled.length}
  bind:this={trigger}
  class="inline-flex min-w-0 cursor-pointer items-center justify-between gap-2 text-start disabled:cursor-default disabled:opacity-50 {classes}"
  onclick={() => {
    if (open) popup?.hidePopover();
    else if (trigger) popup?.showPopover({ source: trigger });
  }}
  onblur={(event) => {
    if (open && event.relatedTarget && !popup?.contains(event.relatedTarget as Node)) {
      popup?.hidePopover();
    }
  }}
  onkeydown={keydown}
>
  <span class="min-w-0 truncate" lang={selected?.lang}>{selected?.label}</span>
  <Icon name="chevron-down" class="size-4 shrink-0" />
</button>

<ul
  id={popupId}
  role="listbox"
  aria-label={label}
  popover
  bind:this={popup}
  onbeforetoggle={toggle}
  onmousedown={keepTriggerFocus}
  class="fixed inset-auto m-0 w-max max-w-[min(24rem,calc(100vw-1rem))] overflow-y-auto rounded-panel border border-empty bg-surface p-2 text-text shadow-lg"
>
  {#if open}
    {#each options as option, index (option.value)}
      <!-- The combobox owns keyboard focus and activation for these options. -->
      <!-- svelte-ignore a11y_click_events_have_key_events -->
      <li
        id={optionId(index)}
        role="option"
        aria-selected={option.value === value}
        aria-disabled={option.disabled || undefined}
        lang={option.lang}
        data-highlighted={index === active || undefined}
        class="flex min-h-11 items-center gap-2.5 rounded-inner px-3 py-2 text-sm aria-disabled:text-text-muted aria-selected:bg-raised aria-selected:font-semibold data-highlighted:outline-2 data-highlighted:-outline-offset-2 data-highlighted:outline-focus {option.disabled
          ? 'cursor-default'
          : 'cursor-pointer hover:bg-tile'}"
        onclick={() => choose(index)}
      >
        <Icon
          name="check"
          class="size-4 shrink-0 text-accent-text {option.value === value ? '' : 'invisible'}"
        />
        <span class="min-w-0 wrap-anywhere">{option.label}</span>
      </li>
    {/each}
  {/if}
</ul>
