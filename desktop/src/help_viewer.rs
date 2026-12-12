// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Help-only entry point. Resolve the guide before opening any application window.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use tauri::http::{Method, Response, StatusCode, header};
use tauri::webview::{NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindowBuilder};

#[cfg(target_os = "macos")]
use crate::help::macos_help_candidate as help_candidate;
#[cfg(target_os = "linux")]
use crate::linux_title_bar::packaged_help_candidate as help_candidate;

const SCHEME: &str = "torrplay-help";
const WINDOW: &str = "offline-help";
#[cfg(not(target_os = "macos"))]
const HELP_ICON: &[u8] = include_bytes!("../icons/help.png");
const ENGLISH_PATH: &str = "/index.html";
const RUSSIAN_PATH: &str = "/ru/index.html";

#[cfg(not(feature = "macos-help"))]
pub(crate) const USAGE_OPTION: &str =
    "  --offline-help  Open the offline Help viewer. Use as the only argument.";

#[cfg(target_os = "linux")]
const LINUX_HELP_DESKTOP_ID: &str = if cfg!(feature = "client") {
    "org.torrplay.client.help"
} else {
    "org.torrplay.desktop.help"
};

struct AppImageRequest {
    image: PathBuf,
    checksum: String,
    ready: PathBuf,
}

impl AppImageRequest {
    #[cfg(target_os = "linux")]
    fn parse(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> Option<Self> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStringExt;
        if arguments.next()?.as_os_str() != OsStr::new("--offline-help")
            || arguments.next()?.as_os_str() != OsStr::new("--appimage-help")
        {
            return None;
        }
        let decode_path = |value: std::ffi::OsString| {
            let value = URL_SAFE_NO_PAD.decode(value.to_str()?).ok()?;
            Some(PathBuf::from(std::ffi::OsString::from_vec(value)))
        };
        let image = decode_path(arguments.next()?)?;
        let checksum = arguments.next()?.into_string().ok()?;
        let ready = decode_path(arguments.next()?)?;
        (arguments.next().is_none()
            && image.is_absolute()
            && ready.is_absolute()
            && checksum.len() == 64
            && checksum.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(Self {
            image,
            checksum,
            ready,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn parse(_: impl Iterator<Item = std::ffi::OsString>) -> Option<Self> {
        None
    }
}

/// Pending launch acknowledgements until the first page finishes loading.
#[derive(Default)]
struct Readiness {
    loaded: bool,
    pending: Vec<PathBuf>,
}

fn acknowledge(path: &Path) -> std::io::Result<()> {
    std::fs::File::create_new(path).map(drop)
}

#[cfg(target_os = "macos")]
pub(crate) fn launch() -> anyhow::Result<()> {
    let bundle = crate::help::macos_help_bundle().context("finding the Help app bundle")?;
    // Launch the exact bundled copy. Start a new process so per-guide
    // instance detection can forward focus without selecting another install.
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-n", "-a"])
        .arg(bundle)
        .status()
        .context("opening the Help app bundle")?;
    anyhow::ensure!(
        status.success(),
        "opening the Help app bundle failed: {status}"
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn launch() -> anyhow::Result<()> {
    use std::process::{Command, Stdio};

    let mut viewer = Command::new(std::env::current_exe()?)
        .arg("--offline-help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the Help viewer")?;
    std::thread::spawn(move || {
        let _ = viewer.wait();
    });
    Ok(())
}

fn language_preference() -> Option<PathBuf> {
    dirs::config_dir().map(|path| path.join("org.torrplay.help/language"))
}

#[cfg(not(feature = "macos-help"))]
pub(crate) fn preferred_language() -> Language {
    Language::preferred(
        language_preference().as_deref(),
        sys_locale::get_locale().as_deref(),
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn guide_checksum(english: &[u8], russian: &[u8]) -> anyhow::Result<String> {
    use gtk::glib::{Checksum, ChecksumType};

    let mut checksum = Checksum::new(ChecksumType::Sha256).context("hashing offline Help")?;
    checksum.update(&(english.len() as u64).to_be_bytes());
    checksum.update(english);
    checksum.update(russian);
    checksum.string().context("hashing offline Help")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    English,
    Russian,
}

impl Language {
    fn from_path(path: &str) -> Option<Self> {
        match path {
            ENGLISH_PATH => Some(Self::English),
            RUSSIAN_PATH => Some(Self::Russian),
            _ => None,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::English => ENGLISH_PATH,
            Self::Russian => RUSSIAN_PATH,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::English => "en-US",
            Self::Russian => "ru",
        }
    }

    fn preferred(preference: Option<&Path>, system_locale: Option<&str>) -> Self {
        match preference
            .and_then(|path| std::fs::read_to_string(path).ok())
            .as_deref()
            .map(str::trim)
        {
            Some("en-US") => Self::English,
            Some("ru") => Self::Russian,
            _ if system_locale.and_then(|locale| locale.split(['-', '_']).next()) == Some("ru") => {
                Self::Russian
            }
            _ => Self::English,
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match (cfg!(feature = "client"), cfg!(windows), self) {
            (true, true, Self::English) => "TorrPlay Service Help",
            (true, true, Self::Russian) => "Справка по службе TorrPlay",
            (true, false, Self::English) => "TorrPlay Client Help",
            (true, false, Self::Russian) => "Справка по клиенту TorrPlay",
            (false, _, Self::English) => "TorrPlay Help",
            (false, _, Self::Russian) => "Справка TorrPlay",
        }
    }

    #[cfg(not(windows))]
    pub(crate) fn recovery_buttons(self) -> (&'static str, &'static str) {
        match self {
            Self::English => ("Open in browser", "Cancel"),
            Self::Russian => ("Открыть в браузере", "Отмена"),
        }
    }

    fn save(self, path: &Path) -> anyhow::Result<()> {
        let directory = path.parent().context("finding the Help config directory")?;
        std::fs::create_dir_all(directory)?;
        let mut preference = tempfile::NamedTempFile::new_in(directory)?;
        preference.write_all(self.tag().as_bytes())?;
        preference
            .persist(path)
            .context("saving the Help language")?;
        Ok(())
    }
}

struct Guide {
    directory: PathBuf,
    english: Vec<u8>,
    russian: Vec<u8>,
}

impl Guide {
    fn load(english: PathBuf) -> anyhow::Result<Self> {
        let directory = english.parent().context("finding the Help directory")?;
        #[cfg(windows)]
        let canonical_directory = directory
            .canonicalize()
            .context("resolving the Help directory")?;
        Ok(Self {
            #[cfg(windows)]
            directory: canonical_directory,
            #[cfg(not(windows))]
            directory: directory.to_owned(),
            english: std::fs::read(&english).context("reading English Help")?,
            russian: std::fs::read(directory.join("ru/index.html"))
                .context("reading Russian Help")?,
        })
    }

    fn identifier(&self, request: Option<&AppImageRequest>) -> String {
        let mut hasher = DefaultHasher::new();
        // Each AppImage invocation gets a new mount directory.
        #[cfg(target_os = "linux")]
        let image = std::env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .and_then(|path| path.canonicalize().ok());
        #[cfg(not(target_os = "linux"))]
        let image: Option<PathBuf> = None;
        request
            .map(|request| request.image.as_path())
            .or(image.as_deref())
            .unwrap_or(&self.directory)
            .hash(&mut hasher);
        #[cfg(target_os = "linux")]
        std::env::var_os("XDG_SESSION_ID")
            .or_else(|| std::env::var_os("WAYLAND_DISPLAY"))
            .or_else(|| std::env::var_os("DISPLAY"))
            .hash(&mut hasher);
        self.english.hash(&mut hasher);
        self.russian.hash(&mut hasher);
        format!("org.torrplay.help.guide{:016x}", hasher.finish())
    }

    fn html(&self, language: Language) -> Vec<u8> {
        match language {
            Language::English => self.english.clone(),
            Language::Russian => self.russian.clone(),
        }
    }
}

pub(crate) fn recovery_path(english: &Path, preferred: Language) -> Option<PathBuf> {
    let directory = english.parent()?;
    let alternate = match preferred {
        Language::English => Language::Russian,
        Language::Russian => Language::English,
    };
    [preferred, alternate]
        .into_iter()
        .map(|language| directory.join(&language.path()[1..]))
        .find(|path| {
            std::fs::File::open(path)
                .is_ok_and(|file| file.metadata().is_ok_and(|metadata| metadata.is_file()))
        })
}

fn recovery_message(language: Language, path: Option<&Path>) -> String {
    match (language, path) {
        (Language::English, Some(path)) => format!(
            "Could not open TorrPlay Help. Open this file in a browser:\n{}",
            path.display()
        ),
        (Language::Russian, Some(path)) => format!(
            "Не удалось открыть справку TorrPlay. Откройте этот файл в браузере:\n{}",
            path.display()
        ),
        (Language::English, None) => "Help is unavailable. Reinstall TorrPlay.".into(),
        (Language::Russian, None) => "Справка недоступна. Переустановите TorrPlay.".into(),
    }
}

pub(crate) fn show_recovery(english: Option<&Path>, language: Language) {
    #[cfg(all(target_os = "linux", feature = "engine"))]
    let staged = if let (Some(english), Some(_)) = (english, std::env::var_os("APPDIR")) {
        match dirs::home_dir()
            .context("finding the home directory for offline Help")
            .and_then(|home| crate::linux_title_bar::stage_appimage_help(english, &home))
        {
            Ok(path) => Some(path),
            Err(error) => {
                eprintln!("TorrPlay Help: {error:#}");
                None
            }
        }
    } else {
        None
    };
    #[cfg(all(target_os = "linux", feature = "engine"))]
    let english = if std::env::var_os("APPDIR").is_some() {
        staged.as_deref()
    } else {
        english
    };

    let path = english.and_then(|path| recovery_path(path, language));
    let dialog = || {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title(language.title())
            .set_description(recovery_message(language, path.as_deref()))
    };
    #[cfg(not(windows))]
    if let Some(path) = path.as_deref() {
        let (open, cancel) = language.recovery_buttons();
        let result = dialog()
            .set_buttons(rfd::MessageButtons::OkCancelCustom(
                open.into(),
                cancel.into(),
            ))
            .show();
        if result == rfd::MessageDialogResult::Custom(open.into()) {
            #[cfg(all(target_os = "linux", feature = "engine"))]
            let result = if let Some(appdir) = std::env::var_os("APPDIR") {
                crate::linux_title_bar::open_staged_help(Path::new(&appdir), path)
            } else {
                tauri_plugin_opener::open_path(path, None::<&str>).map_err(Into::into)
            };
            #[cfg(not(all(target_os = "linux", feature = "engine")))]
            let result = tauri_plugin_opener::open_path(path, None::<&str>);
            if let Err(error) = result {
                eprintln!("TorrPlay Help: {error:#}");
                dialog().show();
            }
        }
        return;
    }
    dialog().show();
}

fn navigation_language(url: &Url) -> Option<Language> {
    let local = (url.scheme() == SCHEME && url.host_str() == Some("localhost"))
        || (cfg!(windows)
            && url.scheme() == "http"
            && url.host_str() == Some("torrplay-help.localhost"));
    if local && url.port().is_none() && url.query().is_none() {
        Language::from_path(url.path())
    } else {
        None
    }
}

fn open_window(
    app: &AppHandle,
    preference: Option<PathBuf>,
    language: Language,
    request: Option<AppImageRequest>,
    readiness: Arc<Mutex<Readiness>>,
) -> anyhow::Result<()> {
    let url: Url = format!("{SCHEME}://localhost{}", language.path()).parse()?;
    let previous = Mutex::new(language);
    #[cfg(target_os = "linux")]
    let show_after_styling = request.is_none();
    // On GTK, installing the title bar can recreate the native window.
    #[cfg(target_os = "linux")]
    let initial = WebviewUrl::External("about:blank".parse()?);
    #[cfg(not(target_os = "linux"))]
    let initial = WebviewUrl::CustomProtocol(url);
    let window = WebviewWindowBuilder::new(app, WINDOW, initial)
        .title(language.title())
        .inner_size(1050.0, 780.0)
        .min_inner_size(360.0, 400.0)
        .visible(request.is_none() && !cfg!(any(windows, target_os = "linux")))
        .initialization_script(include_str!("help-viewer.js"))
        .on_navigation(|url| navigation_language(url).is_some())
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_page_load(move |window, event| {
            if event.event() == PageLoadEvent::Finished
                && let Some(language) = navigation_language(event.url())
            {
                let _ = window.set_title(language.title());
                if let Ok(mut state) = readiness.lock()
                    && !state.loaded
                {
                    if let Some(request) = &request {
                        // A vanished private directory means the requesting app canceled startup.
                        if !request.ready.parent().is_some_and(Path::is_dir)
                            || window.show().is_err()
                            || acknowledge(&request.ready).is_err()
                        {
                            window.app_handle().exit(1);
                            return;
                        }
                        let _ = window.set_focus();
                    }
                    state.loaded = true;
                    for path in state.pending.drain(..) {
                        let _ = acknowledge(&path);
                    }
                }
                if let Ok(mut previous) = previous.lock()
                    && *previous != language
                {
                    *previous = language;
                    if let Some(path) = &preference
                        && let Err(error) = language.save(path)
                    {
                        eprintln!("{error:#}");
                    }
                }
            }
        })
        .build()?;
    #[cfg(target_os = "linux")]
    {
        let help = window.clone();
        window.with_webview(move |platform| {
            use gtk::prelude::*;
            use javascriptcore::ValueExt;
            use webkit2gtk::WebViewExt;

            let webview = platform.inner();
            let view = webview.clone();
            // Read the same system preference as the guide before mapping the window.
            webview.evaluate_javascript(
                "matchMedia('(prefers-color-scheme: light)').matches",
                None,
                None,
                None::<&gtk::gio::Cancellable>,
                move |result| {
                    let styled =
                        result
                            .context("reading the initial Help theme")
                            .and_then(|value| {
                                crate::linux_title_bar::install_help(
                                    &help,
                                    &view,
                                    value.to_boolean(),
                                )
                            });
                    if let Err(error) = styled {
                        eprintln!("TorrPlay Help: {error:#}");
                    }
                    view.load_uri(url.as_str());
                    if show_after_styling {
                        match help.gtk_window() {
                            Ok(window) => window.show_all(),
                            Err(error) => {
                                eprintln!("TorrPlay Help: {error:#}");
                                help.app_handle().exit(1);
                            }
                        }
                    }
                },
            );
        })?;
    }
    #[cfg(windows)]
    {
        set_windows_large_icon(&window)?;
        if let Err(error) = windows_taskbar::set_identity(&window, language) {
            eprintln!("TorrPlay Help: {error:#}");
        }
        install_windows_find_shortcut(&window)?;
        window.show()?;
        let _ = window.set_focus();
    }
    drop(window);
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn window_icon() -> anyhow::Result<tauri::image::Image<'static>> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(HELP_ICON)).read_info()?;
    let size = reader
        .output_buffer_size()
        .context("invalid Help icon size")?;
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels)?;
    anyhow::ensure!(
        info.color_type == png::ColorType::Rgba && info.bit_depth == png::BitDepth::Eight,
        "the Help icon must be an 8-bit RGBA PNG"
    );
    pixels.truncate(info.buffer_size());
    Ok(tauri::image::Image::new_owned(
        pixels,
        info.width,
        info.height,
    ))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn set_windows_large_icon(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ICON_BIG, ICON_SMALL, SendMessageW, WM_GETICON, WM_SETICON,
    };

    let hwnd = window.hwnd()?.0;
    // SAFETY: The Help window is live on this thread, and Tauri owns its
    // title-bar icon for the lifetime of the window.
    unsafe {
        let icon = SendMessageW(hwnd, WM_GETICON, ICON_SMALL as usize, 0);
        if icon != 0 {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon);
        }
    }
    Ok(())
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_taskbar {
    use std::ffi::OsString;

    use anyhow::Context;
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, PROPERTYKEY, WPARAM},
            Storage::EnhancedStorage::{
                PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand,
                PKEY_AppUserModel_RelaunchDisplayNameResource,
                PKEY_AppUserModel_RelaunchIconResource,
            },
            System::{Com::StructuredStorage::PROPVARIANT, Variant::VT_LPWSTR},
            UI::{
                Shell::{
                    DefSubclassProc,
                    PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                    RemoveWindowSubclass, SHStrDupW, SetWindowSubclass,
                },
                WindowsAndMessaging::WM_DESTROY,
            },
        },
        core::HSTRING,
    };

    use super::Language;

    const PROPERTIES: [PROPERTYKEY; 4] = [
        PKEY_AppUserModel_RelaunchIconResource,
        PKEY_AppUserModel_RelaunchCommand,
        PKEY_AppUserModel_RelaunchDisplayNameResource,
        // Setting the ID tells the shell to refresh the window's metadata.
        PKEY_AppUserModel_ID,
    ];

    pub(super) fn set_identity(
        window: &tauri::WebviewWindow,
        language: Language,
    ) -> anyhow::Result<()> {
        let executable = std::env::current_exe()?;
        let icon_path = executable
            .parent()
            .context("finding the installed Help icon")?
            .join("help")
            .join("help.ico");
        let mut icon = icon_path.into_os_string();
        icon.push(",0");
        let mut command = OsString::from("\"");
        command.push(&executable);
        command.push("\" --offline-help");
        let id = if cfg!(feature = "client") {
            "org.torrplay.client.help"
        } else {
            "org.torrplay.desktop.help"
        };
        let values = [
            HSTRING::from(icon),
            HSTRING::from(command),
            HSTRING::from(language.title()),
            HSTRING::from(id),
        ];
        // SAFETY: Tauri creates and configures this window on its UI thread.
        unsafe { set_properties(window.hwnd()?, values) }
    }

    unsafe fn set_properties(
        handle: HWND,
        values: [HSTRING; PROPERTIES.len()],
    ) -> anyhow::Result<()> {
        // SAFETY: The caller owns the live window on this thread. SHStrDupW
        // allocates each string for the PROPVARIANT, which frees it after
        // SetValue copies it.
        unsafe {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(handle)
                .context("getting the Help window's taskbar properties")?;
            // Install teardown before writing anything so partial writes are also
            // cleared when the window closes.
            anyhow::ensure!(
                SetWindowSubclass(handle, Some(on_destroy), 0, 0).as_bool(),
                "could not register Help taskbar property cleanup"
            );
            for (key, value) in PROPERTIES.into_iter().zip(values) {
                let mut property = PROPVARIANT::default();
                let string = SHStrDupW(&value)?;
                let inner = &mut *property.Anonymous.Anonymous;
                inner.vt = VT_LPWSTR;
                inner.Anonymous.pwszVal = string;
                store
                    .SetValue(&key, &property)
                    .context("setting the Help window's taskbar properties")?;
            }
        }
        Ok(())
    }

    pub(super) fn clear_identity(window: &tauri::WebviewWindow) {
        if let Ok(handle) = window.hwnd() {
            // SAFETY: The exit callback runs on the Help window's UI thread.
            unsafe { clear_properties(handle) };
        }
    }

    unsafe fn clear_properties(handle: HWND) {
        // SAFETY: The caller runs on the live window's owning thread. Only
        // clear properties once, through either destruction or app exit.
        unsafe {
            if !RemoveWindowSubclass(handle, Some(on_destroy), 0).as_bool() {
                return;
            }
            if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(handle) {
                let empty = PROPVARIANT::default();
                for key in PROPERTIES.iter().rev() {
                    let _ = store.SetValue(key, &empty);
                }
            }
        }
    }

    unsafe extern "system" fn on_destroy(
        handle: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        // SAFETY: Windows calls this on the owning thread before default
        // message handling, while the HWND and its subclass chain are live.
        unsafe {
            if message == WM_DESTROY {
                clear_properties(handle);
            }
            DefSubclassProc(handle, message, wparam, lparam)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::{
            Win32::{
                System::{
                    Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
                    Variant::VT_EMPTY,
                },
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPED,
                },
            },
            core::{PCWSTR, w},
        };

        unsafe fn properties_are_empty(handle: HWND) -> bool {
            // SAFETY: The test owns the live window on this thread.
            unsafe {
                SHGetPropertyStoreForWindow::<IPropertyStore>(handle).is_ok_and(|store| {
                    PROPERTIES.iter().all(|key| {
                        store
                            .GetValue(key)
                            .is_ok_and(|value| value.Anonymous.Anonymous.vt == VT_EMPTY)
                    })
                })
            }
        }

        unsafe extern "system" fn observe_destruction(
            handle: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            id: usize,
            data: usize,
        ) -> LRESULT {
            // SAFETY: DestroyWindow runs synchronously on this test thread.
            // The observer's data points to the test's live Boolean.
            unsafe {
                if message == WM_DESTROY {
                    *(data as *mut bool) = properties_are_empty(handle);
                    let _ = RemoveWindowSubclass(handle, Some(observe_destruction), id);
                }
                DefSubclassProc(handle, message, wparam, lparam)
            }
        }

        #[test]
        fn taskbar_properties_are_cleared_on_window_close_and_explicit_exit() -> anyhow::Result<()>
        {
            // SAFETY: Each hidden test window and its COM objects stay on this thread.
            unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
                let result = (|| {
                    for explicit_exit in [false, true] {
                        let mut empty_at_destruction = false;
                        let handle = CreateWindowExW(
                            WINDOW_EX_STYLE::default(),
                            w!("STATIC"),
                            PCWSTR::null(),
                            WS_OVERLAPPED,
                            0,
                            0,
                            0,
                            0,
                            None,
                            None,
                            None,
                            None,
                        )?;
                        let result = (|| -> anyhow::Result<()> {
                            anyhow::ensure!(
                                SetWindowSubclass(
                                    handle,
                                    Some(observe_destruction),
                                    0,
                                    (&raw mut empty_at_destruction) as usize
                                )
                                .as_bool(),
                                "could not observe Help window destruction"
                            );
                            set_properties(
                                handle,
                                ["test.ico,0", "test.exe", "Test Help", "TorrPlay.Test.Help"]
                                    .map(HSTRING::from),
                            )?;
                            anyhow::ensure!(
                                !properties_are_empty(handle),
                                "test window has no taskbar properties"
                            );
                            if explicit_exit {
                                // Exercise the helper used by the Help exit hook
                                // directly on the live test window.
                                clear_properties(handle);
                                anyhow::ensure!(
                                    properties_are_empty(handle),
                                    "properties survived explicit exit cleanup"
                                );
                            }
                            Ok(())
                        })();
                        let destroyed = DestroyWindow(handle);
                        if destroyed.is_err() {
                            let _ = RemoveWindowSubclass(handle, Some(observe_destruction), 0);
                        }
                        result?;
                        destroyed?;
                        anyhow::ensure!(
                            empty_at_destruction,
                            "properties survived window destruction"
                        );
                    }
                    Ok(())
                })();
                CoUninitialize();
                result
            }
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn install_windows_find_shortcut(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    use webview2_com::{
        AcceleratorKeyPressedEventHandler,
        Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, ICoreWebView2AcceleratorKeyPressedEventArgs2,
        },
    };
    use windows_core::Interface;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU};

    const F_KEY: u32 = 0x46;

    let help = window.clone();
    window.with_webview(move |webview| {
        let handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut key = 0;
            let mut kind = Default::default();
            // SAFETY: WebView2 invokes this on the controller thread with live
            // event arguments. The output variables stay live across the calls.
            unsafe {
                args.VirtualKey(&mut key)?;
                args.KeyEventKind(&mut kind)?;
                if key != F_KEY
                    || kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                    || GetKeyState(VK_CONTROL.into()) >= 0
                    || GetKeyState(VK_MENU.into()) < 0
                {
                    return Ok(());
                }

                if let Ok(browser_key) = args.cast::<ICoreWebView2AcceleratorKeyPressedEventArgs2>()
                {
                    // Skip the browser Find bar and deliver Ctrl+F to the DOM.
                    return browser_key.SetIsBrowserAcceleratorKeyEnabled(false);
                }

                // Older offline runtimes only let the host consume the key.
                args.SetHandled(true)?;
            }
            let help = help.clone();
            // Defer script evaluation until outside the synchronous WebView2
            // callback. The document handles the same focus action as Ctrl+F.
            tauri::async_runtime::spawn(async move {
                if let Err(error) =
                    help.eval("document.dispatchEvent(new Event('torrplay-find-help'))")
                {
                    tracing::debug!(%error, "could not focus Help search");
                }
            });
            Ok(())
        }));
        let mut token = 0;
        // SAFETY: with_webview runs on the controller thread and the controller
        // retains the registered callback for its own lifetime.
        if let Err(error) = unsafe {
            webview
                .controller()
                .add_AcceleratorKeyPressed(&handler, &mut token)
        } {
            tracing::warn!(%error, "could not register the Windows Help search shortcut");
        }
    })
}

fn focus_help(app: &AppHandle) -> bool {
    app.get_webview_window(WINDOW).is_some_and(|window| {
        let _ = window.unminimize();
        window.set_focus().is_ok()
    })
}

fn run(
    english: &Path,
    preference: Option<PathBuf>,
    language: Language,
    request: Option<AppImageRequest>,
    #[cfg(windows)] application: Arc<Mutex<Option<AppHandle>>>,
) -> anyhow::Result<()> {
    let guide = Arc::new(Guide::load(english.to_owned())?);
    #[cfg(target_os = "linux")]
    let checksum = guide_checksum(&guide.english, &guide.russian)?;
    #[cfg(not(target_os = "linux"))]
    let checksum = String::new();
    if let Some(request) = &request {
        anyhow::ensure!(
            request.checksum == checksum,
            "the AppImage contains a different Help guide"
        );
    }
    let pages = Arc::clone(&guide);
    let mut context = crate::context();
    context.config_mut().identifier = guide.identifier(request.as_ref());
    #[cfg(target_os = "macos")]
    {
        let name = language.title().to_owned();
        context.config_mut().product_name = Some(name.clone());
        context.package_info_mut().name = name;
    }
    #[cfg(not(target_os = "macos"))]
    context.set_default_window_icon(Some(window_icon()?));
    let readiness = Arc::new(Mutex::new(Readiness::default()));
    #[cfg(target_os = "macos")]
    let Some(instance) = crate::help_instance::Instance::open(&context.config().identifier)
        .context("opening the Help instance socket")?
    else {
        return Ok(());
    };

    let builder = tauri::Builder::default();
    #[cfg(not(target_os = "macos"))]
    let builder = {
        let loaded = Arc::clone(&readiness);
        builder.plugin(tauri_plugin_single_instance::init(
            move |app, arguments, _| {
                focus_help(app);
                if let Some(request) =
                    AppImageRequest::parse(arguments.into_iter().skip(1).map(Into::into))
                    && request.checksum == checksum
                    && let Ok(mut state) = loaded.lock()
                {
                    if state.loaded {
                        let _ = acknowledge(&request.ready);
                    } else if state.pending.len() < 16 {
                        state.pending.push(request.ready);
                    }
                }
            },
        ))
    };
    let builder = builder.register_uri_scheme_protocol(SCHEME, move |_, request| {
            let mut response = Response::new(Vec::new());
            if request.method() != Method::GET || request.uri().query().is_some() {
                *response.status_mut() = StatusCode::BAD_REQUEST;
            } else if let Some(language) = Language::from_path(request.uri().path()) {
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("text/html; charset=utf-8"),
                );
                response.headers_mut().insert(
                    header::CONTENT_SECURITY_POLICY,
                    header::HeaderValue::from_static(
                        "default-src 'none'; img-src data:; font-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'",
                    ),
                );
                *response.body_mut() = pages.html(language);
            } else {
                *response.status_mut() = StatusCode::NOT_FOUND;
            }
            response
        });
    let app = builder.build(context)?;
    let startup_error = std::rc::Rc::new(std::cell::RefCell::new(None));
    let error = std::rc::Rc::clone(&startup_error);
    #[cfg(target_os = "macos")]
    let mut instance = Some(instance);
    let mut launch = Some((preference, request, readiness));
    let status = app.run_return(move |handle, event| {
        if matches!(event, tauri::RunEvent::Ready)
            && let Some((preference, request, readiness)) = launch.take()
        {
            #[cfg(windows)]
            if let Ok(mut application) = application.lock() {
                // Queue installer shutdown on this event loop once it can
                // create a window with shell properties.
                *application = Some(handle.clone());
            }
            let start = open_window(handle, preference, language, request, readiness);
            #[cfg(target_os = "macos")]
            let start = start.and_then(|()| {
                if let Some(instance) = instance.as_mut() {
                    let app = handle.clone();
                    instance.listen(move |request| {
                        let focus = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            if focus_help(&focus) {
                                request.acknowledge();
                            }
                        });
                    })?;
                }
                Ok(())
            });
            if let Err(reason) = start {
                *error.borrow_mut() = Some(reason);
                handle.exit(1);
            }
        }
        #[cfg(target_os = "macos")]
        if matches!(event, tauri::RunEvent::Reopen { .. }) {
            focus_help(handle);
        }
        #[cfg(target_os = "macos")]
        if matches!(event, tauri::RunEvent::Exit) {
            instance.take();
        }
        #[cfg(windows)]
        if matches!(event, tauri::RunEvent::Exit) {
            // AppHandle::exit can stop the event loop with the HWND still
            // alive, including when setup asks Help to shut down.
            if let Some(window) = handle.get_webview_window(WINDOW) {
                windows_taskbar::clear_identity(&window);
            }
            if let Ok(mut application) = application.lock() {
                *application = None;
            }
        }
    });
    if let Some(error) = startup_error.take() {
        return Err(error);
    }
    anyhow::ensure!(status == 0, "Help exited with status {status}");
    Ok(())
}

#[cfg(windows)]
fn run_with_setup_guard(
    executable: &Path,
    run: impl FnOnce(Arc<Mutex<Option<AppHandle>>>) -> ExitCode,
) -> ! {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    let _lease = match torrplay_help_install::viewer_lease(executable) {
        Ok(lease) => lease,
        Err(error) => {
            eprintln!("TorrPlay Help: {error}");
            std::process::exit(1);
        }
    };
    let application = Arc::new(Mutex::<Option<AppHandle>>::new(None));
    let status = std::thread::scope(|threads| {
        let (done, stop) = mpsc::channel::<()>();
        let watcher = Arc::clone(&application);
        threads.spawn(move || {
            while stop.recv_timeout(Duration::from_millis(100)) == Err(RecvTimeoutError::Timeout) {
                if torrplay_help_install::updating(executable).unwrap_or(true) {
                    let application = watcher.lock().unwrap_or_else(|error| error.into_inner());
                    if let Some(handle) = application.clone() {
                        drop(application);
                        handle.exit(0);
                        break;
                    }
                    // Setup can also arrive before the event loop or during the
                    // recovery dialog. Hold the lock until exit so window
                    // creation cannot publish an app handle in the meantime.
                    std::process::exit(0);
                }
            }
        });
        let status = run(application);
        drop(done);
        status
    });
    // Keep the executable locked until Windows terminates this process.
    std::process::exit(if status == ExitCode::SUCCESS { 0 } else { 1 });
}

pub(crate) fn main() -> ExitCode {
    // GTK 3 uses the program name for the Wayland app ID. Keep this stable
    // for desktop icon lookup while Tauri uses a separate per-guide instance ID.
    #[cfg(target_os = "linux")]
    gtk::glib::set_prgname(Some(LINUX_HELP_DESKTOP_ID));
    #[cfg(windows)]
    let english = crate::help::windows_help_candidate();
    #[cfg(not(windows))]
    let english = help_candidate();
    let preference = language_preference();
    let language = Language::preferred(preference.as_deref(), sys_locale::get_locale().as_deref());
    let mut arguments = std::env::args_os().skip(1).peekable();
    let _ = arguments.next();
    let request = if arguments.peek().is_some() {
        let request = AppImageRequest::parse(std::env::args_os().skip(1));
        if !cfg!(target_os = "linux") || request.is_none() || std::env::var_os("APPIMAGE").is_none()
        {
            eprintln!("TorrPlay Help: invalid AppImage launch arguments");
            return ExitCode::FAILURE;
        }
        request
    } else {
        None
    };
    // The main macOS binary keeps the CLI entry point, but only the nested
    // Help app initializes AppKit and opens a viewer window.
    if cfg!(all(target_os = "macos", feature = "engine")) {
        return match launch() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("TorrPlay Help: {error:#}");
                show_recovery(english.as_deref(), language);
                ExitCode::FAILURE
            }
        };
    }
    let managed = request.is_some();
    let open = |#[cfg(windows)] application: Arc<Mutex<Option<AppHandle>>>| {
        let result = english
            .as_deref()
            .context("finding packaged Help")
            .and_then(|path| {
                run(
                    path,
                    preference,
                    language,
                    request,
                    #[cfg(windows)]
                    application,
                )
            });
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("TorrPlay Help: {error:#}");
                if !managed {
                    show_recovery(english.as_deref(), language);
                }
                ExitCode::FAILURE
            }
        }
    };
    #[cfg(windows)]
    match std::env::current_exe() {
        Ok(executable) => run_with_setup_guard(&executable, open),
        Err(error) => {
            eprintln!("TorrPlay Help: {error}");
            ExitCode::FAILURE
        }
    }
    #[cfg(not(windows))]
    open()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_path_aliases_use_the_same_guide_identity() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let english = directory.path().join("index.html");
        std::fs::create_dir(directory.path().join("ru"))?;
        std::fs::write(&english, "English Help")?;
        std::fs::write(directory.path().join("ru/index.html"), "Russian Help")?;
        let alias = directory.path().canonicalize()?.join("index.html");
        assert_eq!(
            Guide::load(english)?.identifier(None),
            Guide::load(alias)?.identifier(None),
        );
        Ok(())
    }

    #[test]
    fn recovery_uses_the_other_installed_language_when_needed() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let english = directory.path().join("index.html");
        assert_eq!(recovery_path(&english, Language::Russian), None);
        std::fs::create_dir(&english)?;
        assert_eq!(recovery_path(&english, Language::English), None);
        std::fs::remove_dir(&english)?;
        std::fs::write(&english, "English")?;
        assert_eq!(
            recovery_path(&english, Language::Russian),
            Some(english.clone())
        );
        let russian = directory.path().join("ru/index.html");
        std::fs::create_dir(directory.path().join("ru"))?;
        std::fs::write(&russian, "Russian")?;
        assert_eq!(recovery_path(&english, Language::Russian), Some(russian));
        Ok(())
    }

    #[test]
    fn viewer_uses_system_locale_until_a_language_is_saved() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let preference = directory.path().join("help/language");
        assert_eq!(
            Language::preferred(Some(&preference), Some("ru_RU")).tag(),
            "ru"
        );
        assert_eq!(
            Language::preferred(Some(&preference), Some("de-DE")).tag(),
            "en-US"
        );
        Language::Russian.save(&preference)?;
        assert_eq!(
            Language::preferred(Some(&preference), Some("en-US")).tag(),
            "ru"
        );
        Ok(())
    }

    #[test]
    fn navigation_is_limited_to_the_two_guide_documents() -> anyhow::Result<()> {
        for path in ["/index.html", "/ru/index.html#storage"] {
            let url = format!("{SCHEME}://localhost{path}").parse()?;
            assert!(navigation_language(&url).is_some(), "{path}");
        }
        for url in [
            "https://example.invalid/index.html",
            "torrplay-help://other/index.html",
            "torrplay-help://localhost/other.html",
            "torrplay-help://localhost/index.html?extra",
        ] {
            assert!(navigation_language(&url.parse()?).is_none(), "{url}");
        }
        Ok(())
    }
}
