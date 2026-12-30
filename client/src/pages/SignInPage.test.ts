// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { beforeEach, expect, it, vi } from "vitest";

import App from "../App.svelte";
import { ApiError } from "../lib/api/http";
import type { Backend, CreatedAccessToken } from "../lib/backend";
import { backendContext } from "../lib/context";
import { i18n } from "../lib/i18n/index.svelte";
import { location, navigate } from "../lib/navigation.svelte";
import { profiles } from "../lib/profile.svelte";
import { session, signOut } from "../lib/session.svelte";
import { fakeBackend } from "../testing";
import SignInPage from "./SignInPage.svelte";

const created: CreatedAccessToken = {
  id: "atk_new",
  name: "Web browser",
  scope: "api",
  created_at: "2026-10-24T12:00:00Z",
  expires_at: null,
  last_used_at: null,
  secret: "tpa_secret",
  links: { self: "/api/v1/access-tokens/atk_new" },
};

function backend(signIn: Backend["signIn"]): Backend {
  return fakeBackend({ signIn });
}

async function submit(password: string): Promise<void> {
  await fireEvent.input(screen.getByLabelText("Password"), { target: { value: password } });
  await fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
}

beforeEach(() => {
  signOut();
  navigate("/sign-in?next=%2Flibrary%3Fkind%3Dseries");
});

it("keeps the token and returns to the page that asked", async () => {
  const signIn = vi.fn(async () => created);
  render(SignInPage, { context: backendContext(backend(signIn)) });
  await submit("correct horse");
  await waitFor(() => expect(location.path).toBe("/library"));
  expect(location.search).toBe("?kind=series");
  expect(signIn).toHaveBeenCalledWith("correct horse", "Web browser");
  expect(session.token).toBe("tpa_secret");
  expect(session.tokenId).toBe("atk_new");
  expect(localStorage.getItem("torrplay.access-token")).toBe(
    JSON.stringify({ secret: "tpa_secret", id: "atk_new" }),
  );
});

it("leaves a trailing-slash sign-in page even when next points back to it", async () => {
  navigate("/sign-in/?next=%2Fsign-in%2F");
  render(SignInPage, { context: backendContext(backend(async () => created)) });
  await submit("correct horse");
  await waitFor(() => expect(location.path).toBe("/"));
  expect(session.tokenId).toBe("atk_new");
});

it("says when the password is wrong", async () => {
  const refused = new ApiError(403, {
    type: "tag:torrplay,2026:problem/invalid-credentials",
    title: "Invalid credentials",
    status: 403,
  });
  render(SignInPage, {
    context: backendContext(backend(vi.fn(async () => Promise.reject(refused)))),
  });
  await submit("wrong horse");
  expect(await screen.findByRole("alert")).toHaveTextContent("The password is not correct.");
  expect(session.token).toBeUndefined();
  expect(location.path).toBe("/sign-in");
});

it("reads the profiles again after signing in, past a read that was refused before", async () => {
  profiles.failed = true;
  render(SignInPage, {
    context: backendContext(fakeBackend({ signIn: vi.fn(async () => created) })),
  });

  await fireEvent.input(screen.getByLabelText("Password"), { target: { value: "secret" } });
  await fireEvent.click(screen.getByRole("button", { name: "Sign in" }));

  await waitFor(() => {
    expect(profiles.failed).toBe(false);
  });
});

it.each(["/sign-in/", "/sign-in?next=%2Fsettings"])(
  "abandons the previous sign-in when navigating from %s",
  async (from) => {
    const fetch = vi.fn(async () => new Response(null, { status: 204 }));
    vi.stubGlobal("fetch", fetch);
    try {
      let finish!: (token: CreatedAccessToken) => void;
      const slow = new Promise<CreatedAccessToken>((resolve) => {
        finish = resolve;
      });
      navigate(from);
      render(App, { backend: backend(async () => slow) });
      await submit("first");
      navigate("/sign-in?next=%2Flibrary");
      await waitFor(() => expect(screen.getByLabelText("Password")).toHaveValue(""));
      finish(created);
      await waitFor(() => expect(fetch).toHaveBeenCalledOnce());
      expect(session.token).toBeUndefined();
      expect(location.path).toBe("/sign-in");
    } finally {
      vi.unstubAllGlobals();
    }
  },
);

it.each([false, true])(
  "revokes an abandoned sign-in after leaving (later logout: %s)",
  async (laterLogout) => {
    const fetch = vi.fn<(request: Request) => Promise<Response>>(
      async () => new Response(null, { status: 204 }),
    );
    vi.stubGlobal("fetch", fetch);
    let finish!: (token: CreatedAccessToken) => void;
    const slow = new Promise<CreatedAccessToken>((resolve) => {
      finish = resolve;
    });
    const old = render(SignInPage, { context: backendContext(backend(async () => slow)) });
    await submit("first");
    old.unmount();
    if (laterLogout) {
      const next = render(SignInPage, {
        context: backendContext(backend(async () => ({ ...created, secret: "tpa_second" }))),
      });
      await submit("second");
      await waitFor(() => expect(session.token).toBe("tpa_second"));
      next.unmount();
      signOut();
    }
    finish(created);
    await waitFor(() => expect(fetch).toHaveBeenCalledOnce());
    const request = fetch.mock.calls[0]?.[0];
    expect(request?.method).toBe("DELETE");
    expect(request?.headers.get("Authorization")).toBe("Bearer tpa_secret");
    expect(request?.url).toContain("/access-tokens/atk_new");
    vi.unstubAllGlobals();
    expect(session.token).toBeUndefined();
  },
);

it("translates a visible too-many-access-tokens error when switching languages", async () => {
  const refused = new ApiError(409, {
    type: "tag:skunkie.github.io,2026:torrplay/problems/too-many-access-tokens",
    status: 409,
    title: "Refused",
    detail: "Server diagnostic.",
  });
  render(SignInPage, {
    context: backendContext(backend(vi.fn(async () => Promise.reject(refused)))),
  });
  await submit("password");
  expect(await screen.findByRole("alert")).toHaveTextContent("Server diagnostic.");
  try {
    i18n.locale = "ru";
    expect(
      await screen.findByText("Достигнут лимит токенов доступа. Сначала отзовите один из них."),
    ).toBeInTheDocument();
    expect(screen.queryByText("Server diagnostic.")).toBeNull();
  } finally {
    i18n.locale = "en-US";
  }
});
