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

pub(super) fn refresh_server_choices(preferences: &Preferences) {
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
    add_menu(window, header, connect_label(), move || {
        if let Some(parent) = parent.upgrade()
            && show_dialog(&handle, Some(parent.upcast_ref())).is_err()
        {
            super::failure_dialog(&handle, Failure::Settings);
        }
    })
}

pub(super) fn add_menu(
    window: &gtk::ApplicationWindow,
    header: &gtk::HeaderBar,
    label: &str,
    activate: impl Fn() + 'static,
) -> anyhow::Result<()> {
    let menu = gtk::MenuButton::new();
    menu.set_label(language("Menu", "Меню"));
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
    let item = gtk::Button::with_label(label);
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

pub(super) fn connect_dialog(app: &AppHandle) -> anyhow::Result<()> {
    let remote = app.get_window(LABEL);
    let parent = remote
        .as_ref()
        .filter(|window| window.is_focused().unwrap_or(false))
        .cloned()
        .or_else(|| app.get_window(crate::window::MAIN_WINDOW))
        .or(remote);
    let parent = parent.as_ref().and_then(|window| window.gtk_window().ok());
    show_dialog(app, parent.as_ref().map(|window| window.upcast_ref()))
}

fn show_dialog(app: &AppHandle, parent: Option<&gtk::Window>) -> anyhow::Result<()> {
    if let Some(dialog) = CONNECT_FORM.with_borrow(|form| form.as_ref()?.dialog.upgrade()) {
        dialog.present();
        return Ok(());
    }
    let path = settings_path(app)?;
    let preferences = Rc::new(RefCell::new(Preferences::load(&path)?));
    let dialog = gtk::Dialog::builder()
        .title(connect_label())
        .modal(true)
        .default_width(470)
        .build();
    dialog.set_transient_for(parent);
    crate::linux_title_bar::style_connection_dialog(&dialog, connect_label())?;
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
    let name = gtk::Entry::builder()
        .placeholder_text(language(
            "Display name (optional)",
            "Отображаемое имя (необязательно)",
        ))
        .max_length(128)
        .build();
    name.set_activates_default(true);
    let approval = gtk::CheckButton::with_label(language(
        "Allow unencrypted connection",
        "Разрешить соединение без шифрования",
    ));
    let forget = button("Forget HTTP approval", "Отозвать разрешение на HTTP");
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
    for (label, entry) in [
        (
            language("Saved servers", "Сохранённые серверы"),
            saved.clone().upcast::<gtk::Widget>(),
        ),
        (
            language("Server address", "Адрес сервера"),
            input.clone().upcast::<gtk::Widget>(),
        ),
    ] {
        let label = gtk::Label::new(Some(label));
        label.set_xalign(0.0);
        label.set_mnemonic_widget(Some(&entry));
        content.pack_start(&label, false, false, 0);
        content.pack_start(&entry, false, false, 0);
    }
    content.pack_start(&name, false, false, 0);
    content.pack_start(&controls, false, false, 0);
    content.pack_start(&approval, false, false, 0);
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
    let new_message = message.clone();
    new.connect_clicked(move |_| {
        new_list.set_active(None);
        new_input.set_text("");
        new_name.set_text("");
        new_message.set_text("");
        new_input.grab_focus();
    });

    let active = approval.clone();
    let revoke = forget.clone();
    let hint = message.clone();
    let known = Rc::clone(&preferences);
    let update_approval = move |input: &gtk::Entry| {
        active.set_active(false);
        let http = address(input.text().as_str())
            .ok()
            .filter(|url| url.scheme() == "http");
        let approved = http
            .as_ref()
            .is_some_and(|url| known.borrow().approved(url));
        active.set_visible(http.is_some() && !approved);
        revoke.set_visible(approved);
        hint.set_text(if approved {
            super::approval_notice()
        } else if http.is_some() {
            language(
                "Others on the network can read or modify unencrypted traffic.",
                "Другие участники сети могут читать и изменять данные без шифрования.",
            )
        } else {
            ""
        });
    };
    input.connect_changed(update_approval.clone());

    let state = Rc::clone(&preferences);
    let revoke_path = path.clone();
    let source = input.clone();
    let error = message.clone();
    let handle = app.clone();
    forget.connect_clicked(move |_| {
        let Ok(url) = address(source.text().as_str()) else {
            return;
        };
        let result = (|| -> anyhow::Result<Preferences> {
            let mut next = Preferences::load(&revoke_path)?;
            next.lan_http_approvals
                .retain(|entry| entry != &origin(&url));
            next.write(&revoke_path)?;
            Ok(next)
        })();
        match result {
            Ok(next) => {
                super::approval_removed(&handle, &url);
                *state.borrow_mut() = next;
                update_approval(&source);
            }
            Err(_) => error.set_text(Failure::Settings.message()),
        }
    });

    for (control, deleting) in [(save, false), (remove, true)] {
        let state = Rc::clone(&preferences);
        let source = input.clone();
        let name = name.clone();
        let list = saved.clone();
        let path = path.clone();
        let error = message.clone();
        control.connect_clicked(move |_| {
            let selected = list.active_id();
            let result = (|| -> Result<(Preferences, Option<String>), Failure> {
                let mut next = Preferences::load(&path).map_err(|_| Failure::Settings)?;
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
                    fill_saved(&list, &next);
                    *state.borrow_mut() = next;
                    list.set_active_id(added.as_deref());
                    if deleting {
                        source.set_text("");
                        name.set_text("");
                        source.grab_focus();
                    }
                }
                Err(failure) => error.set_text(failure.message()),
            }
        });
    }

    let handle = app.clone();
    let source = input.clone();
    let current = Rc::clone(&preferences);
    let consent = approval.clone();
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::DeleteEvent {
            crate::client::exit_after_failed_startup(&handle);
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
                message.set_text(failure.message());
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
            crate::client::exit_after_failed_startup(&handle);
        }
    });
    dialog.show_all();
    approval.hide();
    forget.hide();
    let last_connected = preferences.borrow().last_connected.clone();
    saved.set_active_id(last_connected.as_deref());
    input.grab_focus();
    Ok(())
}

#[cfg(feature = "service-player")]
pub(super) async fn password(
    window: &tauri::Window,
    server: String,
) -> anyhow::Result<Option<String>> {
    prompt(
        window,
        language("Sign in to TorrPlay", "Вход в TorrPlay"),
        move |content| {
            let notice = gtk::Label::new(Some(&server));
            content.pack_start(&notice, false, false, 0);
            let entry = gtk::Entry::builder()
                .visibility(false)
                .max_length(256)
                .placeholder_text(language("Password", "Пароль"))
                .build();
            entry.set_activates_default(true);
            content.pack_start(&entry, false, false, 0);
            move || Some(entry.text().to_string())
        },
    )
    .await
}

#[cfg(feature = "service-player")]
pub(super) async fn pick_profile(
    window: &tauri::Window,
    server: String,
    filename: String,
    profiles: Vec<(String, String)>,
) -> anyhow::Result<Option<String>> {
    prompt(window, super::playback::play_label(), move |content| {
        for message in [server.as_str(), &filename, language(
            "Pause playback in the web interface and let it save progress before continuing.",
            "Перед запуском поставьте видео в веб-интерфейсе на паузу и дождитесь сохранения позиции.",
        )] {
            let label = gtk::Label::new(Some(message));
            label.set_line_wrap(true);
            content.pack_start(&label, false, false, 0);
        }
        let list = gtk::ComboBoxText::new();
        list.set_tooltip_text(Some(language("Profile", "Профиль")));
        list.append(None, language("Choose a profile", "Выберите профиль"));
        for (id, name) in profiles {
            list.append(Some(&id), &name);
        }
        list.set_active(Some(0));
        content.pack_start(&list, false, false, 0);
        move || list.active_id().map(|id| id.to_string())
    }).await
}

#[cfg(feature = "service-player")]
async fn prompt<F, V>(
    window: &tauri::Window,
    title: &'static str,
    build: F,
) -> anyhow::Result<Option<String>>
where
    F: FnOnce(&gtk::Box) -> V + Send + 'static,
    V: Fn() -> Option<String> + 'static,
{
    let (send, receive) = tokio::sync::oneshot::channel();
    let parent = window.clone();
    window.run_on_main_thread(move || {
        if send.is_closed() {
            return;
        }
        let Ok(parent) = parent.gtk_window() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title(title)
            .modal(true)
            .transient_for(&parent)
            .destroy_with_parent(true)
            .default_width(440)
            .build();
        dialog.add_button(language("Cancel", "Отмена"), gtk::ResponseType::Cancel);
        dialog.add_button(
            language("Continue", "Продолжить"),
            gtk::ResponseType::Accept,
        );
        dialog.set_default_response(gtk::ResponseType::Accept);
        let content = dialog.content_area();
        content.set_border_width(16);
        content.set_spacing(10);
        let value = build(&content);
        let send = Rc::new(RefCell::new(Some(send)));
        let response = send.clone();
        dialog.connect_response(move |dialog, action| {
            let value = if action == gtk::ResponseType::Accept {
                let Some(value) = value() else { return };
                Some(value)
            } else {
                None
            };
            if let Some(send) = response.borrow_mut().take() {
                let _ = send.send(value);
            }
            dialog.close();
        });
        let weak = dialog.downgrade();
        gtk::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            let Some(dialog) = weak.upgrade() else {
                return gtk::glib::ControlFlow::Break;
            };
            if send.borrow().as_ref().is_none_or(|send| send.is_closed()) {
                dialog.close();
                gtk::glib::ControlFlow::Break
            } else {
                gtk::glib::ControlFlow::Continue
            }
        });
        dialog.show_all();
    })?;
    Ok(receive.await.unwrap_or(None))
}
