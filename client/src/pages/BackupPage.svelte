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
  import { failureMessage, i18n, t } from "../lib/i18n/index.svelte";
  import { resetProfiles } from "../lib/profile.svelte";
  import { androidServer } from "../lib/server-platform";
  import { session } from "../lib/session.svelte";
  import BackupView from "./BackupView.svelte";

  /** How long a download's URL lasts: some browsers read it after the click. */
  const DOWNLOAD_URL_MS = 60_000;

  const backend = useBackend();

  let downloading = $state(false);
  let restoring = $state(false);
  let downloadError = $state<string>();
  let restoreError = $state<string>();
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
    return first ? `${t().backup.notBackup} ${first.detail}` : t().backup.notBackup;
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
  const problemPrefix = "tag:skunkie.github.io,2026:torrplay/problems/";
  const restoreRefusals = new Map([
    [problemPrefix + "internal-error", 500],
    [problemPrefix + "backup-capacity-exceeded", 500],
    [problemPrefix + "engine-unavailable", 503],
    [problemPrefix + "insufficient-storage", 507],
  ]);

  // A proxy may replace the response after the write committed. Only the
  // documented server failures confirm that the replacement failed.
  function restoreFailure(error: unknown, archive: File): string {
    if (!(error instanceof ApiError)) return t().backup.unconfirmed;
    if (error.status >= 500) {
      const problem = error.problem;
      if (problem?.status !== error.status || restoreRefusals.get(problem.type) !== error.status) {
        return t().backup.unconfirmed;
      }
    }
    if (
      androidServer &&
      error.backupLimitBytes !== undefined &&
      archive.size > error.backupLimitBytes &&
      error.status === 413 &&
      error.type === "content-too-large"
    ) {
      return capacityMessage("zip:" + error.backupLimitBytes + ":" + archive.size);
    }
    return refusal(error);
  }

  let transferred = $state(0);
  let result = $state<string>();
  async function transfer(restore: boolean) {
    transferred = 0;
    downloading = !restore;
    restoring = restore;
    result = undefined;
    try {
      const { status, capacity, conflict, uncertain } = await androidBackup(
        restore,
        session.token,
        (count) => (transferred = count),
      );
      const words = t().backup;
      if (uncertain) {
        result = words.uncertain;
        return;
      }
      switch (status) {
        case 200:
          result = words.saved;
          break;
        case 204:
          resetProfiles();
          result = words.restored;
          break;
        case 401: // The bridge routes rejected credentials to sign-in.
        case 499:
          break;
        case 409:
          result = conflict === "foreground" ? words.foreground : words.busy;
          break;
        case 413:
          result = capacityMessage(capacity);
          break;
        case 507:
          result = words.transferNoSpace;
          break;
        case 424:
          result = words.partial;
          break;
        case 400:
        case 422:
          result = words.notBackup;
          break;
        default:
          result = words.provider;
      }
    } catch (error) {
      result = failureMessage(error);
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
      <p role="status">{result ?? ""}</p>
    </div>
  </SettingsShell>
{:else}
  <BackupView
    {downloading}
    {restoring}
    {downloadError}
    {restoreError}
    {restored}
    ondownload={async () => {
      downloading = true;
      downloadError = undefined;
      try {
        const { archive, name } = await backend.getBackup();
        save(archive, name);
      } catch (error) {
        downloadError = refusal(error);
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
        resetProfiles();
      } catch (error) {
        restoreError = restoreFailure(error, archive);
      } finally {
        restoring = false;
      }
    }}
  />
{/if}
