// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, test } from "@playwright/test";

test("the embedded client signs in after setting the first password", async ({ page }) => {
  const password = process.env.TORRPLAY_DOCKER_PASSWORD;
  if (!password) throw new Error("the Docker smoke test supplies a test password");

  await page.goto("/settings/security");
  await page.getByLabel("New password", { exact: true }).fill(password);
  await page.getByLabel("Repeat the new password", { exact: true }).fill(password);
  await page.getByRole("button", { name: "Set password", exact: true }).click();
  await expect(page.getByText("This device", { exact: true })).toBeVisible();
  await page.reload();
  await expect(page.getByText("This device", { exact: true })).toBeVisible();
});
