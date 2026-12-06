// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=torrplayer-windows.rc");
        println!("cargo:rerun-if-changed=../desktop/icons/torrplayer.ico");
        embed_resource::compile_for(
            "torrplayer-windows.rc",
            ["torrplayer"],
            embed_resource::NONE,
        )
        .manifest_required()
        .expect("embed the TorrPlayer Windows icon");
    }
}
