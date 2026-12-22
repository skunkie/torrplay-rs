// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Persistent final saves. A remote session owns its journal across all
//! read-modify-write operations, including writes still running at shutdown.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{PendingSave, ProgressKey};

const JOURNAL_FORMAT: u32 = 1;
pub(super) const MAX_PENDING: usize = 256;
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    format_version: u32,
    pub(super) pending: Vec<PendingSave>,
}

impl Default for Journal {
    fn default() -> Self {
        Self {
            format_version: JOURNAL_FORMAT,
            pending: Vec::new(),
        }
    }
}

impl Journal {
    #[cfg(test)]
    pub(super) fn with_pending(pending: Vec<PendingSave>) -> Self {
        Self {
            pending,
            ..Self::default()
        }
    }

    pub(super) fn read(path: &Path) -> Result<Self> {
        match File::open(path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 <= MAX_BYTES,
                    "oversized progress journal"
                );
                crate::preferences::check_version(
                    &bytes,
                    "progress recovery journal",
                    JOURNAL_FORMAT,
                )?;
                let journal: Self = serde_json::from_slice(&bytes)
                    .context("reading the progress recovery journal")?;
                ensure!(
                    journal.pending.len() <= MAX_PENDING,
                    "too many pending saves"
                );
                Ok(journal)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("opening the progress recovery journal"),
        }
    }

    fn write(&self, path: &Path) -> Result<()> {
        // Never discard a pending final sample to make room for another.
        ensure!(
            self.pending.len() <= MAX_PENDING,
            "progress journal is full"
        );
        let directory = path
            .parent()
            .context("locating the progress recovery directory")?;
        fs::create_dir_all(directory)?;
        let file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file(), self)?;
        ensure!(
            file.as_file().metadata()?.len() <= MAX_BYTES,
            "oversized progress journal"
        );
        file.as_file().sync_all()?;
        file.persist(path)?;
        #[cfg(unix)]
        File::open(directory)?.sync_all()?;
        Ok(())
    }

    pub(super) fn find(&self, key: &ProgressKey) -> Option<&PendingSave> {
        self.pending.iter().find(|entry| entry.key == *key)
    }

    pub(super) fn remove(&mut self, key: &ProgressKey) {
        self.pending.retain(|entry| entry.key != *key);
    }
}

// A native session can hold the recovery lock throughout playback and
// fall back to the server snapshot after a journal error. Publish the
// format warning independently so it stays visible during that session.
#[derive(Clone, Default)]
pub(crate) struct JournalVersion(Arc<AtomicBool>);

impl JournalVersion {
    pub(crate) fn required(&self) -> Option<u32> {
        self.0.load(Ordering::Acquire).then_some(JOURNAL_FORMAT)
    }
}

pub(super) struct JournalStore {
    pub(super) version: JournalVersion,
    path: PathBuf,
    remote_owner: Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
}

impl JournalStore {
    // The local player already serializes access through its recovery mutex.
    // Its journal must remain discoverable when the service changes ports.
    pub(super) fn local(directory: &Path) -> Self {
        Self {
            path: directory.join("player-progress.json"),
            version: JournalVersion::default(),
            remote_owner: None,
        }
    }

    pub(crate) fn remote_path(origin: &reqwest::Url) -> PathBuf {
        // Hex encoding is injective and leaves the normalized origin out of the
        // platform's path syntax. Chunking handles maximum-length DNS names.
        use std::fmt::Write;
        let mut path = PathBuf::from("remote-player-progress");
        for part in origin.origin().ascii_serialization().as_bytes().chunks(80) {
            let segment = part.iter().fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
            path.push(segment);
        }
        path.join("progress.json")
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(super) async fn remote(directory: &Path, origin: &reqwest::Url) -> Self {
        let path = directory.join(Self::remote_path(origin));
        let journal_owner = {
            use std::collections::HashMap;
            use std::sync::{LazyLock, Mutex, Weak};
            use tokio::sync::Mutex as AsyncMutex;

            type JournalOwners = Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>;
            static JOURNALS: LazyLock<JournalOwners> = LazyLock::new(Mutex::default);
            let mut journals = JOURNALS.lock().unwrap_or_else(|error| error.into_inner());
            journals.retain(|_, owner| owner.strong_count() != 0);
            let slot = journals.entry(path.clone()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let owner = Arc::new(AsyncMutex::new(()));
                *slot = Arc::downgrade(&owner);
                owner
            })
        };
        let owner = journal_owner.lock_owned().await;
        Self {
            path,
            version: JournalVersion::default(),
            remote_owner: Some(Arc::new(owner)),
        }
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) async fn read(&self) -> Result<Journal> {
        let path = self.path.clone();
        let result = tokio::task::spawn_blocking(move || Journal::read(&path)).await?;
        self.version.0.store(
            result
                .as_ref()
                .is_err_and(|error| error.is::<crate::preferences::UnsupportedVersion>()),
            Ordering::Release,
        );
        result
    }

    pub(super) async fn persist(&self, journal: &Journal) -> Result<()> {
        tokio::task::spawn_blocking(self.write_task(journal)).await?
    }

    pub(super) fn write_task(
        &self,
        journal: &Journal,
    ) -> impl FnOnce() -> Result<()> + Send + 'static + use<> {
        let path = self.path.clone();
        let journal = journal.clone();
        let owner = self.remote_owner.clone();
        move || {
            // The write can outlive its canceled async session. Keep the
            // journal reserved until the worker finishes replacing it.
            let _owner = owner;
            journal.write(&path)
        }
    }
}
