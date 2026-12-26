// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

// Credential writes can hold the playback identity queue ahead of menu sign-out.
export const CREDENTIAL_WRITE_TIMEOUT_MS = 12_000;

// Bound recovery before opening another watch of the same file.
export const CHECKPOINT_TIMEOUT_MS = 10_000;
