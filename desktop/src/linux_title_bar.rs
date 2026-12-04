// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The native Linux title bar and its offline Help entry point.

#[cfg(feature = "engine")]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(feature = "engine")]
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_shell::ShellExt;

#[cfg(feature = "client")]
const CLIENT_HELP_PATH: &str = "/usr/share/doc/torrplay-client/help/index.html";

#[cfg(feature = "engine")]
static LIGHT_TITLE_BAR: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "engine")]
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
    Some(PathBuf::from(CLIENT_HELP_PATH))
}

pub(crate) fn packaged_help() -> Option<PathBuf> {
    packaged_help_candidate().filter(|path| {
        path.is_file()
            || (crate::help_viewer::preview_launchers()
                && std::env::var_os("APPDIR").is_none()
                && crate::help_viewer::preferred_guide_path(path).is_some())
    })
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

fn help_error_message(path: &Path, locale: Option<&str>) -> String {
    let russian = locale.is_some_and(|locale| locale.starts_with("ru"));
    let (_, title) = help_labels(locale);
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

pub(crate) fn install(
    window: &tauri::WebviewWindow,
    webview: &webkit2gtk::WebView,
) -> anyhow::Result<()> {
    use gtk::prelude::*;

    let native = window.gtk_window()?;
    let app = window.app_handle();
    let header = gtk::HeaderBar::builder()
        .title(&app.package_info().name)
        .has_subtitle(false)
        .show_close_button(true)
        .build();
    header.set_decoration_layout(Some(":minimize,maximize,close"));
    header.style_context().add_class("torrplay-title-bar");
    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&native) {
        let style = gtk::CssProvider::new();
        style.load_from_data(include_bytes!("linux-title-bar.css"))?;
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &style,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    if let Some(path) = packaged_help() {
        let locale = sys_locale::get_locale();
        let (title, label) = help_labels(locale.as_deref());
        let help = gtk::Button::with_label(title);
        help.set_valign(gtk::Align::Center);
        help.set_tooltip_text(Some(label));
        help.style_context().add_class("help");
        let app = app.clone();
        help.connect_clicked(move |_| open_help(&app, path.clone()));
        header.pack_start(&help);
    }
    native.set_titlebar(Some(&header));
    header.show_all();
    follow_title_bar_theme(webview, &header);
    Ok(())
}

fn follow_title_bar_theme(webview: &webkit2gtk::WebView, header: &gtk::HeaderBar) {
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
    // Only the isolated script can send these messages. They only affect the
    // title bar's appearance.
    for (message, light) in [
        ("torrplayTitleBarLight", true),
        ("torrplayTitleBarDark", false),
    ] {
        let header = header.downgrade();
        manager.connect_script_message_received(Some(message), move |_, _| {
            if let Some(header) = header.upgrade() {
                #[cfg(feature = "engine")]
                LIGHT_TITLE_BAR.store(light, Ordering::Relaxed);
                let style = header.style_context();
                if light {
                    style.add_class("light");
                } else {
                    style.remove_class("light");
                }
            }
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

async fn launch_help<R: tauri::Runtime>(
    app: &AppHandle<R>,
    opener: &Path,
    path: &Path,
) -> anyhow::Result<()> {
    // The shell plugin pipes standard streams. Disconnect the command and its
    // browser from those pipes so termination does not depend on browser I/O.
    let command = app
        .shell()
        .command("/bin/sh")
        .args(["-c", "exec \"$1\" \"$2\" </dev/null >/dev/null 2>&1", "sh"])
        .arg(opener)
        .arg(path);
    // xdg-open launches a host browser, which needs the host's libraries,
    // modules, and desktop files.
    #[cfg(feature = "engine")]
    let command = if let Some(appdir) = std::env::var_os("APPDIR") {
        command
            .current_dir("/")
            .env_clear()
            .envs(host_help_environment(
                Path::new(&appdir),
                std::env::vars_os(),
            )?)
    } else {
        command
    };
    let status = command.status().await.context("launching xdg-open")?;
    anyhow::ensure!(
        status.success(),
        "xdg-open failed with exit code {:?}",
        status.code()
    );
    Ok(())
}

#[cfg(feature = "engine")]
fn stage_appimage_help(source: &Path, home: &Path) -> anyhow::Result<PathBuf> {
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
async fn offer_staged_help(
    app: &AppHandle,
    path: &Path,
    language: crate::help_viewer::Language,
) -> bool {
    use crate::help_viewer::Language;
    use tauri_plugin_dialog::MessageDialogButtons;

    let (message, open, cancel) = match language {
        Language::English => (
            "Could not open the Help viewer. You can open this file in your browser.",
            "Open in browser",
            "Cancel",
        ),
        Language::Russian => (
            "Не удалось открыть окно справки. Этот файл можно открыть в браузере.",
            "Открыть в браузере",
            "Отмена",
        ),
    };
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
        #[cfg(feature = "engine")]
        let mut path = path;
        let preview = crate::help_viewer::preview_launchers();
        let result = async {
            #[cfg(feature = "engine")]
            if let Some(appdir) = std::env::var_os("APPDIR") {
                let source = path.clone();
                let home = app.path().home_dir()?;
                path = tauri::async_runtime::spawn_blocking(move || {
                    stage_appimage_help(&source, &home)
                })
                .await??;
                if preview {
                    let checksum = path
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|name| name.to_str())
                        .context("finding the staged Help checksum")?
                        .to_owned();
                    let environment =
                        host_help_environment(Path::new(&appdir), std::env::vars_os())?;
                    let retry = tauri::async_runtime::spawn_blocking(move || {
                        crate::help_launch::reenter(&checksum, environment)
                    })
                    .await?;
                    match retry {
                        Ok(()) => return Ok(()),
                        Err(error) => tracing::warn!(%error, "using the staged AppImage Help"),
                    }
                    let language = crate::help_viewer::preferred_language();
                    if let Some(fallback) = crate::help_viewer::recovery_path(&path, language) {
                        path = fallback;
                    }
                    if !offer_staged_help(&app, &path, language).await {
                        return Ok(());
                    }
                }
                return launch_help(&app, Path::new("xdg-open"), &path).await;
            }
            if preview {
                return crate::help_viewer::launch_preview();
            }
            // The opener can stay running until the HTML handler exits.
            launch_help(&app, Path::new("xdg-open"), &path).await
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(%error, path = %path.display(), "could not open offline help");
            let locale = sys_locale::get_locale();
            let (_, label) = help_labels(locale.as_deref());
            app.dialog()
                .message(help_error_message(&path, locale.as_deref()))
                .title(label)
                .kind(MessageDialogKind::Error)
                .show(|_| {});
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "engine")]
    #[test]
    fn application_help_opens_the_guide_in_each_package_root() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let launcher = directory.path().join("test opener");
        std::fs::write(&launcher, "#!/bin/sh\ncat -- \"$1\" > \"$0.opened\"\n")?;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700))?;
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_shell::init())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))?;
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
            tauri::async_runtime::block_on(launch_help(app.handle(), &launcher, &guide))?;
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
        let command = format!("Exec=xdg-open {CLIENT_HELP_PATH}");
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
        for locale in ["en-US", "ru-RU"] {
            assert!(help_error_message(&help, Some(locale)).ends_with(&help.display().to_string()));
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
        assert_eq!(help_error_message(&help, Some("en-US")), english);
        assert_eq!(help_error_message(&help, Some("ru-RU")), russian);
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
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_shell::init())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))?;
        let result = tauri::async_runtime::block_on(launch_help(app.handle(), &launcher, &help));
        assert!(matches!(result, Err(error) if error.to_string().contains("Some(7)")));
        Ok(())
    }
}
