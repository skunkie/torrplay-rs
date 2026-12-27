// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ApiError } from "../lib/api/http";
import type { Backend } from "../lib/backend";
import { confirmation, finishConfirmation } from "../lib/confirmation.svelte";
import { backendContext } from "../lib/context";
import { i18n } from "../lib/i18n/index.svelte";
import { location, navigate, startNavigation } from "../lib/navigation.svelte";
import type { SettingSection } from "../lib/settings";
import { fakeBackend, settings, system } from "../testing";
import SettingsPage from "./SettingsPage.svelte";

const platform = vi.hoisted(() => ({ androidServer: false }));
vi.mock("../lib/server-platform", () => platform);
afterEach(() => {
  platform.androidServer = false;
});

function show(backend: Backend, section: SettingSection | undefined = "playback") {
  render(SettingsPage, { props: { section }, context: backendContext(backend) });
}

async function type(label: string, value: string): Promise<void> {
  await fireEvent.input(await screen.findByLabelText(label), { target: { value } });
}

function refusal(status: number, members: object): ApiError {
  return new ApiError(status, {
    type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
    title: "Refused",
    status,
    ...members,
  });
}

it("shows the stored values in their units", async () => {
  show(fakeBackend());

  expect(await screen.findByLabelText("Memory for pieces")).toHaveValue("256");
  const library = screen.getByRole("region", { name: "Torrents in the library" });
  const temporary = screen.getByRole("region", { name: "Torrents outside the library" });
  expect(within(library).getByLabelText("Idle timeout")).toHaveValue("30");
  expect(within(temporary).getByLabelText("Idle timeout")).toHaveValue("10");
  expect(screen.getByLabelText("Grace period")).toHaveValue("30");
  expect(screen.getByRole("switch", { name: "Download in the background" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
});

it("saves each idle timeout independently in seconds", async () => {
  const backend = fakeBackend();
  show(backend);
  const library = await screen.findByRole("region", { name: "Torrents in the library" });
  const temporary = screen.getByRole("region", { name: "Torrents outside the library" });
  await fireEvent.input(within(library).getByLabelText("Idle timeout"), { target: { value: "0" } });
  await fireEvent.input(within(temporary).getByLabelText("Idle timeout"), {
    target: { value: "15" },
  });
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await waitFor(() =>
    expect(backend.updateSettings).toHaveBeenCalledWith(
      { memory_torrent_idle_timeout_seconds: 0, temporary_torrent_idle_timeout_seconds: 900 },
      '"s"',
    ),
  );
});

it("offers saving only once something changed, and saves only that", async () => {
  const backend = fakeBackend();
  show(backend);
  await screen.findByLabelText("Memory for pieces");
  expect(screen.queryByRole("button", { name: "Save" })).not.toBeInTheDocument();

  await type("Memory for pieces", "512");
  expect(screen.getByText(/1\s*change/)).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(backend.updateSettings).toHaveBeenCalledWith(
      { cache_capacity_bytes: 512 * 1024 * 1024 },
      '"s"',
    );
  });
  expect(await screen.findByText("Saved")).toBeInTheDocument();
});

it.each([
  ["45", 2700],
  ["0", 0],
])("saves a grace period of %s minutes in seconds", async (minutes, seconds) => {
  const backend = fakeBackend();
  show(backend);

  await type("Grace period", minutes);
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(backend.updateSettings).toHaveBeenCalledWith(
      { temporary_torrent_grace_seconds: seconds },
      '"s"',
    );
  });
});

it("reads the settings again after saving", async () => {
  let stored = settings();
  const backend = fakeBackend({
    getSettings: vi.fn(async () => ({ data: stored, etag: '"s"' })),
    updateSettings: vi.fn(async () => {
      stored = settings({ torrent_peer_limit: 80 });
    }),
  });
  show(backend, "network");

  await type("Peers per torrent", "80");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await screen.findByText("Saved");
  expect(screen.getByLabelText("Peers per torrent")).toHaveValue("80");
  expect(screen.queryByRole("button", { name: "Save" })).not.toBeInTheDocument();
});

it("requires confirmation before adding DLNA to the settings patch", async () => {
  const backend = fakeBackend();
  show(backend, "network");

  await fireEvent.click(await screen.findByRole("switch", { name: "Share with TVs over DLNA" }));
  await fireEvent.click(screen.getByRole("button", { name: "Enable DLNA" }));
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(backend.updateSettings).toHaveBeenCalledWith({ dlna_enabled: true }, '"s"');
  });
});

it("saves additional trackers from the Network settings", async () => {
  const backend = fakeBackend();
  show(backend, "network");

  const first = "https://one.example/announce";
  const second = "udp://two.example:6969/announce";
  const field = await screen.findByLabelText("Additional trackers");
  expect(field).toHaveAccessibleDescription(/apply to running public torrents when you save/);
  await type("Additional trackers", `${first}\nhttps://ONE.example:443/announce`);
  expect(field).toHaveAttribute("aria-invalid", "true");
  expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();

  await type("Additional trackers", ` ${first}\n\n${second} `);
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(backend.updateSettings).toHaveBeenCalledWith(
      { additional_trackers: [first, second] },
      '"s"',
    );
  });
});

it("shows when the command-line tracker list is active and keeps the saved list editable", async () => {
  const backend = fakeBackend({
    getSettings: vi.fn(async () => ({
      data: settings({
        additional_trackers: ["https://one.example/announce"],
        overrides: { additional_trackers: true },
      }),
      etag: '"s"',
    })),
  });
  show(backend, "network");

  const field = await screen.findByLabelText("Additional trackers");
  expect(field).toHaveAccessibleDescription(/using the command-line list for this run/);
  expect(field).not.toHaveAccessibleDescription(/apply to running public torrents when you save/);
  expect(field).toHaveValue("https://one.example/announce");
  expect(field).toBeEnabled();
});

it("names a field's unit inside it, for those who cannot see it too", async () => {
  show(fakeBackend());

  const memory = await screen.findByLabelText("Memory for pieces");
  expect(memory).toHaveAccessibleDescription(expect.stringContaining("MiB"));
  expect(screen.getByLabelText("Idle readers in all")).toHaveAttribute(
    "aria-describedby",
    "setting-idle_reader_limit-hint",
  );
});

it("checks the Android server binding in a browser and omits local controls", async () => {
  platform.androidServer = true;
  const backend = fakeBackend();
  vi.mocked(backend.getSystem)
    .mockResolvedValueOnce(system({ urls: ["http://[2001:db8::1]:8642"] }))
    .mockResolvedValueOnce(system({ urls: ["http://172.31.1.4:8642"] }))
    .mockRejectedValueOnce(new TypeError());
  show(backend, "network");
  const toggle = await screen.findByRole("switch", { name: "Share with TVs over DLNA" });
  expect(toggle).toBeDisabled();
  expect(toggle).toHaveAccessibleDescription(/private IPv4/);
  expect(screen.queryByRole("region", { name: "External access" })).toBeNull();
  expect(screen.queryByRole("link", { name: "Stremio" })).toBeNull();
  await fireEvent(document, new Event("visibilitychange"));
  await waitFor(() => expect(toggle).toBeEnabled());
  await fireEvent(document, new Event("visibilitychange"));
  await waitFor(() => expect(toggle).toBeDisabled());
  expect(toggle).toHaveAccessibleDescription(/status unknown/);
});

it.each([
  [503, "engine-unavailable", "TorrPlay is temporarily unavailable. Try again in a moment."],
  [409, "lifecycle-conflict", "DLNA requires access from other devices on a private IPv4 address."],
] as const)(
  "clears a %i retry error after another client recovers discovery",
  async (status, problem, message) => {
    platform.androidServer = true;
    const backend = fakeBackend();
    const read = vi
      .mocked(backend.getSystem)
      .mockResolvedValue(system({ dlna: { status: "failed", reason: "discovery_failed" } }));
    vi.mocked(backend.getSettings).mockResolvedValue({
      data: settings({ dlna_enabled: true }),
      etag: '"same"',
    });
    vi.mocked(backend.updateSettings).mockRejectedValueOnce(
      refusal(status, { type: "tag:skunkie.github.io,2026:torrplay/problems/" + problem }),
    );
    show(backend, "network");
    await fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
    await screen.findByText(message);
    read.mockResolvedValue(system({ dlna: { status: "running", reason: null } }));
    await fireEvent(document, new Event("visibilitychange"));
    await screen.findByText("Announcing to TVs.");
    expect(screen.queryByText(message)).toBeNull();
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    expect(backend.updateSettings).toHaveBeenCalledOnce();
  },
);

it("clears a rejected enable when another client enables DLNA without discarding other edits", async () => {
  platform.androidServer = true;
  const backend = fakeBackend();
  const urls = ["http://192.168.1.4:8642"];
  const read = vi
    .mocked(backend.getSystem)
    .mockResolvedValue(system({ urls, dlna: { status: "disabled", reason: null } }));
  vi.mocked(backend.updateSettings).mockRejectedValueOnce(
    refusal(409, { type: "tag:skunkie.github.io,2026:torrplay/problems/lifecycle-conflict" }),
  );
  show(backend, "network");
  const toggle = await screen.findByRole("switch", { name: "Share with TVs over DLNA" });
  await waitFor(() => expect(toggle).toBeEnabled());
  const trackers = await screen.findByLabelText("Additional trackers");
  const edit = "https://tracker.example/announce";
  await fireEvent.input(trackers, { target: { value: edit } });
  await fireEvent.click(toggle);
  await fireEvent.click(screen.getByRole("button", { name: "Enable DLNA" }));
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  const message = "DLNA requires access from other devices on a private IPv4 address.";
  await screen.findByText(message);
  read.mockResolvedValue(system({ urls, dlna: { status: "running", reason: null } }));
  vi.mocked(backend.getSettings).mockResolvedValue({
    data: settings({ dlna_enabled: true }),
    etag: '"fresh"',
  });
  await fireEvent(document, new Event("visibilitychange"));
  await screen.findByText("Announcing to TVs.");
  expect(screen.queryByText(message)).toBeNull();
  expect(screen.getByLabelText("Additional trackers")).toHaveValue(edit);
  expect(backend.updateSettings).toHaveBeenCalledOnce();
});

it("refreshes both resources after a concurrent disable during Android discovery retry", async () => {
  platform.androidServer = true;
  const backend = fakeBackend();
  vi.mocked(backend.getSystem).mockResolvedValueOnce(
    system({ dlna: { status: "failed", reason: "discovery_failed" } }),
  );
  vi.mocked(backend.getSettings).mockResolvedValueOnce({
    data: settings({ dlna_enabled: true }),
    etag: '"initial"',
  });
  vi.mocked(backend.updateSettings).mockRejectedValueOnce(new ApiError(412, undefined));
  show(backend, "network");
  await fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
  expect(backend.updateSettings).toHaveBeenCalledWith({ dlna_enabled: true }, '"initial"');
  await screen.findByText("Discovery is off.");
  expect(screen.getByRole("switch", { name: "Share with TVs over DLNA" })).toHaveAttribute(
    "aria-checked",
    "false",
  );
  expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
});

it("keeps a saved DLNA preference visible during a discovery failure", async () => {
  const backend = fakeBackend({
    getSystem: async () => system({ dlna: { status: "failed", reason: "discovery_failed" } }),
    getSettings: async () => ({ data: { ...settings(), dlna_enabled: true }, etag: '"s"' }),
  });
  show(backend, "network");
  expect(await screen.findByText("Could not announce to TVs.")).toBeInTheDocument();
  expect(screen.getByText("TorrPlay will try again automatically.")).toBeInTheDocument();
  expect(screen.getByRole("switch", { name: "Share with TVs over DLNA" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  expect(backend.updateSettings).not.toHaveBeenCalled();
});

it("says what turning on DLNA gives everyone on the network", async () => {
  show(fakeBackend(), "network");

  const toggle = await screen.findByRole("switch", { name: "Share with TVs over DLNA" });
  expect(toggle).toHaveAccessibleDescription(
    "Anyone on your local network can play media without signing in.",
  );
  await fireEvent.click(toggle);
  const dialog = screen.getByRole("dialog");
  expect(dialog).toHaveTextContent(/even if you set a password/);
  expect(dialog).toHaveTextContent(/recently viewed files and resume positions/);
  await fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
  expect(toggle).toHaveAttribute("aria-checked", "false");
  expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
});

it("discards what was typed", async () => {
  const backend = fakeBackend();
  show(backend);

  await type("Memory for pieces", "512");
  await fireEvent.click(screen.getByRole("button", { name: "Discard" }));

  expect(screen.getByLabelText("Memory for pieces")).toHaveValue("256");
  expect(backend.updateSettings).not.toHaveBeenCalled();
  expect(screen.queryByRole("button", { name: "Save" })).not.toBeInTheDocument();
});

it("holds back saving a value out of bounds, saying why", async () => {
  const backend = fakeBackend();
  show(backend);

  await type("Wait for a missing piece", "9000");

  expect(screen.getByRole("alert")).toHaveTextContent("Enter a whole number from 1 to 600.");
  expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
  expect(screen.getByLabelText("Wait for a missing piece")).toHaveAttribute("aria-invalid", "true");
});

it("shows what the server refuses beside its setting and keeps what was typed", async () => {
  const backend = fakeBackend({
    updateSettings: vi.fn(async () => {
      throw refusal(422, {
        errors: [
          { pointer: "/cache_capacity_bytes", detail: "Must hold the largest torrent's piece." },
        ],
      });
    }),
  });
  show(backend);

  await type("Memory for pieces", "4");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  expect(await screen.findByRole("alert")).toHaveTextContent(
    "Must hold the largest torrent's piece.",
  );
  expect(screen.getByLabelText("Memory for pieces")).toHaveValue("4");
});

it("keeps what was typed when the settings changed elsewhere, over the new ones", async () => {
  let stored = settings();
  let tag = '"s"';
  const updateSettings = vi.fn(async (_patch: object, etag: string) => {
    if (etag !== '"s2"') {
      stored = settings({ idle_reader_limit: 20 });
      tag = '"s2"';
      throw refusal(412, {});
    }
  });
  const backend = fakeBackend({
    getSettings: vi.fn(async () => ({ data: stored, etag: tag })),
    updateSettings,
  });
  show(backend);

  await type("Memory for pieces", "512");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  expect(await screen.findByText(/changed somewhere else/)).toBeInTheDocument();
  expect(screen.getByLabelText("Memory for pieces")).toHaveValue("512");
  expect(screen.getByLabelText("Idle readers in all")).toHaveValue("20");

  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(updateSettings).toHaveBeenLastCalledWith(
      { cache_capacity_bytes: 512 * 1024 * 1024 },
      '"s2"',
    );
  });
});

it("reports a failed save and keeps what was typed", async () => {
  const backend = fakeBackend({
    updateSettings: vi.fn(async () => {
      throw new TypeError("offline");
    }),
  });
  show(backend);

  await type("Memory for pieces", "512");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  expect(await screen.findByText("TorrPlay could not be reached.")).toBeInTheDocument();
  expect(screen.getByLabelText("Memory for pieces")).toHaveValue("512");
  expect(screen.getByRole("button", { name: "Save" })).toBeEnabled();
});

it("keeps unsaved edits when retrying a failed refresh after a conflict", async () => {
  const getSettings = vi
    .fn<Backend["getSettings"]>()
    .mockResolvedValueOnce({ data: settings(), etag: '"s"' })
    .mockRejectedValueOnce(new TypeError("offline"))
    .mockResolvedValue({ data: settings({ idle_reader_limit: 20 }), etag: '"s2"' });
  const updateSettings = vi.fn<Backend["updateSettings"]>().mockRejectedValueOnce(refusal(412, {}));
  show(fakeBackend({ getSettings, updateSettings }));

  await type("Memory for pieces", "512");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await fireEvent.click(await screen.findByRole("button", { name: "Try again" }));

  expect(await screen.findByLabelText("Memory for pieces")).toHaveValue("512");
  expect(screen.getByLabelText("Idle readers in all")).toHaveValue("20");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  expect(updateSettings).toHaveBeenLastCalledWith(
    { cache_capacity_bytes: 512 * 1024 * 1024 },
    '"s2"',
  );
});

it("offers to read again when the settings could not be read", async () => {
  const getSettings = vi
    .fn<Backend["getSettings"]>()
    .mockRejectedValueOnce(new TypeError("offline"))
    .mockResolvedValue({ data: settings(), etag: '"s"' });
  show(fakeBackend({ getSettings }));

  expect(await screen.findByRole("alert")).toHaveTextContent("Settings could not be loaded.");
  await fireEvent.click(screen.getByRole("button", { name: "Try again" }));

  expect(await screen.findByLabelText("Memory for pieces")).toHaveValue("256");
});

it.each(["additional_trackers", "overrides"])(
  "offers to retry when Settings lack %s",
  async (key) => {
    const incomplete = settings();
    Reflect.deleteProperty(incomplete, key);
    const getSettings = vi
      .fn<Backend["getSettings"]>()
      .mockResolvedValueOnce({ data: incomplete, etag: '"old"' })
      .mockResolvedValue({ data: settings(), etag: '"s"' });
    show(fakeBackend({ getSettings }), "network");

    expect(await screen.findByRole("alert")).toHaveTextContent("Settings could not be loaded.");
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: "Try again" }));

    expect(await screen.findByLabelText("Additional trackers")).toHaveValue("");
    expect(getSettings.mock.calls).toEqual([[{ bypassCache: false }], [{ bypassCache: true }]]);
  },
);

it("disables DHT while a command-line option keeps it off, saying so", async () => {
  show(
    fakeBackend({
      getSettings: vi.fn(async () => ({
        data: settings({ overrides: { dht_enabled: false } }),
        etag: '"s"',
      })),
    }),
    "network",
  );

  const dht = await screen.findByRole("switch", { name: "Find peers through DHT" });
  expect(dht).toBeDisabled();
  expect(dht).toHaveAttribute("aria-checked", "false");
  expect(screen.getByText(/--no-dht/)).toBeInTheDocument();
});

it("keeps what was typed when moving to another section", async () => {
  const { rerender } = render(SettingsPage, {
    props: { section: "playback" as SettingSection },
    context: backendContext(fakeBackend()),
  });

  await type("Memory for pieces", "512");
  await rerender({ section: "network" });
  expect(await screen.findByLabelText("Peers per torrent")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Save" })).toBeInTheDocument();

  await rerender({ section: "playback" });
  expect(screen.getByLabelText("Memory for pieces")).toHaveValue("512");
});

it("lists the sections on their own page, with none of them current", async () => {
  render(SettingsPage, { props: { section: undefined }, context: backendContext(fakeBackend()) });

  const nav = await screen.findByRole("navigation", { name: "Settings" });
  expect(nav.querySelector('a[href="/settings/playback"]')).toHaveTextContent("Playback and cache");
  expect(nav.querySelector('a[href="/settings/network"]')).toHaveTextContent("Network and DLNA");
  expect(nav.querySelector("[aria-current]")).toBeNull();
});

it("saves when the form is submitted, as Enter does, unless a value is wrong", async () => {
  const backend = fakeBackend();
  show(backend);

  await type("Wait for a missing piece", "9000");
  const form = screen.getByLabelText("Memory for pieces").closest("form");
  if (!form) throw new Error("the settings are a form");
  await fireEvent.submit(form);
  expect(backend.updateSettings).not.toHaveBeenCalled();

  await type("Wait for a missing piece", "90");
  await fireEvent.submit(form);
  await waitFor(() => {
    expect(backend.updateSettings).toHaveBeenCalledWith({ piece_wait_timeout_seconds: 90 }, '"s"');
  });
});

it("lets the other settings be saved past a value it can only round", async () => {
  const backend = fakeBackend({
    getSettings: vi.fn(async () => ({
      data: settings({ cache_capacity_bytes: 300_000_000 }),
      etag: '"s"',
    })),
  });
  show(backend);

  await type("Wait for a missing piece", "90");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  await waitFor(() => {
    expect(backend.updateSettings).toHaveBeenCalledWith({ piece_wait_timeout_seconds: 90 }, '"s"');
  });
});

it("marks a section with a problem while another is shown", async () => {
  const { rerender } = render(SettingsPage, {
    props: { section: "playback" as SettingSection },
    context: backendContext(fakeBackend()),
  });

  await type("Wait for a missing piece", "9000");
  await rerender({ section: "network" });

  expect(
    screen.getByRole("link", { name: /Playback and cache.*needs fixing/ }),
  ).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Network and DLNA" })).toBeInTheDocument();
  expect(screen.getByText(/Some values need fixing/)).toBeInTheDocument();
});

it("says so when the server refuses a value on a section not shown", async () => {
  const backend = fakeBackend({
    updateSettings: vi.fn(async () => {
      throw refusal(422, { errors: [{ pointer: "/cache_capacity_bytes", detail: "Too small." }] });
    }),
  });
  const { rerender } = render(SettingsPage, {
    props: { section: "playback" as SettingSection },
    context: backendContext(backend),
  });

  await type("Memory for pieces", "4");
  await rerender({ section: "network" });
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));

  expect(await screen.findByText(/Some values need fixing/)).toBeInTheDocument();
  expect(
    screen.getByRole("link", { name: /Playback and cache.*needs fixing/ }),
  ).toBeInTheDocument();
});

it("forgets a refusal once the value changes", async () => {
  const backend = fakeBackend({
    updateSettings: vi.fn(async () => {
      throw refusal(422, { errors: [{ pointer: "/cache_capacity_bytes", detail: "Too small." }] });
    }),
  });
  show(backend);
  await type("Memory for pieces", "4");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await screen.findByRole("alert");

  await type("Memory for pieces", "8");

  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it.each(["automatic refresh", "retry after a failed refresh"])(
  "keeps what is typed while a save is running through %s",
  async (refresh) => {
    let finishUpdate = () => {};
    const update = new Promise<void>((resolve) => {
      finishUpdate = resolve;
    });
    const getSettings = vi
      .fn<Backend["getSettings"]>()
      .mockResolvedValueOnce({ data: settings(), etag: '"s"' });
    if (refresh === "retry after a failed refresh") {
      getSettings.mockRejectedValueOnce(new TypeError("offline"));
    }
    getSettings.mockResolvedValue({
      data: settings({ cache_capacity_bytes: 512 * 1024 * 1024 }),
      etag: '"s2"',
    });
    show(fakeBackend({ getSettings, updateSettings: () => update }));

    await type("Memory for pieces", "512");
    await fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await type("Wait for a missing piece", "90");
    finishUpdate();
    if (refresh === "retry after a failed refresh") {
      await fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
    }

    await waitFor(() => {
      expect(screen.getByLabelText("Memory for pieces")).toHaveValue("512");
      expect(screen.getByText(/1\s*change/)).toBeInTheDocument();
    });
    expect(screen.getByLabelText("Wait for a missing piece")).toHaveValue("90");
  },
);

it("ties an error to its field, for those who cannot see it", async () => {
  show(fakeBackend());

  await type("Wait for a missing piece", "9000");

  expect(screen.getByLabelText("Wait for a missing piece")).toHaveAccessibleDescription(
    expect.stringContaining("Enter a whole number from 1 to 600."),
  );
});

describe("with unsaved changes", () => {
  afterEach(() => {
    finishConfirmation(false);
    navigate("/");
  });

  function link(path: string): HTMLAnchorElement {
    const anchor = document.createElement("a");
    anchor.href = path;
    document.body.append(anchor);
    return anchor;
  }

  async function changed(): Promise<() => void> {
    const stop = startNavigation();
    navigate("/settings/playback");
    show(fakeBackend());
    await type("Memory for pieces", "512");
    return stop;
  }

  it("asks before a link leaves the settings, and stays when told to", async () => {
    const stop = await changed();
    await fireEvent.click(link("/library"));

    expect(confirmation.prompt?.title).toBe("Leave without saving your changes?");
    finishConfirmation(false);
    expect(location.path).toBe("/settings/playback");
    stop();
  });

  it("leaves when told to", async () => {
    const stop = await changed();
    await fireEvent.click(link("/library"));

    finishConfirmation(true);
    await waitFor(() => expect(location.path).toBe("/library"));
    stop();
  });

  it("does not ask when moving between the sections", async () => {
    const stop = await changed();
    await fireEvent.click(link("/settings/network"));

    expect(confirmation.prompt).toBeUndefined();
    expect(location.path).toBe("/settings/network");
    stop();
  });

  it("asks before moving to a page of the settings that is not this form", async () => {
    const stop = await changed();
    await fireEvent.click(link("/settings/profiles"));

    expect(confirmation.prompt).toBeDefined();
    expect(location.path).toBe("/settings/playback");
    stop();
  });

  it("guards a change back to the original value while a save is pending", async () => {
    const stop = startNavigation();
    try {
      navigate("/settings/playback");
      let finishUpdate = () => {};
      const update = new Promise<void>((resolve) => {
        finishUpdate = resolve;
      });
      const getSettings = vi
        .fn<Backend["getSettings"]>()
        .mockResolvedValueOnce({ data: settings(), etag: '"s"' })
        .mockResolvedValue({
          data: settings({ cache_capacity_bytes: 512 * 1024 * 1024 }),
          etag: '"s2"',
        });
      show(fakeBackend({ getSettings, updateSettings: () => update }));

      await type("Memory for pieces", "512");
      await fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await type("Memory for pieces", "256");

      await fireEvent.click(link("/library"));
      expect(confirmation.prompt?.title).toBe("Leave without saving your changes?");
      finishConfirmation(false);
      expect(location.path).toBe("/settings/playback");

      finishUpdate();
      expect(await screen.findByRole("button", { name: "Save" })).toBeEnabled();
      expect(screen.getByLabelText("Memory for pieces")).toHaveValue("256");
    } finally {
      stop();
    }
  });

  it("guards a change back to the original value after a save refresh fails", async () => {
    const stop = startNavigation();
    try {
      navigate("/settings/playback");
      let finishUpdate = () => {};
      const update = new Promise<void>((resolve) => {
        finishUpdate = resolve;
      });
      const getSettings = vi
        .fn<Backend["getSettings"]>()
        .mockResolvedValueOnce({ data: settings(), etag: '"s"' })
        .mockRejectedValueOnce(new TypeError("offline"));
      show(fakeBackend({ getSettings, updateSettings: () => update }));

      await type("Memory for pieces", "512");
      await fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await type("Memory for pieces", "256");
      finishUpdate();

      await screen.findByRole("button", { name: "Try again" });
      expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
      await fireEvent.click(link("/library"));
      expect(confirmation.prompt?.title).toBe("Leave without saving your changes?");
      finishConfirmation(false);
      expect(location.path).toBe("/settings/playback");
    } finally {
      stop();
    }
  });

  it("allows page unload without a browser prompt even with unsaved changes", async () => {
    const stop = await changed();
    const event = new Event("beforeunload", { cancelable: true });
    window.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
    stop();
  });
});

it("synchronizes a remote DLNA change without losing edits or the new settings ETag", async () => {
  const backend = fakeBackend();
  show(backend, "network");
  await screen.findByText("Discovery is off.");
  await type("Name on the network", "Study");
  vi.mocked(backend.getSystem).mockResolvedValue(
    system({ dlna: { status: "running", reason: null } }),
  );
  vi.mocked(backend.getSettings).mockResolvedValue({
    data: settings({ dlna_enabled: true }),
    etag: '"remote"',
  });
  await fireEvent(document, new Event("visibilitychange"));
  await screen.findByText("Announcing to TVs.");
  expect(screen.getByText(/The settings changed somewhere else/)).toBeInTheDocument();
  expect(screen.getByRole("switch", { name: "Share with TVs over DLNA" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  expect(screen.getByLabelText("Name on the network")).toHaveValue("Study");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  expect(backend.updateSettings).toHaveBeenCalledWith({ dlna_name: "Study" }, '"remote"');
});

it("cancels obsolete discovery reads and ignores late replies", async () => {
  const backend = fakeBackend();
  let resolve!: (value: ReturnType<typeof system>) => void;
  const promise = new Promise<ReturnType<typeof system>>((done) => (resolve = done));
  const reads = vi.mocked(backend.getSystem).mockReturnValueOnce(promise);
  show(backend, "network");
  await screen.findByLabelText("Name on the network");
  await fireEvent(document, new Event("visibilitychange"));
  await screen.findByText("Discovery is off.");
  resolve(system({ dlna: { status: "running", reason: null } }));
  await promise;
  expect(screen.getByText("Discovery is off.")).toBeInTheDocument();
  expect(reads.mock.calls[0]?.[0]?.aborted).toBe(true);
});

it("translates visible field and general errors without resubmitting", async () => {
  i18n.locale = "en-US";
  try {
    const fake = fakeBackend({
      updateSettings: vi.fn(async () => {
        throw refusal(422, {
          errors: [
            { pointer: "/cache_capacity_bytes", detail: "Too small." },
            { detail: "Invalid settings." },
          ],
        });
      }),
    });
    show(fake);
    await type("Memory for pieces", "4");
    await fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await screen.findByText("Too small.");
    expect(screen.getByText("Invalid settings.")).toBeInTheDocument();
    i18n.locale = "ru";
    expect(
      await screen.findByText("Проверьте значение поля «Память для частей»."),
    ).toBeInTheDocument();
    expect(screen.getByText("Проверьте введённые данные.")).toBeInTheDocument();
    await type("Память для частей", "8");
    i18n.locale = "en-US";
    await screen.findByText("Invalid settings.");
    expect(screen.queryByText("Too small.")).toBeNull();
    expect(screen.getByLabelText("Memory for pieces")).toHaveValue("8");
    expect(fake.updateSettings).toHaveBeenCalledOnce();
  } finally {
    i18n.locale = "en-US";
  }
});

it("only reports late validation errors against unchanged values across languages", async () => {
  let reject!: (error: ApiError) => void;
  const pending = new Promise<never>((_, fail) => {
    reject = fail;
  });
  const updateSettings = vi.fn(() => pending);
  show(fakeBackend({ updateSettings }));
  await type("Memory for pieces", "4");
  await type("Wait for a missing piece", "90");
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
  await type("Memory for pieces", "256");
  reject(
    refusal(422, {
      errors: [
        { pointer: "/cache_capacity_bytes", detail: "Cache too small." },
        { pointer: "/piece_wait_timeout_seconds", detail: "Wait too long." },
        { detail: "Invalid combination." },
      ],
    }),
  );
  try {
    await screen.findByText("Wait too long.");
    expect(screen.queryByText("Cache too small.")).toBeNull();
    expect(screen.getByText("Invalid combination.")).toBeVisible();
    i18n.locale = "ru";
    await screen.findByText("Проверьте значение поля «Ждать недостающую часть».");
    expect(screen.getByLabelText("Память для частей")).toHaveValue("256");
    expect(screen.getByLabelText("Память для частей")).not.toHaveAttribute("aria-invalid", "true");
    expect(screen.queryByText(/Проверьте значение поля «Память/)).toBeNull();
    expect(screen.getByText("Проверьте введённые данные.")).toBeVisible();
    expect(updateSettings).toHaveBeenCalledOnce();
  } finally {
    i18n.locale = "en-US";
  }
});
