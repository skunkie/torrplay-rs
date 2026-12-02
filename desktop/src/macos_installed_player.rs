// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Native application selection and playlist handoff on macOS.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSBundle, NSError, NSFileManager, NSString, NSURL};
use plist::{Dictionary, Value};
use tauri::{Url, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use tempfile::NamedTempFile;
use tokio::sync::oneshot;

const HANDOFF_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LaunchOutcome {
    Accepted,
    Unconfirmed,
}

fn plist_items(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value.into_iter().flat_map(|value| match value {
        Value::Array(items) => items.as_slice(),
        _ => std::slice::from_ref(value),
    })
}

fn supports_m3u(info: &Dictionary) -> bool {
    let declared_extensions = |identifier: &str| {
        ["UTExportedTypeDeclarations", "UTImportedTypeDeclarations"]
            .into_iter()
            .flat_map(|key| plist_items(info.get(key)))
            .filter_map(Value::as_dictionary)
            .filter(|kind| {
                kind.get("UTTypeIdentifier").and_then(Value::as_string) == Some(identifier)
            })
            .filter_map(|kind| {
                kind.get("UTTypeTagSpecification")
                    .and_then(Value::as_dictionary)
            })
            .flat_map(|tags| plist_items(tags.get("public.filename-extension")))
            .any(is_m3u_extension)
    };
    plist_items(info.get("CFBundleDocumentTypes"))
        .filter_map(Value::as_dictionary)
        .filter(|document| {
            matches!(
                document.get("CFBundleTypeRole").and_then(Value::as_string),
                Some("Viewer" | "Editor")
            )
        })
        .any(|document| {
            // A content-type declaration takes precedence over legacy
            // extensions. An explicit M3U declaration also works for apps
            // that Launch Services has yet to register.
            if let Some(types) = document.get("LSItemContentTypes") {
                plist_items(Some(types))
                    .filter_map(Value::as_string)
                    .any(|kind| kind == "public.m3u-playlist" || declared_extensions(kind))
            } else {
                plist_items(document.get("CFBundleTypeExtensions")).any(is_m3u_extension)
            }
        })
}

fn is_m3u_extension(value: &Value) -> bool {
    value
        .as_string()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u"))
}

fn application_url(id: &str) -> Option<Retained<NSURL>> {
    let path = Path::new(id);
    if !path.is_absolute() || !path.extension()?.eq_ignore_ascii_case("app") || !path.is_dir() {
        return None;
    }
    let url = NSURL::from_directory_path(path)?;
    let bundle = NSBundle::bundleWithURL(&url)?;
    let identifier = bundle.bundleIdentifier()?;
    let info = Value::from_file(path.join("Contents/Info.plist")).ok()?;
    let info = info.as_dictionary()?;
    if info.get("CFBundlePackageType").and_then(Value::as_string) != Some("APPL")
        || NSBundle::mainBundle().bundleIdentifier().as_deref() == Some(&*identifier)
        || !super::player_choice::executable(&bundle.executableURL()?.to_file_path()?)
        || !supports_m3u(info)
    {
        return None;
    }
    Some(url)
}

pub(super) fn application_name(id: &str) -> Option<String> {
    autoreleasepool(|_| {
        application_url(id)?;
        Some(
            NSFileManager::defaultManager()
                .displayNameAtPath(&NSString::from_str(id))
                .to_string(),
        )
    })
}

pub(super) async fn pick_application(window: &WebviewWindow) -> Result<Option<String>> {
    let parent = window.clone();
    let (selected, selection) = oneshot::channel();
    window.run_on_main_thread(move || {
        parent
            .dialog()
            .file()
            .set_parent(&parent)
            .set_directory("/Applications")
            .add_filter("Applications", &["app"])
            .pick_file(move |file| {
                let _ = selected.send(file);
            });
    })?;
    let Some(file) = selection.await.context("opening the application chooser")? else {
        return Ok(None);
    };
    let path = file.into_path()?;
    let id = path
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("the application path is not valid Unicode"))?;
    tokio::task::spawn_blocking(move || {
        ensure!(
            application_name(&id).is_some(),
            "select an installed player that opens M3U playlists"
        );
        Ok(Some(id))
    })
    .await
    .context("validating the selected application")?
}

pub(super) fn playlist(url: &Url) -> Result<NamedTempFile> {
    // Both VLC and IINA accept playlist documents. A private file permits
    // Launch Services to deliver the URL to an existing process as well.
    let mut playlist = tempfile::Builder::new()
        .prefix("TorrPlay-")
        .suffix(".m3u")
        .tempfile()?;
    writeln!(playlist, "#EXTM3U\n{url}")?;
    playlist.flush()?;
    Ok(playlist)
}

pub(super) async fn prepare_playlist(id: String, url: Url) -> Result<NamedTempFile> {
    let prepare = tokio::task::spawn_blocking(move || {
        ensure!(
            application_name(&id).is_some(),
            "the installed player is unavailable"
        );
        playlist(&url)
    });
    tokio::time::timeout(HANDOFF_TIMEOUT, prepare)
        .await
        .context("preparing the installed player timed out")?
        .context("preparing installed playback")?
}

pub(super) async fn launch(
    id: &str,
    playlist: &Path,
    dispatch: impl FnOnce(&dyn Fn()) -> Result<()>,
) -> Result<LaunchOutcome> {
    let (accepted, result) = oneshot::channel();
    autoreleasepool(|_| -> Result<()> {
        let app = NSURL::from_directory_path(id).context("opening the installed application")?;
        let file = NSURL::from_file_path(playlist).context("opening the playback playlist")?;
        let files = NSArray::from_slice(&[&*file]);
        let configuration = NSWorkspaceOpenConfiguration::configuration();
        configuration.setAddsToRecentItems(false);
        configuration.setAllowsRunningApplicationSubstitution(false);
        // AppKit calls the completion block on a concurrent queue.
        let accepted = std::sync::Mutex::new(Some(accepted));
        let completion =
            RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
                if let Ok(mut accepted) = accepted.lock()
                    && let Some(accepted) = accepted.take()
                {
                    let _ = accepted.send(!app.is_null() && error.is_null());
                }
            });
        let workspace = NSWorkspace::sharedWorkspace();
        dispatch(&|| {
            workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
                &files,
                &app,
                &configuration,
                Some(&completion),
            );
        })
    })?;
    wait_for_launch(result, HANDOFF_TIMEOUT).await
}

async fn wait_for_launch(
    result: oneshot::Receiver<bool>,
    timeout: Duration,
) -> Result<LaunchOutcome> {
    match tokio::time::timeout(timeout, result).await {
        Ok(Ok(true)) => Ok(LaunchOutcome::Accepted),
        Ok(Ok(false)) => bail!("the installed player could not open the file"),
        // The request has already reached Launch Services. A missing callback
        // cannot tell us that the receiving application stayed closed.
        Ok(Err(_)) | Err(_) => Ok(LaunchOutcome::Unconfirmed),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn playlist_is_private_and_removed_when_released() -> Result<()> {
        let url = Url::parse("http://127.0.0.1:8642/video?token=synthetic")?;
        let playlist = playlist(&url)?;
        let path = playlist.path().to_owned();
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("m3u"));
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        assert_eq!(fs::read_to_string(&path)?, format!("#EXTM3U\n{url}\n"));
        drop(playlist);
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_launch_result_can_still_mean_the_app_opened() -> Result<()> {
        let (pending, result) = oneshot::channel();
        let outcome = wait_for_launch(result, Duration::ZERO).await?;
        assert_eq!(outcome, LaunchOutcome::Unconfirmed);
        drop(pending);

        let (accepted, result) = oneshot::channel();
        assert!(accepted.send(true).is_ok());
        assert_eq!(
            wait_for_launch(result, Duration::ZERO).await?,
            LaunchOutcome::Accepted
        );

        let (rejected, result) = oneshot::channel();
        assert!(rejected.send(false).is_ok());
        assert!(wait_for_launch(result, Duration::ZERO).await.is_err());
        Ok(())
    }

    #[test]
    fn playlist_registration_requires_an_explicit_m3u_type() {
        for (role, extension, content_type, custom_extension, expected) in [
            ("Viewer", "M3U", "", "", true),
            ("Viewer", "*", "", "", false),
            ("None", "m3u", "", "", false),
            ("Viewer", "m3u", "public.plain-text", "", false),
            ("Viewer", "", "public.m3u-playlist", "", true),
            ("Viewer", "", "org.example.playlist", "m3u", true),
            ("Viewer", "", "org.example.playlist", "pls", false),
        ] {
            let mut document = Dictionary::from_iter([
                ("CFBundleTypeRole", Value::String(role.into())),
                (
                    "CFBundleTypeExtensions",
                    Value::Array(vec![extension.into()]),
                ),
            ]);
            if !content_type.is_empty() {
                document.insert(
                    "LSItemContentTypes".into(),
                    Value::Array(vec![content_type.into()]),
                );
            }
            let declaration = Dictionary::from_iter([
                (
                    "UTTypeIdentifier",
                    Value::String("org.example.playlist".into()),
                ),
                (
                    "UTTypeTagSpecification",
                    Value::Dictionary(Dictionary::from_iter([(
                        "public.filename-extension",
                        Value::String(custom_extension.into()),
                    )])),
                ),
            ]);
            let info = Dictionary::from_iter([
                (
                    "CFBundleDocumentTypes",
                    Value::Array(vec![Value::Dictionary(document)]),
                ),
                (
                    "UTImportedTypeDeclarations",
                    Value::Array(vec![Value::Dictionary(declaration)]),
                ),
            ]);
            assert_eq!(
                supports_m3u(&info),
                expected,
                "{role}, {extension}, {content_type}, {custom_extension}"
            );
        }
    }

    #[test]
    fn picks_only_an_executable_application_bundle() -> Result<()> {
        let empty = tempfile::tempdir()?;
        let app = empty.path().join("Test Player.app");
        let id = app.to_str().context("naming the test bundle")?;
        let contents = app.join("Contents");
        let bin = contents.join("MacOS");
        fs::create_dir_all(&bin)?;
        assert!(application_name("Test Player.app").is_none());
        assert!(
            application_name(empty.path().to_str().context("naming the test directory")?).is_none()
        );

        fs::write(
            contents.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>org.torrplay.test-player</string>
  <key>CFBundleExecutable</key><string>test-player</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
        )?;
        let executable = bin.join("test-player");
        fs::write(&executable, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
        assert!(
            application_name(id).is_none(),
            "an app must declare playlist support"
        );

        let info_path = contents.join("Info.plist");
        let mut info = plist::from_file::<_, Dictionary>(&info_path)?;
        info.insert(
            "CFBundleDocumentTypes".into(),
            Value::Array(vec![Value::Dictionary(Dictionary::from_iter([
                ("CFBundleTypeRole", Value::String("Viewer".into())),
                (
                    "LSItemContentTypes",
                    Value::Array(vec!["public.m3u-playlist".into()]),
                ),
            ]))]),
        );
        plist::to_file_xml(&info_path, &info)?;
        assert!(
            application_name(id).is_some_and(|name| name.starts_with("Test Player")),
            "the selected executable app has a display name",
        );
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o644))?;
        assert!(application_name(id).is_none());
        fs::remove_file(executable)?;
        assert!(application_name(id).is_none());
        Ok(())
    }
}
