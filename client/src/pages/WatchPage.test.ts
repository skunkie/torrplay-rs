// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeAll, beforeEach, expect, it, vi } from "vitest";

import App from "../App.svelte";
import { ApiError } from "../lib/api/http";
import type { Backend, Profile, Progress, Torrent, TorrentFile } from "../lib/backend";
import { demoBackend } from "../lib/demo/backend";
import { torrentId } from "../lib/demo/fixtures";
import { i18n, t } from "../lib/i18n/index.svelte";
import { location, navigate, navigatePlayback } from "../lib/navigation.svelte";
import type * as Audio from "../lib/player/audio";
import type { AudioTrack } from "../lib/player/audio";
import {
  type PlaybackHandoff,
  playerChoice,
  selectPlaybackPlayer,
  updateChoice,
} from "../lib/player/choice.svelte";
import type * as Media from "../lib/player/media";
import { PlaybackPreload } from "../lib/player/preload.svelte";
import { loadProfiles, resetProfiles } from "../lib/profile.svelte";
import type * as Routes from "../lib/routes";
import { watchPath } from "../lib/routes";
import { fakeBackend, file, preload, profile, progress, torrent } from "../testing";

const platform = vi.hoisted(() => ({ androidServer: false, demo: false }));
vi.mock("../lib/server-platform", () => platform);
vi.mock("../lib/routes", async (original) => ({
  ...(await original<typeof Routes>()),
  get demo() {
    return platform.demo;
  },
}));

const probed = vi.hoisted(() => ({ tracks: [] as AudioTrack[] }));
const decoding = vi.hoisted(() => ({ tracks: [] as number[], works: true }));

vi.mock("../lib/player/audio", async (original) => ({
  ...(await original<typeof Audio>()),
  probeAudio: async () => ({
    tracks: probed.tracks,
    decoded: async function* () {
      yield* [];
    },
    dispose: () => {},
  }),
}));

vi.mock("../lib/player/audio-sync", () => ({
  AudioSync: class {
    decode(track: number) {
      decoding.tracks.push(track);
      return decoding.works;
    }
    native = () => {};
    destroy = () => {};
  },
}));

const hosted = vi.hoisted(() => ({ tracks: [] as { label: string; shown: boolean }[] }));

// jsdom's text tracks are not event targets, so the page's subtitles
// play on a fake element.
vi.mock("../lib/player/media", async (original) => ({
  ...(await original<typeof Media>()),
  subtitleHost: () => ({
    add(label: string) {
      const track = { label, shown: false };
      hosted.tracks.push(track);
      return {
        get showing() {
          return track.shown;
        },
        show: (shown: boolean) => (track.shown = shown),
        addCue: () => {},
        remove: () => {},
      };
    },
    onChange: () => () => {},
    onSeek: () => () => {},
    currentTime: () => 0,
    waitForTimeChange: () => new Promise(() => {}),
    dispose: () => {},
  }),
}));

function audioTrack(language: string, overrides: Partial<AudioTrack> = {}): AudioTrack {
  return {
    name: undefined,
    language,
    codec: "aac",
    codecString: "mp4a.40.2",
    channels: 2,
    isDefault: false,
    ...overrides,
  };
}

const ana = profile(1, "Ana");
const show = torrent(1, { kind: "series", title: "Harbor Lights", file_count: 2 });
const e1 = file(show, "S01E01.mkv", { season: 1, number: 1 });
const e2 = file(show, "S01E02.mkv", { season: 1, number: 2 });

function backend(of: Torrent, files: TorrentFile[], held: Progress[] = []): Backend {
  return fakeBackend({
    listProfiles: vi.fn(async () => [ana]),
    getTorrent: vi.fn(async () => ({ unchanged: false as const, data: of, etag: '"t"' })),
    listFiles: vi.fn(async () => files),
    listProgress: vi.fn(async () => held),
    setProgress: vi.fn(async (_p: string, _t: string, fileId: string, update) => ({
      ...progress({ ...e1, id: fileId }, 0),
      position_seconds: update.position_seconds,
      viewed: update.viewed,
    })),
    playbackGrant: async () => ({
      token: "tpk_test",
      expiresAt: new Date(Date.now() + 86_400_000),
    }),
  });
}

/** The page's video element once it is shown, with a known duration. */
async function video(duration = 3600): Promise<HTMLVideoElement> {
  // The player page loads on demand, which takes a moment on its first use.
  const element = await waitFor(
    () => {
      const found = document.querySelector("video");
      if (!found) throw new Error("no video yet");
      return found;
    },
    { timeout: 10_000 },
  );
  Object.defineProperty(element, "duration", { configurable: true, get: () => duration });
  return element;
}

// The app loads the player page on demand; loading it once here keeps that
// out of each test's time limit.
beforeAll(async () => {
  await import("./WatchSession.svelte");
}, 60_000);

beforeEach(() => {
  navigate("/");
  resetProfiles();
  localStorage.clear();
  probed.tracks = [];
  decoding.tracks = [];
  decoding.works = true;
  hosted.tracks = [];
  // jsdom plays no codec; this browser plays AAC, as every one does.
  vi.spyOn(HTMLMediaElement.prototype, "canPlayType").mockImplementation((type) =>
    type.includes("mp4a.40.2") ? "probably" : "",
  );
});

it("plays the file with a playback token and resumes where the profile stopped", async () => {
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2], [progress(e1, 0.25)]) });
  const media = await video();
  expect(media.getAttribute("src")).toBe(`${e1.links.content}?token=tpk_test`);
  expect(screen.getByRole("heading", { name: "Harbor Lights" })).toBeInTheDocument();
  expect(screen.getByText("Season 1, Episode 1")).toBeInTheDocument();
  await fireEvent(media, new Event("loadedmetadata"));
  expect(media.currentTime).toBe(900);
});

it("waits for the profiles, so a reload starts one preload, where it resumes", async () => {
  let answer: (people: Profile[]) => void = () => {};
  const fake = backend(show, [e1, e2], [progress(e1, 0.25)]);
  fake.listProfiles = vi.fn(() => new Promise<Profile[]>((resolve) => (answer = resolve)));
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: fake });
  await vi.waitFor(() => expect(fake.listProfiles).toHaveBeenCalled());
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(fake.createPreload).not.toHaveBeenCalled();

  answer([profile(1, "Ana")]);

  await video();
  expect(fake.createPreload).toHaveBeenCalledOnce();
  // A preload from the head names no offset.
  expect(vi.mocked(fake.createPreload).mock.calls[0]?.[2]).toBeDefined();
});

it("reads nothing again under the video when the profiles arrive only later", async () => {
  const fake = backend(show, [e1, e2], []);
  const people = fake.listProfiles;
  fake.listProfiles = vi.fn(async () => {
    throw new TypeError("offline");
  });
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: fake });
  const media = await video();

  fake.listProfiles = people;
  await loadProfiles(fake);
  await tick();

  expect(await video()).toBe(media);
  expect(fake.getTorrent).toHaveBeenCalledOnce();
  expect(fake.createPreload).toHaveBeenCalledOnce();
});

it("shows the video once a read succeeds after one that failed", async () => {
  const fake = backend(show, [e1, e2], []);
  const answer = fake.getTorrent;
  const people = fake.listProfiles;
  fake.getTorrent = vi.fn(async () => {
    throw new TypeError("offline");
  });
  fake.listProfiles = vi.fn(async () => {
    throw new TypeError("offline");
  });
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: fake });
  await screen.findByRole("alert");

  fake.getTorrent = answer;
  fake.listProfiles = people;
  await loadProfiles(fake);

  await video();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("saves the position when playback pauses and keeps the viewed mark", async () => {
  const fake = backend(show, [e1, e2], [{ ...progress(e1, "viewed"), position_seconds: 60 }]);
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: fake });
  const media = await video();
  media.currentTime = 120;
  await fireEvent.pause(media);
  await waitFor(() =>
    expect(fake.setProgress).toHaveBeenCalledWith(
      ana.id,
      show.id,
      e1.id,
      { position_seconds: 120, duration_seconds: 3600, viewed: true },
      { keepalive: false },
    ),
  );
});

it("updates demo playback pins with progress, seeks, and the live resume position", async () => {
  const episode = { ...e1, size_bytes: 64 * 1024 ** 2 };
  const fake = backend(show, [episode], [progress(episode, 0.25)]);
  const move = vi.fn();
  const release = vi.fn();
  fake.beginPlayback = vi.fn(() => ({ move, release }));
  navigate(watchPath(show.id, episode.id));
  render(App, { backend: fake });
  const media = await video();

  media.currentTime = 900;
  await fireEvent.play(media);
  expect(fake.beginPlayback).toHaveBeenCalledWith(
    show.id,
    episode.id,
    Math.floor(episode.size_bytes / 4),
  );
  media.currentTime = 1800;
  await fireEvent.timeUpdate(media);
  expect(move).toHaveBeenLastCalledWith(Math.floor(episode.size_bytes / 2), "progress");
  media.currentTime = 2700;
  await fireEvent.seeked(media);
  expect(move).toHaveBeenLastCalledWith(Math.floor((episode.size_bytes * 3) / 4), "seek");

  await fireEvent.pause(media);
  expect(release).toHaveBeenCalledTimes(1);
  move.mockClear();
  media.currentTime = 450;
  await fireEvent.seeked(media);
  expect(move).not.toHaveBeenCalled();
  await fireEvent.play(media);
  expect(fake.beginPlayback).toHaveBeenLastCalledWith(
    show.id,
    episode.id,
    Math.floor(episode.size_bytes / 8),
  );
});

it("stops the demo player when a temporary torrent expires during a pause", async () => {
  let now = Date.now();
  const demo = demoBackend(() => now);
  const id = torrentId(8);
  const read = await demo.getTorrent(id);
  const files = await demo.listFiles(id);
  const [first] = files;
  const beginPlayback = demo.beginPlayback;
  if (read.unchanged || !first || !beginPlayback) {
    throw new Error("the demo temporary torrent cannot be played");
  }
  const fake = backend(read.data, files);
  fake.getTorrent = demo.getTorrent;
  const { etag } = await demo.getSettings();
  await demo.updateSettings({ temporary_torrent_grace_seconds: 0 }, etag);
  fake.beginPlayback = beginPlayback;
  navigatePlayback(watchPath(id, first.id));
  render(App, { backend: fake });
  const media = await video();
  await fireEvent.play(media);
  await fireEvent.pause(media);

  now += (await demo.getSettings()).data.temporary_torrent_idle_timeout_seconds * 1000;
  await fireEvent.play(media);

  expect(await screen.findByRole("alert")).toHaveTextContent("Title not found");
  expect(media).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Add to library" })).not.toBeInTheDocument();
});

afterEach(() => {
  vi.useRealTimers();
});

/** The radio group of the player's menu named `label`, once it shows. */
function trackMenu(label: string): Promise<HTMLElement & { value: string }> {
  return waitFor(() => {
    const group = document.querySelector(`media-menu-radio-group[aria-label="${label}"]`);
    if (!group) throw new Error(`no menu named ${label}`);
    return group as HTMLElement & { value: string };
  });
}

function optionsOf(group: HTMLElement): (string | undefined)[] {
  return [...group.querySelectorAll("media-menu-radio-item")].map((item) =>
    item.textContent?.trim(),
  );
}

function choose(group: HTMLElement, value: string): Promise<boolean> {
  return fireEvent(group, new CustomEvent("value-change", { detail: { value } }));
}

function menuNamed(label: string): Element | null {
  return document.querySelector(`media-menu-radio-group[aria-label="${label}"]`);
}

it("preloads the file before playing it, showing how far it got", async () => {
  const fake = backend(show, [e1, e2]);
  fake.createPreload = vi.fn(async () => preload("downloading", 8));
  let current = preload("downloading", 8);
  fake.getPreload = vi.fn(async () => current);
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: fake });
  const counter = await screen.findByRole("progressbar", {}, { timeout: 10_000 });
  expect(counter).toHaveAttribute("aria-valuenow", "25");
  expect(screen.getByRole("heading", { level: 1, name: "Harbor Lights" })).toBeInTheDocument();
  expect(screen.getByRole("status")).toHaveTextContent(/^25% · 8\sB \/ 32\sB$/);
  expect(document.querySelector("video")).toBeNull();
  expect(fake.createPreload).toHaveBeenCalledWith(show.id, e1.id, undefined);
  current = preload("ready", 32);
  await video();
  expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
});

it("shows only preload status on Watch until the external player is opening", async () => {
  const fake = backend(show, [e1, e2]);
  const queued = async () => preload("queued", 0);
  const external = fakeBackend({ createPreload: queued, getPreload: queued });
  const pending = new PlaybackPreload(external, show.id, e1.id, undefined);
  navigate(watchPath(show.id, e1.id));
  playerChoice.supported = true;
  playerChoice.pending = true;
  try {
    render(App, { backend: fake });
    expect(await screen.findByText("Opening player…")).toBeInTheDocument();

    playerChoice.preparing = {
      torrentId: show.id,
      fileId: e1.id,
      preload: pending,
      cancel: vi.fn(),
    };
    await screen.findByText("Waiting for other preloads");
    expect(screen.queryByText("Opening player…")).not.toBeInTheDocument();

    playerChoice.preparing = undefined;
    expect(await screen.findByText("Opening player…")).toBeInTheDocument();
  } finally {
    playerChoice.preparing = undefined;
    playerChoice.pending = false;
    playerChoice.supported = false;
    pending.destroy();
  }
});

it("shows a player launch failure below the Watch controls", async () => {
  navigate(watchPath(show.id, e1.id));
  playerChoice.supported = true;
  playerChoice.failed = true;
  playerChoice.holdAfterFailure = true;
  try {
    render(App, { backend: backend(show, [e1, e2]) });
    const alert = await screen.findByText("The selected player could not start.");
    const toolbar = screen.getByRole("link", { name: "Back" }).parentElement;
    expect(alert).toHaveAttribute("role", "alert");
    expect(toolbar).not.toContainElement(alert);
    expect(toolbar?.nextElementSibling).toContainElement(alert);
  } finally {
    playerChoice.supported = false;
    playerChoice.failed = false;
    playerChoice.holdAfterFailure = false;
  }
});

it("preloads where playback resumes", async () => {
  const fake = backend(show, [{ ...e1, size_bytes: 1000 }, e2], [progress(e1, 0.25)]);
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: fake });
  await video();
  expect(fake.createPreload).toHaveBeenCalledWith(show.id, e1.id, 250);
});

it("plays at once when asked not to wait for the preload", async () => {
  const fake = backend(show, [e1, e2]);
  fake.createPreload = vi.fn(async () => preload("queued", 0));
  fake.getPreload = vi.fn(async () => preload("queued", 0));
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: fake });
  expect(
    await screen.findByText("Waiting for other preloads", {}, { timeout: 10_000 }),
  ).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("button", { name: "Play now" }));
  await video();
  expect(fake.deletePreload).not.toHaveBeenCalled();
});

it("offers the next episode at the end", async () => {
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  const media = await video();
  await fireEvent.ended(media);
  expect(await screen.findByText("Season 1, Episode 2")).toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Play now" })).toHaveAttribute(
    "href",
    watchPath(show.id, e2.id),
  );
});

it("plays the next episode when the countdown ends", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await fireEvent.ended(await video());
  expect(await screen.findByText(/^Plays in 10/)).toBeInTheDocument();
  await vi.advanceTimersByTimeAsync(9000);
  expect(location.path).toBe(watchPath(show.id, e1.id));
  await vi.advanceTimersByTimeAsync(1000);
  expect(location.path).toBe(watchPath(show.id, e2.id));
});

it("stays on the episode when asked, keeping a way to play the next", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await fireEvent.ended(await video());
  await fireEvent.click(await screen.findByRole("button", { name: "Stay here" }));
  await vi.advanceTimersByTimeAsync(20_000);
  expect(location.path).toBe(watchPath(show.id, e1.id));
  expect(screen.getByRole("link", { name: "Play" })).toHaveAttribute(
    "href",
    watchPath(show.id, e2.id),
  );
});

it.each([
  [e1.id, "Play now"],
  [e2.id, "Back"],
] as const)(
  "restores end-screen focus after dismissing the last warning on %s",
  async (episode, action) => {
    navigate(watchPath(show.id, episode));
    render(App, { backend: backend(show, [e1, e2]) });
    const media = await video();
    try {
      playerChoice.previousSaveFailed = true;
      await fireEvent.ended(media);
      const summary = await screen.findByRole("button", { name: /Playback warnings/ });
      await fireEvent.click(summary);
      const dialog = screen.getByRole("dialog", { name: t().player.warnings });
      const dismiss = within(dialog).getByRole("button", { name: t().demo.dismiss });
      dismiss.focus();
      await fireEvent.click(dismiss);
      await waitFor(() => expect(dialog).not.toHaveAttribute("open"));
      expect(summary).not.toBeInTheDocument();
      const endScreen = screen.getByRole("region");
      expect(within(endScreen).getByRole("link", { name: action })).toHaveFocus();
    } finally {
      playerChoice.previousSaveFailed = false;
    }
  },
);

it("pauses Up Next while warnings are open and resumes with the remaining time", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  const media = await video();
  try {
    playerChoice.previousSaveFailed = true;
    await fireEvent.ended(media);
    await screen.findByText(t().playerChoice.previousProgressFailed);
    await vi.advanceTimersByTimeAsync(3000);
    expect(screen.getByText(/^Plays in 7/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: /Playback warnings/ }));
    expect(screen.getByRole("dialog", { name: t().player.warnings })).toHaveTextContent(
      t().playerChoice.previousProgressFailed,
    );
    await vi.advanceTimersByTimeAsync(12_000);
    expect(location.path).toBe(watchPath(show.id, e1.id));
    expect(screen.getByText(/^Plays in 7/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: t().player.closeWarnings }));
    await vi.advanceTimersByTimeAsync(7000);
    expect(location.path).toBe(watchPath(show.id, e2.id));
  } finally {
    playerChoice.previousSaveFailed = false;
  }
});

it("holds the countdown while the page is hidden", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  const hidden = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await fireEvent.ended(await video());
  await vi.advanceTimersByTimeAsync(20_000);
  expect(location.path).toBe(watchPath(show.id, e1.id));
  hidden.mockRestore();
});

it("offers the player's own controls", async () => {
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await video();
  const seconds = [
    ...document.querySelectorAll<HTMLElement & { seconds: number }>("media-seek-button"),
  ].map((button) => button.seconds);
  expect(seconds).toEqual([-10, 10]);
  expect(document.querySelector("media-container media-play-button")).not.toBeNull();
  expect(document.querySelector("media-container media-fullscreen-button")).not.toBeNull();
});

const temporary = torrent(2, { title: "Harbor Lights", retention: "temporary" });
const film = file(temporary, "Harbor Lights.mkv");

it("waits for Play on a direct temporary watch link", async () => {
  const fake = backend(temporary, [film]);
  navigate(watchPath(temporary.id, film.id));
  render(App, { backend: fake });

  const play = await screen.findByRole("button", { name: /^Play$/ });
  expect(fake.createPreload).not.toHaveBeenCalled();
  expect(document.querySelector("video")).toBeNull();

  await fireEvent.click(play);
  await video();
  expect(fake.createPreload).toHaveBeenCalledOnce();
});

it("waits for the latest Play request before using a temporary watch snapshot", async () => {
  const fake = backend(temporary, [film]);
  navigate(watchPath(temporary.id, film.id));
  render(App, { backend: fake });
  const play = await screen.findByRole("button", { name: /^Play$/ });
  const read = fake.getTorrent;
  let releaseFirst!: () => void;
  let releaseSecond!: () => void;
  const first = new Promise<void>((resolve) => {
    releaseFirst = resolve;
  });
  const second = new Promise<void>((resolve) => {
    releaseSecond = resolve;
  });
  fake.getTorrent = vi
    .fn()
    .mockImplementationOnce(() => first.then(() => read(temporary.id)))
    .mockImplementationOnce(() => second.then(() => read(temporary.id)));

  await fireEvent.click(play);
  await fireEvent.click(play);
  releaseFirst();
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(fake.createPreload).not.toHaveBeenCalled();
  expect(document.querySelector("video")).toBeNull();
  releaseSecond();
  await video();
  expect(fake.createPreload).toHaveBeenCalledOnce();
});

it("plays adjacent temporary episodes without another Play click", async () => {
  const temporaryShow = { ...show, retention: "temporary" as const };
  const fake = backend(temporaryShow, [e1, e2]);
  navigatePlayback(watchPath(temporaryShow.id, e1.id));
  render(App, { backend: fake });
  await video();

  await fireEvent.click(await screen.findByRole("button", { name: "Next episode" }));
  await waitFor(() => expect(fake.createPreload).toHaveBeenCalledTimes(2));
  expect(location.path).toBe(watchPath(temporaryShow.id, e2.id));
  await video();

  await fireEvent.click(await screen.findByRole("button", { name: "Previous episode" }));
  await waitFor(() => expect(fake.createPreload).toHaveBeenCalledTimes(3));
  expect(location.path).toBe(watchPath(temporaryShow.id, e1.id));
});

it("adds a temporary torrent to the library without disturbing playback", async () => {
  const fake = backend(temporary, [film]);
  navigatePlayback(watchPath(temporary.id, film.id));
  render(App, { backend: fake });
  const playing = await video();

  await fireEvent.click(await screen.findByRole("button", { name: "Add to library" }));

  await waitFor(() => {
    expect(fake.keepTorrent).toHaveBeenCalledWith(temporary.id, "memory");
  });
  expect(await screen.findByText("In the library")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Add to library" })).not.toBeInTheDocument();
  expect(document.querySelector("video")).toBe(playing);
  expect(fake.listProgress).toHaveBeenCalledTimes(1);
  expect(fake.createPreload).toHaveBeenCalledTimes(1);
});

it("holds the button back while the torrent is being added", async () => {
  const fake = backend(temporary, [film]);
  fake.keepTorrent = vi.fn(() => new Promise<void>(() => {}));
  navigatePlayback(watchPath(temporary.id, film.id));
  render(App, { backend: fake });
  await video();

  const add = await screen.findByRole("button", { name: "Add to library" });
  await fireEvent.click(add);

  await waitFor(() => {
    expect(add).toBeDisabled();
  });
});

it("says why a torrent could not be added, and offers it again", async () => {
  const fake = backend(temporary, [film]);
  fake.keepTorrent = vi.fn(async () => {
    throw new TypeError("offline");
  });
  navigatePlayback(watchPath(temporary.id, film.id));
  render(App, { backend: fake });
  await video();

  await fireEvent.click(await screen.findByRole("button", { name: "Add to library" }));

  expect(await screen.findByRole("alert")).toHaveTextContent("TorrPlay could not be reached.");
  expect(screen.getByRole("button", { name: "Add to library" })).toBeEnabled();
  expect(screen.queryByText("In the library")).not.toBeInTheDocument();
});

it("still offers the library when the video ends", async () => {
  navigatePlayback(watchPath(temporary.id, film.id));
  render(App, { backend: backend(temporary, [film]) });

  await fireEvent.ended(await video());

  expect(await screen.findByText("Finished")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Add to library" })).toBeEnabled();
});

it("offers nothing for a torrent already in the library", async () => {
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await video();

  expect(screen.queryByRole("button", { name: "Add to library" })).not.toBeInTheDocument();
  expect(screen.queryByText("In the library")).not.toBeInTheDocument();
});

it("says when the file is not in the torrent", async () => {
  navigate(watchPath(show.id, "fil_gone"));
  render(App, { backend: backend(show, [e1]) });
  expect(await screen.findByRole("alert", {}, { timeout: 10_000 })).toHaveTextContent(
    "This file is not in the torrent.",
  );
});

it("offers the file's audio tracks and decodes the one chosen", async () => {
  probed.tracks = [
    audioTrack("eng", { isDefault: true }),
    audioTrack("rus", { codec: "ac3", codecString: "ac-3", channels: 6 }),
  ];
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await video();
  const menu = await trackMenu("Audio");
  expect(optionsOf(menu)).toEqual(["English (AAC, Stereo)", "Russian (AC-3, 5.1)"]);
  await choose(menu, "1");
  expect(decoding.tracks).toEqual([1]);
  expect(screen.queryByText("This audio track could not be played.")).not.toBeInTheDocument();
});

it("says when a chosen audio track cannot be played", async () => {
  probed.tracks = [audioTrack("eng"), audioTrack("rus")];
  decoding.works = false;
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await video();
  const menu = await trackMenu("Audio");
  await choose(menu, "1");
  expect(await screen.findByText("This audio track could not be played.")).toBeInTheDocument();
  expect(menu.value).toBe("0");
});

it.each(["en-US", "ru"] as const)(
  "stacks session and audio failures and dismisses only the session warning in %s",
  async (locale) => {
    const previous = i18n.locale;
    try {
      i18n.locale = locale;
      probed.tracks = [audioTrack("eng"), audioTrack("rus")];
      decoding.works = false;
      navigate(watchPath(show.id, e1.id));
      render(App, { backend: backend(show, [e1, e2]) });
      await video();
      playerChoice.previousSaveFailed = true;
      await choose(await trackMenu(t().audio.short), "1");
      const audio = await screen.findByText(t().audio.failed);
      const warning = screen.getByText(t().playerChoice.previousProgressFailed);
      const stack = audio.closest(".player-alerts");
      expect(stack).toBeInTheDocument();
      expect(warning.parentElement).toBe(stack);
      await fireEvent.click(screen.getByRole("button", { name: t().demo.dismiss }));
      expect(warning).not.toBeInTheDocument();
      expect(audio).toBeInTheDocument();
    } finally {
      playerChoice.previousSaveFailed = false;
      i18n.locale = previous;
    }
  },
);

it("offers no menu for a file with one audio track", async () => {
  probed.tracks = [audioTrack("eng")];
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await video();
  await Promise.resolve();
  expect(menuNamed("Audio")).toBeNull();
});

it("offers the episode's subtitle files and shows the one chosen", async () => {
  const subtitles = [file(show, "S01E01.rus.srt"), file(show, "S01E02.eng.srt")];
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2, ...subtitles]) });
  await video();
  const menu = await trackMenu("Subtitles");
  expect(optionsOf(menu)).toEqual(["Off", "Russian (SRT)"]);
  expect(menu.value).toBe("-1");
  await choose(menu, "0");
  expect(hosted.tracks).toEqual([{ label: "Russian (SRT)", shown: true }]);
  await choose(menu, "-1");
  expect(hosted.tracks[0]?.shown).toBe(false);
});

it("offers no subtitle menu for a file without subtitles", async () => {
  navigate(watchPath(show.id, e1.id));
  render(App, { backend: backend(show, [e1, e2]) });
  await video();
  await Promise.resolve();
  expect(menuNamed("Subtitles")).toBeNull();
});

// The desktop bridge issues a fresh writer for every watch, including replays.
let nextWriter = 0;
function openWriter() {
  return { progress: null, writer: ++nextWriter };
}

function builtInOptions() {
  const options: NonNullable<typeof playerChoice.options> = {
    player: "built_in",
    torrplay: true,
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
    saving_stopped: false,
  };
  return options;
}

it("reports a missing desktop file before requesting a progress snapshot", async () => {
  const options = builtInOptions();
  const resume = vi.fn();
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "resume_built_in") {
        resume();
        throw new Error("Snapshot request failed with 404");
      }
      return options;
    },
    { playbackAction: () => undefined },
  );
  playerChoice.supported = true;
  playerChoice.options = options;
  try {
    navigate(watchPath(show.id, e2.id));
    render(App, { backend: backend(show, [e1]) });
    expect(await screen.findByRole("alert", {}, { timeout: 10_000 })).toHaveTextContent(
      "This file is not in the torrent.",
    );
    expect(resume).not.toHaveBeenCalled();
  } finally {
    playerChoice.supported = false;
    playerChoice.options = undefined;
    delete window.__TORRPLAY_PLAYER_CHOICE__;
  }
});

it("warns when profiles recover too late to open a desktop writer", async () => {
  const fake = backend(show, [e1, e2]);
  const people = fake.listProfiles;
  fake.listProfiles = vi.fn(async () => {
    throw new TypeError("offline");
  });
  const options = builtInOptions();
  const invoke = vi.fn(async () => options);
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(invoke, { playbackAction: () => undefined });
  playerChoice.supported = true;
  playerChoice.options = options;
  try {
    navigate(watchPath(show.id, e1.id));
    render(App, { backend: fake });
    const playing = await video();
    fake.listProfiles = people;
    await loadProfiles(fake);
    await tick();
    expect(await video()).toBe(playing);
    const warning = await screen.findByText(/Progress saving stopped/);
    expect(warning.closest("media-controls")).toBeNull();
    expect(warning).toBeVisible();
    expect(invoke).not.toHaveBeenCalledWith(expect.objectContaining({ action: "resume_built_in" }));
  } finally {
    playerChoice.supported = false;
    playerChoice.options = undefined;
    delete window.__TORRPLAY_PLAYER_CHOICE__;
  }
});

it.each([
  { active: false, position: 45, expected: undefined },
  { active: true, position: 45, expected: 45 },
  { active: true, position: 100, expected: undefined },
])(
  "hands off playback at $position seconds with active writer $active",
  async ({ active, position, expected }) => {
    const options = builtInOptions();
    const submitted = vi.fn();
    const path = watchPath(show.id, e1.id);
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
      async (
        choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0],
        before?: PlaybackHandoff,
      ) => {
        if (choice.action === "resume_built_in")
          return active ? openWriter() : { progress: null, writer: null };
        if (choice.action === "recover")
          return { recovery: { pending: false, previous_failed: false, suspended_writer: null } };
        if (choice.action === "launch") submitted(await before?.());
        return options;
      },
      { playbackAction: () => undefined },
    );
    playerChoice.supported = true;
    playerChoice.options = options;
    try {
      navigate(path);
      render(App, { backend: backend(show, [e1, e2]) });
      const media = await video(100);
      media.currentTime = position;
      await updateChoice({ action: "recover", profile_id: ana.id, credential: undefined });
      expect(playerChoice.unconfirmed).toBe(false);
      selectPlaybackPlayer(`watch:${path}`, "torrplay");
      const buttons = await screen.findAllByRole("button", { name: "Resume" });
      const resume = buttons.find((button) => !button.closest("media-error-dialog"));
      if (!resume) throw new Error("missing Resume in player controls");
      await fireEvent.click(resume);
      await waitFor(() => expect(submitted).toHaveBeenCalledOnce());
      expect(submitted).toHaveBeenCalledWith(expected);
    } finally {
      selectPlaybackPlayer(`watch:${path}`, undefined);
      playerChoice.supported = false;
      playerChoice.options = undefined;
      playerChoice.unconfirmed = false;
      delete window.__TORRPLAY_PLAYER_CHOICE__;
    }
  },
);

it("waits for desktop status before opening a writer on a reloaded watch", async () => {
  const fake = backend(show, [e1, e2]);
  const options = {
    ...builtInOptions(),
    external: true,
    torrplay_starting: true,
    launch_pending: true,
  };
  let release!: () => void;
  const delayed = new Promise<void>((resolve) => {
    release = resolve;
  });
  const opened = vi.fn();
  const polled = vi.fn();
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "options") {
        polled();
        await delayed;
        return options;
      }
      if (choice.action === "resume_built_in") {
        opened();
        return openWriter();
      }
      return null;
    },
    { playbackAction: () => undefined },
  );
  playerChoice.supported = true;
  playerChoice.options = undefined;
  try {
    navigate(watchPath(show.id, e1.id));
    render(App, { backend: fake });
    await waitFor(() => {
      expect(polled).toHaveBeenCalled();
      expect(fake.listProfiles).toHaveBeenCalled();
      expect(document.querySelector("media-container")).not.toBeNull();
    });
    await tick();
    release();
    expect(await screen.findByText("Opening player…")).toBeInTheDocument();
    expect(opened).not.toHaveBeenCalled();
  } finally {
    release();
    playerChoice.supported = false;
    playerChoice.options = undefined;
    delete window.__TORRPLAY_PLAYER_CHOICE__;
  }
});

it("opens one built-in writer when player status refreshes during the initial load", async () => {
  const options = builtInOptions();
  let release!: () => void;
  const pending = new Promise<void>((resolve) => {
    release = resolve;
  });
  const fake = backend(show, [e1, e2]);
  const get = fake.getTorrent;
  fake.getTorrent = vi.fn(async (...args: Parameters<typeof get>) => {
    await pending;
    return get(...args);
  });
  let resumes = 0;
  window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
    async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
      if (choice.action === "resume_built_in") {
        resumes++;
        return openWriter();
      }
      return options;
    },
    { playbackAction: () => undefined },
  );
  playerChoice.supported = true;
  playerChoice.options = options;
  try {
    navigate(watchPath(show.id, e1.id));
    render(App, { backend: fake });
    await waitFor(() => expect(fake.listFiles).toHaveBeenCalled());
    playerChoice.options = { ...options };
    await tick();
    release();
    await video();
    expect(resumes).toBe(1);
    expect(fake.listFiles).toHaveBeenCalledTimes(1);
  } finally {
    release();
    playerChoice.supported = false;
    playerChoice.options = undefined;
    delete window.__TORRPLAY_PLAYER_CHOICE__;
  }
});

it.each(["home", "episode", "close"])(
  "promotes an unconfirmed hidden position on leaving via %s",
  async (destination) => {
    let release!: () => void;
    const blocked = new Promise<void>((resolve) => {
      release = resolve;
    });
    const saves: boolean[] = [];
    const options = builtInOptions();
    window.__TORRPLAY_PLAYER_CHOICE__ = Object.assign(
      async (choice: Parameters<NonNullable<Window["__TORRPLAY_PLAYER_CHOICE__"]>>[0]) => {
        if (choice.action === "resume_built_in") return openWriter();
        if (choice.action === "save_built_in") {
          saves.push(choice.terminal);
          if (!choice.terminal) await blocked;
          return choice.terminal ? { progress: null, writer: null } : null;
        }
        return options;
      },
      { playbackAction: () => undefined },
    );
    playerChoice.supported = true;
    playerChoice.options = options;
    try {
      navigate(watchPath(show.id, e1.id));
      render(App, { backend: backend(show, [e1, e2]) });
      const media = await video();
      Object.defineProperty(media, "duration", { value: 100, configurable: true });
      media.currentTime = 20;
      const hidden = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
      document.dispatchEvent(new Event("visibilitychange"));
      await waitFor(() => expect(saves).toEqual([false]));
      hidden.mockRestore();
      if (destination === "close") {
        window.dispatchEvent(new Event("torrplay-close"));
        await waitFor(() => expect(saves).toEqual([false, true]));
        return;
      }
      navigate(destination === "home" ? "/" : watchPath(show.id, e2.id));
      await waitFor(() => expect(saves).toEqual([false, true]));
      release();
      const message =
        destination === "home" ? /Progress saving stopped/ : /Progress for the previous video/;
      const notice = await screen.findByText(message);
      expect(notice).toBeInTheDocument();
      if (destination === "episode") expect(notice.closest("media-container")).not.toBeNull();
      await fireEvent.click(screen.getByRole("button", { name: "Got it" }));
      expect(screen.queryByText(message)).toBeNull();
    } finally {
      release();
      playerChoice.previousSaveFailed = false;
      playerChoice.suspendedWriter = undefined;
      playerChoice.options = undefined;
      playerChoice.supported = false;
      delete window.__TORRPLAY_PLAYER_CHOICE__;
    }
  },
);

it.each(["home", "episode"])(
  "reports a late LAN checkpoint failure after navigating to %s",
  async (destination) => {
    platform.androidServer = true;
    try {
      const fake = backend(show, [e1, e2]);
      fake.progressSnapshot = async () => ({
        revision: "first",
        temporary: false,
        progress: null,
        links: { self: "", progress: "" },
      });
      let fail!: () => void;
      const pending = new Promise<Progress>((_, reject) => {
        fail = () => reject(new TypeError("disconnected"));
      });
      const save = vi
        .mocked(fake.setProgress)
        .mockReturnValueOnce(pending)
        .mockRejectedValueOnce(new TypeError("disconnected"));
      navigate(watchPath(show.id, e1.id));
      render(App, { backend: fake });
      (await video()).currentTime = 20;
      navigate(destination === "home" ? "/" : watchPath(show.id, e2.id));
      await waitFor(() => expect(save).toHaveBeenCalledOnce());
      expect(save.mock.calls[0]?.[4]?.keepalive).toBe(true);
      fail();
      const notice = await screen.findByText(/Progress for the previous video/);
      expect(save).toHaveBeenCalledTimes(2);
      if (destination === "episode") expect(notice.closest("media-container")).not.toBeNull();
      await fireEvent.click(screen.getByRole("button", { name: "Got it" }));
      expect(screen.queryByText(/Progress for the previous video/)).toBeNull();
    } finally {
      platform.androidServer = false;
      playerChoice.previousSaveFailed = false;
    }
  },
);

it("does not report a failed LAN progress save before a viewer chooses a profile", async () => {
  platform.androidServer = true;
  try {
    const fake = backend(show, [e1]);
    fake.listProfiles = async () => [ana, profile(2, "Alex")];
    fake.progressSnapshot = vi.fn();
    navigate(watchPath(show.id, e1.id));
    render(App, { backend: fake });
    await video();
    expect(fake.progressSnapshot).not.toHaveBeenCalled();
    expect(screen.queryByText(/Progress saving (stopped|suspended)/)).toBeNull();
  } finally {
    platform.androidServer = false;
  }
});

it("warns the LAN browser when a restore invalidates the current watch", async () => {
  platform.androidServer = true;
  try {
    const fake = backend(show, [e1]);
    fake.progressSnapshot = async () => ({
      revision: "first",
      temporary: false,
      progress: null,
      links: { self: "", progress: "" },
    });
    vi.mocked(fake.setProgress).mockRejectedValue(
      new ApiError(409, {
        status: 409,
        type: "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
        title: "stale",
      }),
    );
    navigate(watchPath(show.id, e1.id));
    render(App, { backend: fake });
    const media = await video();
    media.currentTime = 120;
    await fireEvent.pause(media);
    expect(await screen.findByText(/Progress saving stopped/)).toBeInTheDocument();
    expect(fake.setProgress).toHaveBeenCalledOnce();
    expect(fake.listProgress).not.toHaveBeenCalled();
  } finally {
    platform.androidServer = false;
  }
});

it("plays and saves simulated progress in the demo hosted on Android", async () => {
  platform.androidServer = true;
  platform.demo = true;
  try {
    const fake = backend(show, [e1]);
    navigate(watchPath(show.id, e1.id));
    render(App, { backend: fake });
    const media = await video();
    expect(fake.listProgress).toHaveBeenCalledOnce();
    media.currentTime = 120;
    await fireEvent.pause(media);
    expect(fake.setProgress).toHaveBeenCalledOnce();
  } finally {
    platform.demo = false;
    platform.androidServer = false;
  }
});
