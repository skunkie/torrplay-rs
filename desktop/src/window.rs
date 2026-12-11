// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The window around the client's page, the same in both editions: what stays in it,
//! where downloads go, and how dropped and named files reach the page.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context;
use tauri::webview::{DownloadEvent, PageLoadEvent};
use tauri::{
    AppHandle, DragDropEvent, Manager, Url, WebviewEvent, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;

use crate::opening::{self, Request};

/// The label of the application's one window.
pub const MAIN_WINDOW: &str = "main";

pub(crate) fn locale() -> Option<String> {
    if let Some(locale) = crate::client_language::current() {
        return Some(locale.to_owned());
    }
    sys_locale::get_locale()
}

#[cfg(windows)]
const HELP_REQUEST_PATH: &str = "/__torrplay_desktop/help";

#[cfg(windows)]
fn help_shortcut_script(help_url: &Url) -> String {
    format!(
        "(() => {{\n{}\ninstallHelpShortcut({});\n}})();",
        include_str!("help-shortcut.js"),
        serde_json::json!(help_url.as_str()),
    )
}

/// Preserve an explicit listener address and use IPv4 loopback for a wildcard.
/// A stable origin keeps the page's stored sign-in and language across runs.
pub fn window_url(listening: SocketAddr) -> anyhow::Result<Url> {
    let ip = match listening.ip() {
        ip if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        ip => ip,
    };
    Url::parse(&format!(
        "http://{}/",
        SocketAddr::new(ip, listening.port())
    ))
    .context("the listener's address as a URL")
}

/// What to do with a navigation in the window.
#[derive(Debug, PartialEq, Eq)]
enum Navigation {
    /// Follow it in the window.
    Stay,
    /// Hand it to the system, such as Stremio for its own links.
    Outside,
    /// Ignore it: nothing in the client leads there.
    Refuse,
}

/// Only the application's own pages, and what a page makes for itself, stay in the
/// window, so that nothing else runs with the application's origin.
fn navigation(url: &Url, own: &Url) -> Navigation {
    match url.scheme() {
        "about" | "blob" | "data" => Navigation::Stay,
        _ if url.origin() == own.origin() => Navigation::Stay,
        "http" | "https" | "magnet" | "stremio" => Navigation::Outside,
        _ => Navigation::Refuse,
    }
}

/// `name` in `directory`, numbered like a browser's downloads if it is taken.
fn unused_path(directory: &Path, name: &str) -> PathBuf {
    let candidate = directory.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let name = Path::new(name);
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let extension = name
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    (1u32..)
        .map(|number| directory.join(format!("{stem} ({number}){extension}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or(candidate)
}

/// Says that a download failed, since the page has already finished its part and
/// someone may otherwise think they have the file.
fn notify_download_failed(app: &AppHandle) {
    app.dialog()
        .message(notice_text(
            Notice::DownloadFailed,
            crate::window::locale().as_deref(),
        ))
        .kind(MessageDialogKind::Error)
        .show(|_| {});
}

/// Sends a download to the system's downloads directory, which a page's link has no
/// way to choose here, and shows the file when it is done.
fn handle_download(app: &AppHandle, event: DownloadEvent<'_>) -> bool {
    match event {
        DownloadEvent::Requested { destination, .. } => {
            let name = destination.file_name().map_or_else(
                || "download".into(),
                |name| name.to_string_lossy().into_owned(),
            );
            // A system without configured user directories names none.
            let directory = app
                .path()
                .download_dir()
                .or_else(|_| app.path().home_dir().map(|home| home.join("Downloads")));
            match directory {
                Ok(directory) => {
                    if let Err(error) = std::fs::create_dir_all(&directory) {
                        tracing::warn!(%error, "the downloads directory cannot be created");
                    }
                    *destination = unused_path(&directory, &name);
                    true
                }
                Err(error) => {
                    tracing::error!(%error, "no downloads directory");
                    notify_download_failed(app);
                    false
                }
            }
        }
        DownloadEvent::Finished { path, success, .. } => {
            if success {
                if let Some(path) = path {
                    tracing::info!(path = %path.display(), "a download finished");
                    // On its own thread, since this runs on the window's and it waits for
                    // the file manager to answer.
                    let app = app.clone();
                    std::thread::spawn(move || {
                        if let Err(error) = app.opener().reveal_item_in_dir(&path) {
                            tracing::warn!(%error, "the download cannot be shown");
                        }
                    });
                }
            } else {
                tracing::warn!("a download failed");
                notify_download_failed(app);
            }
            true
        }
        _ => true,
    }
}

/// Reads `request` off the window thread, then schedules delivery to the local page.
/// Report an unreadable file to the user who opened it.
pub fn open_request(app: &AppHandle, request: Request) {
    let app = app.clone();
    std::thread::spawn(move || match opening::delivery_script(&request) {
        Ok(script) => {
            let handle = app.clone();
            if let Err(error) =
                app.run_on_main_thread(move || handle.state::<Pages>().deliver(&handle, script))
            {
                tracing::warn!(%error, "the page cannot be handed what was opened");
            }
        }
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "a torrent file cannot be opened");
            app.dialog()
                .message(format!("{error:#}"))
                .title(notice_text(
                    Notice::FileNotOpened,
                    crate::window::locale().as_deref(),
                ))
                .kind(MessageDialogKind::Error)
                .show(|_| {});
        }
    });
}

/// Follows a file dragged over the window. The application's handler is what gives real
/// paths on every system; the page gets none from a drag on some of them.
fn handle_drag(app: &AppHandle, window: &WebviewWindow, drag: &DragDropEvent) {
    let dragging = |active| {
        if let Err(error) = window.eval(opening::dragging_script(active)) {
            tracing::warn!(%error, "the page cannot be told of a drag");
        }
    };
    match drag {
        DragDropEvent::Enter { paths, .. } => {
            dragging(paths.iter().any(|path| opening::is_torrent_file(path)));
        }
        DragDropEvent::Leave => dragging(false),
        DragDropEvent::Drop { paths, .. } => {
            dragging(false);
            if let Some(request) = opening::dropped_request(paths) {
                open_request(app, request);
            }
        }
        _ => {}
    }
}

/// Exposes local desktop commands only to the app's own top-level page.
fn local_page_script(own: &Url) -> String {
    format!(
        "if (window === window.top && location.origin === {}) {{
            Object.defineProperty(window, '__TORRPLAY_SET_LANGUAGE__', {{
                value: (locale) => window.__TAURI_INTERNALS__.invoke('set_client_language', {{ locale }})
                    .catch(() => console.warn('Could not synchronize the desktop language'))
            }});
            Object.defineProperty(window, '__TORRPLAY_PICK_TORRENT__', {{
                value: (filterName) => {{
                    if (!navigator.userActivation?.isActive) throw new Error('File picking requires user activation');
                    return window.__TAURI_INTERNALS__.invoke('pick_torrent_file', {{ filterName }});
                }}
            }});
        }}",
        serde_json::json!(own.origin().ascii_serialization()),
    )
}

/// Opens the window on `own`, the server's loopback page.
pub fn open_window(app: &AppHandle, own: Url) -> anyhow::Result<()> {
    app.add_capability(
        serde_json::json!({
            "identifier": "desktop-local-page",
            "local": false,
            "remote": { "urls": [format!("{}/*", own.origin().ascii_serialization())] },
            "windows": [MAIN_WINDOW],
            "permissions": ["allow-pick-torrent-file", "allow-set-client-language"]
        })
        .to_string()
        .as_str(),
    )?;
    let opener = app.clone();
    let saver = app.clone();
    #[cfg(windows)]
    let help_url = own.join(HELP_REQUEST_PATH)?;
    #[cfg(windows)]
    let help_script = help_shortcut_script(&help_url);
    // Installing GTK's title bar can recreate the native window. Start loading
    // the application only after that is done.
    #[cfg(target_os = "linux")]
    let initial = Url::parse("about:blank")?;
    #[cfg(not(target_os = "linux"))]
    let initial = own.clone();
    let navigation_origin = own.clone();
    let page_origin = own.origin();
    let builder = WebviewWindowBuilder::new(app, MAIN_WINDOW, WebviewUrl::External(initial))
        .initialization_script(local_page_script(&own))
        // The product's name, so the client's window is named TorrPlay Client and the
        // application's TorrPlay.
        .title(&app.package_info().name)
        .inner_size(1280.0, 800.0)
        .min_inner_size(360.0, 480.0)
        .on_navigation(move |url| {
            // The window handles the help request without a server route or page load.
            #[cfg(windows)]
            if url == &help_url {
                crate::help::open_help(&opener);
                return false;
            }
            match navigation(url, &navigation_origin) {
                Navigation::Stay => true,
                Navigation::Outside => {
                    if let Err(error) = opener.opener().open_url(url.as_str(), None::<&str>) {
                        tracing::warn!(%error, scheme = url.scheme(), "a link cannot be opened");
                    }
                    false
                }
                Navigation::Refuse => {
                    tracing::warn!(scheme = url.scheme(), "a navigation was refused");
                    false
                }
            }
        })
        .on_download(move |_, event| handle_download(&saver, event))
        .on_page_load(move |window, payload| {
            let app = window.app_handle();
            let loaded = matches!(payload.event(), PageLoadEvent::Finished)
                && payload.url().origin() == page_origin;
            #[cfg(any(
                all(
                    feature = "engine",
                    any(target_os = "linux", target_os = "macos", windows)
                ),
                feature = "service-player"
            ))]
            if loaded && let Some(players) = crate::player_choice::NativePlayers::current(app) {
                players.prepare_watch_document(&window);
            }
            app.state::<Pages>().page_loaded(&window, loaded);
        });
    #[cfg(windows)]
    let builder = builder.initialization_script(help_script);
    #[cfg(all(
        feature = "remote-ipc-smoke",
        any(
            all(target_os = "macos", feature = "engine"),
            all(windows, feature = "client")
        )
    ))]
    let builder = builder.initialization_script(crate::remote::storage_smoke_script(&own, "local"));
    #[cfg(any(
        all(
            feature = "engine",
            any(target_os = "linux", target_os = "macos", windows)
        ),
        feature = "service-player"
    ))]
    let builder = match crate::player_choice::NativePlayers::for_window(app, &own) {
        Some(players) => builder.initialization_script(players.initialization_script()),
        None => builder,
    };
    #[cfg(all(windows, feature = "client"))]
    let builder = builder.menu(crate::remote::windows_menu(app, None)?);
    #[cfg(target_os = "linux")]
    // GTK attaches the title bar before showing the window.
    let builder = builder.visible(false);
    let window = builder.build().context("opening the window")?;
    let handle = app.clone();
    window.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            handle.state::<Pages>().closed();
        }
    });

    let dragged = window.clone();
    let handle = app.clone();
    // Child WebViews deliver drag and drop events to the WebView listener.
    window.on_webview_event(move |event| {
        if let WebviewEvent::DragDrop(drag) = event {
            handle_drag(&handle, &dragged, drag);
        }
    });
    #[cfg(target_os = "linux")]
    {
        let main_window = window.clone();
        window.with_webview(move |webview| {
            if let Err(error) = crate::linux_title_bar::install(&main_window, &webview.inner()) {
                tracing::warn!(%error, "could not install the title bar");
            }
            let opened = main_window
                .navigate(own)
                .context("loading the application page")
                .and_then(|()| main_window.show().context("showing the window"));
            if let Err(error) = opened {
                #[cfg(feature = "engine")]
                crate::application::window_failed(main_window.app_handle(), error);
                #[cfg(feature = "client")]
                {
                    tracing::error!(%error, "could not open the client window");
                    main_window.app_handle().exit(1);
                }
            }
        })?;
    }
    Ok(())
}

/// Something to tell the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    #[cfg(feature = "engine")]
    CouldNotStart,
    #[cfg(feature = "engine")]
    StoppedWorking,
    #[cfg(feature = "client")]
    ServiceNotAnswering,
    #[cfg(feature = "client")]
    ClientCouldNotStart,
    #[cfg(feature = "client")]
    NotTheService,
    DownloadFailed,
    FileNotOpened,
}

/// `notice` in `locale`, like `ru-RU`. A failure's reason under it stays in the logs'
/// English.
pub fn notice_text(notice: Notice, locale: Option<&str>) -> &'static str {
    let russian = locale.is_some_and(|locale| locale.starts_with("ru"));
    match (notice, russian) {
        #[cfg(feature = "engine")]
        (Notice::CouldNotStart, false) => "TorrPlay could not start",
        #[cfg(feature = "engine")]
        (Notice::CouldNotStart, true) => "Не удалось запустить TorrPlay",
        #[cfg(feature = "engine")]
        (Notice::StoppedWorking, false) => "TorrPlay stopped working",
        #[cfg(feature = "engine")]
        (Notice::StoppedWorking, true) => "TorrPlay перестал работать",
        #[cfg(feature = "client")]
        (Notice::ServiceNotAnswering, false) => "The TorrPlay service does not answer",
        #[cfg(feature = "client")]
        (Notice::ServiceNotAnswering, true) => "Служба TorrPlay не отвечает",
        #[cfg(feature = "client")]
        (Notice::ClientCouldNotStart, false) => "The TorrPlay client could not start",
        #[cfg(feature = "client")]
        (Notice::ClientCouldNotStart, true) => "Не удалось запустить клиент TorrPlay",
        #[cfg(feature = "client")]
        (Notice::NotTheService, false) => {
            "Another program answers at the TorrPlay service's address"
        }
        #[cfg(feature = "client")]
        (Notice::NotTheService, true) => "По адресу службы TorrPlay отвечает другая программа",
        (Notice::DownloadFailed, false) => "The file could not be saved",
        (Notice::DownloadFailed, true) => "Не удалось сохранить файл",
        (Notice::FileNotOpened, false) => "The file could not be opened",
        (Notice::FileNotOpened, true) => "Не удалось открыть файл",
    }
}

/// What the page has yet to be handed, shared by the window and whatever opens files.
#[derive(Default)]
pub struct Pages {
    delivery: Mutex<Delivery>,
}

/// Whether the page can run scripts yet, and the one waiting until it can: the page
/// opens only the newest of what it is handed, so only that waits.
#[derive(Default)]
struct Delivery {
    loaded: bool,
    waiting: Option<String>,
}

impl Pages {
    /// Runs `script` in the page, or once it has loaded.
    fn deliver(&self, app: &AppHandle, script: String) {
        let Ok(mut delivery) = self.delivery.lock() else {
            return;
        };
        if delivery.loaded
            && let Some(window) = app.get_webview_window(MAIN_WINDOW)
            && run_in_page(&window, &script)
        {
            delivery.waiting = None;
            return;
        }
        delivery.waiting = Some(script);
    }

    /// Notes whether the page has finished loading, running what waited if it has.
    pub fn page_loaded(&self, window: &WebviewWindow, loaded: bool) {
        let Ok(mut delivery) = self.delivery.lock() else {
            return;
        };
        delivery.loaded = loaded;
        if loaded
            && let Some(script) = &delivery.waiting
            && run_in_page(window, script)
        {
            delivery.waiting = None;
        }
    }

    fn closed(&self) {
        if let Ok(mut delivery) = self.delivery.lock() {
            delivery.loaded = false;
        }
    }
}

fn run_in_page(window: &WebviewWindow, script: &str) -> bool {
    match window.eval(script) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "the page cannot be handed what was opened");
            false
        }
    }
}

/// Brings the window forward, as a second launch does.
pub fn bring_forward(window: &WebviewWindow) {
    if let Err(error) = window.unminimize().and_then(|()| window.set_focus()) {
        tracing::warn!(%error, "the window cannot be brought forward");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    #[test]
    fn window_url_uses_loopback_for_an_unspecified_listener() {
        for (listening, expected) in [
            ("[::]:8642", "http://127.0.0.1:8642/"),
            ("0.0.0.0:8642", "http://127.0.0.1:8642/"),
            ("127.0.0.1:9000", "http://127.0.0.1:9000/"),
        ] {
            let address = listening
                .parse()
                .unwrap_or_else(|error| panic!("{listening}: {error}"));
            let opened = window_url(address).map(|url| url.to_string()).ok();
            assert_eq!(opened.as_deref(), Some(expected), "{listening}");
        }
    }

    #[test]
    fn navigation_keeps_only_the_applications_pages_in_the_window() {
        let own = url("http://127.0.0.1:8642/");
        for (target, expected) in [
            ("http://127.0.0.1:8642/library", Navigation::Stay),
            ("about:blank", Navigation::Stay),
            ("blob:http://127.0.0.1:8642/some-id", Navigation::Stay),
            ("data:text/plain,invented", Navigation::Stay),
            ("http://127.0.0.1:9000/", Navigation::Outside),
            ("https://example.invalid/", Navigation::Outside),
            (
                "stremio://127.0.0.1:8642/stremio/manifest.json",
                Navigation::Outside,
            ),
            ("magnet:?xt=urn:btih:0123", Navigation::Outside),
            ("file:///etc/hostname", Navigation::Refuse),
            ("smb://example.invalid/share", Navigation::Refuse),
        ] {
            assert_eq!(navigation(&url(target), &own), expected, "{target}");
        }
    }

    #[test]
    fn unused_path_numbers_a_taken_name() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path();
        assert_eq!(unused_path(path, "backup.tar"), path.join("backup.tar"));
        std::fs::write(path.join("backup.tar"), "")?;
        assert_eq!(unused_path(path, "backup.tar"), path.join("backup (1).tar"));
        std::fs::write(path.join("backup (1).tar"), "")?;
        assert_eq!(unused_path(path, "backup.tar"), path.join("backup (2).tar"));
        std::fs::write(path.join("notes"), "")?;
        assert_eq!(unused_path(path, "notes"), path.join("notes (1)"));
        Ok(())
    }

    #[test]
    fn notices_follow_the_selected_language() {
        for notice in [
            #[cfg(feature = "engine")]
            Notice::CouldNotStart,
            #[cfg(feature = "engine")]
            Notice::StoppedWorking,
            #[cfg(feature = "client")]
            Notice::ServiceNotAnswering,
            #[cfg(feature = "client")]
            Notice::ClientCouldNotStart,
            #[cfg(feature = "client")]
            Notice::NotTheService,
            Notice::DownloadFailed,
            Notice::FileNotOpened,
        ] {
            let english = notice_text(notice, Some("en-US"));
            assert_eq!(notice_text(notice, None), english);
            assert_eq!(notice_text(notice, Some("de-DE")), english);
            assert_ne!(notice_text(notice, Some("ru-RU")), english, "{notice:?}");
        }
    }
}
