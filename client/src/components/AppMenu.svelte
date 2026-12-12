<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->
<script lang="ts">
  import { useBackend } from "../lib/context";
  import { showIntro } from "../lib/demo-intro.svelte";
  import { chooseLocale, i18n, isLocale, locales, profileName, t } from "../lib/i18n/index.svelte";
  import { navigate } from "../lib/navigation.svelte";
  import { changePlaybackIdentity, playerChoice } from "../lib/player/choice.svelte";
  import { chooseProfile, profiles, resetProfiles } from "../lib/profile.svelte";
  import { demo, homePath, settingsPath, signInPath } from "../lib/routes";
  import { session, signOut } from "../lib/session.svelte";
  import { chooseTheme, theme, themes } from "../lib/theme.svelte";
  import ProfileAvatar from "./ProfileAvatar.svelte";
  import SelectField from "./SelectField.svelte";

  interface Props {
    /** Whether the button sits on a hero, which is dark in both themes. */
    overHero?: boolean;
    showSettings?: boolean;
  }

  let { overHero = false, showSettings = true }: Props = $props();

  /** How long signing out waits for the server to revoke the token. */
  const REVOKE_WAIT_MS = 3000;

  const backend = useBackend();

  const name = $derived(profiles.current ? profileName(profiles.current) : undefined);
  let requestedProfile = $state.raw<{ id: string }>();
  const displayedProfile = $derived(
    profiles.people?.find((profile) => profile.id === requestedProfile?.id) ?? profiles.current,
  );

  function selectProfile(id: string) {
    const request = { id };
    requestedProfile = request;
    void changePlaybackIdentity(async () => {
      const chosen = profiles.people?.find((profile) => profile.id === id);
      if (chosen) chooseProfile(chosen);
    })
      .catch(() => {})
      .finally(() => {
        if (requestedProfile === request) requestedProfile = undefined;
      });
  }

  /** Revokes this device's access token, whose secret would otherwise go on
   * working, and forgets it even if the server cannot be told, without waiting long
   * for a server that does not answer. */
  async function leave(): Promise<void> {
    document.getElementById("app-menu")?.hidePopover();
    let playbackUnconfirmed = false;
    const revoke = async () => {
      let revocationUnconfirmed = false;
      if (session.tokenId) {
        let deadline: ReturnType<typeof setTimeout> | undefined;
        revocationUnconfirmed = !(await Promise.race([
          backend.deleteAccessToken(session.tokenId).then(
            () => true,
            () => false,
          ),
          new Promise<boolean>((resolve) => {
            deadline = setTimeout(() => resolve(false), REVOKE_WAIT_MS);
          }),
        ]));
        clearTimeout(deadline);
      }
      signOut(playerChoice.remote ? { revocationUnconfirmed, playbackUnconfirmed } : undefined);
      resetProfiles();
      navigate(signInPath);
    };
    try {
      await changePlaybackIdentity(revoke, true);
    } catch {
      playbackUnconfirmed = true;
      await revoke();
    }
  }
</script>

<!-- The browser's popover restores focus to the button when it closes. -->
<button
  type="button"
  popovertarget="app-menu"
  data-hero={overHero || undefined}
  aria-label={name ? `${t().nav.profile}: ${name}` : t().nav.menu}
  class="btn size-11 bg-raised px-0 font-bold"
>
  {#if profiles.current}
    <ProfileAvatar profile={profiles.current} class="size-full rounded-xl" />
  {:else}
    <svg
      class="size-5"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      aria-hidden="true"><path d="M4 7h16M4 12h16M4 17h16" /></svg
    >
  {/if}
</button>

<div
  id="app-menu"
  popover
  ontoggle={(event) => {
    // Into the menu, for a remote, whose arrows stay among what an open menu holds.
    if (event.newState === "open")
      event.currentTarget.querySelector<HTMLElement>("a, button")?.focus();
  }}
  class="inset-auto top-18 right-4 m-0 w-64 max-w-[calc(100vw-2rem)] flex-col gap-3 rounded-panel bg-tile p-4 text-text open:flex md:right-10"
>
  {#if profiles.current && profiles.people && profiles.people.length > 1}
    <div class="flex flex-col gap-1.5 text-meta font-semibold">
      <label for="app-menu-profile">{t().nav.profile}</label>
      <SelectField
        id="app-menu-profile"
        label={t().nav.profile}
        value={displayedProfile?.id}
        options={profiles.people.map((profile) => ({
          value: profile.id,
          label: profileName(profile),
        }))}
        onchange={selectProfile}
        class="field bg-surface font-normal"
      />
    </div>
  {/if}
  <div class="flex flex-col gap-1.5 text-meta font-semibold">
    <label for="app-menu-language">{t().nav.language}</label>
    <SelectField
      id="app-menu-language"
      label={t().nav.language}
      value={i18n.locale}
      options={Object.entries(locales).map(([value, { name }]) => ({
        value,
        label: name,
        lang: value,
      }))}
      onchange={(chosen) => {
        if (isLocale(chosen)) chooseLocale(chosen);
      }}
      class="field bg-surface font-normal"
    />
  </div>
  <div class="flex flex-col gap-1.5 text-meta font-semibold">
    <label for="app-menu-theme">{t().nav.theme}</label>
    <SelectField
      id="app-menu-theme"
      label={t().nav.theme}
      value={theme.choice}
      options={themes.map((value) => ({ value, label: t().themes[value] }))}
      onchange={chooseTheme}
      class="field bg-surface font-normal"
    />
  </div>
  {#if showSettings}
    <a
      href={settingsPath()}
      class="btn btn-secondary"
      onclick={() => document.getElementById("app-menu")?.hidePopover()}
    >
      {t().settings.title}
    </a>
  {/if}
  {#if demo}
    <button
      type="button"
      class="btn btn-secondary"
      onclick={() => {
        document.getElementById("app-menu")?.hidePopover();
        showIntro();
        navigate(homePath);
      }}
    >
      {t().demo.about}
    </button>
    <!-- Outside the demo, so the page loads again over the real backend. -->
    <a href="/" class="btn btn-secondary">{t().demo.leave}</a>
  {/if}
  {#if session.token}
    <button type="button" class="btn btn-secondary" onclick={leave}>
      {t().nav.signOut}
    </button>
  {/if}
</div>
