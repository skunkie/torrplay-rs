// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The Windows and macOS shell. A raw Wry view carries the limited native
//! playback bridge without acquiring a Tauri WebView identity or capabilities.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use tauri::{
    AppHandle, Manager, Url, Window, WindowBuilder, WindowEvent,
    menu::{Menu, MenuItem, Submenu},
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogResult};
#[cfg(windows)]
use wry::WebViewBuilder;
use wry::{NewWindowResponse, WebView};

use super::{
    Failure, LABEL, TIMEOUT, WindowTarget, connect_label, language, origin, probe, require_approval,
};

mod form;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
pub(super) use form::focus_owned_form;
pub(super) use form::{connect_dialog, refresh_preferences};

const CONNECT: &str = "remote-connect";
const BROWSER: &str = "remote-browser";
const RETRY: &str = "remote-retry";
#[cfg(windows)]
const HELP: &str = "remote-help";

thread_local! {
    static REMOTE: RefCell<Option<Rc<RemoteWindow>>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalUi {
    Hidden,
    Prompt,
    Editing,
}

struct RemoteWindow {
    own: Url,
    window: Window,
    view: RefCell<Option<WebView>>,
    #[cfg(target_os = "macos")]
    observer: macos::Observer,
    attempt: Arc<AtomicBool>,
    generation: Cell<u64>,
    waiting_for_page: Cell<bool>,
    navigating: Cell<bool>,
    #[cfg(windows)]
    navigation: Cell<Option<u64>>,
    #[cfg(windows)]
    recreate_view: Cell<bool>,
    page_ready: Cell<bool>,
    approval_ui: Cell<ApprovalUi>,
    browser_notice: Arc<AtomicBool>,
    probing: RefCell<Option<tokio::task::AbortHandle>>,
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    player: Arc<super::playback::Player>,
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    bridge: Arc<super::ipc::Bridge>,
}

fn current() -> Option<Rc<RemoteWindow>> {
    REMOTE.with_borrow(Clone::clone)
}

pub(super) fn retry_after_approval() {
    if let Some(remote) = current().filter(|remote| remote.approval_ui.get() != ApprovalUi::Hidden)
    {
        remote.begin();
    }
}

// Only restore a prompt dismissed to open the picker. A separate
// local picker can also close while the remote prompt is still visible.
pub(super) fn restore_approval_prompt() {
    if let Some(remote) = current().filter(|remote| remote.approval_ui.get() == ApprovalUi::Editing)
    {
        remote.show_load_error(Failure::Approval);
    }
}

fn approval_prompt_closed(edit: bool) {
    let Some(remote) = current().filter(|remote| remote.approval_ui.get() == ApprovalUi::Prompt)
    else {
        return;
    };
    if edit {
        remote.approval_ui.set(ApprovalUi::Editing);
        super::show_connect(remote.window.app_handle());
    } else {
        let _ = remote.window.close();
    }
}

pub(super) fn approval_removed(app: &AppHandle) {
    if !app.state::<WindowTarget>().approval_revoked() {
        return;
    }
    let Some(remote) = current() else { return };
    remote.attempt.store(false, Ordering::Release);
    remote
        .generation
        .set(remote.generation.get().wrapping_add(1));
    if let Some(task) = remote.probing.borrow_mut().take() {
        task.abort();
    }
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    {
        remote.bridge.invalidate(true);
        remote.player.revoke_approval();
    }
    #[cfg(target_os = "macos")]
    remote.observer.stop();
    if let Some(view) = remote.view.take() {
        #[cfg(windows)]
        windows::stop(&view);
        drop(view);
    }
    let window = remote.window.clone();
    drop(remote);
    if let Err(error) = window.destroy() {
        tracing::warn!(%error, "could not replace revoked remote window");
    }
}

fn tell_browser(window: &Window) {
    let Some(remote) = current() else { return };
    if remote.browser_notice.swap(true, Ordering::AcqRel) {
        return;
    }
    let showing = remote.browser_notice.clone();
    window
        .dialog()
        .message(language(
            "Open the server in your browser to complete this action.",
            "Чтобы выполнить это действие, откройте страницу сервера в браузере.",
        ))
        .title(remote_window_title(window))
        .parent(window)
        .show(move |_| showing.store(false, Ordering::Release));
}

fn remote_window_title(window: &Window) -> String {
    window
        .title()
        .unwrap_or_else(|_| connect_label().to_owned())
}

fn menu_item(
    app: &AppHandle,
    id: &str,
    label: &str,
    enabled: bool,
) -> tauri::Result<MenuItem<tauri::Wry>> {
    MenuItem::with_id(app, id, label, enabled, None::<&str>)
}

#[cfg(windows)]
pub(crate) fn windows_menu(
    app: &AppHandle,
    server: Option<&Url>,
) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    let file = Submenu::with_id(app, "file", language("&File", "&Файл"), true)?;
    if let Some(server) = server {
        file.append(&menu_item(
            app,
            BROWSER,
            language("Open in browser", "Открыть в браузере"),
            true,
        )?)?;
        file.append(&menu_item(
            app,
            RETRY,
            language("Reconnect", "Подключиться заново"),
            true,
        )?)?;
        // A saved display name can hide the server's address in the caption.
        file.append(&tauri::menu::PredefinedMenuItem::separator(app)?)?;
        file.append(&menu_item(
            app,
            "server-address",
            &origin(server).replace('&', "&&"),
            false,
        )?)?;
    } else {
        file.append(&menu_item(app, CONNECT, connect_label(), true)?)?;
    }
    menu.append(&file)?;
    menu.append(&menu_item(app, HELP, language("&Help", "&Справка"), true)?)?;
    Ok(menu)
}

#[cfg(windows)]
pub(super) fn refresh_menu(menu: &Menu<tauri::Wry>) -> tauri::Result<()> {
    if let Some(entry) = menu.get(HELP)
        && let Some(help) = entry.as_menuitem()
    {
        help.set_text(language("&Help", "&Справка"))?;
    }
    if let Some(entry) = menu.get("file")
        && let Some(file) = entry.as_submenu()
    {
        file.set_text(language("&File", "&Файл"))?;
        for (id, label) in [
            (CONNECT, connect_label()),
            (BROWSER, language("Open in browser", "Открыть в браузере")),
            (RETRY, language("Reconnect", "Подключиться заново")),
        ] {
            if let Some(entry) = file.get(id)
                && let Some(item) = entry.as_menuitem()
            {
                item.set_text(label)?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn install_app_menu(app: &AppHandle, menu: &Menu<tauri::Wry>) -> tauri::Result<()> {
    let submenu = match menu.items()?.into_iter().find_map(|entry| {
        entry
            .as_submenu()
            .filter(|submenu| submenu.text().is_ok_and(|text| text == "File"))
            .cloned()
    }) {
        Some(submenu) => submenu,
        None => {
            let submenu = Submenu::new(app, "File", true)?;
            menu.append(&submenu)?;
            submenu
        }
    };
    let item = menu_item(app, CONNECT, connect_label(), true)?;
    submenu.append(&item)?;
    submenu.append(&menu_item(
        app,
        RETRY,
        language("Reconnect", "Подключиться заново"),
        true,
    )?)?;
    submenu.set_text(language("File", "Файл"))?;
    app.manage(MacConnectionItem {
        file: submenu,
        item,
        remote: AtomicBool::new(false),
    });
    Ok(())
}

pub(crate) fn menu_action(app: &AppHandle, id: &str) {
    #[cfg(windows)]
    if id == HELP {
        crate::help::open_help(app);
        return;
    }
    #[cfg(target_os = "macos")]
    let id = if id == CONNECT
        && app
            .state::<MacConnectionItem>()
            .remote
            .load(Ordering::Acquire)
    {
        BROWSER
    } else {
        id
    };
    if id == CONNECT {
        super::show_connect(app);
        return;
    }
    let Some(remote) = current() else { return };
    #[cfg(target_os = "macos")]
    if app
        .get_webview_window(crate::window::MAIN_WINDOW)
        .is_some_and(|local| local.is_focused().unwrap_or(false))
        && !remote.window.is_focused().unwrap_or(false)
    {
        return;
    }
    match id {
        BROWSER => super::open_browser(app, &remote.own),
        RETRY if remote.approval_ui.get() == ApprovalUi::Hidden => remote.begin(),
        _ => {}
    }
}

pub(super) fn open_window(
    app: &AppHandle,
    own: Url,
    preferences: &super::Preferences,
) -> Result<()> {
    let builder = WindowBuilder::new(app, LABEL)
        .title(preferences.window_title(&own))
        .inner_size(1280.0, 800.0)
        .min_inner_size(360.0, 480.0)
        .visible(false);
    #[cfg(windows)]
    let builder = builder.menu(windows_menu(app, Some(&own))?);
    let window = builder.build()?;
    let result = install(app, &window, own, preferences);
    if result.is_err() {
        let _ = window.destroy();
    }
    result
}

#[cfg(target_os = "macos")]
struct MacConnectionItem {
    file: Submenu<tauri::Wry>,
    item: MenuItem<tauri::Wry>,
    remote: AtomicBool,
}

#[cfg(target_os = "macos")]
pub(crate) fn macos_connection_menu(app: &AppHandle, remote: bool) {
    let Some(menu) = app.try_state::<MacConnectionItem>() else {
        return;
    };
    let text = if remote {
        language("Open in browser", "Открыть в браузере")
    } else {
        connect_label()
    };
    if menu.item.set_text(text).is_ok() {
        menu.remote.store(remote, Ordering::Release);
    }
}

#[cfg(target_os = "macos")]
pub(super) fn refresh_language(app: &AppHandle) {
    if let Some(menu) = app.try_state::<MacConnectionItem>() {
        macos_connection_menu(app, menu.remote.load(Ordering::Acquire));
        let _ = menu.file.set_text(language("File", "Файл"));
        if let Some(entry) = menu.file.get(RETRY)
            && let Some(item) = entry.as_menuitem()
        {
            let _ = item.set_text(language("Reconnect", "Подключиться заново"));
        }
    }
    crate::application::refresh_help_menu(app);
}

fn build_view(window: &Window, own: &Url) -> Result<WebView> {
    let notice_window = window.clone();
    let download_window = window.clone();
    let allowed = own.clone();
    #[cfg(windows)]
    let mut context = wry::WebContext::new(Some(
        window
            .app_handle()
            .path()
            .app_data_dir()?
            .join("remote-webview"),
    ));
    #[cfg(windows)]
    let builder = WebViewBuilder::new_with_web_context(&mut context);
    #[cfg(target_os = "macos")]
    let builder = macos::isolated_view();
    let builder = builder
        .with_visible(false)
        .with_navigation_handler({
            let window = window.clone();
            move |uri| {
                if allowed_page(&allowed, &uri) {
                    true
                } else {
                    tell_browser(&window);
                    false
                }
            }
        })
        .with_new_window_req_handler(move |_, _| {
            tell_browser(&notice_window);
            NewWindowResponse::Deny
        })
        .with_download_started_handler(move |_, _| {
            tell_browser(&download_window);
            false
        });
    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_additional_browser_args("--no-proxy-server")
    };
    #[cfg(feature = "remote-ipc-smoke")]
    let builder = builder.with_initialization_script(super::storage_smoke_script(own, "remote"));
    #[cfg(all(windows, feature = "service-player"))]
    let builder = builder.with_initialization_script(windows::PLAYER_SCRIPT);
    let view = builder.build(window)?;
    #[cfg(windows)]
    windows::observe(&view, window)?;
    Ok(view)
}

fn install(
    app: &AppHandle,
    window: &Window,
    own: Url,
    preferences: &super::Preferences,
) -> Result<()> {
    let view = build_view(window, &own)?;
    #[cfg(target_os = "macos")]
    let observer = {
        macos::set_title_tooltip(window, &origin(&own));
        macos::Observer::install(&view, window, own.clone())?
    };
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    let player = super::playback::Player::new(window, own.clone());
    let active = Rc::new(RemoteWindow {
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        bridge: super::ipc::Bridge::new(app, own.clone(), player.clone()),
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        player,
        window: window.clone(),
        view: RefCell::new(Some(view)),
        own: own.clone(),
        #[cfg(target_os = "macos")]
        observer,
        attempt: Arc::new(AtomicBool::new(false)),
        generation: Cell::new(0),
        waiting_for_page: Cell::new(false),
        navigating: Cell::new(false),
        #[cfg(windows)]
        navigation: Cell::new(None),
        #[cfg(windows)]
        recreate_view: Cell::new(false),
        page_ready: Cell::new(false),
        approval_ui: Cell::new(ApprovalUi::Hidden),
        browser_notice: Arc::new(AtomicBool::new(false)),
        probing: RefCell::new(None),
    });
    app.state::<WindowTarget>().opened(own, preferences)?;
    REMOTE.with_borrow_mut(|slot| *slot = Some(active.clone()));
    let handle = app.clone();
    window.on_window_event(move |event| {
        #[cfg(target_os = "macos")]
        if matches!(event, WindowEvent::Focused(true)) {
            macos_connection_menu(&handle, true);
        }
        if let WindowEvent::CloseRequested { api: _api, .. } = event {
            handle.state::<WindowTarget>().closing();
            #[cfg(any(feature = "service-player", target_os = "macos"))]
            if current().is_some_and(|remote| remote.player.close(remote.bridge.begin_close())) {
                _api.prevent_close();
            }
        }
        if matches!(event, WindowEvent::Destroyed) {
            let remote = REMOTE.with_borrow_mut(|slot| slot.take());
            #[cfg(target_os = "macos")]
            macos_connection_menu(&handle, false);
            drop(remote);
            handle.state::<WindowTarget>().closed(&handle);
        }
    });
    window.show()?;
    let _ = window.set_focus();
    active.begin();
    Ok(())
}

fn allowed_page(own: &Url, uri: &str) -> bool {
    Url::parse(uri).is_ok_and(|page| {
        page.scheme() == own.scheme()
            && page.origin() == own.origin()
            && page.username().is_empty()
            && page.password().is_none()
    })
}

impl RemoteWindow {
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    fn dispatch_ipc(&self, source: &str, raw: &str) {
        use super::ipc::{Message, response_script};

        if raw.len() > 4096
            || !allowed_page(&self.own, source)
            || self.with_view(|view| view.url().is_ok_and(|url| url == source)) != Some(true)
        {
            return;
        }
        let Ok(message) = serde_json::from_str::<Message>(raw) else {
            return;
        };
        let bridge = self.bridge.clone();
        let Some((permit, document, generation)) = bridge.admit(&message.command) else {
            return;
        };
        let source = source.to_owned();
        let window = self.window.clone();
        tauri::async_runtime::spawn(async move {
            let result = bridge.command(message.command, generation).await;
            let Ok(script) = response_script(&message.id, result) else {
                return;
            };
            let _ = window.run_on_main_thread(move || {
                let _permit = permit;
                if let Some(remote) =
                    current().filter(|remote| Arc::ptr_eq(&remote.bridge, &bridge))
                {
                    let _ = remote.with_view(|view| {
                        if bridge.current_document(document)
                            && view.url().is_ok_and(|url| url == source)
                        {
                            #[cfg(windows)]
                            let _ = view.evaluate_script(&script);
                            #[cfg(target_os = "macos")]
                            remote.observer.reply(&script);
                        }
                    });
                }
            });
        });
    }

    fn with_view<T>(&self, visit: impl FnOnce(&WebView) -> T) -> Option<T> {
        self.view.borrow().as_ref().map(visit)
    }

    #[cfg(windows)]
    fn navigate(&self) -> bool {
        if self.recreate_view.get() {
            let closed = self.view.take();
            drop(closed);
            let Ok(view) = build_view(&self.window, &self.own) else {
                return false;
            };
            self.view.replace(Some(view));
            self.recreate_view.set(false);
        }
        self.with_view(|view| view.load_url(self.own.as_str()).is_ok()) == Some(true)
    }

    fn begin(&self) {
        if self.attempt.swap(true, Ordering::AcqRel) {
            return;
        }
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.page_ready.set(false);
        if self.approval_ui.replace(ApprovalUi::Hidden) == ApprovalUi::Prompt {
            form::dismiss_approval(self.window.app_handle());
        }
        self.waiting_for_page.set(false);
        self.navigating.set(false);
        #[cfg(windows)]
        self.navigation.set(None);
        let _ = self.with_view(|view| view.set_visible(false));
        if let Err(failure) = require_approval(self.window.app_handle(), &self.own) {
            self.finish(Err(failure));
            return;
        }
        let window = self.window.clone();
        let own = self.own.clone();
        let attempt = self.attempt.clone();
        let task = tauri::async_runtime::spawn(async move {
            let result = probe(own).await;
            let dispatch = window.clone();
            let navigation = attempt.clone();
            let _ = window.run_on_main_thread(move || {
                let Some(remote) = current().filter(|remote| {
                    Arc::ptr_eq(&remote.attempt, &navigation)
                        && remote.generation.get() == generation
                        && remote.attempt.load(Ordering::Acquire)
                }) else {
                    return;
                };
                match result {
                    Ok(()) => {
                        remote.waiting_for_page.set(true);
                        #[cfg(windows)]
                        let loading = remote.navigate();
                        #[cfg(target_os = "macos")]
                        let loading = remote.observer.load(&remote.own);
                        if !loading {
                            remote.finish(Err(Failure::Page));
                        }
                    }
                    Err(failure) => remote.finish(Err(failure)),
                }
            });
            tokio::time::sleep(TIMEOUT).await;
            let _ = dispatch.run_on_main_thread(move || {
                if let Some(remote) = current().filter(|remote| {
                    Arc::ptr_eq(&remote.attempt, &attempt) && remote.generation.get() == generation
                }) {
                    remote.finish(Err(Failure::Timeout));
                }
            });
        });
        self.probing.replace(Some(task.inner().abort_handle()));
    }

    fn navigation_started(&self) -> bool {
        if !self.waiting_for_page.get() && !self.page_ready.get() {
            return false;
        }
        self.navigating.set(true);
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        self.bridge.invalidate(false);
        true
    }

    fn navigation_canceled(&self) {
        if self.waiting_for_page.get() {
            self.navigation_finished(Err(Failure::Page));
        } else {
            self.navigating.set(false);
        }
    }

    fn navigation_finished(&self, result: Result<(), Failure>) {
        if self.waiting_for_page.get() {
            self.finish(result);
        } else if self.page_ready.get() && self.navigating.replace(false) {
            match result {
                Ok(()) => {}
                Err(failure) => self.show_load_error(failure),
            }
        }
    }

    fn finish(&self, result: Result<(), Failure>) {
        if !self.attempt.swap(false, Ordering::AcqRel) {
            return;
        }
        self.waiting_for_page.set(false);
        self.navigating.set(false);
        #[cfg(windows)]
        self.navigation.set(None);
        if let Some(task) = self.probing.borrow_mut().take() {
            task.abort();
        }
        match result {
            Ok(()) => {
                self.page_ready.set(true);
                super::remember_connected(self.window.app_handle(), &self.own);
                let _ = self.with_view(|view| view.set_visible(true));
            }
            Err(failure) => self.show_load_error(failure),
        }
    }

    fn show_load_error(&self, failure: Failure) {
        let approval = failure == Failure::Approval;
        self.approval_ui.set(if approval {
            ApprovalUi::Prompt
        } else {
            ApprovalUi::Hidden
        });
        self.page_ready.set(false);
        self.navigating.set(false);
        #[cfg(windows)]
        self.navigation.set(None);
        #[cfg(windows)]
        if !self.recreate_view.get() {
            self.with_view(windows::stop);
        }
        #[cfg(target_os = "macos")]
        self.observer.stop();
        let _ = self.with_view(|view| view.set_visible(false));
        if approval {
            if let Err(error) = form::approval_prompt(&self.window, &origin(&self.own)) {
                tracing::warn!(%error, "could not show the HTTP approval prompt");
                let _ = self.window.close();
            }
            return;
        }
        let window = self.window.clone();
        let attempt = self.attempt.clone();
        let retry = language("Retry", "Повторить");
        let edit = super::close_and_edit_label();
        let generation = self.generation.get();
        let (kind, buttons) = failure.dialog_controls(MessageDialogButtons::YesNoCancelCustom(
            retry.into(),
            edit.into(),
            language("Close", "Закрыть").into(),
        ));
        self.window
            .dialog()
            .message(failure.message())
            .title(origin(&self.own))
            .parent(&self.window)
            .kind(kind)
            .buttons(buttons)
            .show_with_result(move |result| {
                let handle = window.clone();
                let _ = window.run_on_main_thread(move || {
                    if let Some(remote) = current().filter(|remote| {
                        Arc::ptr_eq(&remote.attempt, &attempt)
                            && remote.generation.get() == generation
                            && !remote.attempt.load(Ordering::Acquire)
                    }) {
                        let action = match result {
                            MessageDialogResult::Custom(label) => label,
                            MessageDialogResult::Yes => retry.into(),
                            MessageDialogResult::No => edit.into(),
                            _ => String::new(),
                        };
                        if action == retry {
                            remote.begin();
                        } else if action == edit {
                            if let Err(failure) = super::edit_failed_address(&handle, &remote.own) {
                                remote.show_load_error(failure);
                            }
                        } else {
                            let _ = handle.close();
                        }
                    }
                });
            });
    }
}

impl Drop for RemoteWindow {
    fn drop(&mut self) {
        if let Some(task) = self.probing.get_mut().take() {
            task.abort();
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn begin_quit() -> Option<Box<dyn FnOnce() + Send>> {
    let remote = current()?;
    remote.player.begin_quit(remote.bridge.begin_close())
}

#[cfg(target_os = "macos")]
pub(crate) fn finish_on_quit() {
    if let Some(wait) = begin_quit() {
        wait();
    }
}
