// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The GTK remote window and its independent WebKit context.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use anyhow::Context;
use gtk::prelude::*;
use tauri::{AppHandle, Manager, Url, WindowBuilder, WindowEvent};
use webkit2gtk::{
    CookieManagerExt, CookiePersistentStorage, DownloadExt, LoadEvent, NavigationPolicyDecision,
    NavigationPolicyDecisionExt, NetworkError, NetworkProxyMode, PolicyDecisionExt,
    PolicyDecisionType, PolicyError, ResponsePolicyDecision, ResponsePolicyDecisionExt,
    URIRequestExt, URIResponseExt, WebContextExt, WebResourceExt, WebView, WebViewExt,
    WebsiteDataManagerExt,
};

use super::{Failure, LABEL, TIMEOUT, WindowTarget, language, probe, require_approval};

struct Loading {
    panel: gtk::glib::WeakRef<gtk::Stack>,
    message: gtk::glib::WeakRef<gtk::Label>,
    retry: gtk::glib::WeakRef<gtk::Button>,
    generation: Cell<u64>,
    waiting: Cell<bool>,
    navigating: Cell<bool>,
    canceled: Cell<bool>,
    failure: Cell<Option<Failure>>,
    task: RefCell<Option<tokio::task::AbortHandle>>,
}

thread_local! {
    static APPROVAL_ACTIONS: RefCell<Option<ApprovalActions>> = const { RefCell::new(None) };
}

struct ApprovalActions {
    retry: Box<dyn Fn()>,
    revoke: Box<dyn Fn()>,
}

pub(super) fn retry_after_approval() {
    APPROVAL_ACTIONS.with_borrow(|actions| {
        if let Some(actions) = actions {
            (actions.retry)();
        }
    });
}

pub(super) fn approval_removed(app: &AppHandle) {
    if !app.state::<WindowTarget>().approval_revoked() {
        return;
    }
    APPROVAL_ACTIONS.with_borrow(|actions| {
        if let Some(actions) = actions {
            (actions.revoke)();
        }
    });
    if let Some(window) = app.get_window(LABEL)
        && let Err(error) = window.destroy()
    {
        tracing::warn!(%error, "could not replace revoked remote window");
    }
}

impl Loading {
    fn status(&self) -> &'static str {
        match self.failure.get() {
            Some(failure) => failure.message(),
            None => language("Connecting…", "Подключение…"),
        }
    }

    fn revoke(&self, view: &WebView) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.failure(Failure::Approval);
        view.stop_loading();
        // This view has its own WebKit context. Terminate its process to
        // stop subresources and scripts as well as the main navigation.
        view.terminate_web_process();
    }

    fn failure(&self, failure: Failure) {
        self.failure.set(Some(failure));
        self.waiting.set(false);
        self.navigating.set(false);
        self.canceled.set(false);
        tracing::warn!(?failure, "remote connection failed");
        if let (Some(panel), Some(message), Some(retry)) = (
            self.panel.upgrade(),
            self.message.upgrade(),
            self.retry.upgrade(),
        ) {
            message.set_text(self.status());
            retry.set_sensitive(true);
            panel.set_visible_child_name("status");
        }
    }

    fn begin(self: &Rc<Self>, view: &WebView, url: &Url) {
        self.failure.set(None);
        let Some(message) = self.message.upgrade() else {
            return;
        };
        message.set_text(self.status());
        if let Some(retry) = self.retry.upgrade() {
            retry.set_sensitive(false);
        }
        self.waiting.set(false);
        self.navigating.set(false);
        self.canceled.set(false);
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let loading = Rc::clone(self);
        let view = view.downgrade();
        let own = url.clone();
        let task = tauri::async_runtime::spawn(probe(own.clone()));
        self.task.replace(Some(task.inner().abort_handle()));
        gtk::glib::MainContext::default().spawn_local(async move {
            let result = task.await.unwrap_or(Err(Failure::Connection));
            let Some(view) = view.upgrade() else { return };
            if loading.generation.get() != generation {
                return;
            }
            loading.task.take();
            if let Err(failure) = result {
                loading.failure(failure);
                return;
            }
            loading.waiting.set(true);
            view.load_uri(own.as_str());
            let view = view.downgrade();
            gtk::glib::timeout_add_local_once(TIMEOUT, move || {
                if loading.generation.get() == generation && loading.waiting.get() {
                    loading.failure(Failure::Timeout);
                    if let Some(view) = view.upgrade() {
                        view.stop_loading();
                    }
                }
            });
        });
    }
}

pub(super) fn open_window(
    app: &AppHandle,
    own: Url,
    preferences: &super::Preferences,
) -> anyhow::Result<()> {
    let directory = app.path().app_data_dir()?.join("remote-webview");
    std::fs::create_dir_all(&directory)?;
    let path = directory
        .to_str()
        .context("locating remote browser storage")?;
    let manager = webkit2gtk::WebsiteDataManager::builder()
        .base_data_directory(path)
        .base_cache_directory(path)
        .build();
    if let Some(cookies) = manager.cookie_manager() {
        let filename = directory.join("cookies.sqlite");
        cookies.set_persistent_storage(
            filename
                .to_str()
                .context("locating remote cookie storage")?,
            CookiePersistentStorage::Sqlite,
        );
    }
    manager.set_network_proxy_settings(NetworkProxyMode::NoProxy, None);
    let context = webkit2gtk::WebContext::with_website_data_manager(&manager);
    let view = WebView::with_context(&context);

    let window = WindowBuilder::new(app, LABEL)
        .title(preferences.window_title(&own))
        .visible(false)
        .inner_size(1280.0, 800.0)
        .min_inner_size(360.0, 480.0)
        .build()?;
    let result = install_view(app, &window, own, preferences, &context, &view);
    if result.is_err() {
        let _ = window.destroy();
    }
    result
}

fn install_view(
    app: &AppHandle,
    window: &tauri::Window,
    own: Url,
    preferences: &super::Preferences,
    context: &webkit2gtk::WebContext,
    view: &WebView,
) -> anyhow::Result<()> {
    let native = window.gtk_window()?;
    let title = window.title()?;
    let header = gtk::HeaderBar::builder()
        .title(&title)
        .show_close_button(true)
        .has_subtitle(false)
        .build();
    crate::linux_title_bar::style_title_bar(&native, &header)?;
    crate::linux_title_bar::set_address_tooltip(&native, &header, &super::origin(&own))?;
    if own.scheme() == "http" {
        let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let indicator =
            gtk::Image::from_icon_name(Some("dialog-warning-symbolic"), gtk::IconSize::Menu);
        indicator.style_context().add_class("connection-warning");
        crate::linux_title_bar::localize(&indicator, |indicator| {
            let warning = language("Unencrypted connection", "Соединение без шифрования");
            indicator.set_tooltip_text(Some(warning));
            if let Some(accessible) = indicator.accessible() {
                accessible.set_name(warning);
            }
        });
        let label = gtk::Label::new(Some(&title));
        native
            .bind_property("title", &label, "label")
            .sync_create()
            .build();
        label.style_context().add_class("title");
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_width_chars(1);
        title_row.pack_start(&indicator, false, false, 0);
        title_row.pack_start(&label, true, true, 0);
        header.set_custom_title(Some(&title_row));
    }
    let handle = app.clone();
    let url = own.clone();
    super::dialog::add_menu(
        &native,
        &header,
        || language("Open in browser", "Открыть в браузере"),
        move || super::open_browser(&handle, &url),
    )?;
    crate::linux_title_bar::add_help_button(app, &header);
    native.set_titlebar(Some(&header));
    header.show_all();
    crate::linux_title_bar::follow_title_bar_theme(view, native.upcast_ref());

    let panel = gtk::Stack::new();
    let status = gtk::Box::new(gtk::Orientation::Vertical, 12);
    status.set_halign(gtk::Align::Center);
    status.set_valign(gtk::Align::Center);
    status.set_margin_start(24);
    status.set_margin_end(24);
    let message = gtk::Label::new(None);
    message.set_line_wrap(true);
    let retry = gtk::Button::new();
    crate::linux_title_bar::localize(&retry, |retry| {
        retry.set_label(language("Retry", "Повторить"))
    });
    status.pack_start(&message, false, false, 0);
    status.pack_start(&retry, false, false, 0);
    let edit = gtk::Button::new();
    crate::linux_title_bar::localize(&edit, |edit| edit.set_label(super::close_and_edit_label()));
    retry
        .bind_property("sensitive", &edit, "sensitive")
        .sync_create()
        .build();
    let handle = app.clone();
    let failed = own.clone();
    edit.connect_clicked(move |_| {
        if let Some(remote) = handle.get_window(LABEL)
            && let Err(failure) = super::edit_failed_address(&remote, &failed)
        {
            super::failure_dialog(&handle, failure);
        }
    });
    status.pack_start(&edit, false, false, 0);
    panel.add_named(&status, "status");
    panel.add_named(view, "page");
    window.default_vbox()?.pack_start(&panel, true, true, 0);
    panel.show_all();
    panel.set_visible_child_name("status");
    let loading = Rc::new(Loading {
        panel: panel.downgrade(),
        message: message.downgrade(),
        retry: retry.downgrade(),
        generation: Cell::new(0),
        waiting: Cell::new(false),
        navigating: Cell::new(false),
        canceled: Cell::new(false),
        failure: Cell::new(None),
        task: RefCell::new(None),
    });

    let status_loading = Rc::downgrade(&loading);
    crate::linux_title_bar::localize(&message, move |message| {
        if let Some(loading) = status_loading.upgrade() {
            message.set_text(loading.status());
        }
    });
    let expected = own.origin();
    let parent = window.gtk_window()?.downgrade();
    let showing = Rc::new(Cell::new(false));
    let notice = Rc::new(move || {
        let Some(parent) = parent.upgrade() else {
            return;
        };
        if showing.replace(true) {
            return;
        }
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&parent)
            .modal(true)
            .destroy_with_parent(true)
            .message_type(gtk::MessageType::Info)
            .buttons(gtk::ButtonsType::Ok)
            .text(language(
                "Open the server in your browser to complete this action.",
                "Чтобы выполнить это действие, откройте страницу сервера в браузере.",
            ))
            .build();
        let showing = showing.clone();
        dialog.connect_response(|dialog, response| {
            if response != gtk::ResponseType::DeleteEvent {
                dialog.close();
            }
        });
        dialog.connect_destroy(move |_| showing.set(false));
        dialog.show();
    });
    let download_notice = Rc::clone(&notice);
    context.connect_download_started(move |_, download| {
        download.cancel();
        download_notice();
    });
    view.connect_decide_policy(move |_, decision, kind| {
        let (allow, notify) = match kind {
            PolicyDecisionType::NavigationAction | PolicyDecisionType::NewWindowAction => {
                let action = decision
                    .downcast_ref::<NavigationPolicyDecision>()
                    .and_then(NavigationPolicyDecisionExt::navigation_action);
                let notify = action
                    .as_ref()
                    .is_some_and(|action| action.is_user_gesture());
                let allow = kind == PolicyDecisionType::NavigationAction
                    && action
                        .and_then(|action| action.request())
                        .and_then(|request| request.uri())
                        .and_then(|uri| Url::parse(&uri).ok())
                        .is_some_and(|destination| {
                            matches!(destination.scheme(), "https" | "http")
                                && destination.username().is_empty()
                                && destination.password().is_none()
                                && destination.origin() == expected
                        });
                (allow, notify)
            }
            PolicyDecisionType::Response => decision
                .downcast_ref::<ResponsePolicyDecision>()
                .map_or((false, false), |response| {
                    (
                        response.is_mime_type_supported(),
                        response.is_main_frame_main_resource(),
                    )
                }),
            _ => (false, false),
        };
        if allow {
            decision.use_();
        } else {
            decision.ignore();
            if notify {
                notice();
            }
        }
        true
    });
    #[cfg(feature = "service-player")]
    let (player, bridge) = {
        let player = super::playback::Player::new(window, own.clone());
        let bridge = super::ipc_linux::install(view, app, own.clone(), player.clone());
        if let Err(error) = &bridge {
            tracing::warn!(%error, "the remote player bridge could not be installed");
        }
        (player, bridge.ok())
    };
    let observer = Rc::clone(&loading);
    view.connect_load_failed(move |_, _, _, error| {
        let canceled = error.matches(NetworkError::Cancelled)
            || error.matches(PolicyError::FrameLoadInterruptedByPolicyChange);
        if observer.navigating.get() {
            if canceled && !observer.waiting.get() {
                observer.canceled.set(true);
            } else {
                observer.failure(Failure::Page);
            }
        }
        true
    });
    let observer = Rc::clone(&loading);
    view.connect_load_failed_with_tls_errors(move |_, _, _, _| {
        if observer.navigating.get() {
            observer.failure(Failure::Certificate);
        }
        true
    });
    let observer = Rc::clone(&loading);
    let handle = app.clone();
    let connected_origin = own.clone();
    view.connect_load_changed(move |view, event| {
        if event == LoadEvent::Started {
            observer.canceled.set(false);
            observer.navigating.set(
                observer.waiting.get()
                    || observer
                        .panel
                        .upgrade()
                        .is_some_and(|panel| panel.visible_child_name().as_deref() == Some("page")),
            );
            return;
        }
        if event != LoadEvent::Finished || !observer.navigating.replace(false) {
            return;
        }
        let waiting = observer.waiting.replace(false);
        let loaded = observer.canceled.replace(false)
            || view
                .main_resource()
                .and_then(|resource| resource.response())
                .is_some_and(|response| {
                    response.status_code() == 200
                        && response.mime_type().as_deref() == Some("text/html")
                });
        if loaded {
            if waiting {
                super::remember_connected(&handle, &connected_origin);
            }
            if let Some(panel) = observer.panel.upgrade() {
                panel.set_visible_child_name("page");
            }
        } else {
            observer.failure(Failure::Page);
        }
    });
    let observer = Rc::clone(&loading);
    #[cfg(feature = "service-player")]
    let worker_bridge = bridge.clone();
    view.connect_web_process_terminated(move |_, _| {
        #[cfg(feature = "service-player")]
        if let Some(bridge) = &worker_bridge {
            bridge.invalidate(false);
        }
        if observer.failure.get() != Some(Failure::Approval) {
            observer.failure(Failure::Page);
        }
    });
    let observer = Rc::clone(&loading);
    view.connect_destroy(move |_| {
        if let Some(task) = observer.task.take() {
            task.abort();
        }
    });
    let observer = Rc::clone(&loading);
    let weak_view = view.downgrade();
    let retry_url = own.clone();
    let handle = app.clone();
    retry.connect_clicked(move |_| {
        if let Some(view) = weak_view.upgrade() {
            match require_approval(&handle, &retry_url) {
                Ok(()) => observer.begin(&view, &retry_url),
                Err(failure) => observer.failure(failure),
            }
        }
    });
    app.state::<WindowTarget>()
        .opened(own.clone(), preferences)?;
    let observer = Rc::downgrade(&loading);
    let weak_view = view.downgrade();
    #[cfg(feature = "service-player")]
    let revoke_player = std::sync::Arc::downgrade(&player);
    #[cfg(feature = "service-player")]
    let closing_bridge = bridge.clone();
    let revoke_view = weak_view.clone();
    let revoke_loading = observer.clone();
    let retry_url = own.clone();
    APPROVAL_ACTIONS.with_borrow_mut(|actions| {
        *actions = Some(ApprovalActions {
            retry: Box::new(move || {
                if let Some(observer) = observer.upgrade()
                    && observer.failure.get() == Some(Failure::Approval)
                    && let Some(view) = weak_view.upgrade()
                {
                    observer.begin(&view, &retry_url);
                }
            }),
            revoke: Box::new(move || {
                #[cfg(feature = "service-player")]
                if let Some(bridge) = &bridge {
                    bridge.invalidate(true);
                }
                #[cfg(feature = "service-player")]
                if let Some(player) = revoke_player.upgrade() {
                    player.revoke_approval();
                }
                if let Some(loading) = revoke_loading.upgrade()
                    && let Some(view) = revoke_view.upgrade()
                {
                    loading.revoke(&view);
                }
            }),
        });
    });
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api: _api, .. } = event {
            handle.state::<WindowTarget>().closing();
            #[cfg(feature = "service-player")]
            if player.close(
                closing_bridge
                    .as_ref()
                    .and_then(|bridge| bridge.begin_close()),
            ) {
                _api.prevent_close();
            }
        }
        if matches!(event, WindowEvent::Destroyed) {
            APPROVAL_ACTIONS.with_borrow_mut(|actions| actions.take());
            handle.state::<WindowTarget>().closed(&handle);
        }
    });
    window.show()?;
    let _ = window.set_focus();
    match require_approval(app, &own) {
        Ok(()) => loading.begin(view, &own),
        Err(failure) => loading.failure(failure),
    }
    Ok(())
}
