// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The Windows and macOS shell. Remote content lives in a raw Wry view with
//! no IPC handler, registered application scheme, or Tauri WebView identity.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use tauri::{
    AppHandle, Manager, Url, Window, WindowBuilder, WindowEvent,
    menu::{Menu, MenuItem, Submenu},
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;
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
pub(super) use form::{connect_dialog, refresh_server_choices};
#[cfg(any(feature = "service-player", target_os = "macos"))]
pub(super) use form::{password, pick_profile};

const CONNECT: &str = "remote-connect";
const BROWSER: &str = "remote-browser";
const RETRY: &str = "remote-retry";
#[cfg(any(feature = "service-player", target_os = "macos"))]
const PLAY: &str = "remote-play";
#[cfg(windows)]
const HELP: &str = "remote-help";

thread_local! {
    static REMOTE: RefCell<Option<Rc<RemoteWindow>>> = const { RefCell::new(None) };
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
    awaiting_approval: Cell<bool>,
    browser_notice: Arc<AtomicBool>,
    probing: RefCell<Option<tokio::task::AbortHandle>>,
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    player: Arc<super::playback::Player>,
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    bridge: Arc<super::ipc::Bridge>,
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    play_item: Option<MenuItem<tauri::Wry>>,
}

fn current() -> Option<Rc<RemoteWindow>> {
    REMOTE.with_borrow(Clone::clone)
}

pub(super) fn retry_after_approval() {
    if let Some(remote) = current().filter(|remote| remote.awaiting_approval.get()) {
        remote.begin();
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
        .title(origin_from_window(window))
        .parent(window)
        .show(move |_| showing.store(false, Ordering::Release));
}

fn origin_from_window(window: &Window) -> String {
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

pub(crate) fn connection_menu(
    app: &AppHandle,
    menu: &Menu<tauri::Wry>,
    remote_controls: bool,
) -> tauri::Result<Option<MenuItem<tauri::Wry>>> {
    #[cfg(windows)]
    let submenu = Submenu::new(app, language("Menu", "Меню"), true)?;
    #[cfg(target_os = "macos")]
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
    #[cfg(windows)]
    if !remote_controls {
        submenu.append(&menu_item(app, CONNECT, connect_label(), true)?)?;
    }
    #[cfg(target_os = "macos")]
    {
        let item = menu_item(app, CONNECT, connect_label(), true)?;
        submenu.append(&item)?;
        app.manage(MacConnectionItem {
            item,
            remote: AtomicBool::new(false),
        });
    }
    #[cfg(any(feature = "service-player", target_os = "macos"))]
    let mut play = None;
    #[cfg(not(any(feature = "service-player", target_os = "macos")))]
    let play = None;
    if remote_controls {
        #[cfg(windows)]
        submenu.append(&menu_item(
            app,
            BROWSER,
            language("Open in browser", "Открыть в браузере"),
            true,
        )?)?;
        submenu.append(&menu_item(
            app,
            RETRY,
            language("Reconnect", "Подключиться заново"),
            true,
        )?)?;
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        if crate::player_choice::configured_player().is_some() {
            let item = menu_item(app, PLAY, super::playback::play_label(), false)?;
            submenu.append(&item)?;
            play = Some(item);
        }
    }
    #[cfg(windows)]
    {
        menu.append(&submenu)?;
        menu.append(&menu_item(app, HELP, language("Help", "Справка"), true)?)?;
    }
    Ok(play)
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
        BROWSER => {
            if require_approval(app, &remote.own).is_err() {
                super::show_connect(app);
            } else if app
                .opener()
                .open_url(remote.own.as_str(), None::<&str>)
                .is_err()
            {
                tell_browser(&remote.window);
            }
        }
        RETRY => remote.begin(),
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        PLAY => {
            #[cfg(target_os = "macos")]
            if !remote.window.is_focused().unwrap_or(false) {
                return;
            }
            remote.update_page();
            remote.player.play();
        }
        _ => {}
    }
}

#[cfg(windows)]
pub(crate) fn install_local_title_bar(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    let app = window.app_handle();
    let menu = Menu::new(app)?;
    connection_menu(app, &menu, false)?;
    let owner = window.as_ref().window();
    window.with_webview(move |view| {
        install_windows_title_bar(&owner, menu, view.controller());
        if let Err(error) = owner.show() {
            tracing::warn!(%error, "could not show the Windows client");
        }
    })
}

#[cfg(windows)]
fn install_windows_title_bar(
    window: &Window,
    menu: Menu<tauri::Wry>,
    controller: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller,
) {
    if let Err(error) = crate::windows_title_bar::install(window, &menu, controller) {
        tracing::warn!(%error, "could not install the Windows title bar");
        if let Err(error) = window.set_menu(menu) {
            tracing::warn!(%error, "could not install the Windows menu");
        }
    }
}

pub(super) fn open_window(app: &AppHandle, own: Url) -> Result<()> {
    let title = if own.scheme() == "http" {
        format!(
            "{} ({})",
            origin(&own),
            language("Unencrypted connection", "Соединение без шифрования")
        )
    } else {
        origin(&own)
    };
    let builder = WindowBuilder::new(app, LABEL)
        .title(title)
        .inner_size(1280.0, 800.0)
        .min_inner_size(360.0, 480.0)
        .visible(false);
    #[cfg(windows)]
    let (menu, play_item) = {
        let menu = Menu::new(app)?;
        let play_item = connection_menu(app, &menu, true)?;
        (menu, play_item)
    };
    #[cfg(target_os = "macos")]
    let play_item = app.state::<RemotePlayItem>().0.clone();
    let window = builder.build()?;
    let result = install(
        app,
        &window,
        own,
        play_item,
        #[cfg(windows)]
        menu,
    );
    if result.is_err() {
        let _ = window.destroy();
    }
    result
}

#[cfg(target_os = "macos")]
struct RemotePlayItem(Option<MenuItem<tauri::Wry>>);

#[cfg(target_os = "macos")]
struct MacConnectionItem {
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
pub(crate) fn install_app_menu(app: &AppHandle, menu: &Menu<tauri::Wry>) -> tauri::Result<()> {
    let play = connection_menu(app, menu, true)?;
    app.manage(RemotePlayItem(play));
    Ok(())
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
    play_item: Option<MenuItem<tauri::Wry>>,
    #[cfg(windows)] menu: Menu<tauri::Wry>,
) -> Result<()> {
    let view = build_view(window, &own)?;
    #[cfg(windows)]
    {
        use wry::WebViewExtWindows;
        install_windows_title_bar(window, menu, view.controller());
    }
    #[cfg(target_os = "macos")]
    let observer = macos::Observer::install(&view, window, own.clone())?;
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
        awaiting_approval: Cell::new(false),
        browser_notice: Arc::new(AtomicBool::new(false)),
        probing: RefCell::new(None),
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        play_item,
    });
    #[cfg(not(any(feature = "service-player", target_os = "macos")))]
    let _ = play_item;
    app.state::<WindowTarget>().opened(own)?;
    REMOTE.with_borrow_mut(|slot| *slot = Some(active.clone()));
    let handle = app.clone();
    window.on_window_event(move |event| {
        #[cfg(target_os = "macos")]
        if let WindowEvent::Focused(focused) = event
            && let Some(remote) = current()
        {
            if *focused {
                macos_connection_menu(&handle, true);
                remote.update_page();
            } else if let Some(item) = &remote.play_item {
                let _ = item.set_enabled(false);
            }
        }
        if let WindowEvent::CloseRequested { api: _api, .. } = event {
            handle.state::<WindowTarget>().closing();
            #[cfg(any(feature = "service-player", target_os = "macos"))]
            if current().is_some_and(|remote| remote.player.close()) {
                _api.prevent_close();
            }
        }
        if matches!(event, WindowEvent::Destroyed) {
            let remote = REMOTE.with_borrow_mut(|slot| slot.take());
            #[cfg(target_os = "macos")]
            macos_connection_menu(&handle, false);
            #[cfg(target_os = "macos")]
            if let Some(item) = remote.as_ref().and_then(|remote| remote.play_item.as_ref()) {
                let _ = item.set_enabled(false);
            }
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
        let generation = bridge.generation.load(Ordering::Acquire);
        let source = source.to_owned();
        let window = self.window.clone();
        tauri::async_runtime::spawn(async move {
            let result = bridge.command(message.command, generation).await;
            let Ok(script) = response_script(message.id, result) else {
                return;
            };
            let _ = window.run_on_main_thread(move || {
                if let Some(remote) =
                    current().filter(|remote| Arc::ptr_eq(&remote.bridge, &bridge))
                {
                    let _ = remote.with_view(|view| {
                        if view.url().is_ok_and(|url| url == source) {
                            let _ = view.evaluate_script(&script);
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
            use wry::WebViewExtWindows;
            if let Err(error) =
                crate::windows_title_bar::replace_controller(&self.window, view.controller())
            {
                tracing::warn!(%error, "could not resize the recreated Windows view");
            }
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
        self.awaiting_approval.set(false);
        self.waiting_for_page.set(false);
        self.navigating.set(false);
        #[cfg(windows)]
        self.navigation.set(None);
        let _ = self.with_view(|view| view.set_visible(false));
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        {
            self.player.observe(None);
            if let Some(item) = &self.play_item {
                let _ = item.set_enabled(false);
            }
        }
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
        self.update_page();
        true
    }

    fn navigation_canceled(&self) {
        if self.waiting_for_page.get() {
            self.navigation_finished(Err(Failure::Page));
        } else {
            self.navigating.set(false);
            self.update_page();
        }
    }

    fn navigation_finished(&self, result: Result<(), Failure>) {
        if self.waiting_for_page.get() {
            self.finish(result);
        } else if self.page_ready.get() && self.navigating.replace(false) {
            match result {
                Ok(()) => self.update_page(),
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
                self.update_page();
            }
            Err(failure) => self.show_load_error(failure),
        }
    }

    fn show_load_error(&self, failure: Failure) {
        let approval = failure == Failure::Approval;
        self.awaiting_approval.set(approval);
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
        self.update_page();
        let _ = self.with_view(|view| view.set_visible(false));
        let window = self.window.clone();
        let attempt = self.attempt.clone();
        let generation = self.generation.get();
        self.window
            .dialog()
            .message(failure.message())
            .title(origin(&self.own))
            .parent(&self.window)
            .kind(MessageDialogKind::Error)
            .buttons(MessageDialogButtons::OkCancelCustom(
                if approval {
                    connect_label()
                } else {
                    language("Retry", "Повторить")
                }
                .into(),
                language("Close", "Закрыть").into(),
            ))
            .show(move |retry| {
                let handle = window.clone();
                let _ = window.run_on_main_thread(move || {
                    if let Some(remote) = current().filter(|remote| {
                        Arc::ptr_eq(&remote.attempt, &attempt)
                            && remote.generation.get() == generation
                            && !remote.attempt.load(Ordering::Acquire)
                    }) {
                        if retry && approval {
                            super::show_connect(handle.app_handle());
                        } else if retry {
                            remote.begin();
                        } else {
                            let _ = handle.close();
                        }
                    }
                });
            });
    }

    fn update_page(&self) {
        #[cfg(any(feature = "service-player", target_os = "macos"))]
        {
            let page = if self.page_ready.get() && !self.navigating.get() {
                self.with_view(|view| view.url().ok().and_then(|uri| Url::parse(&uri).ok()))
                    .flatten()
            } else {
                None
            };
            let enabled = self.player.observe(page.as_ref());
            #[cfg(target_os = "macos")]
            let enabled = enabled && self.window.is_focused().unwrap_or(false);
            if let Some(item) = &self.play_item {
                let _ = item.set_enabled(enabled);
            }
        }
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
    current()?.player.begin_quit()
}

#[cfg(target_os = "macos")]
pub(crate) fn finish_on_quit() {
    if let Some(wait) = begin_quit() {
        wait();
    }
}
