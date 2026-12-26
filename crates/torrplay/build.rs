// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Stops a release or Android build that would embed a web client that was never
//! built, with what to do, instead of rust-embed's error about a folder.

use std::path::Path;

const BUNDLE: &str = "../../client/dist";

fn main() {
    if let (true, Ok(target)) = (
        std::env::var_os("CARGO_FEATURE_HEAP_PROFILING").is_some(),
        std::env::var("TARGET"),
    ) {
        println!("cargo::rustc-env=TORRPLAY_PROFILER_TARGET={target}");
    }
    println!("cargo::rerun-if-changed={BUNDLE}");
    // Host checks with all features can run before the web client is built.
    let embeds = std::env::var_os("CARGO_FEATURE_CLIENT").is_some()
        && (std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_none()
            || std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android"));
    if embeds && !Path::new(BUNDLE).join("index.html").exists() {
        println!(
            "cargo::error=the web client is not built: run `pnpm install && pnpm build` \
             in client/, or build with --no-default-features to leave it out"
        );
    }
}
