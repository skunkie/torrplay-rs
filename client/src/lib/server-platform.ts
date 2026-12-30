// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

// Only the Android LAN listener marks its public HTML shell.
export const androidServer =
  typeof document !== "undefined" &&
  document.querySelector('meta[name="torrplay-server"]')?.getAttribute("content") === "android";
