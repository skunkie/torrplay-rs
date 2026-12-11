// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Opens the reference installed with the Windows desktop packages or macOS app.

use std::path::{Path, PathBuf};

#[cfg(any(windows, all(target_os = "macos", feature = "engine")))]
use tauri::AppHandle;

#[cfg(any(target_os = "macos", test))]
const MACOS_HELP_BUNDLE: &str = "TorrPlay Help.app";

#[cfg(any(target_os = "macos", test))]
fn application_contents(executable: &Path) -> Option<&Path> {
    let binary_dir = executable.parent()?;
    let contents = binary_dir.parent()?;
    if binary_dir.file_name()? != "MacOS" || contents.file_name()? != "Contents" {
        return None;
    }
    Some(contents)
}

#[cfg(any(target_os = "macos", test))]
fn bundle_help_candidate(executable: &Path) -> Option<PathBuf> {
    Some(application_contents(executable)?.join("Resources/help/index.html"))
}

#[cfg(all(target_os = "macos", any(feature = "engine", feature = "macos-help")))]
pub(crate) fn macos_help_bundle() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
    Some(
        application_contents(&executable)?
            .join("Helpers")
            .join(MACOS_HELP_BUNDLE),
    )
}

#[cfg(any(all(target_os = "macos", feature = "engine"), test))]
fn bundle_help_path(executable: &Path) -> Option<PathBuf> {
    bundle_help_candidate(executable).filter(|path| path.is_file())
}

#[cfg(all(target_os = "macos", any(feature = "engine", feature = "macos-help")))]
pub(crate) fn macos_help_candidate() -> Option<PathBuf> {
    bundle_help_candidate(&std::env::current_exe().ok()?.canonicalize().ok()?)
}

#[cfg(all(target_os = "macos", feature = "engine"))]
pub(crate) fn bundled_help() -> Option<PathBuf> {
    bundle_help_path(&std::env::current_exe().ok()?.canonicalize().ok()?)
}

/// NSIS and MSI install the guide beside the desktop executable.
#[cfg(any(windows, test))]
fn windows_help_path(executable: &Path) -> Option<PathBuf> {
    Some(executable.parent()?.join("help").join("index.html"))
}

#[cfg(windows)]
pub(crate) fn windows_help_candidate() -> Option<PathBuf> {
    windows_help_path(&std::env::current_exe().ok()?)
}

#[cfg(all(target_os = "macos", feature = "engine"))]
pub(crate) fn help_labels(locale: Option<&str>) -> (&'static str, &'static str) {
    if locale.is_some_and(|locale| locale.starts_with("ru")) {
        ("Справка", "Справка TorrPlay")
    } else {
        ("Help", "TorrPlay Help")
    }
}

#[cfg(any(windows, all(target_os = "macos", feature = "engine")))]
pub(crate) fn open_help(_app: &AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};

    static OPENING_HELP: AtomicBool = AtomicBool::new(false);
    if OPENING_HELP.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        #[cfg(windows)]
        if std::env::current_exe()
            .is_ok_and(|exe| torrplay_help_install::updating(&exe).unwrap_or(true))
        {
            let language = crate::help_viewer::preferred_language();
            let message = match language {
                crate::help_viewer::Language::English => {
                    "Open Help again after installation or removal finishes."
                }
                crate::help_viewer::Language::Russian => {
                    "Откройте справку снова после завершения установки или удаления TorrPlay."
                }
            };
            rfd::MessageDialog::new()
                .set_title(language.title())
                .set_description(message)
                .show();
            OPENING_HELP.store(false, Ordering::Relaxed);
            return;
        }
        #[cfg(windows)]
        let path = windows_help_candidate();
        #[cfg(target_os = "macos")]
        let path = macos_help_candidate();
        match crate::help_viewer::launch() {
            Ok(()) => tracing::info!(
                path = %path.as_deref().unwrap_or_else(|| Path::new("")).display(),
                "launched offline Help viewer"
            ),
            Err(error) => {
                tracing::error!(%error, "could not launch offline Help viewer");
                crate::help_viewer::show_recovery(
                    path.as_deref(),
                    crate::help_viewer::preferred_language(),
                );
            }
        }
        OPENING_HELP.store(false, Ordering::Relaxed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_macos_help_guide_in_the_viewers_own_bundle() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let help = directory.path().join(MACOS_HELP_BUNDLE).join("Contents");
        let executable = help.join("MacOS/torrplay-help");
        let english = help.join("Resources/help/index.html");
        std::fs::create_dir_all(help.join("MacOS"))?;
        std::fs::create_dir_all(help.join("Resources/help"))?;
        std::fs::write(&english, "English Help")?;
        assert_eq!(bundle_help_path(&executable), Some(english));
        Ok(())
    }

    #[test]
    fn help_is_found_in_a_moved_bundle_with_resources() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let original = directory.path().join("TorrPlay.app");
        let bundle = original.join("Contents");
        let binary_dir = bundle.join("MacOS");
        let executable = binary_dir.join("torrplay-desktop");
        let help = bundle.join("Resources/help/index.html");
        std::fs::create_dir_all(&binary_dir)?;
        assert_eq!(bundle_help_path(&executable), None);
        std::fs::create_dir_all(bundle.join("Resources/help"))?;
        std::fs::write(&help, "offline help")?;
        assert_eq!(bundle_help_path(&executable), Some(help));
        let moved = directory.path().join("Moved TorrPlay.app");
        std::fs::rename(original, &moved)?;
        assert_eq!(
            bundle_help_path(&moved.join("Contents/MacOS/torrplay-desktop")),
            Some(moved.join("Contents/Resources/help/index.html"))
        );
        assert_eq!(
            bundle_help_path(&directory.path().join("torrplay-desktop")),
            None
        );
        Ok(())
    }

    #[test]
    fn windows_help_is_beside_each_desktop_executable() {
        let installed = Path::new("TorrPlay \u{96ea}");
        for name in ["torrplay-client.exe", "torrplay-desktop.exe"] {
            assert_eq!(
                windows_help_path(&installed.join(name)),
                Some(installed.join("help/index.html"))
            );
        }
    }
}
