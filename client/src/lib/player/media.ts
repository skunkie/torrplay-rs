// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import type { Sample } from "./progress";
import type { Cue } from "./subtitle-text";

// Where the client reaches the media element the player wraps: the player page,
// the subtitle path, and the remux go through this module, and decoded audio
// through `audio-sync.ts`, which needs the whole standard element for Web Audio.
// A change of player library changes only these two.

/** Where `media` stands, with its duration once its metadata is known. */
export function sampleOf(media: HTMLMediaElement): Sample {
  return { position: media.currentTime, duration: media.duration };
}

/** Keep only a display-sized still while Android releases the stream. */
export function capturePausedFrame(media: HTMLMediaElement): HTMLCanvasElement | undefined {
  if (
    !(media instanceof HTMLVideoElement) ||
    media.ended ||
    media.readyState < HTMLMediaElement.HAVE_CURRENT_DATA
  )
    return;
  const { videoWidth: width, videoHeight: height } = media;
  if (!width || !height) return;

  try {
    const scale = Math.min(1, 1280 / Math.max(width, height), 720 / Math.min(width, height));
    const frame = document.createElement("canvas");
    frame.width = Math.max(1, Math.round(width * scale));
    frame.height = Math.max(1, Math.round(height * scale));
    const context = frame.getContext("2d");
    if (!context) return;
    context.drawImage(media, 0, 0, frame.width, frame.height);
    return frame;
  } catch {
    // Losing the decoder or canvas must never prevent pause and release.
    return;
  }
}

/** Pause before the Android activity stops presenting the built-in player. */
export function pausePlayback(media: HTMLMediaElement): void {
  media.pause();
}

/** Whether `media` is paused. */
export function isPaused(media: HTMLMediaElement): boolean {
  return media.paused;
}

/** Exits fullscreen for this player before another player opens. */
export async function exitPlayerFullscreen(
  container: HTMLElement,
  media: HTMLMediaElement | undefined,
): Promise<void> {
  const owner = container.ownerDocument as Document & {
    webkitFullscreenElement?: Element | null;
    webkitExitFullscreen?: () => void;
  };
  const video = media as
    | (HTMLMediaElement & {
        webkitPresentationMode?: string;
        webkitSetPresentationMode?: (mode: "inline") => void;
      })
    | undefined;
  const owns = (element: Element | null | undefined) =>
    element != null && (element === container || element === video);
  if (video?.webkitPresentationMode === "fullscreen" && video.webkitSetPresentationMode) {
    const exit = video.webkitSetPresentationMode.bind(video);
    await waitForFullscreenExit(
      video,
      "webkitpresentationmodechanged",
      () => video.webkitPresentationMode !== "fullscreen",
      () => exit("inline"),
    );
  } else if (owns(owner.fullscreenElement)) {
    await owner.exitFullscreen();
  } else if (owns(owner.webkitFullscreenElement) && owner.webkitExitFullscreen) {
    await waitForFullscreenExit(
      owner,
      "webkitfullscreenchange",
      () => !owns(owner.webkitFullscreenElement),
      owner.webkitExitFullscreen.bind(owner),
    );
  }
}

/** WebKit's void exit methods report their result through a state-change event. */
function waitForFullscreenExit(
  target: EventTarget,
  event: string,
  exited: () => boolean,
  exit: () => void,
): Promise<void> {
  return new Promise((resolve, reject) => {
    const controller = new AbortController();
    const timer = setTimeout(() => {
      controller.abort();
      reject(new Error("Fullscreen did not exit"));
    }, 2_000);
    const finish = () => {
      if (!exited()) return;
      clearTimeout(timer);
      controller.abort();
      resolve();
    };
    target.addEventListener(event, finish, { signal: controller.signal });
    try {
      exit();
      finish();
    } catch (error) {
      clearTimeout(timer);
      controller.abort();
      reject(error);
    }
  });
}

/** Holds playback activity until the element pauses, ends, or is detached. */
export function trackPlayback(
  media: HTMLMediaElement,
  begin: (
    sample: Sample,
  ) =>
    | { release: () => void; update: (sample: Sample, kind: "progress" | "seek") => void }
    | undefined,
): () => void {
  let session: ReturnType<typeof begin>;
  const start = () => {
    session ??= begin(sampleOf(media));
  };
  const stop = () => {
    session?.release();
    session = undefined;
  };
  const update = () => session?.update(sampleOf(media), "progress");
  const seek = () => session?.update(sampleOf(media), "seek");
  media.addEventListener("play", start);
  media.addEventListener("pause", stop);
  media.addEventListener("ended", stop);
  media.addEventListener("emptied", stop);
  media.addEventListener("timeupdate", update);
  media.addEventListener("seeking", seek);
  media.addEventListener("seeked", seek);
  if (!media.paused && !media.ended) start();
  return () => {
    media.removeEventListener("play", start);
    media.removeEventListener("pause", stop);
    media.removeEventListener("ended", stop);
    media.removeEventListener("emptied", stop);
    media.removeEventListener("timeupdate", update);
    media.removeEventListener("seeking", seek);
    media.removeEventListener("seeked", seek);
    stop();
  };
}

/** Moves `media` by `seconds`, within its length. */
export function seekBy(media: HTMLMediaElement, seconds: number): void {
  const moved = Math.max(0, media.currentTime + seconds);
  media.currentTime = Number.isFinite(media.duration) ? Math.min(moved, media.duration) : moved;
}

/** What `media`'s browser says of playing `type`, a media type with its codecs. */
export function canPlay(media: HTMLMediaElement, type: string): string {
  return media.canPlayType(type);
}

/** Moves `media` to `seconds` once its metadata is known, so a position
 * set before then is not lost. */
export function seekWhenReady(media: HTMLMediaElement, seconds: number): void {
  if (seconds <= 0) return;
  const seek = () => {
    media.currentTime = Math.min(seconds, media.duration || seconds);
  };
  if (media.readyState >= HTMLMediaElement.HAVE_METADATA) seek();
  else media.addEventListener("loadedmetadata", seek, { once: true });
}

/** A span of media time, in seconds. */
export interface TimeSpan {
  start: number;
  end: number;
}

/** A media element as the remux sees it: what it plays, where playback is,
 * and what it has buffered. */
export interface MediaFeed {
  /** What the element's browser says of playing `type`, a media type. */
  canPlay(type: string): string;
  /** Plays a file or media source, optionally from a position in seconds. */
  play(url: string, position?: number): void;
  /** Replaces the source at `position` without resuming a paused video. */
  replace(url: string, position: number): void;
  /** Lets go of what the element plays. */
  release(): void;
  position(): number;
  /** The buffered spans, earliest first. */
  buffered(): TimeSpan[];
  /** Calls `listener` when a seek starts. */
  onSeeking(listener: () => void): () => void;
  /** Calls `listener` once when the source's metadata arrives. */
  onMetadata(listener: () => void, signal: AbortSignal): void;
  /** Settles when playback's time next changes or a seek starts. */
  waitForTimeChange(signal?: AbortSignal): Promise<void>;
  /** Keeps the element from offering remote playback, as a managed media
   * source requires. */
  keepLocal(): void;
}

/** `media` as a feed. */
export function feedOf(media: HTMLMediaElement): MediaFeed {
  let autoplayHeld = false;
  const restoreAutoplay = () => {
    if (!autoplayHeld) return;
    autoplayHeld = false;
    media.removeEventListener("play", restoreAutoplay);
    media.autoplay = true;
  };
  const play = (url: string, position = 0) => {
    media.src = url;
    if (position > 0) {
      // Reset the old source before setting the new source's initial position.
      // Later seeks can then replace it even before metadata is available.
      media.load();
      media.currentTime = position;
    }
  };
  return {
    canPlay: (type) => media.canPlayType(type),
    play,
    replace(url, position) {
      if (media.paused && media.autoplay) {
        // Keep autoplay off until playback resumes, even if loading falls back again.
        autoplayHeld = true;
        media.autoplay = false;
        media.addEventListener("play", restoreAutoplay, { once: true });
      }
      play(url, position);
    },
    release() {
      media.removeAttribute("src");
      media.load();
      restoreAutoplay();
    },
    position: () => media.currentTime,
    buffered() {
      const ranges = media.buffered;
      return Array.from({ length: ranges.length }, (_, index) => ({
        start: ranges.start(index),
        end: ranges.end(index),
      }));
    },
    onSeeking(listener) {
      media.addEventListener("seeking", listener);
      return () => media.removeEventListener("seeking", listener);
    },
    onMetadata(listener, signal) {
      media.addEventListener("loadedmetadata", listener, { once: true, signal });
    },
    // An unbuffered seek cannot advance playback until the remux appends data.
    waitForTimeChange: (signal) => timeChange(media, signal, ["timeupdate", "seeking"]),
    keepLocal() {
      media.disableRemotePlayback = true;
    },
  };
}

function timeChange(
  media: HTMLMediaElement,
  signal?: AbortSignal,
  events: readonly string[] = ["timeupdate"],
): Promise<void> {
  signal?.throwIfAborted();
  return new Promise((resolve, reject) => {
    const done = () => {
      for (const type of events) media.removeEventListener(type, wake);
      signal?.removeEventListener("abort", abort);
    };
    const wake = () => {
      done();
      resolve();
    };
    const abort = () => {
      done();
      reject(signal?.reason);
    };
    for (const type of events) media.addEventListener(type, wake);
    signal?.addEventListener("abort", abort, { once: true });
  });
}

/** A subtitle track added to a media element. */
export interface HostedTrack {
  /** Whether the track is shown. */
  readonly showing: boolean;
  show(showing: boolean): void;
  addCue(cue: Cue): void;
  remove(): void;
}

/** The subtitle tracks of a media element, and the playback they follow. */
export interface SubtitleHost {
  add(label: string, language: string | undefined): HostedTrack;
  /** Calls `listener` when a track is shown or hidden, by the page or by
   * the player's own controls. */
  onChange(listener: () => void): () => void;
  /** Calls `listener` when a seek starts and when it ends. */
  onSeek(listener: () => void): () => void;
  currentTime(): number;
  /** Settles when playback's time next changes. */
  waitForTimeChange(signal?: AbortSignal): Promise<void>;
  /** Removes every track added. */
  dispose(): void;
}

/** Subtitle tracks on `media` as `<track>` elements, so they leave with
 * the file, filled with cues the client reads itself. */
export function subtitleHost(media: HTMLMediaElement): SubtitleHost {
  // A track loads its source before taking cues, so each loads an empty
  // WebVTT file and receives its cues afterwards.
  const empty = URL.createObjectURL(new Blob(["WEBVTT\n"], { type: "text/vtt" }));
  const elements = new Set<HTMLTrackElement>();
  const listen = (target: EventTarget, types: string[], listener: () => void) => {
    for (const type of types) target.addEventListener(type, listener);
    return () => {
      for (const type of types) target.removeEventListener(type, listener);
    };
  };
  return {
    add(label, language) {
      const element = document.createElement("track");
      element.kind = "subtitles";
      element.label = label;
      if (language) element.srclang = language;
      element.src = empty;
      media.append(element);
      elements.add(element);
      const track = element.track;
      // Browsers may show a disabled subtitle track by themselves, as
      // Chromium does for one in the user's language; they leave hidden
      // ones alone.
      track.mode = "hidden";
      let queued: Cue[] | undefined = [];
      element.addEventListener(
        "load",
        () => {
          for (const cue of queued ?? []) track.addCue(new VTTCue(cue.start, cue.end, cue.text));
          queued = undefined;
        },
        { once: true },
      );
      return {
        get showing() {
          return track.mode === "showing";
        },
        show(showing) {
          track.mode = showing ? "showing" : "hidden";
        },
        addCue(cue) {
          if (queued) queued.push(cue);
          else track.addCue(new VTTCue(cue.start, cue.end, cue.text));
        },
        remove() {
          track.mode = "disabled";
          element.remove();
          elements.delete(element);
        },
      };
    },
    onChange: (listener) => listen(media.textTracks, ["change"], listener),
    onSeek: (listener) => listen(media, ["seeking", "seeked"], listener),
    currentTime: () => media.currentTime,
    waitForTimeChange: (signal) => timeChange(media, signal),
    dispose() {
      for (const element of elements) element.remove();
      elements.clear();
      URL.revokeObjectURL(empty);
    },
  };
}
