// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

#[allow(unsafe_code)]
mod collector;
#[cfg(feature = "listener")]
mod listener;
#[allow(unsafe_code)]
mod platform;
mod profile;
#[cfg(feature = "listener")]
mod report;

pub const SAMPLE_BYTES: usize = 64 * 1024;

#[cfg(all(feature = "probe", any(target_os = "linux", target_os = "android")))]
pub use collector::save_modules;
#[cfg(feature = "probe")]
pub use collector::save_text;
pub use collector::{Allocator, enable, enabled};
#[cfg(feature = "listener")]
pub use listener::{ApplicationSnapshot, Listener, Settings, SnapshotProvider};
pub use profile::capture_pprof;
