// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use gpui::{ClickEvent, Context, Pixels, ScrollHandle, Window, div, prelude::*, px, rgb};
use serde_json::{Value, json};

use crate::playback_state::{Track, TrackKind};
use crate::{CONTROLS_HEIGHT, ControlIcon, ControlTooltip, Player, control_icon};

pub const MENU_WIDTH: f32 = 320.0;
pub const MENU_RIGHT: f32 = 16.0;
pub const MENU_GAP: f32 = 8.0;

const MENU_HEADER: f32 = 36.0;
const MENU_ROW: f32 = 34.0;
const MENU_VISIBLE_ROWS: usize = 6;

#[derive(Clone, Copy)]
pub struct TrackMenu {
    pub kind: TrackKind,
    cursor: Option<usize>,
}

impl TrackKind {
    fn index(self) -> usize {
        match self {
            Self::Audio => 0,
            Self::Subtitle => 1,
        }
    }
}

impl Player {
    fn tracks_of(&self, kind: TrackKind) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(move |track| track.kind == kind)
    }

    pub(crate) fn track_count(&self, kind: TrackKind) -> usize {
        self.tracks_of(kind).count()
    }

    fn menu_height(&self, menu: TrackMenu, window: &Window) -> Pixels {
        let rows = self.track_count(menu.kind) + usize::from(menu.kind == TrackKind::Subtitle);
        let available = window.viewport_size().height - px(CONTROLS_HEIGHT + MENU_GAP);
        px(MENU_HEADER + MENU_ROW * rows.min(MENU_VISIBLE_ROWS) as f32).min(available.max(px(0.0)))
    }

    pub(crate) fn layout_video(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(playback) = &self.playback
            && let Err(error) = playback.target.layout(window, self.track_menu.is_some())
        {
            eprintln!("could not lay out the video: {error:#}");
            self.finish(false, cx);
        }
    }

    fn toggle_track_menu(&mut self, kind: TrackKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.track_menu.is_some_and(|menu| menu.kind == kind) {
            self.close_track_menu(window, cx);
        } else {
            self.track_buttons[kind.index()].focus(window);
            self.track_scroll = ScrollHandle::new();
            self.track_menu = Some(TrackMenu { kind, cursor: None });
            self.layout_video(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn close_track_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.track_menu.take() {
            self.show_overlay_controls(cx);
            if self.track_count(menu.kind) == 0 {
                self.focus.focus(window);
            } else {
                self.track_buttons[menu.kind.index()].focus(window);
            }
            self.layout_video(window, cx);
            cx.notify();
        }
    }

    fn select_track(
        &mut self,
        kind: TrackKind,
        id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send(
            json!([
                "set_property",
                kind.property(),
                id.map_or(json!("no"), Value::from)
            ]),
            cx,
        );
        self.close_track_menu(window, cx);
    }

    pub(crate) fn handle_track_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(menu) = self.track_menu {
            let has_off = menu.kind == TrackKind::Subtitle;
            let end = self.track_count(menu.kind) + usize::from(has_off) - 1;
            match key {
                "escape" => self.close_track_menu(window, cx),
                "up" | "down" => {
                    let index = if key == "up" {
                        menu.cursor.map_or(end, |index| index.saturating_sub(1))
                    } else {
                        menu.cursor
                            .map_or(0, |index| index.saturating_add(1).min(end))
                    };
                    self.track_menu = Some(TrackMenu {
                        cursor: Some(index),
                        ..menu
                    });
                    self.track_scroll.scroll_to_item(index);
                    cx.notify();
                }
                "enter" | "space" => {
                    if let Some(index) = menu.cursor {
                        if has_off && index == 0 {
                            self.select_track(menu.kind, None, window, cx);
                        } else {
                            let id = self
                                .tracks_of(menu.kind)
                                .nth(index - usize::from(has_off))
                                .map(|track| track.id);
                            if let Some(id) = id {
                                self.select_track(menu.kind, Some(id), window, cx);
                            }
                        }
                    } else {
                        self.track_menu = Some(TrackMenu {
                            cursor: Some(0),
                            ..menu
                        });
                        cx.notify();
                    }
                }
                _ => return false,
            }
            return true;
        }
        if matches!(key, "enter" | "space")
            && let Some(kind) = [TrackKind::Audio, TrackKind::Subtitle]
                .into_iter()
                .find(|kind| self.track_buttons[kind.index()].is_focused(window))
        {
            self.toggle_track_menu(kind, window, cx);
            return true;
        }
        false
    }

    fn track_title(&self, kind: TrackKind) -> &'static str {
        match kind {
            TrackKind::Audio => self.text("Audio", "Звук"),
            TrackKind::Subtitle => self.text("Subtitles", "Субтитры"),
        }
    }

    pub(crate) fn track_button(&self, kind: TrackKind, cx: &Context<Self>) -> impl IntoElement {
        let label = self.track_title(kind);
        let open = self.track_menu.is_some_and(|menu| menu.kind == kind);
        let icon = match kind {
            TrackKind::Audio => ControlIcon::Audio,
            TrackKind::Subtitle => ControlIcon::Subtitles,
        };
        div()
            .id(label)
            .track_focus(&self.track_buttons[kind.index()])
            .flex()
            .items_center()
            .justify_center()
            .size(px(32.0))
            .flex_shrink_0()
            .rounded_md()
            .cursor_pointer()
            .when(open, |button| button.bg(rgb(0x344153)))
            .hover(|style| style.bg(rgb(0x344153)))
            .focus(|style| style.border_1().border_color(rgb(0x58bff7)))
            .tooltip(move |_, cx| cx.new(|_| ControlTooltip(label)).into())
            .child(control_icon(icon, true))
            .on_click(cx.listener(move |player, event: &ClickEvent, window, cx| {
                // Keyboard activation is handled on key-down, since Enter can
                // close the menu and restore the trigger's focus before key-up.
                if matches!(event, ClickEvent::Mouse(_)) {
                    player.toggle_track_menu(kind, window, cx);
                }
            }))
    }

    pub(crate) fn track_panel(
        &self,
        menu: TrackMenu,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let has_off = menu.kind == TrackKind::Subtitle;
        let mut rows = div()
            .id("track-choices")
            .track_scroll(&self.track_scroll)
            .overflow_y_scroll()
            .min_h_0();
        if has_off {
            rows = rows.child(track_row(
                menu,
                0,
                None,
                self.text("Off", "Выкл.").to_owned(),
                !self.tracks_of(menu.kind).any(|track| track.selected),
                cx,
            ));
        }
        for (index, track) in self.tracks_of(menu.kind).enumerate() {
            let language = track.language.as_deref().map(|language| match language {
                "en" | "eng" => self.text("English", "Английский"),
                "ru" | "rus" => self.text("Russian", "Русский"),
                _ => language,
            });
            let label = match (&track.title, language) {
                (Some(title), Some(language)) => format!("{title} · {language}"),
                (Some(title), None) => title.clone(),
                (None, language) => {
                    let fallback = match menu.kind {
                        TrackKind::Audio => self.text("Audio track", "Звуковая дорожка"),
                        TrackKind::Subtitle => self.text("Subtitle track", "Дорожка субтитров"),
                    };
                    format!("{} {}", language.unwrap_or(fallback), index + 1)
                }
            };
            rows = rows.child(track_row(
                menu,
                index + usize::from(has_off),
                Some(track.id),
                label,
                track.selected,
                cx,
            ));
        }
        div()
            .absolute()
            .bottom(px(CONTROLS_HEIGHT + MENU_GAP))
            .right(px(MENU_RIGHT))
            .w(px(MENU_WIDTH))
            .h(self.menu_height(menu, window))
            .flex()
            .flex_col()
            .overflow_hidden()
            .occlude()
            .bg(rgb(0x222a36))
            .text_color(rgb(0xf3f4f6))
            .text_sm()
            .child(
                div()
                    .h(px(MENU_HEADER))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .px_3()
                    .border_b_1()
                    .border_color(rgb(0x48505e))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.track_title(menu.kind)),
            )
            .child(rows)
    }
}

fn track_row(
    menu: TrackMenu,
    index: usize,
    id: Option<u64>,
    label: String,
    selected: bool,
    cx: &Context<Player>,
) -> impl IntoElement {
    div()
        .id(index)
        .flex()
        .items_center()
        .gap_2()
        .h(px(MENU_ROW))
        .px_3()
        .cursor_pointer()
        .when(menu.cursor == Some(index), |row| row.bg(rgb(0x344153)))
        .hover(|style| style.bg(rgb(0x344153)))
        .child(div().min_w_0().flex_1().truncate().child(label))
        .when(selected, |row| {
            row.child(div().flex_shrink_0().text_color(rgb(0x58bff7)).child("✓"))
        })
        .on_click(
            cx.listener(move |player, _, window, cx| {
                player.select_track(menu.kind, id, window, cx)
            }),
        )
}
