// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { beforeEach, expect, it, vi } from "vitest";

import App from "../App.svelte";
import { ApiError } from "../lib/api/http";
import type { Backend, TorrentConfiguration } from "../lib/backend";
import { en } from "../lib/i18n/en";
import { i18n } from "../lib/i18n/index.svelte";
import { hasUnsavedEdits } from "../lib/navigation-guard";
import { location, navigate } from "../lib/navigation.svelte";
import { resetProfiles } from "../lib/profile.svelte";
import { editPath, titlePath } from "../lib/routes";
import { configuration, fakeBackend, profile, torrent } from "../testing";

const shown = torrent(1, { name: "Harbor.Lights.2024", title: "Harbor Lights" });

function backend(
  held: TorrentConfiguration = configuration(),
  members: Partial<Backend> = {},
): Backend {
  return fakeBackend({
    listProfiles: vi.fn(async () => [profile(1, "Ana")]),
    getTorrent: vi.fn(async () => ({ unchanged: false as const, data: shown, etag: '"t"' })),
    getConfiguration: vi.fn(async () => ({ data: held, etag: '"c"' })),
    listFiles: vi.fn(async () => []),
    ...members,
  });
}

async function open(fake: Backend): Promise<void> {
  navigate(editPath(shown.id));
  render(App, { backend: fake });
  await screen.findByRole("heading", { level: 1, name: "Edit" });
}

async function save(): Promise<void> {
  await fireEvent.click(screen.getByRole("button", { name: "Save" }));
}

async function saved(): Promise<void> {
  await waitFor(() => {
    expect(location.path).toBe(titlePath(shown.id));
  });
}

beforeEach(() => {
  resetProfiles();
  localStorage.clear();
  URL.createObjectURL = vi.fn(() => "blob:poster");
  URL.revokeObjectURL = vi.fn();
});

it("starts from the configuration and shows the name a blank title falls back to", async () => {
  await open(backend());

  expect(screen.getByLabelText(/^Title/)).toHaveValue("Harbor Lights");
  expect(screen.getByLabelText("Year")).toHaveValue("2024");
  expect(screen.getByLabelText("Description")).toHaveValue("Two keepers.");
  expect(screen.getByText("Harbor.Lights.2024")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Series" })).toHaveAttribute("aria-pressed", "true");
  expect(screen.getByRole("button", { name: "Remove Family" })).toBeInTheDocument();
});

it("sends only what changed, with the ETag it read", async () => {
  const fake = backend();
  await open(fake);

  await fireEvent.input(screen.getByLabelText("Year"), { target: { value: "2025" } });
  await fireEvent.click(screen.getByRole("button", { name: "Movie" }));
  await save();

  await saved();
  expect(fake.updateConfiguration).toHaveBeenCalledWith(
    shown.id,
    { kind: "movie", year: 2025 },
    '"c"',
  );
});

it("sends nothing when nothing changed", async () => {
  const fake = backend();
  await open(fake);

  await save();

  await saved();
  expect(fake.updateConfiguration).not.toHaveBeenCalled();
});

it("clears emptied members with null", async () => {
  const fake = backend();
  await open(fake);

  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: "  " } });
  await fireEvent.input(screen.getByLabelText("Year"), { target: { value: "" } });
  await fireEvent.input(screen.getByLabelText("Description"), { target: { value: "" } });
  await fireEvent.click(screen.getByRole("button", { name: "Automatic" }));
  await save();

  await saved();
  expect(fake.updateConfiguration).toHaveBeenCalledWith(
    shown.id,
    { title: null, kind: null, year: null, description: null },
    '"c"',
  );
});

it("edits lists: Enter adds without saving, duplicates are ignored, values can be removed", async () => {
  const fake = backend();
  await open(fake);
  const genres = screen.getByLabelText("Add to Genres");

  await fireEvent.input(genres, { target: { value: "Mystery" } });
  await fireEvent.keyDown(genres, { key: "Enter" });
  expect(fake.updateConfiguration).not.toHaveBeenCalled();
  await fireEvent.input(genres, { target: { value: "Drama" } });
  await fireEvent.keyDown(genres, { key: "," });
  await fireEvent.click(screen.getByRole("button", { name: "Remove Family" }));
  await save();

  await saved();
  expect(fake.updateConfiguration).toHaveBeenCalledWith(
    shown.id,
    { categories: [], genres: ["Drama", "Mystery"] },
    '"c"',
  );
});

it("keeps a value still being typed when saving", async () => {
  const fake = backend();
  await open(fake);
  const genres = screen.getByLabelText("Add to Genres");

  await fireEvent.input(genres, { target: { value: "Mystery" } });
  await save();

  await saved();
  expect(fake.updateConfiguration).toHaveBeenCalledWith(
    shown.id,
    { genres: ["Drama", "Mystery"] },
    '"c"',
  );
});

it.each([
  ["Year", "1500", "Enter a year from 1800 to 2200."],
  ["Year", "20x4", "Enter a year from 1800 to 2200."],
  ["IMDb ID", "12345", "An IMDb ID looks like tt0000000."],
])("refuses %s %s before sending it", async (label, value, message) => {
  const fake = backend();
  await open(fake);

  await fireEvent.input(screen.getByLabelText(label), { target: { value } });
  await save();

  expect(await screen.findByText(message)).toBeInTheDocument();
  try {
    i18n.locale = "ru";
    await screen.findByText(label === "Year" ? /Укажите год/ : /ID в IMDb выглядит/);
  } finally {
    i18n.locale = "en-US";
  }
  expect(fake.updateConfiguration).not.toHaveBeenCalled();
  expect(location.path).toBe(editPath(shown.id));
});

it("shows the server's objections beside their fields", async () => {
  const fake = backend(configuration(), {
    updateConfiguration: vi.fn(async () => {
      throw new ApiError(422, {
        type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
        title: "Validation failed",
        status: 422,
        detail: "The body is invalid.",
        errors: [{ pointer: "/title", detail: "Must have at most 1024 characters." }],
      });
    }),
  });
  await open(fake);

  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: "Long" } });
  await save();

  expect(await screen.findByText("Must have at most 1024 characters.")).toBeInTheDocument();
  expect(screen.queryByText("The body is invalid.")).not.toBeInTheDocument();
  expect(location.path).toBe(editPath(shown.id));
});

it("reports a change made elsewhere and reloads it rather than overwriting", async () => {
  const held = vi
    .fn()
    .mockResolvedValueOnce({ data: configuration(), etag: '"c"' })
    .mockResolvedValue({ data: configuration({ title: "Renamed" }), etag: '"d"' });
  const fake = backend(configuration(), {
    getConfiguration: held,
    updateConfiguration: vi.fn(async () => {
      throw new ApiError(412, {
        type: "tag:skunkie.github.io,2026:torrplay/problems/precondition-failed",
        title: "Precondition failed",
        status: 412,
      });
    }),
  });
  await open(fake);

  await fireEvent.input(screen.getByLabelText("Year"), { target: { value: "2025" } });
  await save();
  const alert = await screen.findByRole("alert");
  expect(alert).toHaveTextContent("This title changed somewhere else.");
  await fireEvent.click(within(alert).getByRole("button", { name: "Reload" }));

  await waitFor(() => {
    expect(screen.getByLabelText(/^Title/)).toHaveValue("Renamed");
  });
});

it("previews the inferred media kind and updates the icon when the kind changes", async () => {
  await open(backend(configuration({ kind: null })));
  const tile = document.querySelector("[data-poster-tile]");
  expect(tile?.querySelector("[data-icon]")).toHaveAttribute("data-icon", "film");

  await fireEvent.click(screen.getByRole("button", { name: "Series" }));
  expect(tile?.querySelector("[data-icon]")).toHaveAttribute("data-icon", "tv");

  await fireEvent.click(screen.getByRole("button", { name: "Automatic" }));
  expect(tile?.querySelector("[data-icon]")).toHaveAttribute("data-icon", "film");
});

it("uploads a chosen poster", async () => {
  const fake = backend();
  await open(fake);
  const image = new File(["x"], "poster.png", { type: "image/png" });

  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });
  expect(screen.getByRole("button", { name: "Remove the poster" })).toBeInTheDocument();
  await save();

  await saved();
  expect(fake.setPoster).toHaveBeenCalledWith(shown.id, image);
  expect(fake.updateConfiguration).not.toHaveBeenCalled();
});

it("refuses a poster over the limit before uploading it", async () => {
  const fake = backend();
  await open(fake);
  const image = new File([new Uint8Array(1048577)], "poster.png", { type: "image/png" });

  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });

  expect(screen.getByText(/A poster can be at most/)).toBeInTheDocument();
  try {
    i18n.locale = "ru";
    await screen.findByText(/Размер постера не должен превышать/);
  } finally {
    i18n.locale = "en-US";
    await screen.findByText(/A poster can be at most/);
  }
  await save();
  await saved();
  expect(fake.setPoster).not.toHaveBeenCalled();
});

it("clears a rejected replacement warning and previews the media icon when removing the poster", async () => {
  const withPoster = torrent(1, {
    poster: { media_type: "image/png", size_bytes: 1, updated_at: "2026-01-01T00:00:00Z" },
  });
  const fake = backend(configuration(), {
    getTorrent: vi.fn(async () => ({ unchanged: false as const, data: withPoster, etag: '"t"' })),
  });
  await open(fake);

  const image = new File([new Uint8Array(1048577)], "replacement.png", { type: "image/png" });
  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });
  expect(screen.getByText(/A poster can be at most/)).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("button", { name: "Remove the poster" }));
  expect(screen.queryByText(/A poster can be at most/)).toBeNull();
  expect(screen.queryByRole("button", { name: "Remove the poster" })).not.toBeInTheDocument();
  expect(document.querySelector("[data-poster-tile] [data-icon]")).toHaveAttribute(
    "data-icon",
    "tv",
  );
  await save();

  await saved();
  expect(fake.deletePoster).toHaveBeenCalledWith(withPoster.id);
});

it("reports a failure with no details rather than failing silently", async () => {
  const fake = backend(configuration(), {
    setPoster: vi.fn(async () => {
      throw new ApiError(500, undefined);
    }),
  });
  await open(fake);
  const image = new File(["x"], "poster.png", { type: "image/png" });

  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });
  await save();

  expect(await screen.findByRole("alert")).toHaveTextContent("failed with status 500");
  expect(location.path).toBe(editPath(shown.id));
});

it("says when the torrent cannot be read, and tries again", async () => {
  const held = vi
    .fn()
    .mockRejectedValueOnce(new TypeError("offline"))
    .mockResolvedValue({ data: configuration(), etag: '"c"' });
  navigate(editPath(shown.id));
  render(App, { backend: backend(configuration(), { getConfiguration: held }) });

  const alert = await screen.findByRole("alert");
  await fireEvent.click(within(alert).getByRole("button", { name: "Try again" }));

  expect(await screen.findByRole("heading", { level: 1, name: "Edit" })).toBeInTheDocument();
});

it("shows a refusal of one item of a list beside the list", async () => {
  const fake = backend(configuration(), {
    updateConfiguration: vi.fn(async () => {
      throw new ApiError(400, {
        type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
        title: "Invalid",
        status: 400,
        errors: [{ pointer: "/categories/1", detail: "Holds a control character." }],
      });
    }),
  });
  await open(fake);
  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: "New name" } });

  await save();

  expect(await screen.findByText("Holds a control character.")).toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("shows a refusal of what no field shows", async () => {
  const fake = backend(configuration(), {
    updateConfiguration: vi.fn(async () => {
      throw new ApiError(400, {
        type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
        title: "Invalid",
        status: 400,
        errors: [{ pointer: "/retention", detail: "Cannot change here." }],
      });
    }),
  });
  await open(fake);
  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: "New name" } });

  await save();

  expect(await screen.findByRole("alert")).toHaveTextContent("Cannot change here.");
});

it("asks before leaving with unsaved changes, and only then", async () => {
  await open(backend());
  const original = (screen.getByLabelText(/^Title/) as HTMLInputElement).value;

  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: "New name" } });
  await fireEvent.click(screen.getByRole("link", { name: "Cancel" }));
  const prompt = await screen.findByRole("dialog", { name: en.common.leave });
  await fireEvent.click(within(prompt).getByRole("button", { name: en.common.cancel }));
  expect(location.path).toBe(editPath(shown.id));

  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: original } });
  await fireEvent.click(screen.getByRole("link", { name: "Cancel" }));
  expect(screen.queryByRole("dialog", { name: en.common.leave })).toBeNull();
  expect(location.path).toBe(titlePath(shown.id));
});

it("says what a failed poster left saved, and asks only about the poster", async () => {
  const setPoster = vi.fn().mockRejectedValue(new ApiError(500, undefined));
  const updateConfiguration = vi.fn(async () => ({
    data: configuration({ title: "New name" }),
    etag: '"2"',
  }));
  await open(backend(configuration(), { setPoster, updateConfiguration }));
  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: "New name" } });
  const image = new File(["x"], "poster.png", { type: "image/png" });
  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });

  await save();

  expect(await screen.findByText(en.edit.savedExceptPoster)).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("link", { name: "Cancel" }));
  expect(await screen.findByRole("dialog", { name: en.common.leave })).toBeInTheDocument();
});

it("protects the editor through a delayed save rejected by a replaced backend", async () => {
  let fail!: (reason: Error) => void;
  await open(
    backend(configuration(), {
      updateConfiguration: () =>
        new Promise((_, reject) => {
          fail = reject;
        }),
    }),
  );
  const year = screen.getByLabelText("Year");
  await fireEvent.input(year, { target: { value: "2025" } });
  await save();
  const button = screen.getByRole("button", { name: "Save" });
  expect(button).toBeDisabled();
  expect(hasUnsavedEdits()).toBe(true);
  fail(new ApiError(410, undefined));
  await waitFor(() => expect(button).toBeEnabled());
  expect(year).toHaveValue("2025");
  expect(hasUnsavedEdits()).toBe(true);
});

it("translates visible field and general errors without resubmitting", async () => {
  i18n.locale = "en-US";
  try {
    const fake = backend(configuration(), {
      updateConfiguration: vi.fn(async () => {
        throw new ApiError(422, {
          type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
          title: "Validation failed",
          status: 422,
          errors: [
            { pointer: "/title", detail: "Invalid title." },
            { pointer: "/retention", detail: "Cannot change here." },
          ],
        });
      }),
    });
    navigate(editPath(shown.id));
    render(App, { backend: fake });
    await fireEvent.input(await screen.findByLabelText(/^Title/), { target: { value: "Long" } });
    await fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await screen.findByText("Invalid title.");
    expect(screen.getByText("Cannot change here.")).toBeInTheDocument();
    i18n.locale = "ru";
    expect(await screen.findByText("Проверьте значение поля «Название».")).toBeInTheDocument();
    expect(screen.getByText("Проверьте введённые данные.")).toBeInTheDocument();
    expect(screen.queryByText("Cannot change here.")).toBeNull();
    expect(fake.updateConfiguration).toHaveBeenCalledOnce();
  } finally {
    i18n.locale = "en-US";
  }
});

it("locks metadata, tags and artwork through both stages of a save", async () => {
  let finishPatch!: () => void;
  let finishPoster!: () => void;
  const patch = new Promise<void>((resolve) => {
    finishPatch = resolve;
  });
  const poster = new Promise<void>((resolve) => {
    finishPoster = resolve;
  });
  const fake = backend(configuration(), {
    updateConfiguration: vi.fn(async () => {
      await patch;
      return { data: configuration({ title: "Harbor at Night" }), etag: '"2"' };
    }),
    setPoster: vi.fn(() => poster),
  });
  await open(fake);
  const title = screen.getByLabelText(/^Title/);
  await fireEvent.input(title, { target: { value: "Harbor at Night" } });
  const image = new File(["x"], "poster.png", { type: "image/png" });
  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });
  const form = title.closest("form");
  if (!form) throw new Error("Expected the metadata form");
  const controls = form.querySelectorAll("input,textarea,button");
  await save();
  for (const control of controls) expect(control).toBeDisabled();
  await fireEvent.submit(form);
  expect(fake.updateConfiguration).toHaveBeenCalledOnce();
  finishPatch();
  await waitFor(() => expect(fake.setPoster).toHaveBeenCalledWith(shown.id, image));
  for (const control of controls) expect(control).toBeDisabled();
  expect(location.path).toBe(editPath(shown.id));
  finishPoster();
  await saved();
  expect(fake.setPoster).toHaveBeenCalledOnce();
});

it("unlocks the editor after rejection and clears only corrected field errors", async () => {
  let reject!: (error: ApiError) => void;
  const pending = new Promise<never>((_, fail) => {
    reject = fail;
  });
  await open(backend(configuration(), { updateConfiguration: vi.fn(() => pending) }));
  const title = screen.getByLabelText(/^Title/);
  const genres = screen.getByLabelText("Add to Genres");
  await fireEvent.input(title, { target: { value: "New title" } });
  await fireEvent.input(genres, { target: { value: "Mystery" } });
  await fireEvent.keyDown(genres, { key: "Enter" });
  await save();
  expect(title).toBeDisabled();
  expect(genres).toBeDisabled();
  reject(
    new ApiError(422, {
      type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
      title: "Validation failed",
      status: 422,
      errors: [
        { pointer: "/title", detail: "Invalid title." },
        { pointer: "/genres/1", detail: "Invalid genre." },
      ],
    }),
  );
  await screen.findByText("Invalid title.");
  expect(title).toBeEnabled();
  expect(title).toHaveValue("New title");
  expect(genres).toBeEnabled();
  await fireEvent.input(title, { target: { value: "Corrected" } });
  expect(screen.queryByText("Invalid title.")).toBeNull();
  expect(screen.getByText("Invalid genre.")).toBeInTheDocument();
  await fireEvent.click(screen.getByRole("button", { name: "Remove Mystery" }));
  expect(screen.queryByText("Invalid genre.")).toBeNull();
});

it("keeps the next editor open when a previous save finishes", async () => {
  let finish!: () => void;
  const pending = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const fake = backend(configuration(), {
    updateConfiguration: vi.fn(async () => {
      await pending;
      return { data: configuration({ year: 2025 }), etag: '"2"' };
    }),
  });
  await open(fake);
  await fireEvent.input(screen.getByLabelText("Year"), { target: { value: "2025" } });
  await save();
  expect(fake.updateConfiguration).toHaveBeenCalledOnce();

  const next = editPath(torrent(2).id);
  navigate(next);
  await waitFor(() => expect(fake.getConfiguration).toHaveBeenCalledTimes(2));
  const year = await screen.findByLabelText("Year");
  await fireEvent.input(year, { target: { value: "2026" } });
  finish();
  await pending;
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(location.path).toBe(next);
  expect(screen.getByLabelText("Year")).toHaveValue("2026");
});

it.each(["Categories", "Genres"])("protects focused, uncommitted %s text", async (label) => {
  await open(backend());
  const input = screen.getByLabelText("Add to " + label);
  input.focus();
  await fireEvent.input(input, { target: { value: "Mystery" } });
  expect(input).toHaveFocus();
  expect(hasUnsavedEdits()).toBe(true);
  await fireEvent.input(input, { target: { value: "" } });
  expect(hasUnsavedEdits()).toBe(false);
  await fireEvent.input(input, { target: { value: "Mystery" } });
  await fireEvent.click(screen.getByRole("link", { name: "Cancel" }));
  expect(await screen.findByRole("dialog", { name: en.common.leave })).toBeInTheDocument();
});

it("does not overwrite another client's description when retrying a poster", async () => {
  const savedData = configuration({ title: "New name" });
  const getConfiguration = vi
    .fn()
    .mockResolvedValueOnce({ data: configuration(), etag: '"1"' })
    .mockResolvedValue({ data: { ...savedData, description: "Elsewhere" }, etag: '"3"' });
  const updateConfiguration = vi.fn(async () => ({ data: savedData, etag: '"2"' }));
  const setPoster = vi
    .fn()
    .mockRejectedValueOnce(new ApiError(500, undefined))
    .mockResolvedValue(undefined);
  await open(backend(configuration(), { getConfiguration, updateConfiguration, setPoster }));
  await fireEvent.input(screen.getByLabelText(/^Title/), { target: { value: "New name" } });
  const image = new File(["x"], "poster.png", { type: "image/png" });
  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });
  await save();
  await screen.findByText(en.edit.savedExceptPoster);
  await save();
  await saved();
  expect(setPoster).toHaveBeenCalledTimes(2);
  expect(updateConfiguration).toHaveBeenCalledOnce();
});

it("conditions later metadata edits on the version saved before the poster failed", async () => {
  const updateConfiguration = vi
    .fn()
    .mockResolvedValueOnce({ data: configuration({ year: 2025 }), etag: '"saved"' })
    .mockRejectedValueOnce(new ApiError(412, undefined));
  const setPoster = vi.fn().mockRejectedValue(new ApiError(500, undefined));
  await open(backend(configuration(), { updateConfiguration, setPoster }));
  await fireEvent.input(screen.getByLabelText("Year"), { target: { value: "2025" } });
  const image = new File(["x"], "poster.png", { type: "image/png" });
  await fireEvent.change(screen.getByLabelText("Poster"), { target: { files: [image] } });
  await save();
  await screen.findByText(en.edit.savedExceptPoster);
  await fireEvent.input(screen.getByLabelText("Description"), {
    target: { value: "Another edit" },
  });
  await save();
  expect(await screen.findByText(en.edit.changedElsewhere)).toBeInTheDocument();
  expect(updateConfiguration).toHaveBeenLastCalledWith(
    shown.id,
    { description: "Another edit" },
    '"saved"',
  );
  expect(setPoster).toHaveBeenCalledOnce();
});
