// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! TorrPlay's desktop shell, in either edition. With the default `engine` feature it is
//! the application: the server in this process and a window on its loopback page. With
//! the `client` feature instead, it is the service edition's client: the same window on
//! the system service's page. What a browser does around a page, the window does here: saving downloads,
//! handing other addresses to the system, and taking torrent files and magnet URIs
//! from a drop, its command line, or the system.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(all(feature = "engine", feature = "client"))]
compile_error!(
    "build the application with the default `engine` feature, or the client with \
     `--no-default-features --features client`, not both"
);
#[cfg(all(
    feature = "macos-help",
    any(not(target_os = "macos"), feature = "engine", feature = "client")
))]
compile_error!("build macOS Help with --no-default-features --features macos-help on macOS");
#[cfg(not(any(feature = "engine", feature = "client", feature = "macos-help")))]
compile_error!(
    "build the application with the default `engine` feature, or the client with \
     `--no-default-features --features client`"
);
#[cfg(all(feature = "service-player", not(any(target_os = "linux", windows))))]
compile_error!("native playback in the service client requires Linux or Windows");

#[cfg(feature = "engine")]
mod application;
#[cfg(feature = "client")]
mod client;
#[cfg(any(feature = "engine", feature = "client"))]
mod client_language;
#[cfg(any(
    windows,
    all(target_os = "macos", any(feature = "engine", feature = "macos-help")),
    test
))]
mod help;
#[cfg(any(
    all(target_os = "macos", any(feature = "engine", feature = "macos-help")),
    all(any(target_os = "linux", target_os = "macos"), test)
))]
mod help_instance;
#[cfg(all(target_os = "linux", feature = "engine"))]
mod help_launch;
#[cfg(any(
    windows,
    target_os = "linux",
    all(target_os = "macos", any(feature = "engine", feature = "macos-help"))
))]
mod help_viewer;
#[cfg(target_os = "linux")]
mod linux_title_bar;
#[cfg(all(feature = "engine", target_os = "macos"))]
mod macos_installed_player;
// For its tests only: `build.rs` uses it.
#[cfg(test)]
mod merge_patch;
#[cfg(any(feature = "engine", feature = "client"))]
mod opening;
#[cfg(feature = "client")]
mod owner;
#[cfg(any(
    all(
        feature = "engine",
        any(target_os = "linux", target_os = "macos", windows)
    ),
    feature = "service-player"
))]
mod player_choice;
#[cfg(any(
    all(
        feature = "engine",
        any(target_os = "linux", target_os = "macos", windows)
    ),
    feature = "service-player"
))]
mod player_session;
#[cfg(any(
    all(
        feature = "engine",
        any(target_os = "linux", target_os = "macos", windows)
    ),
    all(feature = "client", any(target_os = "linux", windows))
))]
mod preferences;
#[cfg(any(
    all(
        feature = "engine",
        any(target_os = "linux", target_os = "macos", windows)
    ),
    feature = "service-player"
))]
mod progress_recovery;
#[cfg(any(
    all(feature = "client", any(target_os = "linux", windows)),
    all(feature = "engine", target_os = "macos")
))]
mod remote;
#[cfg(feature = "service-player")]
mod service_playback;
#[cfg(any(feature = "engine", feature = "client"))]
mod window;

use std::process::ExitCode;

fn context() -> tauri::Context<tauri::Wry> {
    tauri::generate_context!()
}

#[cfg(feature = "heap-profiling")]
#[global_allocator]
static ALLOCATOR: torrplay::ProfilingAllocator = torrplay::ProfilingAllocator;

#[cfg(feature = "macos-help")]
fn main() -> ExitCode {
    help_viewer::main()
}

#[cfg(not(feature = "macos-help"))]
fn main() -> ExitCode {
    #[cfg(any(
        windows,
        target_os = "linux",
        all(target_os = "macos", feature = "engine")
    ))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--offline-help")) {
        return help_viewer::main();
    }
    #[cfg(all(target_os = "linux", feature = "engine"))]
    help_launch::capture_appimage();
    #[cfg(feature = "engine")]
    return application::main();
    #[cfg(all(feature = "client", not(feature = "engine")))]
    return client::main();
    // Only so that the compile error above stands alone.
    #[cfg(not(any(feature = "engine", feature = "client")))]
    ExitCode::FAILURE
}
