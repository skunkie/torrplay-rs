// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The native Linux title bar and its offline Help entry point.

use std::cell::{Cell, RefCell};
#[cfg(feature = "engine")]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(any(feature = "engine", test))]
use anyhow::Context;
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

use crate::help_viewer::{Language, preferred_language};

#[cfg(feature = "client")]
const CLIENT_HELP_PATH: &str = "/usr/share/doc/torrplay-client/help/index.html";

static LIGHT_TITLE_BAR: AtomicBool = AtomicBool::new(false);

type ThemedWidget = (
    gtk::glib::WeakRef<gtk::Window>,
    gtk::glib::WeakRef<gtk::Widget>,
);

type LocalizedWidget = (gtk::glib::WeakRef<gtk::Widget>, Box<dyn Fn(&gtk::Widget)>);

thread_local! {
    static LOCALIZED: RefCell<Vec<LocalizedWidget>> = const { RefCell::new(Vec::new()) };
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
    static THEMED_WIDGETS: RefCell<Vec<ThemedWidget>> = const { RefCell::new(Vec::new()) };
}

#[cfg(any(feature = "engine", feature = "service-player"))]
pub(crate) fn player_title_bar_theme() -> &'static str {
    if LIGHT_TITLE_BAR.load(Ordering::Relaxed) {
        "light"
    } else {
        "dark"
    }
}

#[cfg(feature = "engine")]
fn application_help_candidate(executable: &Path) -> Option<PathBuf> {
    // Both the Debian installation and the AppImage put the executable in
    // usr/bin and the guide under the same usr directory.
    Some(
        executable
            .parent()?
            .parent()?
            .join("share/doc/torrplay/help/index.html"),
    )
}

#[cfg(feature = "engine")]
pub(crate) fn packaged_help_candidate() -> Option<PathBuf> {
    application_help_candidate(&std::env::current_exe().ok()?)
}

#[cfg(feature = "client")]
pub(crate) fn packaged_help_candidate() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok();
    Some(client_help_candidate(executable.as_deref()))
}

#[cfg(feature = "client")]
fn client_help_candidate(executable: Option<&Path>) -> PathBuf {
    executable
        .and_then(Path::parent)
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent)
        .map(|prefix| prefix.join("share/doc/torrplay-client/help/index.html"))
        .filter(|path| path.parent().is_some_and(Path::is_dir))
        .unwrap_or_else(|| PathBuf::from(CLIENT_HELP_PATH))
}

pub(crate) fn packaged_help() -> Option<PathBuf> {
    packaged_help_candidate().filter(|path| path.parent().is_some_and(Path::is_dir))
}

fn help_labels(locale: Option<&str>) -> (&'static str, &'static str) {
    #[cfg(feature = "client")]
    let (english, russian) = ("TorrPlay Client Help", "Справка по клиенту TorrPlay");
    #[cfg(feature = "engine")]
    let (english, russian) = ("TorrPlay Help", "Справка TorrPlay");
    if locale.is_some_and(|locale| locale.starts_with("ru")) {
        ("Справка", russian)
    } else {
        ("Help", english)
    }
}

fn help_error_message(path: &Path, language: Language) -> String {
    let russian = language == Language::Russian;
    let title = language.title();
    if !path.is_file() {
        return if russian {
            format!("{title} недоступна.")
        } else {
            format!("{title} is unavailable.")
        };
    }
    let path = path.display();
    if russian {
        format!("Не удалось открыть справку TorrPlay. Откройте этот файл в браузере:\n\n{path}")
    } else {
        format!("Could not open {title}. Open this file in your browser:\n\n{path}")
    }
}

// After GTK initializes, set both the Wayland program name and X11 class
// before the first window. Help's per-guide instance ID is not a launcher ID.
pub(crate) fn set_desktop_id(id: &str) {
    gtk::glib::set_prgname(Some(id));
    gtk::gdk::set_program_class(id);
}

pub(crate) fn install(
    window: &tauri::WebviewWindow,
    webview: &webkit2gtk::WebView,
) -> anyhow::Result<()> {
    let native = window.gtk_window()?;
    let app = window.app_handle();
    let header = gtk::HeaderBar::builder()
        .title(&app.package_info().name)
        .has_subtitle(false)
        .show_close_button(true)
        .build();
    #[cfg(feature = "client")]
    crate::remote::add_connection_menu(app, &native, &header)?;
    add_help_button(app, &header);
    install_header(&native, webview, &header)
}

pub(crate) fn install_help(
    window: &tauri::WebviewWindow,
    webview: &webkit2gtk::WebView,
    light: bool,
) -> anyhow::Result<()> {
    use gtk::prelude::*;

    let native = window.gtk_window()?;
    // GTK also updates the header when Help changes the window title.
    let header = gtk::HeaderBar::builder()
        .title(native.title().as_deref().unwrap_or_default())
        .has_subtitle(false)
        .show_close_button(true)
        .build();
    if light {
        native.style_context().add_class("torrplay-light");
    }
    install_header(&native, webview, &header)
}

fn install_header(
    native: &gtk::ApplicationWindow,
    webview: &webkit2gtk::WebView,
    header: &gtk::HeaderBar,
) -> anyhow::Result<()> {
    use gtk::prelude::*;

    style_title_bar(native, header)?;
    native.set_titlebar(Some(header));
    header.show_all();
    follow_title_bar_theme(webview, native.upcast_ref());
    Ok(())
}

pub(crate) fn style_title_bar(
    window: &gtk::ApplicationWindow,
    header: &gtk::HeaderBar,
) -> anyhow::Result<()> {
    use gtk::prelude::*;

    // A 512px RGBA icon exceeds the standard X11 request size. Keep a
    // smaller embedded fallback for shells that don't match desktop files.
    if let Some(icon) = window.icon()
        && icon.width() > 128
        && let Some(small) = icon.scale_simple(128, 128, gtk::gdk_pixbuf::InterpType::Bilinear)
    {
        window.set_icon(Some(&small));
    }
    header.set_decoration_layout(Some(":minimize,maximize,close"));
    style_widget(
        window.upcast_ref(),
        header.upcast_ref(),
        "torrplay-title-bar",
    )
}

#[cfg(feature = "client")]
pub(crate) fn set_address_tooltip(
    window: &gtk::ApplicationWindow,
    header: &gtk::HeaderBar,
    address: &str,
) -> anyhow::Result<()> {
    use gtk::prelude::*;

    // GTK shares its default tooltip across windows with potentially different themes.
    let popup = gtk::Window::builder()
        .type_(gtk::WindowType::Popup)
        .type_hint(gtk::gdk::WindowTypeHint::Tooltip)
        .transient_for(window)
        .destroy_with_parent(true)
        .accept_focus(false)
        .build();
    style_widget(
        window.upcast_ref(),
        popup.upcast_ref(),
        "torrplay-address-tooltip",
    )?;
    if let Some(screen) = GtkWindowExt::screen(&popup)
        && screen.is_composited()
        && let Some(visual) = screen.rgba_visual()
    {
        popup.set_visual(Some(&visual));
        popup.style_context().add_class("rounded");
    }
    let label = gtk::Label::new(Some(address));
    popup.add(&label);
    label.show();
    header.set_tooltip_text(Some(address));
    header.set_tooltip_window(Some(&popup));
    Ok(())
}

#[cfg(feature = "client")]
pub(crate) fn style_connection_dialog(dialog: &gtk::Dialog, title: &str) -> anyhow::Result<()> {
    use gtk::prelude::*;

    style_widget(
        dialog.upcast_ref(),
        dialog.upcast_ref(),
        "torrplay-connection-dialog",
    )?;
    let header = gtk::HeaderBar::builder()
        .title(title)
        .has_subtitle(false)
        .show_close_button(true)
        .decoration_layout(":close")
        .build();
    style_widget(
        dialog.upcast_ref(),
        header.upcast_ref(),
        "torrplay-title-bar",
    )?;
    dialog.set_titlebar(Some(&header));
    header.show_all();
    Ok(())
}

pub(crate) fn style_widget(
    window: &gtk::Window,
    widget: &gtk::Widget,
    class: &str,
) -> anyhow::Result<()> {
    use gtk::prelude::*;

    let owner = window.transient_for().unwrap_or_else(|| window.clone());
    let style = widget.style_context();
    style.add_class(class);
    if owner.style_context().has_class("torrplay-light") {
        style.add_class("light");
    }
    if !STYLE_INSTALLED.get()
        && let Some(screen) = gtk::prelude::GtkWindowExt::screen(window)
    {
        let provider = gtk::CssProvider::new();
        provider.load_from_data(include_bytes!("linux-title-bar.css"))?;
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        STYLE_INSTALLED.set(true);
    }
    THEMED_WIDGETS.with_borrow_mut(|widgets| {
        widgets.retain(|(owner, widget)| owner.upgrade().is_some() && widget.upgrade().is_some());
        widgets.push((owner.downgrade(), widget.downgrade()));
    });
    Ok(())
}

// GTK widgets belong to the UI thread. Keep only weak references so closing
// and reopening either window releases its controls.
pub(crate) fn localize<W: gtk::prelude::IsA<gtk::Widget>>(
    widget: &W,
    update: impl Fn(&W) + 'static,
) {
    use gtk::prelude::*;

    update(widget);
    LOCALIZED.with_borrow_mut(|bindings| {
        bindings.retain(|(widget, _)| widget.upgrade().is_some());
        bindings.push((
            widget.upcast_ref::<gtk::Widget>().downgrade(),
            Box::new(move |widget| {
                if let Some(widget) = widget.downcast_ref::<W>() {
                    update(widget);
                }
            }),
        ));
    });
}

pub(crate) fn refresh_language() {
    LOCALIZED.with_borrow(|bindings| {
        for (widget, update) in bindings {
            if let Some(widget) = widget.upgrade() {
                update(&widget);
            }
        }
    });
}

pub(crate) fn add_help_button(app: &tauri::AppHandle, header: &gtk::HeaderBar) {
    use gtk::prelude::*;

    let Some(path) = packaged_help() else { return };
    let help = gtk::Button::new();
    localize(&help, |help| {
        let (title, label) = help_labels(crate::window::locale().as_deref());
        help.set_label(title);
        help.set_tooltip_text(Some(label));
    });
    help.set_valign(gtk::Align::Center);
    help.style_context().add_class("action");
    let app = app.clone();
    help.connect_clicked(move |_| open_help(&app, path.clone()));
    header.pack_start(&help);
}

pub(crate) fn follow_title_bar_theme(webview: &webkit2gtk::WebView, window: &gtk::Window) {
    use gtk::prelude::*;
    use webkit2gtk::{
        UserContentInjectedFrames, UserContentManagerExt, UserScript, UserScriptInjectionTime,
        WebViewExt,
    };

    const WORLD: &str = "torrplay-title-bar";
    const SCRIPT: &str = include_str!("linux-title-bar.js");
    let Some(manager) = webview.user_content_manager() else {
        tracing::warn!("could not follow the web theme in the title bar");
        return;
    };
    window.connect_is_active_notify(|window| {
        if window.is_active() {
            LIGHT_TITLE_BAR.store(
                window.style_context().has_class("torrplay-light"),
                Ordering::Relaxed,
            );
        }
    });
    // Only the isolated script can send these messages. They only affect the
    // title bar's appearance.
    for (message, light) in [
        ("torrplayTitleBarLight", true),
        ("torrplayTitleBarDark", false),
    ] {
        let window = window.downgrade();
        manager.connect_script_message_received(Some(message), move |_, _| {
            let Some(window) = window.upgrade() else {
                return;
            };
            let style = window.style_context();
            if light {
                style.add_class("torrplay-light");
            } else {
                style.remove_class("torrplay-light");
            }
            if window.is_active() {
                LIGHT_TITLE_BAR.store(light, Ordering::Relaxed);
            }
            THEMED_WIDGETS.with_borrow(|widgets| {
                for (owner, widget) in widgets {
                    if owner.upgrade().as_ref() == Some(&window)
                        && let Some(widget) = widget.upgrade()
                    {
                        let style = widget.style_context();
                        if light {
                            style.add_class("light");
                        } else {
                            style.remove_class("light");
                        }
                    }
                }
            });
        });
        if !manager.register_script_message_handler_in_world(message, WORLD) {
            tracing::warn!("could not follow the web theme in the title bar");
            return;
        }
    }
    manager.add_script(&UserScript::for_world(
        SCRIPT,
        UserContentInjectedFrames::TopFrame,
        UserScriptInjectionTime::End,
        WORLD,
        &[],
        &[],
    ));
    // The first document may already have loaded before the script was added.
    webview.evaluate_javascript(
        SCRIPT,
        Some(WORLD),
        None,
        None::<&gtk::gio::Cancellable>,
        |_| {},
    );
}

#[cfg(any(feature = "engine", test))]
fn launch_help(mut command: std::process::Command) -> anyhow::Result<()> {
    use std::process::Stdio;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    command
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("help-browser-launcher".into())
        .spawn(move || {
            let _ = sender.send(command.status());
        })?;
    // Some xdg-open handlers stay in the foreground until the browser exits.
    // Look for a launch failure without keeping Help open for that lifetime.
    match receiver.recv_timeout(Duration::from_secs(2)) {
        Ok(result) => {
            let status = result.context("launching xdg-open")?;
            anyhow::ensure!(status.success(), "xdg-open failed with {status}");
            Ok(())
        }
        Err(RecvTimeoutError::Timeout) => Ok(()),
        Err(error) => Err(error).context("waiting for xdg-open"),
    }
}

#[cfg(feature = "engine")]
#[allow(unsafe_code)]
pub(crate) fn open_staged_help(appdir: &Path, path: &Path) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;

    // Use the host's libraries, modules, and desktop files for xdg-open.
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(path)
        .env_clear()
        .envs(host_help_environment(appdir, std::env::vars_os())?);

    // AppImage's inherited mount and keepalive descriptors must reach the
    // viewer, but the host browser only needs the staged files. Snapshot the
    // open descriptors before forking so the child needn't allocate or use
    // the filesystem to find them.
    let mut descriptors = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").context("listing inherited descriptors")? {
        if let Some(fd) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            && fd > libc::STDERR_FILENO
        {
            descriptors.push(fd);
        }
    }
    // SAFETY: The callback uses only async-signal-safe fcntl and reads errno.
    // CLOEXEC preserves Rust's exec-error reporting pipe until exec succeeds.
    unsafe {
        command.pre_exec(move || {
            for &fd in &descriptors {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                    let error = std::io::Error::last_os_error();
                    // The directory iterator or another thread may have closed it.
                    if error.raw_os_error() != Some(libc::EBADF) {
                        return Err(error);
                    }
                }
            }
            Ok(())
        });
    }
    launch_help(command)
}

#[cfg(feature = "engine")]
pub(crate) fn stage_appimage_help(source: &Path, home: &Path) -> anyhow::Result<PathBuf> {
    let english = std::fs::read(source)?;
    let russian = std::fs::read(source.with_file_name("ru").join("index.html"))?;
    let checksum = crate::help_viewer::guide_checksum(&english, &russian)?;
    // A visible directory in the home folder is accessible to browsers with
    // a private /tmp or restricted access to hidden directories.
    let directory = home.join("TorrPlay Help");
    std::fs::create_dir_all(&directory)?;
    let pair = directory.join(checksum);
    let copy = tempfile::tempdir_in(&directory)?;
    std::fs::create_dir(copy.path().join("ru"))?;
    std::fs::write(copy.path().join("index.html"), &english)?;
    std::fs::write(copy.path().join("ru/index.html"), &russian)?;
    if let Err(error) = std::fs::rename(copy.path(), &pair) {
        // Another launch may have published the same complete pair.
        if !std::fs::symlink_metadata(&pair).is_ok_and(|metadata| metadata.is_dir())
            || std::fs::read(pair.join("index.html"))? != english
            || std::fs::read(pair.join("ru/index.html"))? != russian
        {
            return Err(error).context("publishing the offline guides");
        }
    }
    Ok(pair.join("index.html"))
}

#[cfg(feature = "engine")]
fn host_help_environment(
    appdir: &Path,
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<Vec<(OsString, OsString)>, std::env::JoinPathsError> {
    let mut environment = Vec::new();
    for (name, mut value) in variables {
        // AppRun and its GTK and GStreamer hooks configure module, plugin,
        // and interpreter discovery. Keep preexisting paths outside the bundle.
        match name.to_str() {
            Some(
                "APPDIR"
                | "APPIMAGE"
                | "GTK_THEME"
                | "GST_REGISTRY_REUSE_PLUGIN_SCANNER"
                | "PYTHONDONTWRITEBYTECODE",
            ) => {
                continue;
            }
            // The pinned AppRun wrapper uses the original QT_PLUGIN_PATH as
            // the suffix in these overrides. Let host GStreamer use its defaults.
            Some("GST_PLUGIN_SYSTEM_PATH" | "GST_PLUGIN_SYSTEM_PATH_1_0") => continue,
            Some(
                "PATH"
                | "LD_LIBRARY_PATH"
                | "PYTHONPATH"
                | "PERLLIB"
                | "QT_PLUGIN_PATH"
                | "GI_TYPELIB_PATH"
                | "GTK_PATH"
                | "GST_PLUGIN_PATH"
                | "GST_PLUGIN_PATH_1_0"
                | "GST_PLUGIN_PATH_0_10"
                | "GST_PLUGIN_SYSTEM_PATH_0_10",
            ) => {
                value = std::env::join_paths(
                    std::env::split_paths(&value).filter(|path| !path.starts_with(appdir)),
                )?;
                if value.is_empty() {
                    continue;
                }
            }
            Some("XDG_DATA_DIRS") => {
                let bundle_share = appdir.join("usr/share");
                let mut paths = std::env::split_paths(&value).peekable();
                if paths.next_if(|path| path == &bundle_share).is_some() {
                    // AppRun and the GTK hook prepend the bundle's data
                    // directory. The hook also inserts /usr/share ahead of
                    // the original value, which may have been unset.
                    while paths.next_if(|path| path == &bundle_share).is_some() {}
                    let _ = paths.next_if(|path| path == Path::new("/usr/share"));
                }
                value = std::env::join_paths(
                    paths.filter(|path| path.is_absolute() && !path.starts_with(appdir)),
                )?;
                if value.is_empty() {
                    continue;
                }
            }
            Some(
                "PYTHONHOME"
                | "GIO_MODULE_DIR"
                | "GSETTINGS_SCHEMA_DIR"
                | "GTK_DATA_PREFIX"
                | "GTK_EXE_PREFIX"
                | "GTK_IM_MODULE_FILE"
                | "GDK_PIXBUF_MODULE_FILE"
                | "GST_PLUGIN_SCANNER"
                | "GST_PLUGIN_SCANNER_1_0"
                | "GST_PLUGIN_SCANNER_0_10"
                | "GST_PTP_HELPER"
                | "GST_PTP_HELPER_1_0"
                | "GST_PTP_HELPER_0_10",
            ) if Path::new(&value).starts_with(appdir) => continue,
            _ => (),
        }
        environment.push((name, value));
    }
    Ok(environment)
}

#[cfg(feature = "engine")]
async fn offer_staged_help(app: &AppHandle, path: &Path, language: Language) -> bool {
    use tauri_plugin_dialog::MessageDialogButtons;

    let message = match language {
        Language::English => {
            "Could not open the Help viewer. You can open this file in your browser."
        }
        Language::Russian => "Не удалось открыть окно справки. Этот файл можно открыть в браузере.",
    };
    let (open, cancel) = language.recovery_buttons();
    let (decision, confirmed) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(format!("{message}\n\n{}", path.display()))
        .title(language.title())
        .buttons(MessageDialogButtons::OkCancelCustom(
            open.into(),
            cancel.into(),
        ))
        .show(move |open| {
            let _ = decision.send(open);
        });
    confirmed.await.unwrap_or(false)
}

fn open_help(app: &AppHandle, path: PathBuf) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let language = preferred_language();
        #[cfg(feature = "engine")]
        let mut path = path;
        let result: anyhow::Result<()> = async {
            #[cfg(feature = "engine")]
            if let Some(appdir) = std::env::var_os("APPDIR") {
                let source = path.clone();
                let home = app.path().home_dir()?;
                path = tauri::async_runtime::spawn_blocking(move || {
                    stage_appimage_help(&source, &home)
                })
                .await??;
                let checksum = path
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    .context("finding the staged Help checksum")?
                    .to_owned();
                let environment = host_help_environment(Path::new(&appdir), std::env::vars_os())?;
                let retry = tauri::async_runtime::spawn_blocking(move || {
                    crate::help_launch::reenter(&checksum, environment)
                })
                .await?;
                match retry {
                    Ok(()) => return Ok(()),
                    Err(error) => tracing::warn!(%error, "using the staged AppImage Help"),
                }
                path = crate::help_viewer::recovery_path(&path, language)
                    .context("finding a readable staged Help guide")?;
                if !offer_staged_help(&app, &path, language).await {
                    return Ok(());
                }
                let guide = path.clone();
                return tauri::async_runtime::spawn_blocking(move || {
                    open_staged_help(Path::new(&appdir), &guide)
                })
                .await?;
            }
            if let Err(error) = crate::help_viewer::launch() {
                let recovery = path.clone();
                tracing::warn!(%error, "could not launch offline Help viewer");
                tauri::async_runtime::spawn_blocking(move || {
                    crate::help_viewer::show_recovery(Some(&recovery), language);
                })
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, path = %path.display(), "could not open offline help");
            app.dialog()
                .message(help_error_message(&path, language))
                .title(language.title())
                .kind(MessageDialogKind::Error)
                .show(|_| {});
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "client")]
    #[test]
    fn client_help_uses_the_guide_from_an_extracted_package() -> anyhow::Result<()> {
        let package = tempfile::tempdir()?;
        let usr = package.path().join("usr");
        let executable = usr.join("bin/torrplay-client");
        assert_eq!(
            client_help_candidate(Some(&executable)),
            Path::new(CLIENT_HELP_PATH)
        );
        let help = usr.join("share/doc/torrplay-client/help");
        std::fs::create_dir_all(&help)?;
        assert_eq!(
            client_help_candidate(Some(&executable)),
            help.join("index.html")
        );
        Ok(())
    }

    #[cfg(feature = "engine")]
    #[test]
    fn application_help_opens_the_guide_in_each_package_root() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let launcher = directory.path().join("test opener");
        std::fs::write(&launcher, "#!/bin/sh\ncat -- \"$1\" > \"$0.opened\"\n")?;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700))?;
        for layout in ["Debian root", "Mounted AppImage"] {
            let usr = directory.path().join(layout).join("usr");
            let executable = usr.join("bin/torrplay-desktop");
            let guide = usr.join("share/doc/torrplay/help/index.html");
            assert_eq!(
                application_help_candidate(&executable).filter(|path| path.is_file()),
                None,
                "{layout}"
            );
            std::fs::create_dir_all(usr.join("share/doc/torrplay/help"))?;
            std::fs::write(&guide, layout)?;
            assert_eq!(
                application_help_candidate(&executable)
                    .filter(|path| path.is_file())
                    .as_ref(),
                Some(&guide)
            );
            let mut command = std::process::Command::new(&launcher);
            command.arg(&guide);
            launch_help(command)?;
            assert_eq!(
                std::fs::read_to_string(directory.path().join("test opener.opened"))?,
                layout,
            );
        }
        Ok(())
    }

    #[cfg(feature = "engine")]
    #[test]
    fn appimage_help_copy_survives_removal_of_the_bundle() -> anyhow::Result<()> {
        let bundle = tempfile::tempdir()?;
        let source = bundle.path().join("index.html");
        let russian = bundle.path().join("ru/index.html");
        let home = tempfile::tempdir()?;
        std::fs::write(&source, "first offline guide")?;
        std::fs::create_dir(bundle.path().join("ru"))?;
        std::fs::write(&russian, "first Russian guide")?;
        let guide = stage_appimage_help(&source, home.path())?;
        assert!(guide.starts_with(home.path().join("TorrPlay Help")));
        assert_eq!(stage_appimage_help(&source, home.path())?, guide);

        std::fs::write(&russian, "updated Russian guide")?;
        let updated = stage_appimage_help(&source, home.path())?;
        assert_ne!(guide, updated);
        bundle.close()?;
        assert_eq!(std::fs::read_to_string(&guide)?, "first offline guide");
        assert_eq!(std::fs::read_to_string(&updated)?, "first offline guide");
        assert_eq!(
            std::fs::read_to_string(guide.with_file_name("ru").join("index.html"))?,
            "first Russian guide",
        );
        assert_eq!(
            std::fs::read_to_string(updated.with_file_name("ru").join("index.html"))?,
            "updated Russian guide",
        );
        Ok(())
    }

    #[cfg(feature = "engine")]
    #[test]
    fn appimage_help_launch_keeps_host_paths_and_discards_bundle_paths() -> anyhow::Result<()> {
        let appdir = Path::new("/tmp/.mount_torrplay");
        let variables = [
            ("APPDIR", "/tmp/.mount_torrplay"),
            ("APPIMAGE", "/home/user/TorrPlay.AppImage"),
            ("LD_LIBRARY_PATH", "/tmp/.mount_torrplay/usr/lib"),
            (
                "PATH",
                "/tmp/.mount_torrplay/usr/bin:/home/user/bin:/usr/bin",
            ),
            (
                "XDG_DATA_DIRS",
                "/tmp/.mount_torrplay/usr/share/:/tmp/.mount_torrplay/usr/share:/usr/share:/home/user/share:/usr/share",
            ),
            ("PYTHONHOME", "/tmp/.mount_torrplay/usr/"),
            ("PYTHONDONTWRITEBYTECODE", "1"),
            ("PYTHONPATH", "/tmp/.mount_torrplay/usr/share/pyshared:/home/user/python"),
            ("PERLLIB", "/tmp/.mount_torrplay/usr/share/perl5/:/tmp/.mount_torrplay/usr/lib/perl5/:"),
            ("QT_PLUGIN_PATH", "/tmp/.mount_torrplay/usr/lib/qt5/plugins/:/home/user/qt-plugins"),
            ("GTK_DATA_PREFIX", "/tmp/.mount_torrplay"),
            ("GTK_THEME", "Adwaita"),
            ("GTK_EXE_PREFIX", "/tmp/.mount_torrplay/usr"),
            (
                "GTK_PATH",
                "/tmp/.mount_torrplay/usr/lib/gtk-3.0:/usr/lib/gtk-3.0",
            ),
            (
                "GTK_IM_MODULE_FILE",
                "/tmp/.mount_torrplay/usr/lib/immodules.cache",
            ),
            (
                "GDK_PIXBUF_MODULE_FILE",
                "/tmp/.mount_torrplay/usr/lib/loaders.cache",
            ),
            ("GIO_MODULE_DIR", "/tmp/.mount_torrplay/usr/lib/gio/modules"),
            (
                "GSETTINGS_SCHEMA_DIR",
                "/tmp/.mount_torrplay/usr/share/glib-2.0/schemas",
            ),
            (
                "GI_TYPELIB_PATH",
                "/tmp/.mount_torrplay/usr/lib/girepository-1.0",
            ),
            (
                "GST_PLUGIN_SYSTEM_PATH",
                "/tmp/.mount_torrplay/usr/lib/gstreamer:/home/user/qt-plugins",
            ),
            (
                "GST_PLUGIN_SYSTEM_PATH_1_0",
                "/tmp/.mount_torrplay/usr/lib/gstreamer-1.0:/home/user/qt-plugins",
            ),
            (
                "GST_PLUGIN_PATH_1_0",
                "/tmp/.mount_torrplay/usr/lib/gstreamer-1.0:/home/user/plugins",
            ),
            (
                "GST_PLUGIN_SCANNER_1_0",
                "/tmp/.mount_torrplay/usr/libexec/gst-plugin-scanner",
            ),
            (
                "GST_PTP_HELPER_1_0",
                "/tmp/.mount_torrplay/usr/libexec/gst-ptp-helper",
            ),
            ("GST_REGISTRY_REUSE_PLUGIN_SCANNER", "no"),
            ("DISPLAY", ":0"),
        ]
        .map(|(name, value)| (name.into(), value.into()));
        assert_eq!(
            host_help_environment(appdir, variables)?,
            [
                ("PATH", "/home/user/bin:/usr/bin"),
                ("XDG_DATA_DIRS", "/home/user/share:/usr/share"),
                ("PYTHONPATH", "/home/user/python"),
                ("QT_PLUGIN_PATH", "/home/user/qt-plugins"),
                ("GTK_PATH", "/usr/lib/gtk-3.0"),
                ("GST_PLUGIN_PATH_1_0", "/home/user/plugins"),
                ("DISPLAY", ":0"),
            ]
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        );
        Ok(())
    }

    #[cfg(feature = "engine")]
    #[test]
    fn appimage_help_restores_the_default_desktop_entry_search_path() -> anyhow::Result<()> {
        let environment = host_help_environment(
            Path::new("/tmp/.mount_torrplay"),
            [(
                "XDG_DATA_DIRS".into(),
                "/tmp/.mount_torrplay/usr/share/:/tmp/.mount_torrplay/usr/share:/usr/share:".into(),
            )],
        )?;
        assert!(environment.is_empty());
        Ok(())
    }

    #[cfg(feature = "client")]
    #[test]
    fn the_help_button_and_applications_launcher_share_packaged_help() {
        let entry = include_str!("../../packaging/linux/org.torrplay.client.help.desktop");
        let command = "Exec=torrplay-client --offline-help";
        assert!(entry.lines().any(|line| line == command));
        for (locale, field) in [("en-US", "Name"), ("ru-RU", "Name[ru]")] {
            let (_, label) = help_labels(Some(locale));
            let name = format!("{field}={label}");
            assert!(entry.lines().any(|line| line == name));
        }
    }

    #[test]
    fn removed_help_is_reported_as_unavailable() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let help = directory.path().join("index.html");
        std::fs::write(&help, "offline help")?;
        for language in [Language::English, Language::Russian] {
            assert!(help_error_message(&help, language).ends_with(&help.display().to_string()));
        }
        std::fs::remove_file(&help)?;
        #[cfg(feature = "client")]
        let (english, russian) = (
            "TorrPlay Client Help is unavailable.",
            "Справка по клиенту TorrPlay недоступна.",
        );
        #[cfg(feature = "engine")]
        let (english, russian) = (
            "TorrPlay Help is unavailable.",
            "Справка TorrPlay недоступна.",
        );
        assert_eq!(help_error_message(&help, Language::English), english);
        assert_eq!(help_error_message(&help, Language::Russian), russian);
        Ok(())
    }

    #[test]
    fn a_delayed_help_launcher_failure_is_reported() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let help = directory.path().join("client help.html");
        std::fs::write(&help, "offline help")?;
        let launcher = directory.path().join("test launcher");
        std::fs::write(
            &launcher,
            "#!/bin/sh\ntest -f \"$1\" || exit 8\nsleep 0.4\nexit 7\n",
        )?;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700))?;
        let mut command = std::process::Command::new(&launcher);
        command.arg(&help);
        let result = launch_help(command);
        assert!(matches!(result, Err(error) if error.to_string().ends_with("exit status: 7")));
        Ok(())
    }
}
