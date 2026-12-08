// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { defineConfig } from "@playwright/test";

import { APPLICATION_URL } from "./e2e/constants";

const dockerURL = process.env.TORRPLAY_DOCKER_URL;
const dockerTest = "**/docker-password.spec.ts";

export default defineConfig({
  testDir: "e2e",
  ...(dockerURL
    ? { testMatch: dockerTest }
    : { globalSetup: "./e2e/rig.ts", testIgnore: dockerTest }),
  // The tests share one application and its library.
  workers: 1,
  forbidOnly: true,
  reporter: "list",
  timeout: 60_000,
  use: {
    baseURL: dockerURL ?? APPLICATION_URL,
    // Keep using the runner's Chrome for media tests. The Docker test only
    // needs the Playwright Chromium headless shell on either architecture.
    ...(dockerURL
      ? {}
      : {
          channel: "chrome",
          launchOptions: { args: ["--autoplay-policy=no-user-gesture-required"] },
        }),
    trace: "retain-on-failure",
  },
});
