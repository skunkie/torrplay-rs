// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The native connection dialog and controls for editing saved servers.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;
use tauri::{AppHandle, Manager};

use super::{
    Failure, LABEL, Preferences, SavedServer, Target, address, button, connect, connect_label,
    language, origin, settings_path,
};

struct ConnectForm {
    dialog: gtk::glib::WeakRef<gtk::Dialog>,
    refresh: Box<dyn Fn(&Preferences)>,
}

thread_local! {
    static CONNECT_FORM: RefCell<Option<ConnectForm>> = const { RefCell::new(None) };
}

pub(super) fn refresh_preferences(preferences: &Preferences) {
    CONNECT_FORM.with_borrow(|form| {
        if let Some(form) = form {
            (form.refresh)(preferences);
        }
    });
}

pub fn add_connection_menu(
    app: &AppHandle,
    window: &gtk::ApplicationWindow,
    header: &gtk::HeaderBar,
) -> anyhow::Result<()> {
    let handle = app.clone();
    let parent = window.downgrade();
    add_menu(window, header, connect_label, move || {
        if let Some(parent) = parent.upgrade()
            && let Err(error) = show_dialog(&handle, Some(parent.upcast_ref()), None)
        {
            super::failure_dialog(&handle, error);
        }
    })
}

pub(super) fn add_menu(
    window: &gtk::ApplicationWindow,
    header: &gtk::HeaderBar,
    label: fn() -> &'static str,
    activate: impl Fn() + 'static,
) -> anyhow::Result<()> {
    let menu = gtk::MenuButton::new();
    crate::linux_title_bar::localize(&menu, |menu| menu.set_label(language("Menu", "Меню")));
    menu.style_context().add_class("action");
    menu.set_always_show_image(true);
    menu.set_image(Some(&gtk::Image::from_icon_name(
        Some("pan-down-symbolic"),
        gtk::IconSize::Menu,
    )));
    menu.set_image_position(gtk::PositionType::Right);
    let popover = gtk::Popover::new(Some(&menu));
    crate::linux_title_bar::style_widget(
        window.upcast_ref(),
        popover.upcast_ref(),
        "torrplay-connection-menu",
    )?;
    popover.set_position(gtk::PositionType::Bottom);
    let item = gtk::Button::new();
    crate::linux_title_bar::localize(&item, move |item| item.set_label(label()));
    popover.add(&item);
    item.show();
    menu.set_popover(Some(&popover));

    let popover = popover.downgrade();
    item.connect_clicked(move |_| {
        if let Some(popover) = popover.upgrade() {
            popover.popdown();
        }
        activate();
    });
    header.pack_start(&menu);
    Ok(())
}

pub(crate) fn picker_open() -> bool {
    CONNECT_FORM.with_borrow(|form| {
        form.as_ref()
            .and_then(|form| form.dialog.upgrade())
            .is_some()
    })
}

pub(super) fn connect_dialog(app: &AppHandle, failed: Option<&str>) -> Result<(), Failure> {
    if failed.is_some() {
        return show_dialog(app, None, failed);
    }
    let remote = app.get_window(LABEL);
    let parent = remote
        .as_ref()
        .filter(|window| window.is_focused().unwrap_or(false))
        .cloned()
        .or_else(|| app.get_window(crate::window::MAIN_WINDOW))
        .or(remote);
    let parent = parent.as_ref().and_then(|window| window.gtk_window().ok());
    show_dialog(app, parent.as_ref().map(|window| window.upcast_ref()), None)
}

fn show_dialog(
    app: &AppHandle,
    parent: Option<&gtk::Window>,
    failed: Option<&str>,
) -> Result<(), Failure> {
    if let Some(dialog) = CONNECT_FORM.with_borrow(|form| form.as_ref()?.dialog.upgrade()) {
        dialog.present();
        return Ok(());
    }
    let path = settings_path(app).map_err(Failure::settings)?;
    let preferences = Rc::new(RefCell::new(
        Preferences::load(&path).map_err(Failure::settings)?,
    ));
    let dialog = gtk::Dialog::builder()
        .title(connect_label())
        .modal(true)
        .default_width(520)
        .build();
    dialog.set_transient_for(parent);
    crate::linux_title_bar::style_connection_dialog(&dialog, connect_label())
        .map_err(|_| Failure::Dialog)?;
    dialog.add_button(language("Cancel", "Отмена"), gtk::ResponseType::Cancel);
    let connect_button = dialog.add_button(
        language("Connect", "Подключиться"),
        gtk::ResponseType::Accept,
    );
    connect_button.style_context().add_class("suggested-action");
    dialog.set_default_response(gtk::ResponseType::Accept);

    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_border_width(16);
    let saved = gtk::ComboBoxText::new();
    let input = gtk::Entry::builder()
        .placeholder_text("https://torrplay.example")
        .build();
    input.set_activates_default(true);
    let name = gtk::Entry::builder().max_length(128).build();
    name.set_activates_default(true);
    let approval = gtk::CheckButton::with_label(language(
        "Allow unencrypted connection",
        "Разрешить соединение без шифрования",
    ));
    let forget = button("Forget HTTP approval", "Отозвать разрешение на HTTP");
    forget.set_halign(gtk::Align::Start);
    let new = button("New server", "Новый сервер");
    let save = button("Save server", "Сохранить сервер");
    let remove = button("Remove saved server", "Удалить сохранённый сервер");
    remove.set_sensitive(false);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    controls.pack_start(&new, false, false, 0);
    controls.pack_start(&save, false, false, 0);
    controls.pack_start(&remove, false, false, 0);
    let message = gtk::Label::new(None);
    message.set_line_wrap(true);
    message.set_xalign(0.0);
    let failure = Rc::new(Cell::new(None));
    let current_failure = Rc::clone(&failure);
    let status = message.clone();
    let show_failure = move |error: Option<Failure>| {
        current_failure.set(error);
        status.set_text(error.map_or("", Failure::message));
    };
    let playback = gtk::Label::new(Some(super::playback_disclosure()));
    playback.set_line_wrap(true);
    playback.set_xalign(0.0);
    let separator = gtk::Separator::new(gtk::Orientation::Horizontal);
    let approved_status = gtk::Label::new(Some(super::approval_status()));
    approved_status.set_xalign(0.0);
    approved_status.set_line_wrap(true);
    approved_status.style_context().add_class("approval-status");
    let http_hint = gtk::Label::new(None);
    http_hint.set_line_wrap(true);
    http_hint.set_xalign(0.0);
    for (label, entry) in [
        (
            language("Saved servers", "Сохранённые серверы"),
            saved.clone().upcast::<gtk::Widget>(),
        ),
        (
            language("Server address", "Адрес сервера"),
            input.clone().upcast::<gtk::Widget>(),
        ),
        (
            language(
                "Display name (optional)",
                "Отображаемое имя (необязательно)",
            ),
            name.clone().upcast::<gtk::Widget>(),
        ),
    ] {
        let label = gtk::Label::new(Some(label));
        label.set_xalign(0.0);
        label.set_mnemonic_widget(Some(&entry));
        content.pack_start(&label, false, false, 0);
        content.pack_start(&entry, false, false, 0);
    }
    content.pack_start(&controls, false, false, 0);
    content.pack_start(&playback, false, false, 0);
    content.pack_start(&separator, false, false, 0);
    content.pack_start(&approval, false, false, 0);
    content.pack_start(&approved_status, false, false, 0);
    content.pack_start(&http_hint, false, false, 0);
    content.pack_start(&forget, false, false, 0);
    content.pack_start(&message, false, false, 0);

    fn fill_saved(list: &gtk::ComboBoxText, preferences: &Preferences) {
        list.remove_all();
        for (origin, label) in preferences.server_choices() {
            list.append(Some(origin), &label);
        }
    }
    fill_saved(&saved, &preferences.borrow());
    let selected_input = input.clone();
    let selected_name = name.clone();
    let servers = Rc::clone(&preferences);
    let remove_saved = remove.clone();
    let refreshing = Rc::new(Cell::new(false));
    let updating = refreshing.clone();
    saved.connect_changed(move |saved| {
        if updating.get() {
            return;
        }
        let id = saved.active_id();
        let prefs = servers.borrow();
        let server = id.as_deref().and_then(|id| prefs.saved_server(id));
        remove_saved.set_sensitive(server.is_some());
        if let Some(id) = id {
            selected_name.set_text(server.map_or("", |server| &server.name));
            selected_input.set_text(&id);
        }
    });
    let choices = saved.downgrade();
    let remove_button = remove.downgrade();
    let current = preferences.clone();
    let draft = input.downgrade();
    let active = approval.clone();
    let revoke = forget.downgrade();
    let refresh_failure = show_failure.clone();
    let update_approval = move |input: &gtk::Entry, prefs: &Preferences| {
        let http = address(input.text().as_str())
            .ok()
            .filter(|url| url.scheme() == "http");
        let approved = http.as_ref().is_some_and(|url| prefs.approved(url));
        let pending = http.is_some() && !approved;
        if !pending {
            active.set_active(false);
        }
        if approved && failure.get() == Some(Failure::Approval) {
            refresh_failure(None);
        }
        separator.set_visible(http.is_some());
        active.set_visible(pending);
        approved_status.set_visible(approved);
        http_hint.set_visible(http.is_some());
        if let Some(revoke) = revoke.upgrade() {
            revoke.set_visible(approved);
        }
        http_hint.set_text(if approved {
            super::approval_notice()
        } else if pending {
            super::lan_http_disclosure()
        } else {
            ""
        });
    };
    let initial_approval = update_approval.clone();
    let refresh_approval = update_approval.clone();
    CONNECT_FORM.with_borrow_mut(|form| {
        *form = Some(ConnectForm {
            dialog: dialog.downgrade(),
            refresh: Box::new(move |next| {
                let Some(choices) = choices.upgrade() else {
                    return;
                };
                let selected = choices.active_id();
                *current.borrow_mut() = next.clone();
                refreshing.set(true);
                fill_saved(&choices, next);
                choices.set_active_id(selected.as_deref());
                refreshing.set(false);
                if let Some(remove) = remove_button.upgrade() {
                    remove.set_sensitive(
                        selected
                            .as_deref()
                            .is_some_and(|id| next.saved_server(id).is_some()),
                    );
                }
                if let Some(input) = draft.upgrade() {
                    refresh_approval(&input, next);
                }
            }),
        });
    });
    let connect_accepted = Rc::new(Cell::new(false));
    let accepted = connect_accepted.clone();
    let parent = parent.map(ObjectExt::downgrade);
    dialog.connect_destroy(move |_| {
        CONNECT_FORM.with_borrow_mut(|form| form.take());
        if !accepted.get()
            && let Some(parent) = parent.clone()
        {
            gtk::glib::idle_add_local_once(move || {
                if let Some(parent) = parent.upgrade().filter(WidgetExt::is_visible) {
                    parent.present();
                }
            });
        }
    });
    let new_list = saved.clone();
    let new_input = input.clone();
    let new_name = name.clone();
    let new_failure = show_failure.clone();
    new.connect_clicked(move |_| {
        new_list.set_active(None);
        new_input.set_text("");
        new_name.set_text("");
        new_failure(None);
        new_input.grab_focus();
    });

    let active = approval.clone();
    let address_failure = show_failure.clone();
    let known = Rc::clone(&preferences);
    let address_approval = update_approval.clone();
    input.connect_changed(move |input| {
        active.set_active(false);
        address_failure(None);
        address_approval(input, &known.borrow());
    });

    let state = Rc::clone(&preferences);
    let revoke_path = path.clone();
    let source = input.clone();
    let revoke_failure = show_failure.clone();
    let handle = app.clone();
    forget.connect_clicked(move |_| {
        let Ok(url) = address(source.text().as_str()) else {
            return;
        };
        let result = (|| -> anyhow::Result<Option<Failure>> {
            let mut next = Preferences::load(&revoke_path)?;
            let warning = next.forget_approval(&url, |prefs| prefs.write(&revoke_path))?;
            super::approval_removed(&handle, &url);
            update_approval(&source, &next);
            *state.borrow_mut() = next;
            Ok(warning)
        })();
        revoke_failure(result.unwrap_or_else(|error| Some(Failure::settings(error))));
    });

    for (control, deleting) in [(save, false), (remove, true)] {
        let state = Rc::clone(&preferences);
        let source = input.clone();
        let name = name.clone();
        let list = saved.clone();
        let path = path.clone();
        let editing_failure = show_failure.clone();
        let handle = app.clone();
        control.connect_clicked(move |_| {
            let selected = list.active_id();
            let result = (|| -> Result<(Preferences, Option<String>), Failure> {
                let mut next = Preferences::load(&path).map_err(Failure::settings)?;
                let selected = selected.as_deref();
                let mut added = None;
                if !deleting {
                    let value = origin(&address(source.text().as_str())?);
                    if next.saved_servers.iter().any(|entry| {
                        entry.origin == value && Some(entry.origin.as_str()) != selected
                    }) {
                        return Err(Failure::Duplicate);
                    }
                    let server = SavedServer {
                        origin: value.clone(),
                        name: name.text().trim().to_owned(),
                    };
                    if let Some(index) = next
                        .saved_servers
                        .iter()
                        .position(|entry| Some(entry.origin.as_str()) == selected)
                    {
                        next.saved_servers[index] = server;
                    } else {
                        next.saved_servers.push(server);
                    }
                    added = Some(value);
                } else {
                    next.saved_servers
                        .retain(|entry| Some(entry.origin.as_str()) != selected);
                }
                next.write(&path).map_err(|_| Failure::Settings)?;
                Ok((next, added))
            })();
            match result {
                Ok((next, added)) => {
                    super::refresh_window_title(&handle, Some(&next));
                    fill_saved(&list, &next);
                    *state.borrow_mut() = next;
                    list.set_active_id(added.as_deref());
                    if deleting {
                        source.set_text("");
                        name.set_text("");
                        source.grab_focus();
                    }
                }
                Err(failure) => editing_failure(Some(failure)),
            }
        });
    }

    let handle = app.clone();
    let source = input.clone();
    let current = Rc::clone(&preferences);
    let consent = approval.clone();
    let cancel_status = i32::from(failed.is_none());
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::DeleteEvent {
            crate::client::exit_if_idle(&handle, cancel_status);
            return;
        }
        if response == gtk::ResponseType::Accept {
            let result = address(source.text().as_str()).and_then(|url| {
                if url.scheme() == "http"
                    && !consent.is_active()
                    && !current.borrow().approved(&url)
                {
                    return Err(Failure::Approval);
                }
                connect(
                    &handle,
                    Target {
                        url,
                        allow_http: consent.is_active(),
                    },
                )
            });
            if let Err(failure) = result {
                show_failure(Some(failure));
                source.grab_focus();
                return;
            }
            connect_accepted.set(true);
            dialog.close();
            let handle = handle.clone();
            gtk::glib::idle_add_local_once(move || {
                if !handle.state::<super::WindowTarget>().is_closing()
                    && let Some(window) = handle.get_window(LABEL)
                {
                    let _ = window.set_focus();
                }
            });
        } else {
            dialog.close();
            crate::client::exit_if_idle(&handle, cancel_status);
        }
    });
    content.show_all();
    {
        let prefs = preferences.borrow();
        let (address, selection) = prefs.initial_server(failed);
        if selection.is_some() {
            saved.set_active_id(selection);
        } else {
            input.set_text(address);
        }
    }
    initial_approval(&input, &preferences.borrow());
    dialog.show();
    input.grab_focus();
    Ok(())
}
