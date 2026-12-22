// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The local client owns the language. Cache its last choice for errors
//! before page load and launches that only open a remote server.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock, mpsc};
use std::thread;

use anyhow::Context;
use tauri::{AppHandle, Manager};

use crate::window::MAIN_WINDOW;

static LANGUAGE: RwLock<Option<&'static str>> = RwLock::new(None);

fn supported(locale: &str) -> Option<&'static str> {
    match locale {
        "en-US" => Some("en-US"),
        "ru" => Some("ru"),
        _ => None,
    }
}

pub(super) fn current() -> Option<&'static str> {
    *LANGUAGE.read().ok()?
}

fn path(app: &AppHandle) -> tauri::Result<PathBuf> {
    Ok(app.path().app_local_data_dir()?.join("client-language"))
}

fn read_tag(path: &Path) -> Option<&'static str> {
    let mut tag = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(6)
        .read_to_string(&mut tag)
        .ok()?;
    supported(&tag)
}

fn save_tag(path: &Path, tag: &str) -> anyhow::Result<()> {
    // A previous write can fail even when the visible language is current.
    if read_tag(path) != Some(tag) {
        let directory = path.parent().context("missing language directory")?;
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(tag.as_bytes())?;
        file.persist(path)?;
    }
    Ok(())
}

// The UI only signals a change. A single pending wakeup covers every
// subsequent choice until the writer reads the latest language.
struct Writer {
    wake: mpsc::SyncSender<()>,
    worker: thread::JoinHandle<()>,
}

impl Writer {
    fn start(mut write: impl FnMut() + Send + 'static) -> std::io::Result<Self> {
        let (wake, pending) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("client-language".into())
            .spawn(move || {
                while pending.recv().is_ok() {
                    write();
                }
            })?;
        Ok(Self { wake, worker })
    }

    fn request(&self) {
        if let Err(mpsc::TrySendError::Disconnected(())) = self.wake.try_send(()) {
            tracing::warn!("client language writer stopped");
        }
    }

    fn finish(self) {
        drop(self.wake);
        if self.worker.join().is_err() {
            tracing::warn!("client language writer panicked");
        }
    }
}

type LanguageWriter = Mutex<Option<Writer>>;

fn start_writer(app: &AppHandle) -> anyhow::Result<Writer> {
    let path = path(app)?;
    let tag = read_tag(&path);
    if let Ok(mut language) = LANGUAGE.write() {
        *language = tag;
    }
    Ok(Writer::start(move || {
        if let Some(tag) = current()
            && let Err(error) = save_tag(&path, tag)
        {
            tracing::warn!(%error, "could not save the client language");
        }
    })?)
}

pub(super) fn restore(app: &AppHandle) {
    let writer = start_writer(app)
        .map_err(|error| tracing::warn!(%error, "could not initialize language persistence"))
        .ok();
    app.manage(LanguageWriter::new(writer));
}

pub(super) fn finish(app: &AppHandle) {
    let writer = app
        .state::<LanguageWriter>()
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    if let Some(writer) = writer {
        writer.finish();
    }
}

#[tauri::command]
pub(crate) fn set_client_language(window: tauri::WebviewWindow, locale: String) {
    let Some(tag) = supported(&locale) else {
        return;
    };
    if window.label() != MAIN_WINDOW {
        return;
    }
    let app = window.app_handle().clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(mut language) = LANGUAGE.write() else {
            return;
        };
        let changed = language.replace(tag) != Some(tag);
        drop(language);
        if let Ok(slot) = app.state::<LanguageWriter>().lock()
            && let Some(writer) = slot.as_ref()
        {
            writer.request();
        }
        if changed {
            #[cfg(target_os = "linux")]
            crate::linux_title_bar::refresh_language();
            #[cfg(any(
                all(feature = "client", any(target_os = "linux", windows)),
                all(feature = "engine", target_os = "macos")
            ))]
            crate::remote::refresh_language(&app);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_updates_coalesce_and_finish_flushes_the_last_choice() -> anyhow::Result<()> {
        use std::sync::Arc;
        let latest = Arc::new(Mutex::new("ru"));
        let choice = latest.clone();
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (saved, writes) = mpsc::channel();
        let writer = Writer::start(move || {
            let tag = *choice.lock().unwrap();
            if tag == "ru" {
                started.send(()).unwrap();
                blocked.recv().unwrap();
            }
            saved.send(tag).unwrap();
        })?;
        writer.request();
        running.recv_timeout(std::time::Duration::from_secs(5))?;
        for tag in ["en-US", "ru", "en-US"] {
            *latest.lock().unwrap() = tag;
            writer.request();
        }
        release.send(())?;
        writer.finish();
        assert_eq!(writes.into_iter().collect::<Vec<_>>(), ["ru", "en-US"]);
        Ok(())
    }

    #[test]
    fn first_launch_creates_the_language_directory() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("data/client-language");
        save_tag(&path, "ru")?;
        assert_eq!(read_tag(&path), Some("ru"));
        Ok(())
    }

    #[test]
    fn saving_the_same_language_retries_a_failed_write() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("client-language");
        std::fs::create_dir(&path)?;
        assert!(save_tag(&path, "ru").is_err());
        std::fs::remove_dir(&path)?;
        save_tag(&path, "ru")?;
        assert_eq!(read_tag(&path), Some("ru"));
        save_tag(&path, "en-US")?;
        assert_eq!(read_tag(&path), Some("en-US"));
        std::fs::write(&path, "en-US-extra")?;
        assert_eq!(read_tag(&path), None);
        Ok(())
    }
}
