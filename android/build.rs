// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rerun-if-changed=../client/dist");
        tauri_build::build();
    }
}
