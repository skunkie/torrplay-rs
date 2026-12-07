<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import type { Snippet } from "svelte";

  interface Props {
    /** Whether it shows. */
    open: boolean;
    title: string;
    confirm: string;
    cancel: string;
    busy: boolean;
    /** Asks to go ahead; the owner closes it when that is done. */
    onconfirm: () => void;
    /** Told when it is dismissed, by its button or the Escape key. */
    oncancel: () => void;
    children?: Snippet;
  }

  let { open, title, confirm, cancel, busy, onconfirm, oncancel, children }: Props = $props();

  const titleId = $props.id();
  let dialog = $state<HTMLDialogElement>();
  let heading = $state<HTMLHeadingElement>();

  // A modal `dialog` makes the page behind it inert.
  $effect(() => {
    if (!dialog) return;
    if (open && !dialog.open) {
      dialog.showModal();
      // A short dialog should open on its question. The browser can defer
      // scrolling the focused Cancel button into view until after showModal().
      if (heading && dialog.scrollHeight > dialog.clientHeight) {
        heading.tabIndex = -1;
        heading.focus({ preventScroll: true });
        dialog.scrollTop = 0;
      }
    } else if (!open && dialog.open) {
      dialog.close();
      heading?.removeAttribute("tabindex");
    }
  });
</script>

<dialog
  bind:this={dialog}
  aria-labelledby={titleId}
  class="m-auto max-h-[calc(100dvh-2rem)] w-115 max-w-[calc(100vw-2rem)] overflow-y-auto rounded-panel bg-surface p-4 wrap-anywhere text-text backdrop:bg-scrim/60 sm:p-6"
  oncancel={(event) => {
    event.preventDefault();
    oncancel();
  }}
>
  <div class="flex flex-col gap-3">
    <h2 bind:this={heading} id={titleId} class="text-xl font-bold">{title}</h2>
    {@render children?.()}
    <div class="mt-2 flex flex-wrap justify-end gap-2">
      <button
        type="button"
        class="btn h-auto min-h-11 max-w-full bg-tile px-3 py-2 text-center text-text sm:px-4"
        onclick={oncancel}
      >
        {cancel}
      </button>
      <button
        type="button"
        class="btn h-auto min-h-11 max-w-full bg-arriving px-3 py-2 text-center text-on-accent sm:px-4"
        disabled={busy}
        onclick={onconfirm}
      >
        {confirm}
      </button>
    </div>
  </div>
</dialog>
