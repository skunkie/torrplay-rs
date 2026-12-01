// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use gpui::{
    App, CursorStyle, Decorations, Div, FontWeight, MouseButton, PathBuilder, ResizeEdge, Window,
    canvas, div, point, prelude::*, px, rgb,
};

pub(crate) const TITLE: &str = "TorrPlayer";
pub(crate) const HEIGHT: f32 = 32.0;

pub(crate) fn visible(window: &Window) -> bool {
    cfg!(target_os = "linux")
        && !window.is_fullscreen()
        && matches!(window.window_decorations(), Decorations::Client { .. })
}

pub(crate) fn render(window: &Window, light: bool) -> Div {
    // Keep the metrics and colors in sync with desktop/src/linux-title-bar.css.
    let (background, foreground, border, hover) = if light {
        (0xeef2f7, 0x0f172a, 0xcbd5e1, 0xffffff)
    } else {
        (0x1e293b, 0xf1f5f9, 0x334155, 0x334155)
    };
    let controls = window.window_controls();
    let maximized = window.is_maximized();
    let maximize = if maximized { restore } else { maximize_icon };
    div()
        .relative()
        .w_full()
        .h(px(HEIGHT))
        .flex_shrink_0()
        .border_b_1()
        .border_color(rgb(border))
        .bg(rgb(background))
        .text_color(rgb(foreground))
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(TITLE)
                .on_mouse_down(MouseButton::Left, move |event, window, _| {
                    if event.click_count == 2 && controls.maximize {
                        window.zoom_window();
                    } else {
                        window.start_window_move();
                    }
                })
                .when(controls.window_menu, |bar| {
                    bar.on_mouse_down(MouseButton::Right, |event, window, _| {
                        window.show_window_menu(event.position);
                    })
                }),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right(px(8.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .when(controls.minimize, |row| {
                    row.child(button(
                        "minimize",
                        &[&[(2., 7.), (8., 7.)]],
                        foreground,
                        hover,
                        |window| window.minimize_window(),
                    ))
                })
                .when(controls.maximize, |row| {
                    row.child(button(
                        "maximize",
                        maximize(),
                        foreground,
                        hover,
                        |window| window.zoom_window(),
                    ))
                })
                .child(button(
                    "close",
                    &[&[(2., 2.), (8., 8.)], &[(8., 2.), (2., 8.)]],
                    foreground,
                    0xb91c1c,
                    Window::remove_window,
                )),
        )
}

type IconPath = &'static [&'static [(f32, f32)]];

fn maximize_icon() -> IconPath {
    &[&[(2., 2.), (8., 2.), (8., 8.), (2., 8.), (2., 2.)]]
}

fn restore() -> IconPath {
    &[
        &[(4., 3.), (4., 1.), (9., 1.), (9., 6.), (7., 6.)],
        &[(1., 3.), (7., 3.), (7., 9.), (1., 9.), (1., 3.)],
    ]
}

fn button(
    id: &'static str,
    paths: IconPath,
    foreground: u32,
    hover: u32,
    action: impl Fn(&mut Window) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .occlude()
        .w(px(32.0))
        .h(px(28.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .text_color(rgb(foreground))
        .hover(move |style| {
            let style = style.bg(rgb(hover));
            if id == "close" {
                style.text_color(rgb(0xffffff))
            } else {
                style
            }
        })
        .on_click(move |_, window, _: &mut App| action(window))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let mut icon = PathBuilder::stroke(px(1.5));
                    for path in paths {
                        if let Some((&(x, y), rest)) = path.split_first() {
                            icon.move_to(bounds.origin + point(px(x), px(y)));
                            for &(x, y) in rest {
                                icon.line_to(bounds.origin + point(px(x), px(y)));
                            }
                        }
                    }
                    if let Ok(icon) = icon.build() {
                        window.paint_path(icon, window.text_style().color);
                    }
                },
            )
            .size(px(10.0)),
        )
}

pub(crate) fn resize_handles() -> impl IntoIterator<Item = Div> {
    use CursorStyle::{
        ResizeLeftRight, ResizeUpDown, ResizeUpLeftDownRight, ResizeUpRightDownLeft,
    };
    use ResizeEdge::*;

    let edge_size = px(5.0);
    [
        (
            Top,
            ResizeUpDown,
            div().top_0().left(edge_size).right(edge_size).h(edge_size),
        ),
        (
            Bottom,
            ResizeUpDown,
            div()
                .bottom_0()
                .left(edge_size)
                .right(edge_size)
                .h(edge_size),
        ),
        (
            Left,
            ResizeLeftRight,
            div().left_0().top(edge_size).bottom(edge_size).w(edge_size),
        ),
        (
            Right,
            ResizeLeftRight,
            div()
                .right_0()
                .top(edge_size)
                .bottom(edge_size)
                .w(edge_size),
        ),
        (
            TopLeft,
            ResizeUpLeftDownRight,
            div().top_0().left_0().size(edge_size),
        ),
        (
            TopRight,
            ResizeUpRightDownLeft,
            div().top_0().right_0().size(edge_size),
        ),
        (
            BottomLeft,
            ResizeUpRightDownLeft,
            div().bottom_0().left_0().size(edge_size),
        ),
        (
            BottomRight,
            ResizeUpLeftDownRight,
            div().bottom_0().right_0().size(edge_size),
        ),
    ]
    .map(|(edge, cursor, handle)| {
        handle.absolute().occlude().cursor(cursor).on_mouse_down(
            MouseButton::Left,
            move |_, window, _| {
                window.start_window_resize(edge);
            },
        )
    })
}
