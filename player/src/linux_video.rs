// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use anyhow::{Context as _, Result, bail};
use gpui::{Window, px};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::FALLBACK_CONTROLS_HEIGHT;
use crate::title_bar;
use crate::track_menu::{MENU_RIGHT, MENU_WIDTH};

// Window managers without desktop-file matching read ARGB pixels directly.
pub(crate) fn install_icon() -> Result<()> {
    let (connection, screen) = x11rb::connect(None)?;
    let window = gpui_window(&connection, connection.setup().roots[screen].root)?;
    let icon = image::load_from_memory_with_format(
        include_bytes!("../../desktop/icons/torrplayer.png"),
        image::ImageFormat::Png,
    )?
    .into_rgba8();
    let mut data = vec![icon.width(), icon.height()];
    data.extend(icon.pixels().map(|pixel| {
        let [r, g, b, a] = pixel.0;
        u32::from_be_bytes([a, r, g, b])
    }));
    let atom = connection
        .intern_atom(false, b"_NET_WM_ICON")?
        .reply()?
        .atom;
    connection
        .change_property32(
            x11rb::protocol::xproto::PropMode::REPLACE,
            window,
            atom,
            AtomEnum::CARDINAL,
            &data,
        )?
        .check()?;
    Ok(())
}

pub(crate) struct VideoSurface {
    connection: RustConnection,
    pub(crate) window: u32,
}

impl VideoSurface {
    pub(crate) fn attach(window: &Window) -> Result<Self> {
        let (connection, screen) = x11rb::connect(None).context("connect to the X11 display")?;
        Self::new(connection, screen, window)
    }

    fn new(connection: RustConnection, screen: usize, window: &Window) -> Result<Self> {
        let screen = &connection.setup().roots[screen];
        let parent = gpui_window(&connection, screen.root)?;
        let id = connection.generate_id()?;
        let (top, width, height) = video_geometry(window);
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                parent,
                0,
                top,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(screen.black_pixel),
            )?
            .check()?;
        connection.map_window(id)?.check()?;
        Ok(Self {
            connection,
            window: id,
        })
    }

    pub(crate) fn layout(&self, window: &Window, menu_open: bool) -> Result<()> {
        let (top, width, height) = video_geometry(window);
        // A separate native child window draws above GPUI. Leave a strip
        // beside the video while the track menu is visible.
        let width = if menu_open {
            let reserved = ((MENU_WIDTH + MENU_RIGHT * 2.0) * window.scale_factor()).round() as u16;
            width.saturating_sub(reserved).max(1)
        } else {
            width
        };
        self.connection.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .y(i32::from(top))
                .width(u32::from(width))
                .height(u32::from(height)),
        )?;
        self.connection.flush()?;
        Ok(())
    }
}

fn gpui_window(connection: &RustConnection, root: u32) -> Result<u32> {
    // GPUI 0.2.2's X11 HasWindowHandle implementation panics. This process
    // opens one GPUI window, which GPUI tags with its PID before mapping it.
    let pid_atom = connection.intern_atom(true, b"_NET_WM_PID")?.reply()?.atom;
    let top_level = connection.query_tree(root)?.reply()?.children;
    for &id in top_level.iter().rev() {
        let pid = connection.get_property(false, id, pid_atom, AtomEnum::CARDINAL, 0, 1)?;
        if pid
            .reply()
            .ok()
            .and_then(|property| property.value32()?.next())
            == Some(std::process::id())
        {
            return Ok(id);
        }
    }
    // A reparenting window manager may already have put it inside a frame.
    for id in top_level.into_iter().rev() {
        if let Ok(frame) = connection.query_tree(id)?.reply() {
            for child in frame.children {
                let pid =
                    connection.get_property(false, child, pid_atom, AtomEnum::CARDINAL, 0, 1)?;
                if pid
                    .reply()
                    .ok()
                    .and_then(|property| property.value32()?.next())
                    == Some(std::process::id())
                {
                    return Ok(child);
                }
            }
        }
    }
    bail!("could not find the GPUI window on X11");
}

fn video_geometry(window: &Window) -> (i16, u16, u16) {
    let viewport = window.viewport_size();
    let scale = window.scale_factor();
    let header = if title_bar::visible(window) {
        title_bar::HEIGHT
    } else {
        0.0
    };
    let width = f32::from(viewport.width) * scale;
    let height = f32::from(viewport.height - px(FALLBACK_CONTROLS_HEIGHT + header)) * scale;
    (
        (header * scale).round() as i16,
        width.round().max(1.0) as u16,
        height.round().max(1.0) as u16,
    )
}
