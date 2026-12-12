// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The GTK remote window and its independent WebKit context.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use anyhow::Context;
use gtk::prelude::*;
use tauri::{AppHandle, Manager, Url, WindowBuilder, WindowEvent};
use tauri_plugin_dialog::{DialogExt as TauriDialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;
use webkit2gtk::{
    CookieManagerExt, CookiePersistentStorage, DownloadExt, LoadEvent, NavigationPolicyDecision,
    NavigationPolicyDecisionExt, NetworkError, NetworkProxyMode, PolicyDecisionExt,
    PolicyDecisionType, PolicyError, ResponsePolicyDecision, ResponsePolicyDecisionExt,
    URIRequestExt, URIResponseExt, WebContextExt, WebResourceExt, WebView, WebViewExt,
    WebsiteDataManagerExt,
};

use super::{
    Failure, LABEL, TIMEOUT, WindowTarget, button, language, origin, probe, require_approval,
};

fn open_browser(app: &AppHandle, url: &Url) {
    if require_approval(app, url).is_err() {
        super::show_connect(app);
        return;
    }
    if app.opener().open_url(url.as_str(), None::<&str>).is_err() {
        app.dialog()
            .message(language(
                "Could not open the browser.",
                "Не удалось открыть браузер.",
            ))
            .kind(MessageDialogKind::Error)
            .show(|_| {});
    }
}

struct Loading {
    panel: gtk::glib::WeakRef<gtk::Stack>,
    message: gtk::glib::WeakRef<gtk::Label>,
    retry: gtk::glib::WeakRef<gtk::Button>,
    generation: Cell<u64>,
    waiting: Cell<bool>,
    navigating: Cell<bool>,
    canceled: Cell<bool>,
    awaiting_approval: Cell<bool>,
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
        self.awaiting_approval.set(failure == Failure::Approval);
        self.waiting.set(false);
        self.navigating.set(false);
        self.canceled.set(false);
        tracing::warn!(?failure, "remote connection failed");
        if let (Some(panel), Some(message), Some(retry)) = (
            self.panel.upgrade(),
            self.message.upgrade(),
            self.retry.upgrade(),
        ) {
            message.set_text(failure.message());
            retry.set_sensitive(true);
            panel.set_visible_child_name("status");
        }
    }

    fn begin(self: &Rc<Self>, view: &WebView, url: &Url) {
        self.awaiting_approval.set(false);
        let Some(message) = self.message.upgrade() else {
            return;
        };
        message.set_text(language("Connecting…", "Подключение…"));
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

pub(super) fn open_window(app: &AppHandle, own: Url) -> anyhow::Result<()> {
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
        .title(origin(&own))
        .visible(false)
        .inner_size(1280.0, 800.0)
        .min_inner_size(360.0, 480.0)
        .build()?;
    let result = install_view(app, &window, own, &context, &view);
    if result.is_err() {
        let _ = window.destroy();
    }
    result
}

fn install_view(
    app: &AppHandle,
    window: &tauri::Window,
    own: Url,
    context: &webkit2gtk::WebContext,
    view: &WebView,
) -> anyhow::Result<()> {
    let native = window.gtk_window()?;
    let address = origin(&own);
    let title = if own.scheme() == "http" {
        format!(
            "{address} ({})",
            language("Unencrypted connection", "Соединение без шифрования")
        )
    } else {
        address
    };
    let header = gtk::HeaderBar::builder()
        .title(&title)
        .show_close_button(true)
        .has_subtitle(false)
        .build();
    crate::linux_title_bar::style_title_bar(&native, &header)?;
    header.set_tooltip_text(Some(&title));
    let handle = app.clone();
    let url = own.clone();
    super::dialog::add_menu(
        &native,
        &header,
        language("Open in browser", "Открыть в браузере"),
        move || open_browser(&handle, &url),
    )?;
    crate::linux_title_bar::add_help_button(app, &header);
    native.set_titlebar(Some(&header));
    header.show_all();

    let panel = gtk::Stack::new();
    let status = gtk::Box::new(gtk::Orientation::Vertical, 12);
    status.set_halign(gtk::Align::Center);
    status.set_valign(gtk::Align::Center);
    status.set_margin_start(24);
    status.set_margin_end(24);
    let message = gtk::Label::new(None);
    message.set_line_wrap(true);
    let retry = button("Retry", "Повторить");
    status.pack_start(&message, false, false, 0);
    status.pack_start(&retry, false, false, 0);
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
        awaiting_approval: Cell::new(false),
        task: RefCell::new(None),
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
    let (player, bridge, refresh_play) = {
        let player = super::playback::Player::new(window, own.clone());
        let bridge = super::ipc_linux::install(view, app, own.clone(), player.clone());
        if let Err(error) = &bridge {
            tracing::warn!(%error, "the remote player bridge could not be installed");
        }
        let mut refresh_play = None;
        if bridge.is_err() && crate::player_choice::configured_player().is_some() {
            let play = gtk::Button::with_label(super::playback::play_label());
            play.style_context().add_class("action");
            play.set_sensitive(false);
            let stack = panel.downgrade();
            let webview = view.downgrade();
            let loading = Rc::downgrade(&loading);
            let available_page = move || {
                if stack.upgrade()?.visible_child_name().as_deref() != Some("page") {
                    return None;
                }
                let view = webview.upgrade()?;
                if view.is_loading() || loading.upgrade()?.navigating.get() {
                    return None;
                }
                Url::parse(&view.uri()?).ok()
            };
            let update = player.clone();
            let button = play.downgrade();
            let visible_page = available_page.clone();
            let refresh = Rc::new(move || {
                let available = update.observe(visible_page().as_ref());
                if let Some(button) = button.upgrade() {
                    button.set_sensitive(available);
                }
            });
            let uri_changed = refresh.clone();
            view.connect_uri_notify(move |_| uri_changed());
            let load_changed = refresh.clone();
            view.connect_is_loading_notify(move |_| load_changed());
            let page_changed = refresh.clone();
            panel.connect_visible_child_name_notify(move |_| page_changed());
            refresh_play = Some(refresh);
            let launch = player.clone();
            play.connect_clicked(move |_| {
                if launch.observe(available_page().as_ref()) {
                    launch.play();
                }
            });
            header.pack_start(&play);
            play.show();
        }
        (player, bridge.ok(), refresh_play)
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
            #[cfg(feature = "service-player")]
            if let Some(refresh) = &refresh_play {
                refresh();
            }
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
            #[cfg(feature = "service-player")]
            if let Some(refresh) = &refresh_play {
                refresh();
            }
        } else {
            observer.failure(Failure::Page);
        }
    });
    let observer = Rc::clone(&loading);
    view.connect_web_process_terminated(move |_, _| {
        if !observer.awaiting_approval.get() {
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
    app.state::<WindowTarget>().opened(own.clone())?;
    let observer = Rc::downgrade(&loading);
    let weak_view = view.downgrade();
    #[cfg(feature = "service-player")]
    let revoke_player = std::sync::Arc::downgrade(&player);
    let revoke_view = weak_view.clone();
    let revoke_loading = observer.clone();
    let retry_url = own.clone();
    APPROVAL_ACTIONS.with_borrow_mut(|actions| {
        *actions = Some(ApprovalActions {
            retry: Box::new(move || {
                if let Some(observer) = observer.upgrade()
                    && observer.awaiting_approval.get()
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
            if player.close() {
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
