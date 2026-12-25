// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import App from "../App.svelte";
import { add, clearAddition } from "../lib/addition.svelte";
import type * as Android from "../lib/android";
import {
  androidForeground,
  androidImport,
  androidMedia,
  androidWatch,
  CheckpointRejected,
  defaultAndroidPlayer,
  importAvailable,
  launchAndroidPlayer,
  pickAndroidTorrent,
  releaseMedia,
  resumeAndroidForeground,
  setAndroidPlayer,
} from "../lib/android";
import { location, navigate, navigatePlayback } from "../lib/navigation.svelte";
import { loadProfiles, resetProfiles } from "../lib/profile.svelte";
import { settingsPath, titlePath, watchPath } from "../lib/routes";
import { beginSignIn, session, signIn, signOut } from "../lib/session.svelte";
import { fakeBackend, file, preload, profile, progress, torrent } from "../testing";

// The test setup loads the session through the shared image grant.
vi.hoisted(() => vi.resetModules());
afterEach(cleanup);
const launch = vi.hoisted(() => vi.fn(async () => true));
vi.mock("../lib/android", async (original) => ({
  ...(await original<typeof Android>()),
  android: true,
  pollInbox: vi.fn(),
  importAvailable: vi.fn(),
  pickAndroidTorrent: vi.fn(async () => null),
  recoverAndroidProgress: vi.fn(),
  resumeAndroidForeground: vi.fn(),
  androidForeground: vi.fn(async () => ({ status: 200, active: true })),
  launchAndroidPlayer: launch,
  androidWatch: vi.fn(async () => ({ save: vi.fn(async () => true) })),
  androidMedia: vi.fn(async () => "http://127.0.0.1:1234/android-media/test"),
  releaseMedia: vi.fn(),
  endAndroidWatch: vi.fn(),
}));

const film = torrent(1, { title: "Harbor Lights" });
const movie = file(film, "Harbor Lights.mkv");
movie.links.content = "/api/v1/torrents/film/files/movie/content";
const path = watchPath(film.id, movie.id);
function backend() {
  return fakeBackend({
    listProfiles: async () => [profile(1, "Ana")],
    getTorrent: async () => ({ unchanged: false as const, data: film, etag: '"t"' }),
    listFiles: async () => [movie],
  });
}

beforeEach(() => {
  vi.clearAllMocks();
  navigate("/");
  resetProfiles();
  localStorage.clear();
});

it("holds a cold-start import through sign-in until profiles are available", async () => {
  const people = delayed<ReturnType<typeof profile>[]>();
  const app = fakeBackend({ listProfiles: () => people.promise });
  window.torrplayInbox = [{ kind: "androidFile", handle: "cold" }];
  try {
    render(App, { backend: app });
    await fireEvent(window, new Event("torrplay-inbox"));
    expect(app.previewTorrent).not.toHaveBeenCalled();
    navigate("/sign-in");
    await screen.findByLabelText("Password");
    people.finish([profile(1, "Ana")]);
    await people.promise;
    expect(app.previewTorrent).not.toHaveBeenCalled();
    navigate("/");
    await waitFor(() => expect(app.previewTorrent).toHaveBeenCalledOnce());
  } finally {
    delete window.torrplayInbox;
  }
});

it("replaces sign-in with password setup after native recovery", async () => {
  navigate("/sign-in?next=/library");
  render(App, { backend: backend() });
  await fireEvent(document, new Event("torrplay-password-removed"));
  await waitFor(() => expect(location.path).toBe(settingsPath("security")));
  expect(location.search).toBe("");
  expect(await screen.findByRole("button", { name: "Set password" })).toBeInTheDocument();
});

it.each(["built_in", "held", "external", "security", "new login"] as const)(
  "rechecks a timed-out password removal before %s",
  async (destination) => {
    signIn({ secret: "old", id: "first" });
    try {
      const app = backend();
      const set = { updated_at: "2026-10-24T12:00:00Z", links: { self: "/api/v1/password" } };
      const check = delayed<undefined>();
      const get = vi
        .mocked(app.getPassword)
        .mockResolvedValueOnce(set)
        .mockResolvedValueOnce(set)
        .mockReturnValueOnce(check.promise);
      vi.mocked(app.deletePassword).mockRejectedValueOnce(new Error("timeout"));
      navigate(settingsPath("security"));
      render(App, { backend: app });
      await fireEvent.click(await screen.findByRole("button", { name: "Remove password" }));
      await fireEvent.click(
        within(screen.getByRole("dialog")).getByRole("button", { name: "Remove password" }),
      );
      // The first check still sees the password. The queued DELETE commits later.
      await waitFor(() => expect(get).toHaveBeenCalledTimes(2));
      expect(session.token).toBe("old");
      // Canceling a new sign-in leaves this device on the same token.
      beginSignIn().cancel();
      if (destination === "security" || destination === "new login") {
        navigate("/");
        await waitFor(() =>
          expect(screen.queryByRole("button", { name: "Remove password" })).toBeNull(),
        );
        navigate(settingsPath("security"));
      } else {
        setAndroidPlayer(destination === "held" ? "built_in" : destination);
        if (destination === "external" || destination === "held") {
          navigate(path);
          await fireEvent.click(await screen.findByRole("button", { name: "Play" }));
        } else navigatePlayback(path);
      }
      await waitFor(() => expect(get).toHaveBeenCalledTimes(3));
      expect(launch).not.toHaveBeenCalled();
      expect(androidMedia).not.toHaveBeenCalled();
      if (destination === "external") beginSignIn().cancel();
      if (destination === "new login") signIn({ secret: "new", id: "second" });
      check.finish(undefined);
      if (destination === "built_in" || destination === "held")
        await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
      else if (destination === "external")
        await waitFor(() => expect(launch).toHaveBeenCalledOnce());
      else await screen.findByRole("button", { name: "Set password" });
      const expected = destination === "new login" ? "new" : undefined;
      expect(session.token).toBe(expected);
      if (expected) expect(localStorage.getItem("torrplay.access-token")).toContain("second");
      else expect(localStorage.getItem("torrplay.access-token")).toBeNull();
      expect(vi.mocked(androidMedia).mock.calls[0]?.[1]).toBeUndefined();
      expect(vi.mocked(launchAndroidPlayer).mock.calls[0]?.[1]).toBeUndefined();
      expect(app.deletePassword).toHaveBeenCalledOnce();
    } finally {
      signOut();
    }
  },
);

it("can stop the foreground session after server settings fail to load", async () => {
  navigate(settingsPath("playback"));
  const app = backend();
  vi.mocked(app.getSettings).mockRejectedValue(new Error("offline"));
  const foreground = vi.mocked(androidForeground);
  foreground.mockResolvedValueOnce({ status: 200, owner: "one", active: true });
  render(App, { backend: app });
  await screen.findByText("Settings could not be loaded.");
  const control = screen.getByRole("switch", { name: "Keep foreground service on" });
  await waitFor(() => expect(control).toBeEnabled());
  foreground.mockResolvedValueOnce({ status: 200, owner: undefined, active: false });
  await fireEvent.click(control);
  expect(foreground.mock.calls.at(-1)?.slice(0, 2)).toEqual(["stop", "one"]);
});

it.each(["external", "built_in"] as const)(
  "labels saved progress for the %s player",
  async (player) => {
    setAndroidPlayer(player);
    const app = backend();
    app.listProgress = vi.fn(async () => [progress(movie, 0.5)]);
    navigate(titlePath(film.id));
    render(App, { backend: app });
    await waitFor(() => expect(app.listProgress).toHaveBeenCalled());
    expect(
      await screen.findByRole("link", { name: player === "external" ? "Play" : "Resume" }),
    ).toHaveAttribute("href", path);
  },
);

it("stores Android's default immediately without updating server settings", async () => {
  navigate(settingsPath("playback"));
  const app = backend();
  render(App, { backend: app });
  const picker = await screen.findByRole("combobox", { name: "Default player" });
  expect(picker).toHaveTextContent("Built-in player");
  await fireEvent.click(picker);
  await fireEvent.click(screen.getByRole("option", { name: "External player" }));
  expect(defaultAndroidPlayer()).toBe("external");
  expect(app.updateSettings).not.toHaveBeenCalled();
  await fireEvent.click(picker);
  await fireEvent.click(screen.getByRole("option", { name: "Built-in player" }));
  expect(defaultAndroidPlayer()).toBe("built_in");
});

it("allows saving idle downloads with the foreground service off", async () => {
  navigate(settingsPath("playback"));
  const app = backend();
  vi.mocked(androidForeground).mockResolvedValueOnce({
    status: 200,
    owner: undefined,
    active: false,
  });
  render(App, { backend: app });
  const group = within(await screen.findByRole("region", { name: "Background operation" }));
  const service = group.getByRole("switch", { name: "Keep foreground service on" });
  const idle = await group.findByRole("switch", { name: "Download to disk when idle" });
  await waitFor(() => expect(service).toBeEnabled());
  expect(service).toHaveAttribute("aria-checked", "false");
  expect(idle).toBeEnabled();
  expect(idle).toHaveAccessibleDescription(/turn on the foreground service/);
  expect(within(screen.getByRole("region", { name: "Cache" })).queryByRole("switch")).toBeNull();
  await fireEvent.click(idle);
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() =>
    expect(app.updateSettings).toHaveBeenCalledWith(
      { background_downloads_enabled: false },
      expect.any(String),
    ),
  );
  expect(service).toHaveAttribute("aria-checked", "false");
});

it("keeps the foreground preference independent of the disk setting", async () => {
  navigate(settingsPath("playback"));
  const app = backend();
  const foreground = vi.mocked(androidForeground);
  foreground.mockResolvedValueOnce({ status: 200, owner: undefined, active: false });
  render(App, { backend: app });
  const control = await screen.findByRole("switch", { name: "Keep foreground service on" });
  const stored = screen.getByRole("switch", { name: "Download to disk when idle" });
  await waitFor(() => expect(control).toBeEnabled());
  expect(control).toHaveAttribute("aria-checked", "false");
  foreground.mockResolvedValueOnce({ status: 499, owner: undefined, active: false });
  await fireEvent.click(control);
  expect(control).toHaveAttribute("aria-checked", "false");
  foreground.mockResolvedValueOnce({ status: 200, owner: "one", active: true });
  await fireEvent.click(control);
  expect(control).toHaveAttribute("aria-checked", "true");
  foreground.mockResolvedValueOnce({ status: 200, owner: undefined, active: false });
  await fireEvent.click(control);
  expect(foreground.mock.calls.at(-1)?.slice(0, 2)).toEqual(["stop", "one"]);
  expect(control).toHaveAttribute("aria-checked", "false");
  expect(stored).toHaveAttribute("aria-checked", "true");
  expect(app.updateSettings).not.toHaveBeenCalled();
});

it("shows an interrupted foreground preference as enabled until explicitly disabled", async () => {
  navigate(settingsPath("playback"));
  const foreground = vi.mocked(androidForeground);
  foreground.mockResolvedValueOnce({ status: 200, owner: "saved", active: false });
  render(App, { backend: backend() });
  const control = await screen.findByRole("switch", { name: "Keep foreground service on" });
  await waitFor(() => expect(control).toHaveAttribute("aria-checked", "true"));
  expect(control).toHaveAccessibleDescription(/currently stopped/);
  foreground.mockResolvedValueOnce({ status: 200, owner: undefined, active: false });
  await fireEvent.click(control);
  expect(foreground.mock.calls.at(-1)?.slice(0, 2)).toEqual(["stop", "saved"]);
  expect(control).toHaveAttribute("aria-checked", "false");
});

it("uses built-in playback for an unknown preference without a switch button", async () => {
  localStorage.setItem("torrplay.android.player", "unknown");
  navigatePlayback(path);
  render(App, { backend: backend() });
  await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce(), { timeout: 5000 });
  expect(launch).not.toHaveBeenCalled();
  expect(screen.queryByRole("button", { name: /installed player|external player/i })).toBeNull();
});

it("preloads once and launches directly without opening a built-in watch", async () => {
  setAndroidPlayer("external");
  navigatePlayback(path);
  const app = backend();
  render(App, { backend: app });
  await waitFor(() => expect(launch).toHaveBeenCalledOnce());
  expect(app.createPreload).toHaveBeenCalledOnce();
  expect(launch).toHaveBeenCalledOnce();
  expect(androidWatch).not.toHaveBeenCalled();
  expect(androidMedia).not.toHaveBeenCalled();
  await fireEvent(document, new Event("visibilitychange"));
  expect(launch).toHaveBeenCalledOnce();
});

it("returns to the title after Android accepts the handoff while hidden", async () => {
  setAndroidPlayer("external");
  const reply = delayed<boolean>();
  launch.mockReturnValueOnce(reply.promise);
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    navigate(titlePath(film.id));
    render(App, { backend: backend() });
    await fireEvent.click(await screen.findByRole("link", { name: "Play" }));
    await waitFor(() => expect(launch).toHaveBeenCalledOnce());
    hidden.mockReturnValue(true);
    await fireEvent(document, new Event("visibilitychange"));
    reply.finish(true);
    await waitFor(() => expect(location.path).toBe(titlePath(film.id)));
    hidden.mockReturnValue(false);
    await fireEvent(document, new Event("visibilitychange"));
    await screen.findByRole("link", { name: "Play" });
    expect(screen.queryByRole("button", { name: "Play in the built-in player" })).toBeNull();
    window.history.forward();
    await screen.findByRole("button", { name: "Play" });
    expect(launch).toHaveBeenCalledOnce();
    expect(androidWatch).not.toHaveBeenCalled();
  } finally {
    hidden.mockRestore();
  }
});

function seriesBackend() {
  const show = torrent(2, { kind: "series", title: "Harbor Lights", file_count: 2 });
  const first = file(show, "S01E01.mkv", { season: 1, number: 1 });
  const next = file(show, "S01E02.mkv", { season: 1, number: 2 });
  first.links.content = "/api/v1/torrents/show/files/first/content";
  next.links.content = "/api/v1/torrents/show/files/next/content";
  const app = backend();
  app.getTorrent = async () => ({ unchanged: false, data: show, etag: '"show"' });
  app.listFiles = async () => [first, next];
  return { app, show, first, next };
}

function mockTrackLists() {
  // jsdom models track lists as arrays without the browser event API.
  for (const name of ["audioTracks", "textTracks"] as const) {
    const tracks = Object.assign(new EventTarget(), { length: 0 });
    vi.spyOn(HTMLMediaElement.prototype, name, "get").mockReturnValue(tracks as never);
  }
}

it("shows library save failures before starting built-in fallback", async () => {
  const app = backend();
  const temporary = { ...film, retention: "temporary" as const };
  app.getTorrent = async () => ({ unchanged: false, data: temporary, etag: '"t"' });
  vi.mocked(app.keepTorrent).mockRejectedValueOnce(new TypeError("offline"));
  setAndroidPlayer("external");
  launch.mockResolvedValueOnce(false);
  navigate(titlePath(film.id));
  navigatePlayback(path);
  render(App, { backend: app });
  await screen.findByRole("button", { name: "Play in the built-in player" });
  const add = screen.getByRole("button", { name: "Add to library" });
  await fireEvent.click(add);
  expect(await screen.findByText("TorrPlay could not be reached.")).toHaveAttribute(
    "role",
    "alert",
  );
  expect(document.querySelector("video")).toBeNull();
  await fireEvent.click(add);
  await screen.findByText("In the library");
  expect(screen.queryByText("TorrPlay could not be reached.")).toBeNull();
});

it("waits for Play when the next episode countdown ends after Android fallback", async () => {
  const { app, show, first, next } = seriesBackend();
  setAndroidPlayer("external");
  launch.mockResolvedValueOnce(false);
  navigate(titlePath(show.id));
  navigatePlayback(watchPath(show.id, first.id));
  mockTrackLists();
  vi.useFakeTimers({ shouldAdvanceTime: true });
  try {
    render(App, { backend: app });
    await fireEvent.click(
      await screen.findByRole("button", { name: "Play in the built-in player" }),
    );
    await fireEvent.ended(await playingVideo());
    await screen.findByText(/^Plays in 10/);
    await vi.advanceTimersByTimeAsync(12000);
    expect(location.path).toBe(watchPath(show.id, next.id));
    const play = await screen.findByRole("button", { name: "Play" });
    expect(launch).toHaveBeenCalledOnce();
    expect(androidWatch).toHaveBeenCalledOnce();
    await fireEvent.click(play);
    await waitFor(() => expect(launch).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(location.path).toBe(titlePath(show.id)));
  } finally {
    vi.restoreAllMocks();
    vi.useRealTimers();
  }
});

it("returns to the series after launching the next episode from built-in fallback", async () => {
  const { app, show, first } = seriesBackend();
  setAndroidPlayer("external");
  launch.mockResolvedValueOnce(false);
  navigate("/library?q=Harbor");
  navigate(titlePath(show.id));
  navigatePlayback(watchPath(show.id, first.id));
  render(App, { backend: app });
  await fireEvent.click(await screen.findByRole("button", { name: "Play in the built-in player" }));
  await playingVideo();
  await fireEvent.click(await screen.findByRole("button", { name: "Next episode" }));
  await waitFor(() => expect(launch).toHaveBeenCalledTimes(2));
  await waitFor(() => expect(location.path).toBe(titlePath(show.id)));
  expect(screen.queryByRole("button", { name: "Play in the built-in player" })).toBeNull();
  expect(androidWatch).toHaveBeenCalledOnce();
  window.history.back();
  await waitFor(() => expect(location.path).toBe("/library"));
  expect(location.search).toBe("?q=Harbor");
  expect(launch).toHaveBeenCalledTimes(2);
});

it.each(["file", "magnet"])(
  "returns to the temporary title after launching a %s from Add",
  async (source) => {
    const app = backend();
    const temporary = { ...film, retention: "temporary" as const };
    app.getTorrent = async () => ({ unchanged: false, data: temporary, etag: '"t"' });
    vi.mocked(app.createTorrent).mockResolvedValue(temporary);
    setAndroidPlayer("external");
    navigate("/add");
    render(App, { backend: app });
    await screen.findByLabelText("Magnet link");
    if (source === "file") {
      previewImport(app);
      add({ kind: "file", file: androidImport("staged") });
    } else {
      await fireEvent.input(screen.getByLabelText("Magnet link"), {
        target: { value: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Harbor" },
      });
    }
    const play = await screen.findByRole("button", { name: "Play Harbor Lights.mkv" });
    await waitFor(() => expect(play).toBeEnabled());
    await fireEvent.click(play);
    await waitFor(() => expect(launch).toHaveBeenCalledOnce());
    await waitFor(() => expect(location.path).toBe(titlePath(film.id)));
    await screen.findByRole("link", { name: "Play" });
    expect(app.createTorrent).toHaveBeenCalledOnce();
    expect(app.deleteTorrent).not.toHaveBeenCalled();
    expect(androidWatch).not.toHaveBeenCalled();
  },
);

it("ignores a late handoff reply after leaving the watch", async () => {
  setAndroidPlayer("external");
  const reply = delayed<boolean>();
  launch.mockReturnValueOnce(reply.promise);
  navigatePlayback(path);
  render(App, { backend: backend() });
  await waitFor(() => expect(launch).toHaveBeenCalledOnce());
  navigate(settingsPath("playback"));
  await screen.findByRole("combobox", { name: "Default player" });
  const back = vi.spyOn(window.history, "back");
  try {
    reply.finish(true);
    await reply.promise;
    expect(back).not.toHaveBeenCalled();
    expect(location.path).toBe(settingsPath("playback"));
  } finally {
    back.mockRestore();
  }
});

it("keeps fallback retryable after a rejected writer", async () => {
  setAndroidPlayer("external");
  launch.mockResolvedValueOnce(false);
  navigatePlayback(path);
  const app = backend();
  render(App, { backend: app });
  const fallback = await screen.findByRole("button", { name: "Play in the built-in player" });
  expect(androidWatch).not.toHaveBeenCalled();
  expect(fallback).toBeEnabled();
  vi.mocked(androidWatch).mockRejectedValueOnce(new Error("busy"));
  await fireEvent.click(fallback);
  await screen.findByText("The selected player could not start.");
  await fireEvent.click(screen.getByRole("button", { name: "Play in the built-in player" }));
  await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
  expect(launch).toHaveBeenCalledOnce();
});

it("abandons the external preload on Home even if creation replies later", async () => {
  setAndroidPlayer("external");
  const app = backend();
  const preparing = delayed<ReturnType<typeof preload>>();
  vi.mocked(app.createPreload).mockReturnValueOnce(preparing.promise);
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    navigatePlayback(path);
    render(App, { backend: app });
    await waitFor(() => expect(app.createPreload).toHaveBeenCalledOnce());
    hidden.mockReturnValue(true);
    await fireEvent(document, new Event("visibilitychange"));
    vi.mocked(app.deletePreload).mockRejectedValueOnce(new Error("detached"));
    const created = preload("downloading", 1);
    preparing.finish(created);
    await waitFor(() => expect(app.deletePreload).toHaveBeenCalledOnce());
    hidden.mockReturnValue(false);
    await fireEvent(document, new Event("visibilitychange"));
    await screen.findByRole("button", { name: "Play in the built-in player" });
    navigate("/library");
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "Play in the built-in player" })).toBeNull(),
    );
    await fireEvent(document, new Event("torrplay-android-ready"));
    await waitFor(() => expect(app.deletePreload).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(app.deletePreload).toHaveBeenCalledWith(film.id, movie.id, created.id),
    );
    expect(launch).not.toHaveBeenCalled();
  } finally {
    preparing.finish(preload("ready", 32));
    hidden.mockRestore();
  }
});

it("lets the preload expire when dispatch confirmation is lost", async () => {
  setAndroidPlayer("external");
  launch.mockRejectedValueOnce(new Error("lost reply"));
  navigatePlayback(path);
  const app = backend();
  render(App, { backend: app });
  await screen.findByText("The selected player could not start.");
  expect(app.createPreload).toHaveBeenCalledOnce();
  expect(app.deletePreload).not.toHaveBeenCalled();
});

it("waits for explicit play on page restoration and offers a one-time fallback on failure", async () => {
  setAndroidPlayer("external");
  launch.mockResolvedValueOnce(false);
  navigate(path);
  render(App, { backend: backend() });
  const play = await screen.findByRole("button", { name: "Play" });
  expect(launch).not.toHaveBeenCalled();
  await fireEvent.click(play);
  await screen.findByText("The selected player could not start.");
  expect(androidMedia).not.toHaveBeenCalled();
  await fireEvent.click(screen.getByRole("button", { name: "Play in the built-in player" }));
  await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
  expect(androidWatch).toHaveBeenCalledOnce();
  expect(defaultAndroidPlayer()).toBe("external");
  expect(launch).toHaveBeenCalledOnce();
});

it("does not autoplay a restored disk watch or open a writer before Play", async () => {
  navigate(path);
  const app = backend();
  render(App, { backend: app });
  const play = await screen.findByRole("button", { name: "Play" });
  expect(app.createPreload).not.toHaveBeenCalled();
  expect(androidWatch).not.toHaveBeenCalled();
  await fireEvent.click(play);
  await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
});

it("keeps the one-time fallback when a service restart reloads a handoff", async () => {
  setAndroidPlayer("external");
  navigate(path);
  window.history.replaceState({ ...window.history.state, androidHandoff: true }, "");
  render(App, { backend: backend() });
  await fireEvent.click(await screen.findByRole("button", { name: "Play in the built-in player" }));
  await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
  expect(launch).not.toHaveBeenCalled();
});

it("keeps the previous choice if local storage refuses the write", async () => {
  navigate(settingsPath("playback"));
  render(App, { backend: backend() });
  const picker = await screen.findByRole("combobox", { name: "Default player" });
  await fireEvent.click(picker);
  const write = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
    throw new Error("storage unavailable");
  });
  try {
    await fireEvent.click(screen.getByRole("option", { name: "External player" }));
    expect(picker).toHaveTextContent("Built-in player");
    expect(screen.getByRole("alert")).toBeInTheDocument();
  } finally {
    write.mockRestore();
  }
});

function delayed<T>() {
  let finish!: (value: T) => void;
  const promise = new Promise<T>((resolve) => {
    finish = resolve;
  });
  return { promise, finish };
}

it("ignores a detached snapshot failure and waits for Play after returning", async () => {
  const snapshot = delayed<undefined>();
  vi.mocked(androidWatch).mockImplementationOnce(async () => {
    await snapshot.promise;
    throw new Error("detached");
  });
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    navigatePlayback(path);
    const app = backend();
    render(App, { backend: app });
    await waitFor(() => expect(androidWatch).toHaveBeenCalledOnce());
    hidden.mockReturnValue(true);
    await fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    await fireEvent(document, new Event("visibilitychange"));
    snapshot.finish(undefined);
    const play = await screen.findByRole("button", { name: "Play" });
    expect(app.createPreload).not.toHaveBeenCalled();
    await fireEvent.click(play);
    await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
  } finally {
    hidden.mockRestore();
  }
});

it.each(["preload", "grant"])("requires Play after Home during a pending %s", async (stage) => {
  const app = backend();
  const preparing = delayed<ReturnType<typeof preload>>();
  const granting = delayed<string>();
  if (stage === "preload") vi.mocked(app.createPreload).mockReturnValueOnce(preparing.promise);
  else vi.mocked(androidMedia).mockReturnValueOnce(granting.promise);
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    navigatePlayback(path);
    render(App, { backend: app });
    await waitFor(() =>
      expect(stage === "preload" ? app.createPreload : androidMedia).toHaveBeenCalledOnce(),
    );
    hidden.mockReturnValue(true);
    await fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    await fireEvent(document, new Event("visibilitychange"));
    preparing.finish(preload("ready", 32));
    granting.finish("late");
    const play = await screen.findByRole("button", { name: "Play" });
    if (stage === "grant") await waitFor(() => expect(releaseMedia).toHaveBeenCalledWith("late"));
    else expect(androidMedia).not.toHaveBeenCalled();
    expect(document.querySelector("video")).toBeNull();
    await fireEvent.click(play);
    await waitFor(() => expect(document.querySelector("video")).not.toBeNull());
  } finally {
    hidden.mockRestore();
  }
});

it.each([
  ["confirmed", false],
  ["journaled", false],
  ["rejected", false],
  ["confirmed", true],
  ["journaled", true],
  ["rejected", true],
] as const)(
  "gates the next external episode on the outgoing save (%s, via library %s)",
  async (outcome, viaLibrary) => {
    const { app, show, first, next } = seriesBackend();
    vi.spyOn(app, "getTorrent");
    const saving = delayed<boolean>();
    const save = vi.fn(async () => {
      const confirmed = await saving.promise;
      if (outcome === "rejected") throw new CheckpointRejected("checkpoint rejected");
      return confirmed;
    });
    vi.mocked(androidWatch).mockResolvedValueOnce({ progress: undefined, save });
    setAndroidPlayer("external");
    launch.mockResolvedValueOnce(false);
    navigatePlayback(watchPath(show.id, first.id));
    render(App, { backend: app });
    await fireEvent.click(
      await screen.findByRole("button", { name: "Play in the built-in player" }),
    );
    const video = await playingVideo();
    video.currentTime = 25;
    expect(app.deletePreload).toHaveBeenCalledWith(show.id, first.id, preload("ready", 32).id);
    vi.mocked(app.deletePreload).mockClear();
    // The first cleanup attempt races detachment. Retry the same owner
    // before reserving the next episode, even when release initially fails.
    vi.mocked(app.deletePreload).mockRejectedValueOnce(new Error("detached"));

    if (viaLibrary) {
      navigate("/library");
      await waitFor(() => expect(document.querySelector("video")).toBeNull());
      navigatePlayback(watchPath(show.id, next.id));
    } else {
      await fireEvent.click(await screen.findByRole("button", { name: "Next episode" }));
    }
    await waitFor(() => expect(save).toHaveBeenCalledWith(25, 100, true));
    await waitFor(() => expect(app.getTorrent).toHaveBeenCalledTimes(3));
    expect(launch).toHaveBeenCalledOnce();
    saving.finish(outcome === "confirmed");
    if (outcome === "confirmed") {
      await waitFor(() => expect(launch).toHaveBeenCalledTimes(2));
      expect(app.deletePreload).toHaveBeenCalledTimes(2);
      expect(app.deletePreload).toHaveBeenCalledWith(show.id, first.id, preload("ready", 32).id);
    } else {
      await screen.findByText("Some playback progress could not be confirmed.");
      expect(screen.queryByText("The selected player could not start.")).toBeNull();
      expect(launch).toHaveBeenCalledOnce();
      if (outcome === "rejected") {
        navigate("/library");
        await waitFor(() =>
          expect(screen.queryByText("Some playback progress could not be confirmed.")).toBeNull(),
        );
        app.listFiles = async () => [next];
        navigatePlayback(watchPath(show.id, next.id));
        await waitFor(() => expect(launch).toHaveBeenCalledTimes(2));
      }
    }
  },
);

it.each([
  ["drop", 33],
  ["paste", 34],
] as const)("routes a large %s to the native picker", async (kind, mib) => {
  const app = backend();
  render(App, { backend: app });
  const input = new File([], "large.torrent");
  Object.defineProperty(input, "size", { value: mib * 1024 * 1024 });
  const transfer = { files: [input], types: ["Files"] };
  if (kind === "drop") await fireEvent.drop(window, { dataTransfer: transfer });
  else await fireEvent.paste(document.body, { clipboardData: transfer });
  expect(pickAndroidTorrent).toHaveBeenCalledOnce();
  expect(app.previewTorrent).not.toHaveBeenCalled();
});

it.each([true, false])("offers retry only for a reusable native import (%s)", async (available) => {
  const app = backend();
  previewImport(app);
  vi.mocked(app.createTorrent).mockRejectedValue(new Error("offline"));
  vi.mocked(importAvailable).mockResolvedValue(available);
  navigate("/add");
  render(App, { backend: app });
  const staged = androidImport("file");
  add({ kind: "file", file: staged });
  try {
    const submit = await screen.findByRole("button", { name: "Add to library" });
    await waitFor(() => expect(submit).toBeEnabled());
    await fireEvent.click(submit);
    await waitFor(() => expect(importAvailable).toHaveBeenCalledWith(staged));
    if (available) await waitFor(() => expect(submit).toBeEnabled());
    else await waitFor(() => expect(submit).not.toBeInTheDocument());
  } finally {
    clearAddition();
  }
});

async function playingVideo() {
  const video = await waitFor(() => {
    const element = document.querySelector("video");
    if (!element) throw new Error("Expected a built-in video");
    return element;
  });
  Object.defineProperty(video, "duration", { value: 100, configurable: true });
  return video;
}

it("retains a final sample behind a journaled periodic checkpoint", async () => {
  const save = vi.fn(async () => false);
  vi.mocked(androidWatch).mockResolvedValueOnce({ progress: undefined, save });
  navigatePlayback(path);
  render(App, { backend: backend() });
  const video = await playingVideo();
  video.currentTime = 10;
  await fireEvent.pause(video);
  await waitFor(() => expect(save).toHaveBeenCalledWith(10, 100, false));
  await screen.findByText(/Progress saving stopped/);
  video.currentTime = 20;
  await fireEvent.pause(video);
  expect(save).toHaveBeenCalledOnce();
  video.currentTime = 100;
  await fireEvent.pause(video);
  await fireEvent.ended(video);
  expect(save).toHaveBeenCalledWith(100, 100, true);
  video.currentTime = 0;
  await fireEvent.play(video);
  video.currentTime = 10;
  navigate("/");
  await waitFor(() => expect(save).toHaveBeenLastCalledWith(10, 100, true));
});

it("uses the competing snapshot after Home instead of resubmitting stale progress", async () => {
  const stale = vi.fn(async () => {
    throw new Error("stale");
  });
  const current = vi.fn(async () => true);
  vi.mocked(androidWatch)
    .mockResolvedValueOnce({ progress: undefined, save: stale })
    .mockResolvedValueOnce({
      progress: { ...progress(movie, 0.8), position_seconds: 80, duration_seconds: 100 },
      save: current,
    });
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    navigatePlayback(path);
    render(App, { backend: backend() });
    const first = await playingVideo();
    first.currentTime = 25;
    await fireEvent.pause(first);
    await screen.findByText(/Progress saving stopped/);
    hidden.mockReturnValue(true);
    await fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    await fireEvent(document, new Event("visibilitychange"));
    await fireEvent.click(await screen.findByRole("button", { name: /Play|Resume/ }));
    const reopened = await playingVideo();
    await fireEvent(reopened, new Event("loadedmetadata"));
    expect(reopened.currentTime).toBe(80);
    navigate("/");
    await waitFor(() => expect(current).toHaveBeenCalledWith(80, 100, true));
    expect(current).not.toHaveBeenCalledWith(25, 100, true);
  } finally {
    hidden.mockRestore();
  }
});

it("keeps a suspension notice when a profile recovers during a read-only watch", async () => {
  const app = backend();
  vi.spyOn(app, "listProfiles").mockRejectedValueOnce(new Error("unavailable"));
  navigatePlayback(path);
  render(App, { backend: app });
  await playingVideo();
  await screen.findByText(/Progress saving stopped/);
  await loadProfiles(app);
  expect(screen.getByText(/Progress saving stopped/)).toBeInTheDocument();
  expect(androidWatch).not.toHaveBeenCalled();
});

it("cancels the next episode countdown when Home removes the built-in video", async () => {
  const { app, show, first } = seriesBackend();
  const current = watchPath(show.id, first.id);
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  mockTrackLists();
  vi.useFakeTimers({ shouldAdvanceTime: true });
  try {
    navigatePlayback(current);
    render(App, { backend: app });
    await fireEvent.ended(await playingVideo());
    await screen.findByText(/^Plays in 10/);
    hidden.mockReturnValue(true);
    await fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    await fireEvent(document, new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(12000);
    expect(location.path).toBe(current);
    expect(document.querySelector("video")).toBeNull();
    expect(androidMedia).toHaveBeenCalledOnce();
    await fireEvent.click(await screen.findByRole("button", { name: /Play|Resume/ }));
    const stalled = await playingVideo();
    await vi.advanceTimersByTimeAsync(12000);
    expect(location.path).toBe(current);
    expect(document.querySelector("video")).toBe(stalled);
    expect(screen.queryByText(/^Plays in/)).toBeNull();
  } finally {
    hidden.mockRestore();
    vi.restoreAllMocks();
    vi.useRealTimers();
  }
});

it("plays the committed position without a writer when checkpoint recovery is busy", async () => {
  vi.mocked(androidWatch).mockResolvedValueOnce({
    progress: { ...progress(movie, 0.4), position_seconds: 40, duration_seconds: 100 },
    save: undefined,
  });
  navigatePlayback(path);
  render(App, { backend: backend() });
  const video = await playingVideo();
  await fireEvent(video, new Event("loadedmetadata"));
  expect(video.currentTime).toBe(40);
  await screen.findByText(/Progress saving stopped/);
});

it("asks before preloading and offers built-in playback when foreground mode is declined", async () => {
  setAndroidPlayer("external");
  const fg = vi.mocked(androidForeground);
  fg.mockResolvedValueOnce({ status: 200, active: false, owner: undefined }).mockResolvedValueOnce({
    status: 499,
    active: false,
    owner: undefined,
  });
  navigatePlayback(path);
  const app = backend();
  render(App, { backend: app });
  await screen.findByText("The selected player could not start.");
  expect(fg.mock.calls.map(([command]) => command)).toEqual(["status", "start"]);
  expect(app.createPreload).not.toHaveBeenCalled();
  expect(launch).not.toHaveBeenCalled();
  await fireEvent.click(screen.getByRole("button", { name: "Play in the built-in player" }));
  await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
});

it("cleans up the preload on definite dispatch failure without stopping the service", async () => {
  setAndroidPlayer("external");
  launch.mockResolvedValueOnce(false);
  navigatePlayback(path);
  const app = backend();
  render(App, { backend: app });
  await screen.findByText("The selected player could not start.");
  await waitFor(() => expect(app.deletePreload).toHaveBeenCalledOnce());
  expect(vi.mocked(androidForeground).mock.calls.map(([command]) => command)).toEqual(["status"]);
  expect(androidWatch).not.toHaveBeenCalled();
});

it.each(["metadata", "creation"])(
  "cancels pending Play on Home during %s but keeps the preview",
  async (phase) => {
    setAndroidPlayer("external");
    const app = backend();
    const creation = delayed<typeof film>();
    let known = false;
    app.getTorrent = async () => ({
      unchanged: false,
      etag: '"t"',
      data: known ? film : { ...film, observed_state: "retrieving_metadata" },
    });
    app.createTorrent = vi.fn(async () => film);
    if (phase === "creation")
      vi.mocked(app.createTorrent)
        .mockRejectedValueOnce(new Error("offline"))
        .mockReturnValueOnce(creation.promise);
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    try {
      navigate("/add");
      render(App, { backend: app });
      await fireEvent.input(await screen.findByLabelText("Magnet link"), {
        target: { value: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Harbor" },
      });
      const play = await screen.findByRole("button", { name: /^Play/ });
      await waitFor(() => expect(play).toBeEnabled());
      await fireEvent.click(play);
      if (phase === "creation")
        await waitFor(() => expect(app.createTorrent).toHaveBeenCalledTimes(2));
      else await screen.findByText("Waiting for peers to send the file list…");
      hidden.mockReturnValue(true);
      visibility.mockReturnValue("hidden");
      await fireEvent(document, new Event("visibilitychange"));
      known = true;
      hidden.mockReturnValue(false);
      visibility.mockReturnValue("visible");
      await fireEvent(document, new Event("visibilitychange"));
      creation.finish(film);
      await screen.findByText("Harbor Lights.mkv");
      expect(location.path).toBe("/add");
      expect(launch).not.toHaveBeenCalled();
      expect(screen.getByRole("button", { name: "Play Harbor Lights.mkv" })).toBeEnabled();
    } finally {
      hidden.mockRestore();
      visibility.mockRestore();
    }
  },
);

function previewImport(app: ReturnType<typeof backend>) {
  vi.mocked(app.previewTorrent).mockResolvedValue({
    info_hashes: [],
    name: "Harbor",
    size_bytes: 1,
    file_count: 1,
    files: [movie],
    files_truncated: false,
    trackers: [],
    links: {},
  } as Awaited<ReturnType<typeof app.previewTorrent>>);
}

it.each(["Play", "Add to library"])(
  "reuses a completed native import for %s after Home",
  async (action) => {
    const app = backend();
    previewImport(app);
    const creation = delayed<typeof film>();
    vi.mocked(app.createTorrent).mockReturnValueOnce(creation.promise);
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
    navigate("/add");
    render(App, { backend: app });
    add({ kind: "file", file: androidImport("staged") });
    try {
      const play = await screen.findByRole("button", { name: "Play Harbor Lights.mkv" });
      await waitFor(() => expect(play).toBeEnabled());
      await fireEvent.click(play);
      await waitFor(() => expect(app.createTorrent).toHaveBeenCalledOnce());
      hidden.mockReturnValue(true);
      await fireEvent(document, new Event("visibilitychange"));
      hidden.mockReturnValue(false);
      await fireEvent(document, new Event("visibilitychange"));
      creation.finish(film);
      await waitFor(() => expect(play).toBeEnabled());
      expect(location.path).toBe("/add");
      await fireEvent.click(
        action === "Play" ? play : screen.getByRole("button", { name: action }),
      );
      if (action === "Play") await waitFor(() => expect(location.path).toBe(path));
      else await waitFor(() => expect(app.keepTorrent).toHaveBeenCalledWith(film.id, "memory"));
      expect(app.createTorrent).toHaveBeenCalledOnce();
      expect(app.deleteTorrent).not.toHaveBeenCalled();
    } finally {
      hidden.mockRestore();
      clearAddition();
    }
  },
);

it("allows external playback without a profile when there are no unsettled saves", async () => {
  const app = backend();
  vi.spyOn(app, "listProfiles").mockRejectedValue(new Error("unavailable"));
  setAndroidPlayer("external");
  navigatePlayback(path);
  render(App, { backend: app });
  await waitFor(() => expect(launch).toHaveBeenCalledOnce());
  expect(androidWatch).not.toHaveBeenCalled();
  expect(androidForeground).toHaveBeenCalledWith("status");
});

it("recovers inbox delivery and foreground resumption together on reattachment", async () => {
  const app = backend();
  const retry = delayed<ReturnType<typeof profile>[]>();
  vi.spyOn(app, "listProfiles")
    .mockRejectedValueOnce(new Error("unavailable"))
    .mockReturnValueOnce(retry.promise);
  navigate("/add");
  render(App, { backend: app });
  await screen.findByLabelText("Magnet link");
  window.torrplayInbox = [{ kind: "androidFile", handle: "pending" }];
  try {
    await fireEvent(document, new Event("torrplay-android-ready"));
    await fireEvent(document, new Event("torrplay-android-ready"));
    expect(app.listProfiles).toHaveBeenCalledTimes(2);
    expect(resumeAndroidForeground).not.toHaveBeenCalled();
    expect(app.previewTorrent).not.toHaveBeenCalled();
    retry.finish([profile(1, "Ana")]);
    await waitFor(() => expect(resumeAndroidForeground).toHaveBeenCalledOnce());
    await waitFor(() => expect(app.previewTorrent).toHaveBeenCalledOnce());
  } finally {
    delete window.torrplayInbox;
    clearAddition();
  }
});

it.each([false, true])(
  "waits for the recovered profile snapshot before starting a held watch (fallback %s)",
  async (fallback) => {
    if (fallback) setAndroidPlayer("external");
    navigate(path);
    if (fallback)
      window.history.replaceState({ ...window.history.state, androidHandoff: true }, "");
    const app = backend();
    vi.spyOn(app, "listProfiles").mockRejectedValueOnce(new Error("offline"));
    render(App, { backend: app });
    const play = await screen.findByRole("button", {
      name: fallback ? "Play in the built-in player" : "Play",
    });
    const listed = delayed<(typeof movie)[]>();
    const read = vi.spyOn(app, "listFiles").mockReturnValueOnce(listed.promise);
    await fireEvent.click(play);
    await waitFor(() => expect(read).toHaveBeenCalledOnce());
    await loadProfiles(app);
    expect(androidMedia).not.toHaveBeenCalled();
    listed.finish([movie]);
    await waitFor(() => expect(androidMedia).toHaveBeenCalledOnce());
    expect(androidWatch).toHaveBeenCalledOnce();
    expect(launch).not.toHaveBeenCalled();
  },
);

it("retries a failed profile read on Add while the engine stays ready", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  try {
    const app = backend();
    const read = vi.spyOn(app, "listProfiles").mockRejectedValueOnce(new Error("offline"));
    navigate("/add");
    render(App, { backend: app });
    await screen.findByLabelText("Magnet link");
    expect(read).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(5100);
    expect(read).toHaveBeenCalledTimes(2);
    expect(resumeAndroidForeground).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(5100);
    expect(read).toHaveBeenCalledTimes(2);
  } finally {
    vi.useRealTimers();
  }
});
