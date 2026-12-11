// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import App from "./App.svelte";
import { clearAddition } from "./lib/addition.svelte";
import { ApiError } from "./lib/api/http";
import type { Backend } from "./lib/backend";
import { en } from "./lib/i18n/en";
import { location, navigate, replaceQuery } from "./lib/navigation.svelte";
import { changePlaybackIdentity, playerChoice } from "./lib/player/choice.svelte";
import { chooseProfile, resetProfiles } from "./lib/profile.svelte";
import { addPath, homePath, libraryPath, settingsPath, titlePath } from "./lib/routes";
import { session, signIn, signOut } from "./lib/session.svelte";
import { fakeBackend, profile, system, torrent } from "./testing";

const shown = torrent(1);

function backend(members: Partial<Backend> = {}): Backend {
  return fakeBackend({
    listProfiles: vi.fn(async () => [profile(1, "Ana")]),
    listUpNext: vi.fn(async () => ({
      unchanged: false as const,
      data: { items: [], links: {} },
      etag: '"u"',
    })) as never,
    listTorrents: vi.fn(async () => ({
      unchanged: false as const,
      data: {
        items: [shown],
        total_count: 1,
        facets: { total_count: 1, categories: [], genres: [], uncategorized: 0 },
        links: {},
      },
      etag: '"l"',
    })) as never,
    getTorrent: vi.fn(async () => ({ unchanged: false as const, data: shown, etag: '"t"' })),
    ...members,
  });
}

/** A drop or paste of `files`, as the window receives it. */
function holding(files: File[]): DataTransfer {
  return {
    types: ["Files"],
    files,
    getData: () => "",
  } as unknown as DataTransfer;
}

const IMAGE = new File(["x"], "screenshot.png", { type: "image/png" });
const METAINFO = new File(["d"], "harbor.torrent");

beforeEach(() => {
  resetProfiles();
  localStorage.clear();
  vi.mocked(window.scrollTo).mockClear();
});

afterEach(() => {
  clearAddition();
  delete window.__TORRPLAY_PLAYER_CHOICE__;
  playerChoice.supported = false;
  playerChoice.remote = false;
  playerChoice.options = undefined;
  playerChoice.unconfirmed = false;
  signOut();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  navigate(homePath);
});

it("can remove an unavailable installed player from playback settings", async () => {
  let status: NonNullable<typeof playerChoice.options> = {
    player: "installed",
    torrplay: false,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: true,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    external: false,
    unconfirmed: false,
  };
  const invoke = vi.fn(
    async (request: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (request.action === "clear_application") {
        status = { ...status, installed_configured: false, player: "built_in" };
      }
      return status;
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });

  const remove = await screen.findByRole("button", { name: "Remove from settings" });
  expect(screen.queryByText("Advanced")).not.toBeInTheDocument();
  remove.focus();
  await fireEvent.click(remove);
  expect(invoke).toHaveBeenCalledWith({ action: "clear_application" }, undefined);
  await waitFor(() =>
    expect(screen.queryByRole("button", { name: "Remove from settings" })).not.toBeInTheDocument(),
  );
  expect((document.querySelector("#default-player") as HTMLSelectElement).value).toBe("built_in");
  expect(screen.getByRole("button", { name: "Choose application" })).toHaveFocus();
});

it("offers the application picker without bundled TorrPlayer", async () => {
  const options: NonNullable<typeof playerChoice.options> = {
    player: "built_in",
    torrplay: false,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard",
    installed: null,
    installed_configured: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    external: false,
    unconfirmed: false,
  };
  const invoke = vi.fn(async () => options);
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });

  const picker = await screen.findByRole("button", { name: "Choose application" });
  expect(picker).toBeEnabled();
  await fireEvent.click(picker);
  expect(invoke).toHaveBeenCalledWith({ action: "pick_application" }, undefined);
});

it("shows only the default player setting in a remote session", async () => {
  const invoke = vi.fn(async () => ({
    player: "torrplay" as const,
    torrplay: true,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    external: false,
    unconfirmed: false,
  }));
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });

  expect(
    await screen.findByRole("combobox", { name: en.playerChoice.defaultPlayer }),
  ).toBeEnabled();
  expect(screen.queryByRole("button", { name: en.playerChoice.chooseApplication })).toBeNull();
  expect(screen.queryByText(en.playerChoice.advanced)).toBeNull();
});

it("shows incompatible remote player settings before an edit and clears the warning on recovery", async () => {
  vi.useFakeTimers();
  try {
    let incompatible = true;
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
      async () => ({
        ...localPlayerOptions(),
        ...(incompatible ? { required_player_settings_version: 1 } : {}),
      }),
      { playbackAction: () => undefined },
    );
    playerChoice.supported = true;
    playerChoice.remote = true;
    navigate(settingsPath("playback"));
    render(App, { backend: backend() });
    await vi.advanceTimersByTimeAsync(1);
    const picker = screen.getByRole("combobox", { name: en.playerChoice.defaultPlayer });
    expect(picker).toBeDisabled();
    expect(screen.getByText(en.playerChoice.settingsVersion(1))).toBeInTheDocument();
    incompatible = false;
    await vi.advanceTimersByTimeAsync(1100);
    expect(picker).toBeEnabled();
    expect(screen.queryByText(en.playerChoice.settingsVersion(1))).toBeNull();
  } finally {
    vi.useRealTimers();
  }
});

it("explains the required player settings version only for incompatible files", async () => {
  let error: Error = Object.assign(new Error("incompatible"), {
    required_player_settings_version: 1,
  });
  const invoke = vi.fn(
    async (request: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (request.action === "set") throw error;
      return localPlayerOptions();
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });

  const picker = await screen.findByRole("combobox", { name: en.playerChoice.defaultPlayer });
  async function chooseTorrPlayer() {
    await fireEvent.click(picker);
    await fireEvent.click(screen.getByRole("option", { name: "TorrPlayer" }));
  }
  await chooseTorrPlayer();
  expect(await screen.findByText(en.playerChoice.settingsVersion(1))).toHaveTextContent(
    "format version 1 for player.json",
  );
  error = new Error("write failed");
  await chooseTorrPlayer();
  expect(await screen.findByText(en.playerChoice.settingsFailed)).toBeInTheDocument();
  expect(screen.queryByText(en.playerChoice.settingsVersion(1))).toBeNull();
});

it("keeps TorrPlayer buffer presets under a collapsed disclosure and saves a selection", async () => {
  let status: NonNullable<typeof playerChoice.options> = {
    player: "built_in",
    torrplay: true,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard",
    installed: null,
    installed_configured: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    external: false,
    unconfirmed: false,
  };
  const invoke = vi.fn(
    async (request: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (request.action === "set_torrplayer_buffer") {
        status = { ...status, preferences_revision: 1, torrplayer_buffer: request.preset };
      }
      return status;
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });

  const advanced = await screen.findByText("Advanced");
  expect(advanced.parentElement).not.toHaveAttribute("open");
  await fireEvent.click(advanced);
  const buffer = screen.getByRole("combobox", { name: "TorrPlayer buffer" });
  expect(buffer).toHaveTextContent("Standard (5 s / 64 MiB)");
  await fireEvent.click(buffer);
  expect(
    screen.getByRole("option", { name: "Larger (10\u00A0s / 96\u00A0MiB)" }),
  ).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("option", { name: "Largest (15\u00A0s / 128\u00A0MiB)" }));
  expect(invoke).toHaveBeenCalledWith(
    { action: "set_torrplayer_buffer", preset: "largest" },
    undefined,
  );
  await waitFor(() => expect(buffer).toHaveTextContent("Largest (15 s / 128 MiB)"));
  expect(buffer).toHaveFocus();
});

function localPlayerOptions() {
  return {
    player: "built_in" as const,
    torrplay: true,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard" as const,
    installed: null,
    installed_configured: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    external: false,
    unconfirmed: false,
  };
}

it("polls only when the desktop requests recovery, independently of warnings", async () => {
  vi.useFakeTimers();
  try {
    const person = profile(1, "Ana");
    let polls = 0;
    const options = localPlayerOptions();
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
      async (choice: { action: string }) => {
        if (choice.action === "options") return { ...options };
        if (choice.action === "recover") polls++;
        return null;
      },
      { playbackAction: () => undefined },
    );
    playerChoice.supported = true;
    chooseProfile(person);
    render(App, { backend: backend({ listProfiles: async () => [person] }) });
    await vi.advanceTimersByTimeAsync(1);
    expect(polls).toBeGreaterThan(0);
    const initial = polls;
    playerChoice.unconfirmed = true;
    options.unconfirmed = true;
    await vi.advanceTimersByTimeAsync(5000);
    expect(polls).toBe(initial);
    options.unconfirmed = false;
    playerChoice.unconfirmed = false;
    options.recovery_pending = true;
    await vi.advanceTimersByTimeAsync(5000);
    expect(polls).toBe(initial + 1);
    options.recovery_pending = false;
    await vi.advanceTimersByTimeAsync(5000);
    expect(polls).toBe(initial + 1);
  } finally {
    vi.useRealTimers();
  }
});

it("dismisses a progress warning across polls without stopping recovery or hiding new warnings", async () => {
  vi.useFakeTimers();
  try {
    const [first, second] = [profile(1, "Ana"), profile(2, "Bo")];
    const status = { ...localPlayerOptions(), unconfirmed: true, recovery_pending: true };
    const invoke = vi.fn(async (choice: { action: string }) =>
      choice.action === "options" ? { ...status } : null,
    );
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
    playerChoice.supported = true;
    chooseProfile(first);
    render(App, { backend: backend({ listProfiles: async () => [first, second] }) });
    await vi.advanceTimersByTimeAsync(1);
    const warning = () => screen.queryByText(en.playerChoice.progressUnconfirmed);
    const dismiss = () => fireEvent.click(screen.getByRole("button", { name: "Got it" }));
    expect(warning()).toBeInTheDocument();
    await dismiss();
    invoke.mockClear();
    navigate(libraryPath);
    await vi.advanceTimersByTimeAsync(6000);
    expect(invoke).toHaveBeenCalledWith(expect.objectContaining({ action: "recover" }), undefined);
    expect(playerChoice.options?.unconfirmed).toBe(true);
    expect(warning()).not.toBeInTheDocument();

    status.unconfirmed = false;
    await vi.advanceTimersByTimeAsync(1100);
    status.unconfirmed = true;
    await vi.advanceTimersByTimeAsync(1100);
    expect(warning()).toBeInTheDocument();
    await dismiss();
    chooseProfile(second);
    await vi.advanceTimersByTimeAsync(1);
    expect(warning()).toBeInTheDocument();
  } finally {
    vi.useRealTimers();
  }
});

it("does not duplicate the native journal version warning with a floating notice", async () => {
  const options = { ...localPlayerOptions(), unconfirmed: true };
  playerChoice.options = { ...options, required_progress_version: 1 };
  playerChoice.unconfirmed = true;
  render(App, { backend: backend() });
  await tick();
  expect(screen.queryByText(en.playerChoice.progressUnconfirmed)).not.toBeInTheDocument();
  playerChoice.options = options;
  await tick();
  expect(screen.getByText(en.playerChoice.progressUnconfirmed)).toBeInTheDocument();
});

it("skips recovery for a profile superseded during native invalidation", async () => {
  const [first, second, third] = [profile(1, "Ana"), profile(2, "Bo"), profile(3, "Cy")];
  const recovered: string[] = [];
  let finishInvalidation = () => {};
  const waiting = new Promise<void>((resolve) => {
    finishInvalidation = resolve;
  });
  const options = localPlayerOptions();
  let invalidations = 0;
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "invalidate" && ++invalidations === 1) await waiting;
      if (choice.action === "recover") recovered.push(choice.profile_id);
      return options;
    },
    { playbackAction: () => undefined },
  );
  playerChoice.supported = true;
  chooseProfile(first);
  render(App, { backend: backend({ listProfiles: async () => [first, second, third] }) });
  await waitFor(() => expect(recovered).toContain(first.id));
  chooseProfile(second);
  await waitFor(() => expect(invalidations).toBe(1));
  chooseProfile(third);
  await waitFor(() => expect(recovered).toContain(third.id));
  finishInvalidation();
  // Yield until the invalidation reply and its awaiting effect have run.
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  expect(recovered).not.toContain(second.id);
});

it("keeps an unconfirmed remote save visible across player polls", async () => {
  vi.useFakeTimers();
  const first = profile(1, "Ana");
  const second = profile(2, "Bo");
  let finishInvalidation = () => {};
  const invalidation = new Promise<void>((resolve) => {
    finishInvalidation = resolve;
  });
  const options: NonNullable<typeof playerChoice.options> = {
    player: "built_in",
    torrplay: true,
    recovery_pending: false,
    preferences_revision: 0,
    torrplayer_buffer: "standard",
    installed: null,
    installed_configured: false,
    generation: 0,
    installed_active: false,
    launch_pending: false,
    torrplay_starting: false,
    installed_starting: false,
    external: false,
    unconfirmed: false,
  };
  const invoke = vi.fn<(choice: { action: string }) => Promise<typeof options>>(async (choice) => {
    if (choice.action === "invalidate") await invalidation;
    return options;
  });
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  chooseProfile(first);
  const app = render(App, { backend: backend({ listProfiles: async () => [first, second] }) });
  try {
    await vi.advanceTimersByTimeAsync(0);
    playerChoice.unconfirmed = true;
    await vi.advanceTimersByTimeAsync(6000);
    expect(invoke).toHaveBeenCalledWith({ action: "options" }, undefined);
    expect(invoke.mock.calls.map(([choice]) => choice.action)).not.toContain("recover");
    expect(screen.getByText(en.playerChoice.progressUnconfirmed)).toBeInTheDocument();

    chooseProfile(second);
    await vi.advanceTimersByTimeAsync(0);
    expect(invoke).toHaveBeenCalledWith({ action: "invalidate" }, undefined);
    expect(invoke.mock.calls.map(([choice]) => choice.action)).not.toContain("recover");
    expect(screen.queryByText(en.playerChoice.progressUnconfirmed)).not.toBeInTheDocument();

    playerChoice.unconfirmed = true;
    finishInvalidation();
    await vi.advanceTimersByTimeAsync(0);
    expect(screen.getByText(en.playerChoice.progressUnconfirmed)).toBeInTheDocument();
  } finally {
    finishInvalidation();
    app.unmount();
    vi.useRealTimers();
  }
});

it("keeps what was typed when moving from the settings page to one of its sections", async () => {
  navigate(settingsPath());
  render(App, { backend: backend() });
  const field = await screen.findByLabelText("Memory for pieces");
  await fireEvent.input(field, { target: { value: "123" } });

  await fireEvent.click(screen.getByRole("link", { name: "Network and DLNA" }));
  await waitFor(() => expect(location.path).toBe(settingsPath("network")));
  await fireEvent.click(screen.getByRole("link", { name: "Playback and cache" }));

  expect(await screen.findByLabelText("Memory for pieces")).toHaveValue("123");
});

it("asks before the back button leaves what was typed, and stays when told to", async () => {
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });
  await fireEvent.input(await screen.findByLabelText("Memory for pieces"), {
    target: { value: "123" },
  });
  const here = location.path;

  window.history.replaceState(null, "", homePath);
  window.dispatchEvent(new PopStateEvent("popstate"));

  const prompt = await screen.findByRole("dialog", { name: en.common.leave });
  await fireEvent(prompt, new Event("cancel", { cancelable: true }));
  expect(location.path).toBe(here);
  expect(window.location.pathname).toBe(here);
});

it("starts a new page at its top", async () => {
  render(App, { backend: backend() });

  navigate(libraryPath);
  expect(window.scrollTo).toHaveBeenCalledWith(0, 0);
});

it("keeps a query in a browser whose URLSearchParams has no size, as TVs may", () => {
  navigate(libraryPath);
  const query = new URLSearchParams({ q: "show" });
  Object.defineProperty(query, "size", { value: undefined });

  replaceQuery(query);

  expect(location.search).toBe("?q=show");
});

it("starts following navigation once, however many pages it then shows", async () => {
  const added = vi.spyOn(window, "addEventListener");
  navigate(homePath);
  render(App, { backend: backend() });
  await screen.findByRole("main");
  const count = () => added.mock.calls.filter(([type]) => type === "popstate").length;
  const started = count();

  navigate(libraryPath);
  await tick();
  navigate(homePath);
  await tick();

  expect(count()).toBe(started);
});

it("puts a page back where it was once it is tall enough, unless the viewer scrolls", async () => {
  navigate(libraryPath);
  render(App, { backend: backend() });
  await screen.findByRole("heading", { level: 1, name: "Library" });
  const scrollY = vi.spyOn(window, "scrollY", "get").mockReturnValue(300);
  navigate(titlePath(shown.id));
  scrollY.mockReturnValue(0);
  vi.mocked(window.scrollTo).mockClear();

  window.history.back();
  await waitFor(() => expect(window.scrollTo).toHaveBeenCalledWith(0, 300));
  await waitFor(() => expect(location.path).toBe(libraryPath));
  const tries = vi.mocked(window.scrollTo).mock.calls.length;
  await new Promise((resolve) => setTimeout(resolve, 60));
  expect(vi.mocked(window.scrollTo).mock.calls.length).toBeGreaterThan(tries);

  window.dispatchEvent(new Event("wheel"));
  const stopped = vi.mocked(window.scrollTo).mock.calls.length;
  await new Promise((resolve) => setTimeout(resolve, 60));
  expect(vi.mocked(window.scrollTo).mock.calls.length).toBe(stopped);
});

it("names the page in the document's title", async () => {
  navigate(libraryPath);
  render(App, { backend: backend() });
  await waitFor(() => expect(document.title).toBe("Library — TorrPlay"));

  navigate(titlePath(shown.id));
  await waitFor(() => expect(document.title).toBe("Title 1 — TorrPlay"));

  navigate(homePath);
  await waitFor(() => expect(document.title).toBe("TorrPlay"));
});

it("moves focus into a new page", async () => {
  navigate(homePath);
  render(App, { backend: backend() });
  await screen.findByRole("main");

  navigate(libraryPath);

  await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("main")));
});

it("goes back from a title to the list it was reached from", async () => {
  navigate(`${libraryPath}?genre=Drama`);
  render(App, { backend: backend() });
  await screen.findByRole("heading", { level: 1, name: "Library" });

  navigate(titlePath(shown.id));

  const back = await screen.findByRole("link", { name: "Back" });
  expect(back).toHaveAttribute("href", `${libraryPath}?genre=Drama`);
});

it("goes back to the list the client opened on", async () => {
  window.history.pushState(null, "", `${libraryPath}?genre=Drama`);
  render(App, { backend: backend() });
  await screen.findByRole("heading", { level: 1, name: "Library" });

  navigate(titlePath(shown.id));

  const back = await screen.findByRole("link", { name: "Back" });
  expect(back).toHaveAttribute("href", `${libraryPath}?genre=Drama`);
});

it("keeps Home as the Back destination for a title opened directly", async () => {
  window.history.pushState(null, "", titlePath(shown.id));
  render(App, { backend: backend() });
  expect(await screen.findByRole("link", { name: "Back" })).toHaveAttribute("href", homePath);

  navigate(libraryPath);
  await screen.findByRole("heading", { level: 1, name: "Library" });
  window.history.back();

  expect(await screen.findByRole("link", { name: "Back" })).toHaveAttribute("href", homePath);
});

it("leaves the page for a dropped torrent file, but not for another file", async () => {
  navigate(libraryPath);
  render(App, {
    backend: backend({
      previewTorrent: vi.fn(async () => {
        throw new TypeError("offline");
      }),
    }),
  });
  await screen.findByRole("heading", { level: 1, name: "Library" });

  await fireEvent.drop(window, { dataTransfer: holding([IMAGE]) });
  expect(location.path).toBe(libraryPath);

  await fireEvent.drop(window, { dataTransfer: holding([METAINFO]) });
  expect(location.path).toBe(addPath);
});

it("leaves for a dropped file whose name and type say nothing, as a download's may", async () => {
  navigate(libraryPath);
  render(App, {
    backend: backend({
      previewTorrent: vi.fn(async () => {
        throw new TypeError("offline");
      }),
    }),
  });
  await screen.findByRole("heading", { level: 1, name: "Library" });

  await fireEvent.drop(window, { dataTransfer: holding([new File(["d"], "download")]) });

  expect(location.path).toBe(addPath);
});

it("says why when another file is dropped on the add page itself", async () => {
  navigate(addPath);
  render(App, {
    backend: backend({
      previewTorrent: vi.fn(async () => {
        throw new ApiError(400, {
          type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
          title: "Invalid",
          status: 400,
        });
      }),
    }),
  });
  await screen.findByLabelText("Magnet link");

  await fireEvent.drop(window, { dataTransfer: holding([IMAGE]) });

  expect(await screen.findByRole("alert")).toHaveTextContent(en.add.fileInvalid);
});

it("does not let a dropped file take away what was typed without asking", async () => {
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });
  await fireEvent.input(await screen.findByLabelText("Memory for pieces"), {
    target: { value: "123" },
  });

  await fireEvent.drop(window, { dataTransfer: holding([METAINFO]) });

  const prompt = await screen.findByRole("dialog", { name: en.common.leave });
  await fireEvent.click(within(prompt).getByRole("button", { name: en.common.cancel }));
  expect(location.path).toBe(settingsPath("playback"));
});

it.each(["/sign-in", "/sign-in/"])("keeps a live session when Back revisits %s", async (path) => {
  signIn({ secret: "tpa_secret", id: "tok_1" });
  navigate(path + "?next=%2Flibrary");
  render(App, { backend: backend() });
  await waitFor(() => expect(location.path).toBe(libraryPath));
  await waitFor(() => expect(screen.queryByLabelText("Password")).toBeNull());
});

it("invalidates once for an explicit profile switch and again for a direct change", async () => {
  const first = profile(1, "Ana");
  const second = profile(2, "Bo");
  const invoke = vi.fn(async () => null);
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  chooseProfile(first);
  render(App, { backend: backend({ listProfiles: async () => [first, second] }) });
  await tick();
  invoke.mockClear();
  await changePlaybackIdentity(async () => chooseProfile(second));
  await tick();
  expect(invoke).toHaveBeenCalledTimes(1);
  chooseProfile(first);
  await tick();
  expect(invoke).toHaveBeenCalledTimes(2);
});

it("still stops ready playback if credentials expire during a profile switch", async () => {
  let resolve = () => {};
  const promise = new Promise<void>((finish) => {
    resolve = finish;
  });
  const invoke = vi.fn(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "invalidate" && !choice.sign_out) await promise;
      return null;
    },
  );
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  signIn({ secret: "tpa_secret", id: "tok_1" });
  render(App, { backend: backend() });
  await tick();
  const switching = changePlaybackIdentity(async () => {});
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith({ action: "invalidate", sign_out: false }, undefined),
  );
  signOut();
  resetProfiles();
  resolve();
  await switching;
  await tick();
  expect(invoke).toHaveBeenCalledWith({ action: "invalidate", sign_out: true }, undefined);
});

it("keeps a pending menu sign-out ahead of a password change", async () => {
  signIn({ secret: "old", id: "old-id" });
  let release!: () => void;
  const pending = new Promise<void>((resolve) => {
    release = resolve;
  });
  const invoke = vi.fn(async (choice: { action: string }) => {
    if (choice.action === "invalidate") await pending;
    return null;
  });
  playerChoice.supported = true;
  playerChoice.remote = true;
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  const remove = vi.fn(async () => new Response(null, { status: 204 }));
  vi.stubGlobal("fetch", remove);
  const change = vi.fn(async () => {
    throw new Error("wrong password");
  });
  navigate(settingsPath("security"));
  render(App, {
    backend: backend({
      getPassword: async () => ({
        updated_at: "2026-01-01T00:00:00Z",
        links: { self: "/api/v1/password" },
      }),
      listAccessTokens: async () => [],
      setPassword: change,
    }),
  });
  await fireEvent.click(await screen.findByRole("button", { name: "Change password" }));
  for (const label of ["Current password", "New password", "Repeat the new password"]) {
    await fireEvent.input(await screen.findByLabelText(label), {
      target: { value: label === "Current password" ? "old passphrase" : "new passphrase" },
    });
  }
  await fireEvent.click(screen.getByLabelText(/Sign out every device/));
  const submit = screen.getByRole("button", { name: "Change password" });
  await fireEvent.click(screen.getByRole("button", { name: "Sign out", hidden: true }));
  try {
    expect(submit).toBeDisabled();
    const form = submit.closest("form");
    if (!form) throw new Error("Missing password form");
    await fireEvent.submit(form);
  } finally {
    release();
  }
  await waitFor(() => expect(session.token).toBeUndefined());
  expect(remove).toHaveBeenCalledOnce();
  expect(change).not.toHaveBeenCalled();
});

it("finishes menu sign-out before a delayed password-change login and revokes its reply", async () => {
  const invoke = vi.fn(async () => null);
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  signIn({ secret: "old", id: "old-id" });
  let resolve!: () => void;
  const pending = new Promise<void>((done) => {
    resolve = done;
  });
  const issue = vi.fn(async () => {
    await pending;
    return {
      secret: "new",
      id: "new-id",
      name: "browser",
      scope: "api" as const,
      created_at: "2026-01-01T00:00:00Z",
      expires_at: null,
      last_used_at: null,
      links: { self: "/api/v1/access-tokens/new-id" },
    };
  });
  const remove = vi.fn<(request: Request) => Promise<Response>>(
    async () => new Response(null, { status: 204 }),
  );
  vi.stubGlobal("fetch", remove);
  navigate(settingsPath("security"));
  render(App, {
    backend: backend({
      getPassword: async () => ({
        updated_at: "2026-01-01T00:00:00Z",
        links: { self: "/api/v1/password" },
      }),
      listAccessTokens: async () => [],
      setPassword: async () => {},
      signIn: issue,
    }),
  });
  await fireEvent.click(await screen.findByRole("button", { name: "Change password" }));
  for (const label of ["Current password", "New password", "Repeat the new password"]) {
    await fireEvent.input(await screen.findByLabelText(label), {
      target: { value: label === "Current password" ? "old passphrase" : "new passphrase" },
    });
  }
  await fireEvent.click(screen.getByLabelText(/Sign out every device/));
  await fireEvent.click(screen.getByRole("button", { name: "Change password" }));
  await waitFor(() => expect(issue).toHaveBeenCalled());
  await fireEvent.click(screen.getByRole("button", { name: "Sign out", hidden: true }));
  await waitFor(() => expect(session.token).toBeUndefined());
  expect(location.path).toBe("/sign-in");
  resolve();
  await waitFor(() => expect(remove).toHaveBeenCalledTimes(2));
  expect(remove.mock.calls[1]?.[0].url).toContain("/access-tokens/new-id");
  expect(session.token).toBeUndefined();
});

it("reports failed native shutdown after involuntary credential loss", async () => {
  const invoke = vi.fn(async (choice: { action: string }) => {
    if (choice.action === "invalidate") throw new Error("bridge failed");
    return null;
  });
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  signIn({ secret: "tpa_secret", id: "tok_1" });
  navigate(homePath);
  render(App, { backend: backend() });
  await tick();
  signOut();
  await waitFor(() => expect(session.signOutWarnings?.playbackUnconfirmed).toBe(true));
});

it("stops ready remote playback when credentials are lost", async () => {
  const invoke = vi.fn(async () => null);
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  signIn({ secret: "tpa_secret", id: "tok_1" });
  navigate(homePath);
  render(App, { backend: backend() });
  await tick();
  signOut();
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith({ action: "invalidate", sign_out: true }, undefined),
  );
});

it.each([true, false])(
  "keeps a newer login after delayed native sign-out (failed: %s)",
  async (failed) => {
    let release!: () => void;
    const waiting = new Promise<void>((resolve) => {
      release = resolve;
    });
    const invoke = vi.fn(async (choice: { action: string }) => {
      if (choice.action === "invalidate") {
        await waiting;
        if (failed) throw new Error("bridge unavailable");
      }
      return null;
    });
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
    playerChoice.supported = true;
    playerChoice.remote = true;
    signIn({ secret: "first", id: "one" });
    navigate(homePath);
    const deleteAccessToken = vi.fn(async () => new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", deleteAccessToken);
    render(App, { backend: backend() });
    await fireEvent.click(await screen.findByRole("button", { name: "Sign out", hidden: true }));
    await waitFor(() => expect(playerChoice.changingIdentity).toBe(true));
    signOut();
    signIn({ secret: "second", id: "two" });
    release();
    await waitFor(() => expect(playerChoice.changingIdentity).toBe(false));
    expect(deleteAccessToken).not.toHaveBeenCalled();
    expect(session.token).toBe("second");
    expect(location.path).toBe(homePath);
  },
);

it("keeps a single revocation in flight on repeated menu sign-out", async () => {
  signIn({ secret: "tpa_secret", id: "tok_1" });
  navigate(homePath);
  let finish!: (response: Response) => void;
  const pending = new Promise<Response>((resolve) => {
    finish = resolve;
  });
  const revoke = vi.fn<(request: Request) => Promise<Response>>(() => pending);
  vi.stubGlobal("fetch", revoke);
  render(App, { backend: backend() });
  const button = await screen.findByRole("button", { name: "Sign out", hidden: true });
  await fireEvent.click(button);
  await waitFor(() => expect(revoke).toHaveBeenCalledOnce());
  expect(button).toBeDisabled();
  await fireEvent.click(button);
  finish(new Response(null, { status: 204 }));
  await waitFor(() => expect(location.path).toBe("/sign-in"));
  expect(revoke).toHaveBeenCalledOnce();
  expectDeviceRevocation(revoke.mock.calls[0]?.[0]);
});

it("signs out without waiting long for a server that does not answer", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  signIn({ secret: "tpa_secret", id: "tok_1" });
  navigate(homePath);
  vi.stubGlobal(
    "fetch",
    (request: Request) =>
      new Promise((_, reject) => {
        request.signal.addEventListener("abort", () => reject(request.signal.reason), {
          once: true,
        });
      }),
  );
  render(App, { backend: backend() });

  await fireEvent.click(await screen.findByRole("button", { name: "Sign out", hidden: true }));
  expect(location.path).toBe(homePath);
  await vi.advanceTimersByTimeAsync(3000);

  expect(location.path).toBe("/sign-in");
  vi.useRealTimers();
});

function expectDeviceRevocation(request: Request | undefined) {
  expect(request?.method).toBe("DELETE");
  expect(request?.url).toContain("/access-tokens/tok_1");
  expect(request?.headers.get("Authorization")).toBe("Bearer tpa_secret");
}

it("revokes this device's token on signing out, and signs out even if that fails", async () => {
  const deleteAccessToken = vi.fn<(request: Request) => Promise<Response>>(async () => {
    throw new TypeError("offline");
  });
  signIn({ secret: "tpa_secret", id: "tok_1" });
  navigate(homePath);
  vi.stubGlobal("fetch", deleteAccessToken);
  render(App, { backend: backend() });

  await fireEvent.click(await screen.findByRole("button", { name: "Sign out", hidden: true }));

  await waitFor(() => expect(location.path).toBe("/sign-in"));
  expectDeviceRevocation(deleteAccessToken.mock.calls[0]?.[0]);
});

it.each(["missing ID", "offline", "401"])("reports both sign-out failures (%s)", async (reason) => {
  const missingId = reason === "missing ID";
  const invoke = vi.fn(async (choice: { action: string }) => {
    if (choice.action === "invalidate") throw new Error("Remote bridge unavailable");
    return null;
  });
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.remote = true;
  signIn({ secret: "tpa_secret", id: "tok_1" });
  if (missingId) session.tokenId = undefined;
  navigate(homePath);
  const deleteAccessToken = vi.fn<(request: Request) => Promise<Response>>(async () => {
    if (reason === "401") return new Response(null, { status: 401 });
    throw new TypeError("offline");
  });
  vi.stubGlobal("fetch", deleteAccessToken);
  render(App, { backend: backend() });

  await fireEvent.click(await screen.findByRole("button", { name: "Sign out", hidden: true }));
  expect(await screen.findByText(en.signIn.revocationUnconfirmed)).toBeInTheDocument();
  expect(screen.getByText(en.signIn.playbackUnconfirmed)).toBeInTheDocument();
  expect(location.path).toBe("/sign-in");
  if (missingId) expect(deleteAccessToken).not.toHaveBeenCalled();
  else expectDeviceRevocation(deleteAccessToken.mock.calls[0]?.[0]);
});

it("ends a page with the build, and goes without it when it cannot be read", async () => {
  navigate(libraryPath);
  const shownBuild = render(App, { props: { backend: backend() } });
  expect(await screen.findByText(/TorrPlay 0\.1\.0 · 5c5f18f/)).toBeInTheDocument();
  shownBuild.unmount();

  render(App, {
    props: { backend: backend({ getSystem: vi.fn(() => Promise.reject(new Error("no"))) }) },
  });
  await screen.findByRole("heading", { name: en.nav.library });
  expect(screen.queryByText(/TorrPlay 0\.1\.0/)).not.toBeInTheDocument();
});

it("does not read the build on the sign-in page, which has no credential yet", async () => {
  navigate("/sign-in");
  const getSystem = vi.fn(async () => system());
  render(App, { props: { backend: backend({ getSystem }) } });
  await tick();
  expect(getSystem).not.toHaveBeenCalled();
});

it("keeps language and theme available on sign-in and shows Settings after sign-in", async () => {
  navigate("/sign-in");
  render(App, { backend: backend() });

  const popover = document.getElementById("app-menu");
  if (!popover) throw new Error("Missing app menu");
  const menu = within(popover);
  expect(menu.getByRole("combobox", { name: en.nav.language, hidden: true })).toBeInTheDocument();
  expect(menu.getByRole("combobox", { name: en.nav.theme, hidden: true })).toBeInTheDocument();
  expect(menu.queryByRole("link", { name: en.settings.title, hidden: true })).toBeNull();

  signIn({ secret: "tpa_secret", id: "tok_1" });
  navigate(homePath);
  expect(await menu.findByRole("link", { name: en.settings.title, hidden: true })).toHaveAttribute(
    "href",
    settingsPath(),
  );
});
