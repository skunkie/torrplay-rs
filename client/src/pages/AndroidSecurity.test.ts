// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, expect, it, vi } from "vitest";

import type * as Android from "../lib/android";
import { canRecoverPassword } from "../lib/android";
import type { Backend } from "../lib/backend";
import { backendContext } from "../lib/context";
import { en } from "../lib/i18n/en";
import { signOut } from "../lib/session.svelte";
import { fakeBackend } from "../testing";
import SecurityPage from "./SecurityPage.svelte";
import SignInPage from "./SignInPage.svelte";

vi.hoisted(() => vi.resetModules());
vi.mock("../lib/android", async (original) => ({
  ...(await original<typeof Android>()),
  android: true,
  canRecoverPassword: vi.fn(async () => true),
  endAndroidSession: vi.fn(),
}));

afterEach(() => {
  cleanup();
  signOut();
});

const password = "harbor lights";
const signIn = () =>
  vi.fn<Backend["signIn"]>().mockResolvedValue({
    id: "atk_new",
    name: "TorrPlay for Android",
    secret: "tpa_new",
    scope: "api",
    created_at: "2026-10-24T12:00:00Z",
    expires_at: null,
    last_used_at: null,
    links: { self: "/api/v1/access-tokens/atk_new" },
  });

it("labels an Android sign-in", async () => {
  const backend = fakeBackend({ signIn: signIn() });
  render(SignInPage, { context: backendContext(backend) });
  await fireEvent.input(screen.getByLabelText("Password"), { target: { value: password } });
  await fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
  expect(backend.signIn).toHaveBeenCalledWith(password, "TorrPlay for Android");
});

it("explains local access and labels the automatic sign-in after setting a password", async () => {
  const backend = fakeBackend({
    getPassword: vi
      .fn<Backend["getPassword"]>()
      .mockResolvedValueOnce(undefined)
      .mockResolvedValue({
        updated_at: "2026-10-24T12:00:00Z",
        links: { self: "/api/v1/password" },
      }),
    setPassword: async () => {},
    signIn: signIn(),
    listAccessTokens: async () => [],
  });
  render(SecurityPage, { context: backendContext(backend) });
  expect(await screen.findByText(en.security.localPasswordNone)).toBeVisible();
  for (const label of ["New password", "Repeat the new password"])
    await fireEvent.input(screen.getByLabelText(label), { target: { value: password } });
  await fireEvent.click(screen.getByRole("button", { name: "Set password" }));
  await waitFor(() =>
    expect(backend.signIn).toHaveBeenCalledWith(password, "TorrPlay for Android"),
  );
  expect(await screen.findByText(en.security.localPasswordSet)).toBeVisible();
  expect(screen.queryByText(en.security.tokensIntro)).toBeNull();
  expect(screen.queryByRole("button", { name: "New token" })).toBeNull();
  await fireEvent.click(screen.getByRole("button", { name: "Remove password" }));
  expect(await screen.findByText(en.security.localRemoveBody)).toHaveTextContent("restore backups");
  expect(en.security.localRemoveBody).toContain("other devices");
  expect(en.security.localPasswordNone).toContain("other devices");
  expect(en.security.localPasswordSet).toContain("other devices");
  expect(await screen.findByText(en.security.localTokens)).toHaveTextContent("other devices");
});

it("waits for a secure screen lock before accepting a new password", async () => {
  vi.mocked(canRecoverPassword).mockResolvedValueOnce(false);
  render(SecurityPage, {
    context: backendContext(fakeBackend({ getPassword: async () => undefined })),
  });
  expect(await screen.findByText(en.security.screenLock)).toBeVisible();
  expect(screen.queryByLabelText("New password")).toBeNull();
  expect(screen.getByRole("button", { name: "Set password" })).toBeDisabled();
  await fireEvent(document, new Event("torrplay-android-ready"));
  expect(await screen.findByLabelText("New password")).toBeEnabled();
});
