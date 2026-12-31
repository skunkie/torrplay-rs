// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { tick } from "svelte";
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
  discardImport,
  importAvailable,
  launchAndroidPlayer,
  pickAndroidTorrent,
  releaseMedia,
  resumeAndroidForeground,
  setAndroidLanguage,
  setAndroidPlayer,
} from "../lib/android";
import { ApiError } from "../lib/api/http";
import { finishConfirmation } from "../lib/confirmation.svelte";
import { i18n } from "../lib/i18n/index.svelte";
import { guardNavigation, location, navigate, navigatePlayback } from "../lib/navigation.svelte";
import { playerChoice } from "../lib/player/choice.svelte";
import { loadProfiles, resetProfiles } from "../lib/profile.svelte";
import { settingsPath, titlePath, watchPath } from "../lib/routes";
import { beginSignIn, session, signIn, signOut } from "../lib/session.svelte";
import { fakeBackend, file, preload, profile, progress, settings, torrent } from "../testing";

// The test setup loads the session through the shared image grant.
vi.hoisted(() => vi.resetModules());
afterEach(cleanup);
const launch = vi.hoisted(() => vi.fn(async (): Promise<boolean | undefined> => true));
vi.mock("../lib/android", async (original) => ({
  ...(await original<typeof Android>()),
  android: true,
  setAndroidLanguage: vi.fn(),
  pollInbox: vi.fn(),
  discardImport: vi.fn(),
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

it.each(["built_in", "external", "LAN"] as const)(
  "drops a credential revoked by remote password removal before %s",
  async (destination) => {
    signIn({ secret: "old", id: "first" });
    try {
      const app = backend();
      const foreground = vi.mocked(androidForeground);
      if (destination === "LAN") {
        navigate(settingsPath("network"));
        foreground.mockResolvedValueOnce({
          status: 200,
          owner: "one",
          lan: { enabled: false, network: "wifi", host: "192.0.2.1", port: 8642, hosts: "" },
        });
      } else {
        setAndroidPlayer(destination);
        navigatePlayback(path);
      }
      render(App, { backend: app });
      if (destination === "LAN") {
        await fireEvent.click(
          await screen.findByRole("switch", { name: "Allow access from other devices" }),
        );
        await waitFor(() =>
          expect(foreground).toHaveBeenCalledWith(
            "start",
            "one",
            undefined,
            expect.objectContaining({ network: "wifi" }),
          ),
        );
      } else {
        const media = destination === "external" ? launchAndroidPlayer : androidMedia;
        await waitFor(() => expect(media).toHaveBeenCalledOnce());
        expect(vi.mocked(media).mock.calls[0]?.[1]).toBeUndefined();
      }
      expect(session.token).toBeUndefined();
      expect(localStorage.getItem("torrplay.access-token")).toBeNull();
    } finally {
      signOut();
    }
  },
);

it("offers a foreground status retry and restores Stop for the current owner", async () => {
  navigate(settingsPath("playback"));
  const foreground = vi
    .mocked(androidForeground)
    .mockResolvedValueOnce({ status: 200, owner: "old", active: true })
    .mockResolvedValueOnce({ status: 503 })
    .mockResolvedValueOnce({ status: 200, owner: "new", active: true });
  render(App, { backend: backend() });
  const control = { name: "Keep foreground service on" };
  await waitFor(() => expect(screen.getByRole("switch", control)).toBeEnabled());
  await fireEvent(document, new Event("visibilitychange"));
  await screen.findByText("Could not check the foreground service.");
  await fireEvent.click(screen.getByRole("button", { name: "Try again" }));
  await fireEvent.click(await screen.findByRole("switch", control));
  expect(foreground.mock.calls.at(-1)?.slice(0, 2)).toEqual(["stop", "new"]);
});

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

const wifi = { network: "wifi", host: "192.168.1.22", enabled: false, port: 8642, hosts: "" };
const running = { ...wifi, enabled: true, origin: "http://192.168.1.22:8642" };
const access = { name: "Allow access from other devices" };
const sharing = { name: "Share with TVs over DLNA" };

it("keeps a previous LAN address visible but never offers it as a network choice", async () => {
  navigate(settingsPath("network"));
  const saved = {
    enabled: false,
    savedHost: "[2001:db8::1]",
    port: 9876,
    hosts: "tv.example, media.example",
  };
  const foreground = vi
    .mocked(androidForeground)
    .mockResolvedValueOnce({ status: 200, lan: saved });
  render(App, { backend: backend() });
  const control = await screen.findByRole("switch", access);
  expect(control).toBeDisabled();
  expect(screen.getByText("Saved address")).toBeInTheDocument();
  expect(screen.getByText("[2001:db8::1]:9876")).toBeInTheDocument();
  expect(screen.getByText(saved.hosts)).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Copy" })).toBeNull();

  foreground.mockResolvedValueOnce({ status: 200, lan: { ...wifi, ...saved } });
  await fireEvent(document, new Event("visibilitychange"));
  await waitFor(() => expect(control).toBeEnabled());
  expect(screen.getByText("[2001:db8::1]:9876")).toBeInTheDocument();
  expect(control).toHaveAccessibleDescription(/confirm the address again/);
  expect(screen.getByText("Proposed address http://192.168.1.22:9876")).toBeInTheDocument();
  foreground.mockResolvedValueOnce({ status: 499 });
  await fireEvent.click(control);
  await waitFor(() => expect(foreground.mock.calls.at(-1)?.[3]?.network).toBe(wifi.network));
});

it("keeps Stop available while approved LAN access waits to resume automatically", async () => {
  navigate(settingsPath("network"));
  const waiting = {
    status: 200,
    owner: "one",
    lan: { ...wifi, enabled: true, savedHost: wifi.host },
  };
  const foreground = vi.mocked(androidForeground).mockResolvedValueOnce(waiting);
  render(App, { backend: backend() });
  const control = await screen.findByRole("switch", access);
  expect(control).toHaveAttribute("aria-checked", "true");
  expect(control).toBeEnabled();
  expect(control).toHaveAccessibleDescription(/automatically/);
  expect(screen.getByText(`${wifi.host}:${wifi.port}`)).toBeVisible();
  const confirm = { name: "Confirm address" };
  expect(screen.queryByRole("button", confirm)).toBeNull();
  const port = screen.getByLabelText("Port");
  await fireEvent.input(port, { target: { value: "9876" } });
  expect(screen.getByRole("button", confirm)).toBeEnabled();
  await fireEvent.input(port, { target: { value: String(wifi.port) } });
  expect(screen.queryByRole("button", confirm)).toBeNull();

  foreground.mockResolvedValueOnce({ ...waiting, lan: running });
  await fireEvent(document, new Event("visibilitychange"));
  await screen.findByText(running.origin);
  expect(screen.queryByText("Saved address")).toBeNull();
  expect(foreground.mock.calls.map(([command]) => command)).toEqual(["status", "status"]);
  foreground.mockResolvedValueOnce(waiting).mockResolvedValueOnce({ ...waiting, lan: wifi });
  await fireEvent(document, new Event("visibilitychange"));
  await waitFor(() => expect(control).toHaveAccessibleDescription(/automatically/));
  await fireEvent.click(control);
  expect(foreground).toHaveBeenCalledWith("lanStop", "one");
  expect(control).toHaveAttribute("aria-checked", "false");
});

it("drops reverted LAN edits when a notification Stop clears the binding", async () => {
  navigate(settingsPath("network"));
  const lan = { ...running, port: 9876, hosts: "tv.example", origin: "http://192.168.1.22:9876" };
  const foreground = vi
    .mocked(androidForeground)
    .mockResolvedValueOnce({ status: 200, owner: "one", lan });
  render(App, { backend: backend() });
  const control = await screen.findByRole("switch", access);
  const port = screen.getByLabelText("Port");
  const hosts = screen.getByLabelText(/Allowed hosts/);
  await fireEvent.input(port, { target: { value: "9999" } });
  await fireEvent.input(hosts, { target: { value: "new.example" } });
  foreground.mockResolvedValueOnce({ status: 200, owner: "one", lan });
  await fireEvent(document, new Event("visibilitychange"));
  expect(port).toHaveValue(9999);
  expect(hosts).toHaveValue("new.example");

  await fireEvent.input(port, { target: { value: String(lan.port) } });
  await fireEvent.input(hosts, { target: { value: lan.hosts } });
  expect(screen.queryByRole("button", { name: "Confirm address" })).toBeNull();
  foreground.mockResolvedValueOnce({ status: 200, lan: wifi });
  await fireEvent(document, new Event("visibilitychange"));
  await waitFor(() => expect(control).toHaveAttribute("aria-checked", "false"));
  expect(port).toHaveValue(wifi.port);
  expect(hosts).toHaveValue("");
});

it("preserves only unsaved LAN fields across a failed status read and notification Stop", async () => {
  navigate(settingsPath("network"));
  vi.mocked(androidForeground)
    .mockResolvedValueOnce({ status: 200, owner: "one", lan: { ...running, hosts: "tv.example" } })
    .mockResolvedValueOnce({ status: 503 })
    .mockResolvedValueOnce({ status: 200, lan: wifi });
  render(App, { backend: backend() });
  await fireEvent.input(await screen.findByLabelText("Port"), { target: { value: "9999" } });
  await fireEvent(document, new Event("visibilitychange"));
  await screen.findByText("Could not check external access.");
  const external = screen.getByRole("region", { name: "External access" });
  await fireEvent.click(within(external).getByRole("button", { name: "Try again" }));
  expect(await screen.findByLabelText("Port")).toHaveValue(9999);
  expect(screen.getByLabelText(/Allowed hosts/)).toHaveValue("");
});

it("blocks LAN edits until the owner retries a failed foreground Stop", async () => {
  navigate(settingsPath("network"));
  const blocked = { status: 200, owner: "one", lan: { ...wifi, reason: "stop_required" as const } };
  const foreground = vi.mocked(androidForeground).mockResolvedValueOnce(blocked);
  render(App, { backend: backend() });
  const toggle = await screen.findByRole("switch", access);
  expect(toggle).toBeDisabled();
  expect(toggle).toHaveAccessibleDescription(/Playback and cache/);
  expect(screen.queryByLabelText("Port")).toBeNull();
  expect(screen.queryByRole("button", { name: "Reset access" })).toBeNull();
  foreground.mockResolvedValueOnce(blocked).mockResolvedValueOnce({ status: 200, lan: wifi });
  navigate(settingsPath("playback"));
  const service = await screen.findByRole("switch", { name: "Keep foreground service on" });
  await waitFor(() => expect(service).toBeEnabled());
  expect(service).toHaveAccessibleDescription(/turn off the foreground service again/i);
  await fireEvent.click(service);
  expect(foreground).toHaveBeenCalledWith("stop", "one", undefined);
});

it("reports a denied clipboard write and clears the warning after copying", async () => {
  navigate(settingsPath("network"));
  vi.mocked(androidForeground).mockResolvedValueOnce({ status: 200, lan: running });
  render(App, { backend: backend() });
  const copy = await screen.findByRole("button", { name: "Copy" });
  const writeText = vi.fn(async () => {}).mockRejectedValueOnce(new Error("denied"));
  vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
  try {
    await fireEvent.click(copy);
    expect(await screen.findByText(/Could not copy the address/)).toBeInTheDocument();
    expect(screen.getByText(running.origin)).toBeInTheDocument();
    await fireEvent.click(copy);
    await screen.findByRole("button", { name: "Copied" });
    expect(screen.queryByText(/Could not copy the address/)).toBeNull();
  } finally {
    vi.unstubAllGlobals();
  }
});

it("localizes a DLNA enable conflict after LAN access stops before Save", async () => {
  navigate(settingsPath("network"));
  vi.mocked(androidForeground)
    .mockResolvedValueOnce({ status: 200, owner: "one", lan: running })
    .mockResolvedValueOnce({ status: 200, owner: "one", lan: wifi });
  const app = backend();
  vi.mocked(app.updateSettings).mockRejectedValueOnce(
    new ApiError(409, {
      status: 409,
      title: "Conflict",
      type: "/lifecycle-conflict",
      detail: "DLNA requires active LAN access on a private IPv4 address.",
    }),
  );
  render(App, { backend: app });
  await screen.findByText(running.origin);
  await fireEvent.click(await screen.findByRole("switch", sharing));
  await fireEvent.click(screen.getByRole("button", { name: "Enable DLNA" }));
  await fireEvent.click(screen.getByRole("switch", access));
  const locale = i18n.locale;
  try {
    i18n.locale = "ru";
    await fireEvent.click(await screen.findByRole("button", { name: "Сохранить" }));
    expect(await screen.findByText(/Для DLNA.*частн.*IPv4/)).toBeInTheDocument();
    expect(screen.queryByText(/DLNA requires/)).toBeNull();
  } finally {
    i18n.locale = locale;
  }
});

it("ignores a late LAN start reply after reopening Network and DLNA", async () => {
  navigate(settingsPath("network"));
  const start = delayed<Awaited<ReturnType<typeof androidForeground>>>();
  const foreground = vi
    .mocked(androidForeground)
    .mockResolvedValueOnce({ status: 200, lan: wifi })
    .mockReturnValueOnce(start.promise);
  render(App, { backend: backend() });
  await fireEvent.click(await screen.findByRole("switch", access));
  await waitFor(() => expect(foreground).toHaveBeenCalledTimes(2));
  navigate(settingsPath("playback"));
  await screen.findByRole("switch", { name: "Keep foreground service on" });
  foreground.mockResolvedValueOnce({ status: 200, lan: wifi });
  navigate(settingsPath("network"));
  await screen.findByRole("switch", access);
  const share = await screen.findByRole("switch", sharing);
  expect(share).toBeDisabled();
  start.finish({ status: 200, lan: running });
  await start.promise;
  await tick();
  expect(share).toBeDisabled();
});

it("requires an active private IPv4 binding for new sharing and drops stale addresses on read failure", async () => {
  navigate(settingsPath("network"));
  const foreground = vi.mocked(androidForeground).mockResolvedValueOnce({ status: 200, lan: wifi });
  const app = backend();
  render(App, { backend: app });
  const external = await screen.findByRole("region", { name: "External access" });
  const share = await screen.findByRole("switch", sharing);
  expect(share).toBeDisabled();
  expect(share).toHaveAccessibleDescription(/Allow access from other devices/);
  const reads = vi.mocked(app.getSystem).mock.calls.length;
  foreground.mockResolvedValueOnce({ status: 200, owner: "one", lan: running });
  await fireEvent.click(await within(external).findByRole("switch", access));
  await screen.findByText(running.origin);
  expect(share).toBeEnabled();
  expect(app.getSystem).toHaveBeenCalledTimes(reads + 1);
  foreground.mockResolvedValueOnce({ status: 503 });
  await fireEvent(document, new Event("visibilitychange"));
  await screen.findByText("Could not check external access.");
  expect(screen.queryByText(running.origin)).toBeNull();
  expect(screen.queryByRole("button", { name: "Copy" })).toBeNull();
  expect(share).toBeDisabled();
  foreground.mockResolvedValueOnce({ status: 200, lan: { ...wifi, reason: "binding_changed" } });
  await fireEvent.click(within(external).getByRole("button", { name: "Try again" }));
  expect(await within(external).findByRole("switch", access)).toHaveAccessibleDescription(
    /network or address changed/,
  );
});

it("can disable or rename saved sharing while inactive", async () => {
  navigate(settingsPath("network"));
  vi.mocked(androidForeground).mockResolvedValueOnce({
    status: 200,
    lan: { ...wifi, reason: "listener_failed" },
  });
  const app = backend();
  vi.mocked(app.getSettings).mockResolvedValue({
    data: settings({ dlna_enabled: true }),
    etag: '"s"',
  });
  render(App, { backend: app });
  expect(await screen.findByRole("switch", access)).toHaveAccessibleDescription(
    /stopped accepting connections/,
  );
  await fireEvent.input(await screen.findByLabelText("Name on the network"), {
    target: { value: "Home" },
  });
  await fireEvent.click(screen.getByRole("switch", sharing));
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  expect(app.updateSettings).toHaveBeenCalledWith(
    { dlna_enabled: false, dlna_name: "Home" },
    '"s"',
  );
});

it("retries a failed LAN reset without stopping the foreground service", async () => {
  navigate(settingsPath("network"));
  const foreground = vi
    .mocked(androidForeground)
    .mockResolvedValueOnce({
      status: 200,
      owner: "one",
      lan: { ...wifi, reason: "reset_required" },
    })
    .mockResolvedValueOnce({ status: 200, owner: "one", lan: wifi });
  render(App, { backend: backend() });
  expect(await screen.findByRole("switch", access)).toBeDisabled();
  await fireEvent.click(screen.getByRole("button", { name: "Reset access" }));
  expect(foreground).toHaveBeenCalledWith("lanStop", "one");
  await waitFor(() => expect(screen.getByRole("switch", access)).toBeEnabled());
  expect(screen.queryByRole("button", { name: "Reset access" })).toBeNull();
});

it("offers LAN access separately and leaves the foreground session running after LAN Stop", async () => {
  navigate(settingsPath("network"));
  const foreground = vi.mocked(androidForeground);
  const lan = {
    enabled: false,
    network: "connection",
    host: "192.0.2.20",
    addresses: [
      { network: "connection", host: "192.0.2.20" },
      { network: "v6", host: "[2001:db8::1]" },
    ],
    port: 8642,
    hosts: "",
  };
  foreground.mockResolvedValueOnce({ status: 200, lan });
  render(App, { backend: backend() });
  const control = await screen.findByRole("switch", { name: "Allow access from other devices" });
  expect(control).toHaveAttribute("aria-checked", "false");
  await fireEvent.input(screen.getByLabelText("Port"), { target: { value: "0" } });
  expect(control).toBeDisabled();
  await fireEvent.input(screen.getByLabelText("Port"), { target: { value: "9876" } });
  foreground.mockResolvedValueOnce({ status: 499 });
  await fireEvent.click(control);
  expect(control).toHaveAttribute("aria-checked", "false");
  await fireEvent.change(screen.getByLabelText("Listen address"), { target: { value: "v6" } });
  expect(screen.getByText(/Proposed address http:\/\/\[2001:db8::1\]:9876/)).toBeInTheDocument();
  const origin = "http://[2001:db8::1]:9876";
  foreground.mockResolvedValueOnce({
    status: 200,
    owner: "one",
    active: true,
    lan: { ...lan, network: "v6", host: "[2001:db8::1]", port: 9876, enabled: true, origin },
  });
  await fireEvent.click(control);
  expect(foreground.mock.calls.at(-1)?.[3]).toEqual({
    network: "v6",
    port: 9876,
    hosts: "",
  });
  const address = screen.getByText(origin);
  const share = screen.getByRole("switch", { name: "Share with TVs over DLNA" });
  expect(share).toBeDisabled();
  expect(share).toHaveAccessibleDescription(/private IPv4/);
  const peers = screen.getByLabelText("Peers per torrent");
  expect(address.compareDocumentPosition(share) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(share.compareDocumentPosition(peers) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  const writeText = vi.fn(async () => {});
  vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
  try {
    await fireEvent.click(screen.getByRole("button", { name: "Copy" }));
    expect(writeText).toHaveBeenCalledWith(origin);
    expect(await screen.findByRole("button", { name: "Copied" })).toBeInTheDocument();
  } finally {
    vi.unstubAllGlobals();
  }
  foreground.mockResolvedValueOnce({ status: 200, owner: "one", active: true, lan });
  await fireEvent.click(control);
  expect(foreground.mock.calls.at(-1)?.slice(0, 2)).toEqual(["lanStop", "one"]);
  expect(screen.queryByRole("switch", { name: "Keep foreground service on" })).toBeNull();
  expect(screen.queryByText(origin)).toBeNull();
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

it("forgets Play if Home and return precede the first Watch mount", async () => {
  setAndroidPlayer("external");
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    const app = backend();
    navigate(titlePath(film.id));
    render(App, { backend: app });
    await screen.findByRole("link", { name: "Play" });
    // Deliver both events synchronously, before even the import can resolve.
    navigatePlayback(path);
    hidden.mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    const play = await screen.findByRole("button", { name: "Play" });
    expect(app.createPreload).not.toHaveBeenCalled();
    expect(launch).not.toHaveBeenCalled();
    await fireEvent.click(play);
    await waitFor(() => expect(launch).toHaveBeenCalledOnce());
  } finally {
    hidden.mockRestore();
  }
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
    await screen.findByText(/^Opens in 10/);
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
  launch.mockResolvedValueOnce(undefined);
  navigate(titlePath(film.id));
  navigatePlayback(path);
  const app = backend();
  render(App, { backend: app });
  await waitFor(() => expect(location.path).toBe(titlePath(film.id)));
  expect(screen.queryByText("The selected player could not start.")).toBeNull();
  expect(screen.queryByRole("button", { name: "Play in the built-in player" })).toBeNull();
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
  await waitFor(() => expect(save).toHaveBeenLastCalledWith(10, 100, true, false, true));
});

it("marks a final seek to zero after replaying a completed video", async () => {
  const save = vi.fn(async () => true);
  vi.mocked(androidWatch).mockResolvedValueOnce({ progress: undefined, save });
  navigatePlayback(path);
  render(App, { backend: backend() });
  const video = await playingVideo();
  video.currentTime = 100;
  await fireEvent.ended(video);
  video.currentTime = 0;
  await fireEvent.play(video);
  video.currentTime = 30;
  await fireEvent.pause(video);
  video.currentTime = 0;
  await fireEvent.seeked(video);
  navigate("/");
  await waitFor(() => expect(save).toHaveBeenLastCalledWith(0, 100, true, false, true));
});

function pausedPlayback() {
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  const drawImage = vi.fn();
  const context = vi
    .spyOn(HTMLCanvasElement.prototype, "getContext")
    .mockReturnValue({ drawImage } as unknown as CanvasRenderingContext2D);
  async function switchApps() {
    hidden.mockReturnValue(true);
    await fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    await fireEvent(document, new Event("visibilitychange"));
  }
  function decoded(video: HTMLVideoElement) {
    Object.defineProperties(video, {
      videoWidth: { value: 640 },
      videoHeight: { value: 360 },
      readyState: { value: HTMLMediaElement.HAVE_CURRENT_DATA },
    });
  }
  return {
    drawImage,
    switchApps,
    decoded,
    async start() {
      navigatePlayback(path);
      render(App, { backend: backend() });
      const first = await playingVideo();
      decoded(first);
      const grantUrl = first.src;
      await switchApps();
      return { first, grantUrl };
    },
    restore() {
      context.mockRestore();
      hidden.mockRestore();
    },
  };
}

it("returns focus to Resume when the last warning clears over the paused frame", async () => {
  const playback = pausedPlayback();
  try {
    await playback.start();
    playerChoice.previousSaveFailed = true;
    const trigger = await screen.findByRole("button", { name: "Playback warnings (1)" });
    trigger.focus();
    await fireEvent.click(trigger);
    const dialog = await screen.findByRole("dialog", { name: "Playback warnings" });
    within(dialog).getByRole("button", { name: "Close" }).focus();
    playerChoice.previousSaveFailed = false;
    await waitFor(() => expect(screen.getByRole("button", { name: "Resume" })).toHaveFocus());
    expect(dialog).not.toHaveAttribute("open");
    expect(trigger).not.toBeInTheDocument();
    expect(androidMedia).toHaveBeenCalledOnce();
  } finally {
    playerChoice.previousSaveFailed = false;
    playback.restore();
  }
});

it("keeps a still across app switches and reopens the stream only on explicit resume", async () => {
  const { start, drawImage, switchApps, decoded, restore } = pausedPlayback();
  try {
    const { first, grantUrl } = await start();
    expect(drawImage).toHaveBeenCalledWith(first, 0, 0, 640, 360);
    expect(releaseMedia).toHaveBeenCalledWith(grantUrl);
    expect(document.querySelector("video")).toBeNull();
    const still = document.querySelector("[data-hero] canvas");
    expect(still).toBeVisible();
    await switchApps();
    expect(document.querySelector("[data-hero] canvas")).toBe(still);
    expect(androidMedia).toHaveBeenCalledOnce();
    expect(androidWatch).toHaveBeenCalledOnce();
    const resume = screen.getByRole("button", { name: "Resume" });
    expect(resume.querySelector("svg")).toBeInTheDocument();
    await fireEvent.click(resume);
    const second = await playingVideo();
    expect(still).not.toBeInTheDocument();
    expect(androidMedia).toHaveBeenCalledTimes(2);
    expect(androidWatch).toHaveBeenCalledTimes(2);

    decoded(second);
    drawImage.mockImplementationOnce(() => {
      throw new Error("Decoder unavailable");
    });
    await switchApps();
    expect(drawImage).toHaveBeenCalledTimes(2);
    expect(document.querySelector("[data-hero] canvas")).toBeNull();
    expect(document.querySelector("video")).toBeNull();
    expect(releaseMedia).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("button", { name: /Play|Resume/ })).toBeEnabled();
  } finally {
    restore();
  }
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
    expect(current).not.toHaveBeenCalled();
    reopened.currentTime = 81;
    navigate("/");
    await waitFor(() => expect(current).toHaveBeenCalledWith(81, 100, true));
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
  await screen.findByText(/Progress saving suspended/);
  await loadProfiles(app);
  expect(screen.getByText(/Progress saving suspended/)).toBeInTheDocument();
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
  await screen.findByText(/Progress saving suspended/);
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

it.each([false, true])(
  "discards a canceled import even after a redirect (%s)",
  async (redirect) => {
    navigate(settingsPath("network"));
    const stop = guardNavigation();
    const file = androidImport("declined");
    try {
      vi.mocked(discardImport).mockClear();
      add({ kind: "file", file });
      if (redirect) navigate("/");
      finishConfirmation(false);
      await tick();
      expect(discardImport).toHaveBeenCalledExactlyOnceWith(file);
      expect(location.path).toBe(redirect ? "/" : settingsPath("network"));
    } finally {
      stop();
    }
  },
);

it("asks for a fresh selection when a staged preview expires after a busy upload", async () => {
  const app = backend();
  vi.mocked(app.previewTorrent)
    .mockRejectedValueOnce(
      new ApiError(429, { type: "tag:example/torrent-upload-busy", title: "Busy", status: 429 }),
    )
    .mockRejectedValueOnce(new ApiError(503, undefined));
  vi.mocked(importAvailable).mockResolvedValueOnce(true).mockResolvedValueOnce(false);
  navigate("/add");
  render(App, { backend: app });
  const staged = androidImport("expired");
  add({ kind: "file", file: staged });
  await fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
  await screen.findByText("Select the torrent file again to continue.");
  expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  expect(discardImport).toHaveBeenCalledWith(staged);
});

it("explains malformed Android magnet intents in Add", async () => {
  navigate("/");
  window.torrplayInbox = [{ kind: "magnet", uri: "magnet:?dn=Movie" }];
  const app = backend();
  render(App, { backend: app });
  await screen.findByText("This magnet link could not be read.");
  expect(app.createTorrent).not.toHaveBeenCalled();
});

it.each(["Play", "Add to library", "Leave"])(
  "handles %s after a native import completes while hidden",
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
      if (action === "Leave") {
        // Another client may already have promoted the same registration.
        navigate("/library");
        await tick();
        expect(app.deleteTorrent).not.toHaveBeenCalled();
        return;
      }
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

async function transferTorrent(kind: "paste" | "drop") {
  const transfer = { files: [new File([], "movie.torrent")], types: ["Files"] };
  if (kind === "drop") await fireEvent.drop(window, { dataTransfer: transfer });
  else await fireEvent.paste(document.body, { clipboardData: transfer });
}

it.each(["drop", "paste"] as const)(
  "reports failed %s without replacing the Android draft",
  async (kind) => {
    const previous = i18n.locale;
    try {
      i18n.locale = "ru";
      navigate("/add");
      render(App, { backend: backend() });
      const input = await screen.findByLabelText("Magnet-ссылка");
      await fireEvent.input(input, { target: { value: "magnet:?" } });
      vi.mocked(pickAndroidTorrent).mockRejectedValueOnce(new Error("Unavailable"));
      await transferTorrent(kind);
      const message = "Не удалось открыть окно выбора файла. Повторите попытку.";
      expect(await screen.findByText(message)).toBeInTheDocument();
      expect(screen.queryByText("Unavailable")).toBeNull();
      expect(location.path).toBe("/add");
      expect(input).toHaveValue("magnet:?");
      if (kind === "paste") await fireEvent.click(screen.getByRole("button", { name: "Понятно" }));
      else await fireEvent.click(screen.getByRole("button", { name: "Выбрать файл" }));
      expect(screen.queryByText(message)).toBeNull();
    } finally {
      i18n.locale = previous;
    }
  },
);

it.each(["navigate", "return", "retry", "button"])(
  "ignores a late picker rejection after %s",
  async (action) => {
    const original = action === "button" ? "/add" : settingsPath("network");
    navigate(original);
    render(App, { backend: backend() });
    let fail!: (error: Error) => void;
    vi.mocked(pickAndroidTorrent).mockReturnValueOnce(
      new Promise<null>((_, reject) => {
        fail = reject;
      }),
    );
    await transferTorrent("drop");
    expect(pickAndroidTorrent).toHaveBeenCalledOnce();
    if (action === "button")
      await fireEvent.click(screen.getByRole("button", { name: "Choose a file" }));
    else if (action === "retry") await transferTorrent("paste");
    else navigate("/");
    if (action === "return") navigate(settingsPath("network"));
    fail(new Error("Unavailable"));
    await tick();
    expect(location.path).toBe(action === "navigate" ? "/" : original);
    expect(screen.queryByText(/Could not open the file picker/)).toBeNull();
  },
);

it("distinguishes a failed Android picker from an unreadable torrent file", async () => {
  navigate("/add");
  render(App, { backend: backend() });
  vi.mocked(pickAndroidTorrent).mockRejectedValueOnce(new Error("Unavailable"));
  await fireEvent.click(await screen.findByRole("button", { name: "Choose a file" }));
  expect(await screen.findByText("Could not open the file picker. Try again.")).toBeInTheDocument();
  try {
    i18n.locale = "ru";
    expect(
      await screen.findByText("Не удалось открыть окно выбора файла. Повторите попытку."),
    ).toBeInTheDocument();
    await transferTorrent("paste");
    expect(screen.queryByText(/Не удалось открыть окно/)).toBeNull();
  } finally {
    i18n.locale = "en-US";
  }
});

it.each(["untouched", "confirmed", "pending"])(
  "finalizes only pending Android saves on close (%s)",
  async (state) => {
    let confirm!: (ok: boolean) => void;
    const first = new Promise<boolean>((resolve) => {
      confirm = resolve;
    });
    const save = vi.fn(async () => true).mockReturnValueOnce(first);
    vi.mocked(androidWatch).mockResolvedValueOnce({ progress: undefined, save });
    navigatePlayback(path);
    render(App, { backend: backend() });
    const video = await playingVideo();
    if (state !== "untouched") {
      video.currentTime = 10;
      await fireEvent.pause(video);
      expect(save).toHaveBeenCalledWith(10, 100, false);
    }
    if (state === "confirmed") {
      confirm(true);
      await tick();
    }
    await fireEvent(window, new Event("pagehide"));
    expect(save).toHaveBeenCalledTimes(state === "pending" ? 2 : state === "confirmed" ? 1 : 0);
    if (state === "pending") expect(save).toHaveBeenLastCalledWith(10, 100, true);
    confirm(true);
  },
);

it("retries an unacknowledged completion in the journal when leaving the same frame", async () => {
  const save = vi.fn(async () => false).mockRejectedValueOnce(new TypeError("bridge busy"));
  vi.mocked(androidWatch).mockResolvedValueOnce({ progress: undefined, save });
  navigatePlayback(path);
  render(App, { backend: backend() });
  const video = await playingVideo();
  video.currentTime = 100;
  await fireEvent.ended(video);
  await screen.findByText(/Progress saving stopped/);
  expect(save).toHaveBeenCalledExactlyOnceWith(100, 100, true);
  await fireEvent(window, new Event("pagehide"));
  expect(save).toHaveBeenLastCalledWith(100, 100, true, true);
  await tick();
  await fireEvent(window, new Event("pagehide"));
  expect(save).toHaveBeenCalledTimes(2);
});

it.each([false, true])(
  "clears a picker rejection when a magnet replaces the draft (late %s)",
  async (late) => {
    navigate("/add");
    render(App, { backend: backend() });
    const input = await screen.findByLabelText("Magnet link");
    let fail!: (reason: Error) => void;
    vi.mocked(pickAndroidTorrent).mockReturnValueOnce(
      new Promise<null>((_, reject) => {
        fail = reject;
      }),
    );
    await transferTorrent("drop");
    if (!late) {
      fail(new Error("Unavailable"));
      await screen.findByText(/Could not open the file picker/);
    }
    await fireEvent.input(input, {
      target: { value: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Harbor" },
    });
    try {
      await waitFor(() => expect(input).not.toBeInTheDocument());
      if (late) fail(new Error("Unavailable"));
      await tick();
      expect(location.path).toBe("/add");
      expect(screen.queryByText(/Could not open the file picker/)).toBeNull();
    } finally {
      clearAddition();
    }
  },
);

it("explains the native document selection step during a drag in both languages", async () => {
  render(App, { backend: backend() });
  await fireEvent.dragEnter(window, { dataTransfer: { types: ["Files"] } });
  await screen.findByText("Drop to open the file picker");
  try {
    i18n.locale = "ru";
    await screen.findByText("Отпустите, чтобы открыть окно выбора файла");
    expect(screen.getByText("Выберите торрент-файл в открывшемся окне.")).toBeVisible();
    expect(screen.queryByText(/Откроется страница добавления/)).toBeNull();
  } finally {
    i18n.locale = "en-US";
  }
});

it("protects external access drafts separately from ordinary settings", async () => {
  navigate(settingsPath("network"));
  vi.mocked(androidForeground).mockResolvedValue({ status: 200, lan: wifi });
  render(App, { backend: backend() });
  const port = await screen.findByLabelText("Port");
  await fireEvent.input(port, { target: { value: "9999" } });
  const playback = document.querySelector('a[href="/settings/playback"]');
  if (!playback) throw new Error("Missing playback settings");
  await fireEvent.click(playback);
  await screen.findByRole("dialog");
  finishConfirmation(false);
  await tick();
  expect(location.path).toBe(settingsPath("network"));
  expect(port).toHaveValue(9999);
  await fireEvent.input(port, { target: { value: "8642" } });
  await fireEvent.click(playback);
  await waitFor(() => expect(location.path).toBe(settingsPath("playback")));
});

it("keeps native confirmation dialogs in the selected app language", async () => {
  const previous = i18n.locale;
  try {
    i18n.locale = "en-US";
    render(App, { backend: backend() });
    await waitFor(() => expect(setAndroidLanguage).toHaveBeenLastCalledWith("en-US"));
    i18n.locale = "ru";
    await waitFor(() => expect(setAndroidLanguage).toHaveBeenLastCalledWith("ru"));
  } finally {
    i18n.locale = previous;
  }
});

it("cancels the native snapshot when leaving a loading watch", async () => {
  const pending = delayed<Awaited<ReturnType<typeof androidWatch>>>();
  vi.mocked(androidWatch).mockReturnValueOnce(pending.promise);
  navigatePlayback(path);
  render(App, { backend: backend() });
  await waitFor(() => expect(androidWatch).toHaveBeenCalledOnce());
  const signal = vi.mocked(androidWatch).mock.calls[0]?.[4];
  expect(signal?.aborted).toBe(false);
  navigate("/");
  await waitFor(() => expect(signal?.aborted).toBe(true));
  pending.finish({ progress: undefined, save: undefined });
});
