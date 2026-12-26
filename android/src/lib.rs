// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Android owns the lifetime of the embedded server, independently of its WebView.
#[cfg(any(test, target_os = "android"))]
mod backend;
#[cfg(any(test, target_os = "android"))]
#[cfg_attr(test, allow(dead_code))]
mod dns;
#[cfg(any(test, target_os = "android"))]
mod gate;
#[cfg(any(test, target_os = "android"))]
mod grant_deadline;
#[cfg(any(test, target_os = "android"))]
mod lan;

#[cfg(target_os = "android")]
mod shell;

#[cfg(target_os = "android")]
#[tauri::mobile_entry_point]
pub fn run() {
    shell::run();
}
