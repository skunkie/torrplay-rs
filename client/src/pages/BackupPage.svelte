<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import SettingsShell from "../components/SettingsShell.svelte";
  import { android, androidBackup } from "../lib/android";
  import { ApiError } from "../lib/api/http";
  import { errorsOf } from "../lib/backend";
  import { useBackend } from "../lib/context";
  import { formatBytes } from "../lib/format";
  import {
    deferredFailure,
    failureMessage,
    i18n,
    localizedDetail,
    t,
  } from "../lib/i18n/index.svelte";
  import { resetProfiles } from "../lib/profile.svelte";
  import { demo } from "../lib/routes";
  import { androidServer } from "../lib/server-platform";
  import { session } from "../lib/session.svelte";
  import BackupView from "./BackupView.svelte";

  /** How long a download's URL lasts: some browsers read it after the click. */
  const DOWNLOAD_URL_MS = 60_000;

  const backend = useBackend();

  let downloading = $state(false);
  let restoring = $state(false);
  let downloadError = $state<() => string>();
  let restoreError = $state<() => string>();
  let restored = $state(false);

  /** Hands `archive` to the browser as a download. The request needs the access
   * token, which a plain link could not send. */
  function save(archive: Blob, name: string): void {
    const url = URL.createObjectURL(archive);
    const link = document.createElement("a");
    link.href = url;
    link.download = name;
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), DOWNLOAD_URL_MS);
  }

  /** Why a backup failed: the client's words for what it knows of, with the
   * member at fault when the server names one. */
  function refusal(error: unknown): string {
    if (error instanceof ApiError && error.type === "backup-capacity-exceeded") {
      return t().backup.serverCapacity;
    }
    if (error instanceof ApiError && error.type === "insufficient-storage") {
      return t().backup.noSpace;
    }
    if (!(error instanceof ApiError) || error.type !== "validation-failed") {
      return failureMessage(error);
    }
    const [first] = errorsOf(error);
    const words = t().backup;
    if (!first) return words.notBackup;
    const hints: Record<string, string> = {
      profiles: first.pointer === "/profiles" ? words.invalidProfiles : words.invalidProfile,
      torrents: words.invalidTorrent,
      settings: words.invalidSettings,
    };
    const section = first.pointer?.split("/")[1];
    const hint = section && Object.hasOwn(hints, section) ? hints[section] : "";
    return [words.notBackup, localizedDetail(first.detail, hint ?? "")].filter(Boolean).join(" ");
  }
  function capacityMessage(reason?: string): string {
    const words = t().backup;
    const [code, maximum, measured] = reason?.split(":") ?? [];
    if (!code || !Object.hasOwn(words.limits, code)) return words.capacity;
    const message = words.limits[code as keyof typeof words.limits];
    const limit = Number(maximum);
    const observed = Number(measured);
    if (!Number.isSafeInteger(limit) || limit <= 0) return message;
    const counts = ["entries", "currentTorrents", "torrents", "rows", "replacementRows"].includes(
      code,
    );
    const number = new Intl.NumberFormat(i18n.locale);
    const format = (value: number) => (counts ? number.format(value) : formatBytes(value, "down"));
    const actual =
      Number.isSafeInteger(observed) && observed > limit && format(observed) !== format(limit)
        ? words.measured.replace("{0}", format(observed))
        : "";
    return [message, words.maximum.replace("{0}", format(limit)), actual].filter(Boolean).join(" ");
  }
  const restoreRefusals = [
    [408, "request-timeout"],
    [413, "content-too-large"],
    [415, "unsupported-media-type"],
    [422, "validation-failed"],
    [500, "internal-error"],
    [500, "backup-capacity-exceeded"],
    [503, "engine-unavailable"],
    [507, "insufficient-storage"],
  ] as const;

  // A proxy may replace the response after the write committed. Only the
  // documented server failures confirm that the replacement failed.
  function restoreFailure(error: unknown, size: number): string {
    if (!(error instanceof ApiError)) return t().backup.unconfirmed;
    if (!restoreRefusals.some(([status, name]) => error.confirms(status, name))) {
      return t().backup.unconfirmed;
    }
    if (error.status === 408) return t().backup.timedOut;
    if (error.status === 415) return t().backup.notBackup;
    if (
      androidServer &&
      error.backupLimitBytes !== undefined &&
      size > error.backupLimitBytes &&
      error.status === 413
    ) {
      return capacityMessage("zip:" + error.backupLimitBytes + ":" + size);
    }
    return refusal(error);
  }

  let transferred = $state(0);
  let result = $state<() => string | undefined>();
  function transferMessage({
    status,
    uncertain,
    interruption,
    capacity,
    conflict,
  }: Awaited<ReturnType<typeof androidBackup>>) {
    const words = t().backup;
    if (uncertain) return words.uncertain;
    if (interruption === "background") return words.backgroundInterrupted;
    if (interruption === "network") return words.interrupted;
    switch (status) {
      case 200:
        return words.saved;
      case 204:
        return words.restored;
      case 401: // The bridge routes rejected credentials to sign-in.
      case 499:
        return undefined;
      case 408:
        return words.timedOut;
      case 409:
        return conflict === "foreground" ? words.foreground : words.busy;
      case 503:
        return words.busy;
      case 413:
        return capacityMessage(capacity);
      case 507:
        return words.transferNoSpace;
      case 424:
        return words.partial;
      case 400:
      case 422:
        return words.notBackup;
      default:
        return words.provider;
    }
  }

  async function transfer(restore: boolean) {
    transferred = 0;
    downloading = !restore;
    restoring = restore;
    result = undefined;
    try {
      const reply = await androidBackup(restore, session.token, (count) => (transferred = count));
      if (reply.status === 204 && !reply.uncertain) resetProfiles();
      result = () => transferMessage(reply);
    } catch (error) {
      result = deferredFailure(error);
    } finally {
      downloading = false;
      restoring = false;
    }
  }
</script>

{#if android}
  <SettingsShell section="backup" current="backup">
    <div class="space-y-4">
      <p>{t().backup.downloadBody}</p>
      <p>{t().backup.downloadSecret}</p>
      <button
        class="rounded-lg bg-accent px-4 py-2"
        disabled={downloading || restoring}
        onclick={() => transfer(false)}
        >{downloading ? t().backup.downloading : t().backup.downloadTitle}</button
      >
      <p>{t().backup.restoreBody}</p>
      <button
        class="rounded-lg bg-accent px-4 py-2"
        disabled={downloading || restoring}
        onclick={() => transfer(true)}
        >{restoring ? t().backup.restoring : t().backup.restoreTitle}</button
      >
      {#if (downloading || restoring) && transferred}
        <p>{formatBytes(transferred)}</p>
      {/if}
      <p role="status">{result?.() ?? ""}</p>
    </div>
  </SettingsShell>
{:else}
  <BackupView
    {downloading}
    {restoring}
    downloadError={downloadError?.()}
    restoreError={restoreError?.()}
    {restored}
    ondownload={async () => {
      downloading = true;
      downloadError = undefined;
      try {
        const { archive, name } = await backend.getBackup();
        save(archive, name);
      } catch (error) {
        downloadError = () => refusal(error);
      } finally {
        downloading = false;
      }
    }}
    onrestore={async (archive) => {
      restoring = true;
      restoreError = undefined;
      restored = false;
      try {
        await backend.restoreBackup(archive);
        restored = true;
        // The current profile may be gone, and the rest may have changed.
        if (!demo) resetProfiles();
      } catch (error) {
        const size = archive.size;
        restoreError = () => restoreFailure(error, size);
      } finally {
        restoring = false;
      }
    }}
  />
{/if}
