// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The backup resource, as docs/lifecycle.md describes: a zip archive of the
//! application's records, which `GET` writes from a snapshot of the store and
//! `PUT` restores in place of the current ones.
//!
//! Both directions go through a temporary file in the data directory, so a
//! slow client holds no database transaction open and an upload is checked
//! whole before anything changes. The archive holds `backup.json`, the
//! contract's `Backup`, beside the torrent files, posters, and avatars.
//!
//! [`create_backup`] and [`restore_backup`] do the same for a stopped
//! application, through its store alone.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use torrplay_api as api;
use torrplay_core::engine::{Engine, EngineError, Inspection, InspectionCapacity, Source};
use torrplay_core::id::{FileId, InfoHashV1, ProfileId, TorrentId, UpNextEntryId, random_uuid};
use torrplay_core::image::{IMAGE_MAX_BYTES, ImageInfo, ImageType};
use torrplay_core::library::{self, Kind, Library};
use torrplay_core::lifecycle::{Configuration, DesiredState, StorageMode};
use torrplay_core::metadata::Metadata;
use torrplay_core::profiles::{
    self, DURATION_MAX_MS, PROFILE_LIMIT, Profile, ProfileKind, Progress, TITLE_PROGRESS_LIMIT,
    TitleKey, TitleProgress,
};
use torrplay_core::settings::{Explicit, LogLevel};
use torrplay_store::{
    BackupUsage, Contents, ImageOwner, ImageReader, Replacement, Snapshot, SnapshotContents, Store,
    StoredDismissal, StoredProgress, StoredSettings, StoredTemporaryProgress, StoredTitleProgress,
    StoredTorrent,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::app::{App, store_failed};
use crate::body::METAINFO_MAX_BYTES;
use crate::content::disposition;
use crate::headers::{MediaType, negotiate};
use crate::problem::{InvalidValue, Location, Problem, ProblemType};
use crate::representation::{BASE, NO_STORE, image_type};

const ZIP: &str = "application/zip";

/// The archive's document.
const DOCUMENT: &str = "backup.json";

/// The archive format this release writes, and the latest it reads.
const FORMAT_VERSION: i32 = 1;

/// The largest archive a restore accepts, and the most its entries may
/// inflate to together.
pub(crate) const BACKUP_MAX_BYTES: u64 = 16 << 30;

/// The most `backup.json` may inflate to.
const DOCUMENT_MAX_BYTES: u64 = 512 << 20;

/// What the data directory's temporary files of backups are named.
const TEMPORARY_PREFIX: &str = "backup-";
const TEMPORARY_SUFFIX: &str = ".tmp";

pub(crate) fn backup_path() -> String {
    format!("{BASE}/backup")
}

/// Deletes the temporary files of backups that a crash left in `directory`,
/// returning their paths. Blocks on disk I/O; run it at startup.
pub fn delete_temporary_files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut deleted = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let temporary = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with(TEMPORARY_PREFIX) && name.ends_with(TEMPORARY_SUFFIX)
            });
        if temporary && path.is_file() {
            std::fs::remove_file(&path)?;
            deleted.push(path);
        }
    }
    Ok(deleted)
}

/// A temporary file in the data directory, deleted when dropped, so neither
/// a failure nor a client that goes away leaves it behind.
struct TemporaryFile {
    path: PathBuf,
}

impl TemporaryFile {
    fn new(directory: &Path) -> Result<Self, Problem> {
        let id = random_uuid().map_err(|error| {
            tracing::error!(%error, "no random bytes for a backup's temporary file");
            Problem::internal()
        })?;
        Ok(Self {
            path: directory.join(format!("{TEMPORARY_PREFIX}{id}{TEMPORARY_SUFFIX}")),
        })
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        // A file that was never created, or is already gone, needs nothing.
        let _ = std::fs::remove_file(&self.path);
    }
}

fn insufficient_storage(needed: u64, free: u64) -> Problem {
    Problem::new(
        ProblemType::InsufficientStorage,
        format!("The backup needs {needed} bytes, and the data directory has {free} free."),
    )
}

/// Fails with `insufficient-storage` unless the data directory has `needed`
/// bytes free.
fn require_room<E: Engine>(app: &App<E>, needed: u64) -> Result<(), Problem> {
    match app.data_free_bytes() {
        Some(free) if free < needed => Err(insufficient_storage(needed, free)),
        _ => Ok(()),
    }
}

fn io_failed(error: &io::Error) -> Problem {
    if error.kind() == io::ErrorKind::StorageFull {
        Problem::new(
            ProblemType::InsufficientStorage,
            "The data directory ran out of space for the backup.",
        )
    } else {
        tracing::error!(%error, "a backup's temporary file failed");
        Problem::internal()
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Problem> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        tracing::error!(%error, "a backup's worker panicked");
        Problem::internal()
    })
}

async fn archive_work<T: Send + 'static>(
    permit: tokio::sync::OwnedMutexGuard<()>,
    work: impl FnOnce() -> Result<T, Problem> + Send + 'static,
) -> Result<(T, tokio::sync::OwnedMutexGuard<()>), Problem> {
    blocking(move || work().map(|value| (value, permit))).await?
}

fn time(value: SystemTime) -> DateTime<Utc> {
    value.into()
}

fn seconds(milliseconds: u64) -> f64 {
    // Durations are at most DURATION_MAX_MS, well within f64's precision.
    milliseconds as f64 / 1000.0
}

/// The archive's name, after the time it was written.
pub fn file_name(at: SystemTime) -> String {
    format!("torrplay-backup-{}.zip", time(at).format("%Y%m%dT%H%M%SZ"))
}

fn headers(name: &str, length: Option<u64>) -> Result<Response, Problem> {
    let mut response = StatusCode::OK.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
    if let Some(length) = length {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::try_from(disposition(name, false)).map_err(|_| Problem::internal())?,
    );
    // Torrent files may carry a private tracker's passkey.
    headers.insert(header::CACHE_CONTROL, NO_STORE);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

/// `GET /api/v1/backup`: writes the archive, then sends it.
pub(crate) async fn get<E: Engine>(
    State(app): State<Arc<App<E>>>,
    method: Method,
    request: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&request, ZIP)?;
    let now = app.now();
    let name = file_name(now);
    if method == Method::HEAD {
        // The length would take writing the archive, and an empty body of
        // unknown length claims none.
        let (parts, _) = headers(&name, None)?.into_parts();
        let unknown = futures_util::stream::empty::<Result<bytes::Bytes, io::Error>>();
        return Ok(Response::from_parts(parts, Body::from_stream(unknown)));
    }
    let directory = app.data_directory();
    let writing = app.backup_lane().await;
    // The snapshot is a copy of the database, and the archive at most as
    // large again.
    let database_bytes = tokio::fs::metadata(app.store().path())
        .await
        .map_or(0, |metadata| metadata.len());
    if cfg!(target_os = "android") {
        check_library(
            app.store().backup_usage().await.map_err(store_failed)?,
            false,
        )?;
        require_room(&app, MOBILE_DB + 2 * MOBILE_ZIP)?;
    } else {
        require_room(&app, database_bytes.saturating_mul(2))?;
    }
    let snapshot = TemporaryFile::new(&directory)?;
    app.store()
        .snapshot(&snapshot.path)
        .await
        .map_err(store_failed)?;
    let archive = TemporaryFile::new(&directory)?;
    let written = Written {
        application_version: env!("CARGO_PKG_VERSION"),
        created_at: now,
    };
    let versions = cfg!(target_os = "android").then(|| app.restore_versions());
    let ((archive, length), _writing) = archive_work(writing, move || {
        let file = File::create_new(&archive.path).map_err(|error| io_failed(&error))?;
        let length = write_archive(&snapshot.path, file, &written)?;
        if let Some(versions) = versions {
            let parsed = read_archive(&archive.path)?;
            let restored = check_mobile_sources::<E>(parsed, inspection_budget(&request))?;
            check_replacement(&snapshot.path, &archive.path, restored, versions)?;
        }
        Ok::<_, Problem>((archive, length))
    })
    .await?;
    let file = tokio::fs::File::open(&archive.path)
        .await
        .map_err(|error| io_failed(&error))?;
    // The stream owns the temporary file, which goes once it is sent or the
    // client goes away.
    let stream = tokio_util::io::ReaderStream::new(file).map(move |chunk| {
        let _owned = &archive;
        chunk
    });
    let (parts, _) = headers(&name, Some(length))?.into_parts();
    Ok(Response::from_parts(parts, Body::from_stream(stream)))
}

fn check_replacement(
    snapshot: &Path,
    archive: &Path,
    restored: Restored,
    versions: (u64, u64),
) -> Result<(), Problem> {
    let replacement = restored.replacement(archive, versions)?;
    let usage = Snapshot::replacement_usage(snapshot, replacement).map_err(store_failed)?;
    replacement_limit(usage).map_err(capacity)
}

/// What a backup records about the application that wrote it.
struct Written {
    application_version: &'static str,
    created_at: SystemTime,
}

/// A backup a restore could not take, which is never written.
fn over_bound(what: &str, bound: u64) -> Problem {
    tracing::error!(what, bound, "a backup would exceed what a restore accepts");
    Problem::new(
        ProblemType::InternalError,
        format!("The backup's {what} would exceed {bound} bytes, which a restore refuses."),
    )
}

// Provisional admission limits for the test APK. Bound the old and new
// libraries separately, including validation before any replacement.
const MOBILE_DB: u64 = 8 << 20;
const MOBILE_ZIP: u64 = 12 << 20;
const MOBILE_JSON: u64 = 256 << 10;

// Only the Android service supplies this private header. Unknown or missing
// tiers get the smallest allowance, even on an otherwise trusted request.
fn inspection_budget(request: &HeaderMap) -> usize {
    match request
        .get("x-torrplay-inspection-mib")
        .map(HeaderValue::as_bytes)
    {
        Some(b"128") => 128,
        Some(b"64") => 64,
        Some(b"32") => 32,
        _ => 16,
    }
}

// Private Android bridge signal. Only stable reason codes cross into the UI.
pub(crate) fn capacity(reason: &'static str) -> Problem {
    Problem::new(
        ProblemType::InternalError,
        "The backup exceeds this device's capacity.",
    )
    .with_header(
        header::HeaderName::from_static("x-torrplay-capacity"),
        HeaderValue::from_static(reason),
    )
}

pub(crate) fn replacement_fits(usage: BackupUsage) -> Result<(), torrplay_store::StoreError> {
    replacement_limit(usage).map_err(torrplay_store::StoreError::BackupCapacity)
}

fn replacement_limit(usage: BackupUsage) -> Result<(), &'static str> {
    library_limit(usage, true).map_err(|reason| match reason {
        "database" => "replacementDatabase",
        "rows" => "replacementRows",
        other => other,
    })
}

fn check_library(usage: BackupUsage, exporting: bool) -> Result<(), Problem> {
    library_limit(usage, exporting).map_err(capacity)
}

fn library_limit(usage: BackupUsage, exporting: bool) -> Result<(), &'static str> {
    if usage.live_bytes > MOBILE_DB as i64 {
        return Err("database");
    }
    if usage.rows > 4096 {
        return Err("rows");
    }
    if usage.torrents > 256 {
        return Err("torrents");
    }
    if exporting && usage.blobs >= 512 {
        return Err("entries");
    }
    if exporting && usage.largest_metainfo > 512 * 1024 {
        return Err("metainfo");
    }
    Ok(())
}

// Bound the directory before the ZIP reader builds its index. Mobile
// exports need neither ZIP64 nor a self-extracting prefix.
fn check_directory(file: &mut File) -> Result<(), Problem> {
    use std::io::{Seek, SeekFrom};
    let len = file.metadata().map_err(|e| io_failed(&e))?.len();
    if len > MOBILE_ZIP {
        return Err(capacity("zip"));
    }
    let mut tail = vec![0; len.min(65557) as usize];
    file.seek(SeekFrom::End(-(tail.len() as i64)))
        .and_then(|_| file.read_exact(&mut tail))
        .map_err(|e| io_failed(&e))?;
    let Some(offset) = tail.windows(4).rposition(|w| w == b"PK\x05\x06") else {
        return Err(invalid_archive("Missing ZIP directory."));
    };
    let end = &tail[offset..];
    if end.len() < 22 {
        return Err(invalid_archive("Truncated ZIP directory."));
    }
    let short = |i| u16::from_le_bytes([end[i], end[i + 1]]);
    let long = |i| u32::from_le_bytes([end[i], end[i + 1], end[i + 2], end[i + 3]]) as u64;
    if short(10) > 512 {
        return Err(capacity("entries"));
    }
    if short(8) != short(10)
        || long(12) > 256 * 1024
        || long(16) + long(12) + end.len() as u64 != len
        || end.len() != 22 + usize::from(short(20))
        || (offset >= 20 && &tail[offset - 20..offset - 16] == b"PK\x06\x07")
    {
        return Err(capacity("directory"));
    }
    file.rewind().map_err(|e| io_failed(&e))?;
    Ok(())
}

struct DocumentWriter<'a, W> {
    output: &'a mut W,
    total: u64,
    limit: u64,
}
impl<W: Write> Write for DocumentWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.total += bytes.len() as u64;
        if self.total > self.limit {
            return Err(io::Error::other("backup.json too large"));
        }
        self.output.write_all(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// Writes the archive of the snapshot at `snapshot` to `file`, returning its
/// length.
fn write_archive(snapshot: &Path, file: File, written: &Written) -> Result<u64, Problem> {
    if cfg!(target_os = "android") {
        check_library(Snapshot::usage(snapshot).map_err(store_failed)?, true)?;
    }
    let (snapshot, contents) = Snapshot::for_export(snapshot).map_err(store_failed)?;
    let mut zip = ZipWriter::new(BufWriter::new(file));
    let zip_failed = |error: zip::result::ZipError| match error {
        zip::result::ZipError::Io(error) => io_failed(&error),
        error => {
            tracing::error!(%error, "a backup's archive could not be written");
            Problem::internal()
        }
    };
    // Images and torrent files are compressed already or small.
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let stored = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(false);
    zip.start_file(DOCUMENT, deflated).map_err(zip_failed)?;
    let limit = if cfg!(target_os = "android") {
        MOBILE_JSON
    } else {
        DOCUMENT_MAX_BYTES
    };
    let mut sink = DocumentWriter {
        output: &mut zip,
        total: 0,
        limit,
    };
    if let Err(error) = serde_json::to_writer(&mut sink, &document(&contents, written)) {
        if sink.total > limit {
            return Err(if cfg!(target_os = "android") {
                capacity("json")
            } else {
                over_bound(DOCUMENT, limit)
            });
        }
        return Err(io_failed(&io::Error::from(error)));
    }
    let mut total = sink.total;
    let mut add = |zip: &mut ZipWriter<BufWriter<File>>,
                   name: String,
                   options: SimpleFileOptions,
                   bytes: &[u8]|
     -> Result<(), Problem> {
        total += bytes.len() as u64;
        if total > BACKUP_MAX_BYTES {
            return Err(over_bound("entries", BACKUP_MAX_BYTES));
        }
        zip.start_file(name, options).map_err(zip_failed)?;
        zip.write_all(bytes).map_err(|error| io_failed(&error))
    };
    for torrent in &contents.torrents {
        if let Some(bytes) = snapshot.metainfo(&torrent.id).map_err(store_failed)? {
            if bytes.len() > METAINFO_MAX_BYTES {
                return Err(over_bound("torrent file", METAINFO_MAX_BYTES as u64));
            }
            add(&mut zip, metainfo_entry(&torrent.id), stored, &bytes)?;
        }
        if torrent.poster.is_some() {
            let bytes = snapshot
                .poster(&torrent.id)
                .map_err(store_failed)?
                .ok_or_else(Problem::internal)?;
            add(&mut zip, poster_entry(&torrent.id), stored, &bytes)?;
        }
    }
    for profile in &contents.profiles {
        if profile.avatar.is_some() {
            let bytes = snapshot
                .avatar(&profile.id)
                .map_err(store_failed)?
                .ok_or_else(Problem::internal)?;
            add(&mut zip, avatar_entry(&profile.id), stored, &bytes)?;
        }
    }
    let mut writer = zip.finish().map_err(zip_failed)?;
    writer.flush().map_err(|error| io_failed(&error))?;
    let file = writer
        .into_inner()
        .map_err(|error| io_failed(error.error()))?;
    file.sync_all().map_err(|error| io_failed(&error))?;
    Ok(file.metadata().map_err(|error| io_failed(&error))?.len())
}

fn metainfo_entry(id: &TorrentId) -> String {
    format!("metainfo/{id}.torrent")
}

fn poster_entry(id: &TorrentId) -> String {
    format!("posters/{id}")
}

fn avatar_entry(id: &ProfileId) -> String {
    format!("avatars/{id}")
}

fn image(info: &ImageInfo) -> (api::ImageMediaType, i64, DateTime<Utc>) {
    (
        image_type(info.image_type),
        i64::try_from(info.size_bytes).unwrap_or(i64::MAX),
        time(info.updated_at),
    )
}

/// The `Backup` document of a snapshot's records.
// Serialize converted torrents one at a time. Blob data stays in the snapshot.
#[derive(serde::Serialize)]
struct Document<'a> {
    application_version: &'static str,
    created_at: DateTime<Utc>,
    format_version: i32,
    profiles: Vec<api::BackupProfile>,
    settings: api::BackupSettings,
    #[serde(serialize_with = "serialize_torrents")]
    torrents: &'a [StoredTorrent],
}

fn serialize_torrents<S: serde::Serializer>(
    items: &[StoredTorrent],
    out: S,
) -> Result<S::Ok, S::Error> {
    out.collect_seq(items.iter().map(torrent))
}

fn document<'a>(contents: &'a SnapshotContents, written: &Written) -> Document<'a> {
    let mut profiles: Vec<api::BackupProfile> = contents
        .profiles
        .iter()
        .map(|profile| api::BackupProfile {
            id: profile.id.to_string(),
            name: profile.name.clone(),
            kind: match profile.kind {
                ProfileKind::Person => api::ProfileKind::Person,
                ProfileKind::Device => api::ProfileKind::Device,
            },
            created_at: time(profile.created_at),
            avatar: profile.avatar.as_ref().map(|avatar| {
                let (media_type, size_bytes, updated_at) = image(avatar);
                api::BackupProfileAvatar {
                    media_type,
                    size_bytes,
                    updated_at,
                }
            }),
            progress: Vec::new(),
            title_progress: Vec::new(),
            temporary_progress: Vec::new(),
            dismissals: Vec::new(),
        })
        .collect();
    let index: HashMap<String, usize> = profiles
        .iter()
        .enumerate()
        .map(|(index, profile)| (profile.id.clone(), index))
        .collect();
    let of = |profile: &ProfileId| index.get(profile.as_str()).copied();
    for stored in &contents.progress {
        if let Some(at) = of(&stored.profile) {
            profiles[at].progress.push(api::BackupProgress {
                torrent_id: stored.torrent.to_string(),
                file_id: stored.file.to_string(),
                position_seconds: seconds(stored.progress.position_ms),
                duration_seconds: seconds(stored.progress.duration_ms),
                viewed_at: stored.progress.viewed_at.map(time),
                updated_at: time(stored.progress.updated_at),
            });
        }
    }
    for stored in &contents.titles {
        if let Some(at) = of(&stored.profile) {
            let progress = &stored.progress.progress;
            profiles[at].title_progress.push(api::BackupTitleProgress {
                title_key: stored.key.to_string(),
                position_seconds: seconds(progress.position_ms),
                duration_seconds: seconds(progress.duration_ms),
                viewed_at: progress.viewed_at.map(time),
                updated_at: time(progress.updated_at),
                torrent_id: stored
                    .progress
                    .played
                    .as_ref()
                    .map(|(torrent, _)| torrent.to_string()),
                file_id: stored
                    .progress
                    .played
                    .as_ref()
                    .map(|(_, file)| file.to_string()),
            });
        }
    }
    for stored in &contents.temporary_progress {
        if let Some(at) = of(&stored.profile) {
            profiles[at]
                .temporary_progress
                .push(api::BackupTemporaryProgress {
                    info_hash: info_hash(&stored.info_hash),
                    file_id: stored.file.to_string(),
                    position_seconds: seconds(stored.progress.position_ms),
                    duration_seconds: seconds(stored.progress.duration_ms),
                    viewed_at: stored.progress.viewed_at.map(time),
                    updated_at: time(stored.progress.updated_at),
                });
        }
    }
    for stored in &contents.dismissals {
        if let Some(at) = of(&stored.profile) {
            profiles[at].dismissals.push(api::BackupDismissal {
                up_next_entry_id: stored.entry.to_string(),
                torrent_id: stored.torrent.to_string(),
                dismissed_at: time(stored.at),
            });
        }
    }
    Document {
        format_version: FORMAT_VERSION,
        application_version: written.application_version,
        created_at: time(written.created_at),
        settings: settings(&contents.settings.explicit),
        torrents: &contents.torrents,
        profiles,
    }
}

fn info_hash(value: &InfoHashV1) -> api::InfoHash {
    api::InfoHash {
        algorithm: api::InfoHashAlgorithm::Sha1,
        value: value.to_string(),
    }
}

fn torrent(stored: &StoredTorrent) -> api::BackupTorrent {
    let configuration = &stored.configuration;
    let library = configuration.library();
    api::BackupTorrent {
        id: stored.id.to_string(),
        info_hash: info_hash(&stored.info_hash),
        created_at: time(stored.created_at),
        magnet_uri: stored.magnet_uri.clone(),
        configuration: api::BackupTorrentConfiguration {
            desired_state: match configuration.desired_state() {
                DesiredState::Started => api::DesiredState::Started,
                DesiredState::Paused => api::DesiredState::Paused,
            },
            storage_mode: match configuration.storage_mode() {
                StorageMode::Memory => api::StorageMode::Memory,
                StorageMode::Disk => api::StorageMode::Disk,
            },
            title: library.title.clone(),
            kind: library.kind.map(|kind| match kind {
                Kind::Movie => api::TorrentKind::Movie,
                Kind::Series => api::TorrentKind::Series,
                Kind::Other => api::TorrentKind::Other,
            }),
            year: library.year.map(i32::from),
            imdb_id: library.imdb_id.clone(),
            description: library.description.clone(),
            categories: library.categories.clone(),
            genres: library.genres.clone(),
        },
        poster: stored.poster.as_ref().map(|poster| {
            let (media_type, size_bytes, updated_at) = image(poster);
            api::BackupTorrentPoster {
                media_type,
                size_bytes,
                updated_at,
            }
        }),
    }
}

fn number(value: Option<u64>) -> Option<i64> {
    value.map(|value| i64::try_from(value).unwrap_or(i64::MAX))
}

fn small(value: Option<u64>) -> Option<i32> {
    value.map(|value| i32::try_from(value).unwrap_or(i32::MAX))
}

fn settings(explicit: &Explicit) -> api::BackupSettings {
    api::BackupSettings {
        piece_wait_timeout_seconds: small(explicit.piece_wait_timeout_seconds),
        idle_reader_timeout_seconds: small(explicit.idle_reader_timeout_seconds),
        torrent_idle_reader_limit: small(explicit.torrent_idle_reader_limit),
        idle_reader_limit: small(explicit.idle_reader_limit),
        shutdown_drain_seconds: small(explicit.shutdown_drain_seconds),
        torrent_peer_limit: small(explicit.torrent_peer_limit),
        cache_capacity_bytes: number(explicit.cache_capacity_bytes),
        memory_torrent_idle_timeout_seconds: small(explicit.memory_torrent_idle_timeout_seconds),
        temporary_torrent_idle_timeout_seconds: small(
            explicit.temporary_torrent_idle_timeout_seconds,
        ),
        temporary_torrent_grace_seconds: small(explicit.temporary_torrent_grace_seconds),
        temporary_torrent_limit: small(explicit.temporary_torrent_limit),
        temporary_torrent_progress_retention_seconds: small(
            explicit.temporary_torrent_progress_retention_seconds,
        ),
        background_downloads_enabled: explicit.background_downloads_enabled,
        dlna_enabled: explicit.dlna_enabled,
        dlna_name: explicit.dlna_name.clone(),
        dht_enabled: explicit.dht_enabled,
        additional_trackers: (!explicit.additional_trackers.is_empty())
            .then(|| explicit.additional_trackers.clone()),
        log_level: explicit.log_level.map(|level| match level {
            LogLevel::Error => api::LogLevel::Error,
            LogLevel::Warn => api::LogLevel::Warn,
            LogLevel::Info => api::LogLevel::Info,
            LogLevel::Debug => api::LogLevel::Debug,
            LogLevel::Trace => api::LogLevel::Trace,
        }),
    }
}

/// `PUT /api/v1/backup`: receives the archive, checks it whole, and
/// replaces the records with its own.
pub(crate) async fn set<E: Engine>(
    State(app): State<Arc<App<E>>>,
    request: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    app.require_engine()?;
    if MediaType::of_request(&request).is_none_or(|media| media.essence != ZIP) {
        return Err(Problem::new(
            ProblemType::UnsupportedMediaType,
            format!("The operation accepts {ZIP}."),
        )
        .with_header(header::ACCEPT, HeaderValue::from_static(ZIP)));
    }
    let declared = request
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > BACKUP_MAX_BYTES) {
        return Err(too_large());
    }
    if let Some(length) = declared {
        require_room(&app, length)?;
    }
    let upload = TemporaryFile::new(&app.data_directory())?;
    let mobile = cfg!(target_os = "android");
    let admission = if mobile {
        check_library(
            app.store().backup_usage().await.map_err(store_failed)?,
            false,
        )
        .and_then(|()| require_room(&app, MOBILE_DB * 2 + MOBILE_ZIP))
    } else {
        Ok(())
    };
    receive(body, &upload.path, app.body_timeout(), mobile, admission).await?;
    let path = upload.path.clone();
    let (restored, permit) = if mobile {
        let permit = app.backup_lane().await;
        app.require_engine()?;
        let (restored, permit) = archive_work(permit, move || {
            check_mobile_sources::<E>(read_archive(&path)?, inspection_budget(&request))
        })
        .await?;
        (restored, Some(permit))
    } else {
        let parsed = blocking(move || read_archive(&path)).await??;
        let mut inspections = Vec::with_capacity(parsed.torrents.len());
        for (index, source) in sources(&parsed) {
            inspections.push(SourceCheck {
                index,
                magnet: matches!(source, Source::MagnetUri(_)),
                result: app.engine().inspect(&source).await,
            });
        }
        (check_sources(parsed, inspections)?, None)
    };
    let path = upload.path.clone();
    app.restore_backup(restored, images(path, Some(upload)), permit)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Reads the posters and avatars of the archive at `path` as a replacement
/// writes them, keeping `upload`, the archive's temporary file, until then.
fn images(path: PathBuf, upload: Option<TemporaryFile>) -> ImageReader {
    let mut archive = None;
    Box::new(move |owner: ImageOwner<'_>| {
        let _owned = &upload;
        let archive = match &mut archive {
            Some(archive) => archive,
            None => archive.insert(ZipArchive::new(File::open(&path)?).map_err(io::Error::other)?),
        };
        let name = match owner {
            ImageOwner::Torrent(id) => poster_entry(id),
            ImageOwner::Profile(id) => avatar_entry(id),
        };
        let mut bytes = Vec::new();
        archive
            .by_name(&name)
            .map_err(io::Error::other)?
            .take(IMAGE_MAX_BYTES as u64)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn too_large() -> Problem {
    Problem::new(
        ProblemType::ContentTooLarge,
        format!("The request body exceeds {BACKUP_MAX_BYTES} bytes."),
    )
}

/// Writes the body to `path` as it arrives, refusing one that grows past
/// [`BACKUP_MAX_BYTES`] or stops arriving for the request body timeout.
async fn receive(
    body: Body,
    path: &Path,
    timeout: Duration,
    mobile: bool,
    admission: Result<(), Problem>,
) -> Result<(), Problem> {
    // Android reads the response only after closing its chunked request.
    // Drain a rejected upload within the same size and time limits so a
    // broken pipe cannot mask the server's capacity reason.
    let mut output = match admission {
        Ok(()) => tokio::fs::File::create_new(path)
            .await
            .map_err(|error| io_failed(&error)),
        Err(error) => Err(error),
    };
    if !mobile && let Err(error) = output {
        return Err(error);
    }
    let mut body = body;
    let mut received = 0u64;
    loop {
        let frame = match tokio::time::timeout(timeout, body.frame()).await {
            Ok(Some(frame)) => frame.map_err(|_| {
                Problem::new(
                    ProblemType::MalformedRequest,
                    "The request body could not be read.",
                )
            })?,
            Ok(None) => break,
            Err(_) => {
                return Err(Problem::new(
                    ProblemType::RequestTimeout,
                    format!(
                        "The request body stopped arriving for {} seconds.",
                        timeout.as_secs()
                    ),
                )
                .with_header(header::CONNECTION, HeaderValue::from_static("close")));
            }
        };
        if let Ok(data) = frame.into_data() {
            received += data.len() as u64;
            if received > BACKUP_MAX_BYTES {
                return Err(too_large());
            }
            if mobile && received > MOBILE_ZIP {
                return Err(capacity("zip"));
            }
            if let Ok(file) = &mut output
                && let Err(error) = file.write_all(&data).await
            {
                if !mobile {
                    return Err(io_failed(&error));
                }
                output = Err(io_failed(&error));
            }
        }
    }
    finish_upload(output?).await
}

async fn finish_upload(mut output: tokio::fs::File) -> Result<(), Problem> {
    // Tokio can defer an ENOSPC from the final write until flush.
    output.flush().await.map_err(|error| io_failed(&error))?;
    output.sync_all().await.map_err(|error| io_failed(&error))
}

/// What an archive holds, checked as far as it can be without the engine.
pub(crate) struct Parsed {
    torrents: Vec<ParsedTorrent>,
    explicit: Explicit,
    profiles: Vec<Profile>,
    progress: Vec<(String, StoredProgress)>,
    titles: Vec<StoredTitleProgress>,
    temporary_progress: Vec<StoredTemporaryProgress>,
    dismissals: Vec<StoredDismissal>,
}

struct ParsedTorrent {
    pointer: String,
    id: TorrentId,
    info_hash: InfoHashV1,
    created_at: SystemTime,
    desired_state: DesiredState,
    storage_mode: StorageMode,
    library: Library,
    magnet_uri: Option<String>,
    metainfo: Option<Vec<u8>>,
    poster: Option<ImageInfo>,
}

/// The records a restore writes, checked whole.
pub(crate) struct Restored {
    /// The torrents, whose configurations take their versions when written.
    pub(crate) torrents: Vec<RestoredTorrent>,
    pub(crate) explicit: Explicit,
    pub(crate) profiles: Vec<Profile>,
    pub(crate) progress: Vec<StoredProgress>,
    pub(crate) titles: Vec<StoredTitleProgress>,
    pub(crate) temporary_progress: Vec<StoredTemporaryProgress>,
    pub(crate) dismissals: Vec<StoredDismissal>,
}

impl Restored {
    fn replacement(
        self,
        archive: &Path,
        (version, settings_version): (u64, u64),
    ) -> Result<Replacement, Problem> {
        Ok(Replacement {
            torrents: stored_torrents(self.torrents, version)?,
            settings: StoredSettings {
                explicit: self.explicit,
                version: settings_version,
            },
            profiles: self.profiles,
            progress: self.progress,
            titles: self.titles,
            temporary_progress: self.temporary_progress,
            dismissals: self.dismissals,
            images: images(archive.to_owned(), None),
        })
    }
}

/// A torrent a restore writes, before its configuration's version is drawn.
pub(crate) struct RestoredTorrent {
    pub(crate) id: TorrentId,
    pub(crate) info_hash: InfoHashV1,
    pub(crate) created_at: SystemTime,
    pub(crate) desired_state: DesiredState,
    pub(crate) storage_mode: StorageMode,
    pub(crate) library: Library,
    pub(crate) magnet_uri: Option<String>,
    pub(crate) metainfo: Option<Vec<u8>>,
    pub(crate) poster: Option<ImageInfo>,
}

fn invalid_archive(detail: impl Into<String>) -> Problem {
    Problem::new(ProblemType::ValidationFailed, detail)
}

/// Reads an entry of at most `bound` bytes, refusing a larger one before
/// inflating it and again while reading, since its header may not tell
/// the truth.
fn entry(
    archive: &mut ZipArchive<File>,
    name: &str,
    bound: u64,
) -> Result<Option<Vec<u8>>, String> {
    let mut file = match archive.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(format!("Its entry {name} cannot be read: {error}.")),
    };
    if file.encrypted() {
        return Err(format!("Its entry {name} is encrypted."));
    }
    if file.size() > bound {
        return Err(format!("Its entry {name} inflates past {bound} bytes."));
    }
    let declared = file.size();
    let bound = if cfg!(target_os = "android") {
        declared
    } else {
        bound
    };
    let mut bytes = Vec::new();
    file.by_ref()
        .take(bound + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Its entry {name} cannot be read: {error}."))?;
    if bytes.len() as u64 > bound || (cfg!(target_os = "android") && bytes.len() as u64 != declared)
    {
        return Err(format!("Its entry {name} inflates past {bound} bytes."));
    }
    Ok(Some(bytes))
}

/// Reads and checks the archive at `path`: its entries, `backup.json`, and
/// every rule a restore holds it to that needs no engine.
fn read_archive(path: &Path) -> Result<Parsed, Problem> {
    let mut file = File::open(path).map_err(|error| io_failed(&error))?;
    if cfg!(target_os = "android") {
        check_directory(&mut file)?;
    }
    let mut archive =
        ZipArchive::new(file).map_err(|_| invalid_archive("The backup is not a zip archive."))?;
    let mut names = HashSet::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        let unreadable = |error| invalid_archive(format!("The archive cannot be read: {error}."));
        let file = archive.by_index_raw(index).map_err(unreadable)?;
        let name = file.name().map_err(unreadable)?.into_owned();
        if file.encrypted() {
            return Err(invalid_archive(format!("Its entry {name} is encrypted.")));
        }
        total = total.saturating_add(file.size());
        if cfg!(target_os = "android") {
            if total > MOBILE_DB {
                return Err(capacity("inflated"));
            }
            if name.len() > 256 {
                return Err(capacity("filename"));
            }
            if name == DOCUMENT && file.size() > MOBILE_JSON {
                return Err(capacity("json"));
            }
            if name.starts_with("metainfo/") && file.size() > 512 * 1024 {
                return Err(capacity("metainfo"));
            }
        }
        if !file.is_dir() {
            names.insert(name);
        } else if !matches!(name.as_str(), "metainfo/" | "posters/" | "avatars/") {
            return Err(invalid_archive(format!(
                "The archive holds {name}, which a backup does not."
            )));
        }
    }
    if total > BACKUP_MAX_BYTES {
        return Err(invalid_archive(format!(
            "Its entries inflate past {BACKUP_MAX_BYTES} bytes."
        )));
    }
    let document = entry(&mut archive, DOCUMENT, DOCUMENT_MAX_BYTES)
        .map_err(invalid_archive)?
        .ok_or_else(|| invalid_archive("The archive holds no backup.json."))?;
    let (backup, mut errors) = if cfg!(target_os = "android") {
        mobile_document(&document)?
    } else {
        let value: Value = serde_json::from_slice(&document)
            .map_err(|error| invalid_archive(format!("Its backup.json is not JSON: {error}.")))?;

        if let Some(version) = value.get("format_version").and_then(Value::as_i64)
            && version > i64::from(FORMAT_VERSION)
        {
            return Err(Problem::invalid_body(vec![InvalidValue::pointer(
                "/format_version",
                format!("Is a later format than {FORMAT_VERSION}, which this release reads."),
            )]));
        }
        let backup: api::Backup = api::Backup::deserialize(&value).map_err(|error| {
            invalid_archive(format!("Its backup.json is not a Backup: {error}."))
        })?;

        let mut errors = Vec::new();
        let typed = serde_json::to_value(&backup).map_err(|_| Problem::internal())?;
        unknown_members(&value, &typed, &mut String::new(), &mut errors);
        drop((value, typed));
        (backup, errors)
    };
    drop(document);
    if backup.format_version < 1 {
        errors.push(InvalidValue::pointer(
            "/format_version",
            "Must be at least 1.",
        ));
    }
    let mut parsed = Checker {
        errors,
        names: &names,
        archive: &mut archive,
    }
    .check(backup);
    if let Ok(parsed) = &mut parsed {
        let mut expected: HashSet<String> = HashSet::from([DOCUMENT.to_owned()]);
        for torrent in &parsed.torrents {
            if torrent.metainfo.is_some() {
                expected.insert(metainfo_entry(&torrent.id));
            }
            if torrent.poster.is_some() {
                expected.insert(poster_entry(&torrent.id));
            }
        }
        for profile in &parsed.profiles {
            if profile.avatar.is_some() {
                expected.insert(avatar_entry(&profile.id));
            }
        }
        if let Some(extra) = names.iter().find(|name| !expected.contains(*name)) {
            return Err(invalid_archive(format!(
                "The archive holds {extra}, which its backup.json does not name."
            )));
        }
    }
    parsed
}

// Count structural bytes without allocating a JSON tree. The parser still
// validates strings and escapes after this admission check.
fn within_structure_limit(bytes: &[u8]) -> bool {
    let mut string = false;
    let mut tokens = 0;
    let mut input = bytes.iter().copied();
    while let Some(byte) = input.next() {
        match byte {
            b'\\' if string => {
                input.next();
            }
            b'"' => string = !string,
            b',' | b'{' | b'[' if !string => {
                tokens += 1;
                if tokens > 16384 {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

// Borrow the arrays from the bounded document. Check members one record
// at a time so the typed archive never coexists with two full JSON trees.
fn mobile_document(bytes: &[u8]) -> Result<(api::Backup, Vec<InvalidValue>), Problem> {
    use serde_json::value::RawValue;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input<'a> {
        format_version: i32,
        created_at: DateTime<Utc>,
        application_version: String,
        #[serde(borrow)]
        settings: &'a RawValue,
        #[serde(borrow)]
        profiles: Vec<&'a RawValue>,
        #[serde(borrow)]
        torrents: Vec<&'a RawValue>,
    }
    fn record<T: serde::de::DeserializeOwned + serde::Serialize>(
        raw: &RawValue,
        mut at: String,
        errors: &mut Vec<InvalidValue>,
    ) -> Result<T, Problem> {
        if raw.get().len() > 128 * 1024 {
            return Err(capacity("record"));
        }
        let given: Value = serde_json::from_str(raw.get())
            .map_err(|_| invalid_archive("Invalid backup record."))?;
        let typed =
            T::deserialize(&given).map_err(|_| invalid_archive("Invalid backup record."))?;
        let encoded = serde_json::to_value(&typed).map_err(|_| Problem::internal())?;
        unknown_members(&given, &encoded, &mut at, errors);
        Ok(typed)
    }
    // Bound the number of structural tokens before allocating vectors.
    if !within_structure_limit(bytes) {
        return Err(capacity("complexity"));
    }
    let input: Input =
        serde_json::from_slice(bytes).map_err(|_| invalid_archive("Invalid backup.json."))?;
    if input.format_version > FORMAT_VERSION {
        return Err(invalid_archive("Unsupported backup format."));
    }
    if input.torrents.len() > 256 {
        return Err(capacity("torrents"));
    }
    if input.profiles.len() > PROFILE_LIMIT + 1 {
        return Err(capacity("profiles"));
    }
    let mut errors = Vec::new();
    let backup = api::Backup {
        format_version: input.format_version,
        application_version: input.application_version,
        created_at: input.created_at,
        settings: record(input.settings, "/settings".into(), &mut errors)?,
        profiles: input
            .profiles
            .into_iter()
            .enumerate()
            .map(|(i, r)| record(r, format!("/profiles/{i}"), &mut errors))
            .collect::<Result<_, _>>()?,
        torrents: input
            .torrents
            .into_iter()
            .enumerate()
            .map(|(i, r)| record(r, format!("/torrents/{i}"), &mut errors))
            .collect::<Result<_, _>>()?,
    };
    Ok((backup, errors))
}

/// Adds a pointer for each member of `given` that the typed document left
/// out, since the generated types ignore members they do not know.
fn unknown_members(given: &Value, typed: &Value, at: &mut String, errors: &mut Vec<InvalidValue>) {
    match (given, typed) {
        (Value::Object(given), Value::Object(typed)) => {
            for (name, value) in given {
                let length = at.len();
                at.push('/');
                at.push_str(&name.replace('~', "~0").replace('/', "~1"));
                match typed.get(name) {
                    Some(typed) => unknown_members(value, typed, at, errors),
                    None => errors.push(InvalidValue::pointer(
                        at.clone(),
                        if value.is_null() {
                            "Must not be null."
                        } else {
                            "Is not a member a backup has."
                        },
                    )),
                }
                at.truncate(length);
            }
        }
        (Value::Array(given), Value::Array(typed)) => {
            for (index, (value, typed)) in given.iter().zip(typed).enumerate() {
                let length = at.len();
                at.push('/');
                at.push_str(&index.to_string());
                unknown_members(value, typed, at, errors);
                at.truncate(length);
            }
        }
        _ => {}
    }
}

/// Checks a typed document against the rules that need no engine.
struct Checker<'a> {
    errors: Vec<InvalidValue>,
    names: &'a HashSet<String>,
    archive: &'a mut ZipArchive<File>,
}

impl Checker<'_> {
    fn fail(&mut self, pointer: impl Into<String>, detail: impl Into<String>) {
        self.errors.push(InvalidValue::pointer(pointer, detail));
    }

    fn check(mut self, backup: api::Backup) -> Result<Parsed, Problem> {
        let explicit = self.settings(&backup.settings);
        let mut torrents = Vec::new();
        let mut ids = HashSet::new();
        let mut info_hashes = HashSet::new();
        for (index, torrent) in backup.torrents.into_iter().enumerate() {
            let pointer = format!("/torrents/{index}");
            // ZIP admission charges each member once. Claim its ID before
            // reading any blob, even if subsequent validation fails.
            if let Some(id) = TorrentId::from_stored(&torrent.id)
                && !ids.insert(id)
            {
                self.fail(format!("{pointer}/id"), "Repeats an earlier torrent's ID.");
                continue;
            }
            if let Some(parsed) = self.torrent(&pointer, torrent) {
                if !info_hashes.insert(parsed.info_hash) {
                    self.fail(
                        format!("{pointer}/info_hash"),
                        "Repeats an earlier torrent's info hash.",
                    );
                }
                torrents.push(parsed);
            }
        }
        let mut parsed = Parsed {
            torrents,
            explicit,
            profiles: Vec::new(),
            progress: Vec::new(),
            titles: Vec::new(),
            temporary_progress: Vec::new(),
            dismissals: Vec::new(),
        };
        let mut names = HashSet::new();
        let mut profile_ids = HashSet::new();
        let (mut people, mut devices) = (0, 0);
        for (index, profile) in backup.profiles.into_iter().enumerate() {
            let pointer = format!("/profiles/{index}");
            if let Some(found) = self.profile(&pointer, profile, &ids, &mut parsed) {
                if !profile_ids.insert(found.id.clone()) {
                    self.fail(format!("{pointer}/id"), "Repeats an earlier profile's ID.");
                }
                if !names.insert(found.name.clone()) {
                    self.fail(
                        format!("{pointer}/name"),
                        "Repeats an earlier profile's name.",
                    );
                }
                match found.kind {
                    ProfileKind::Person => people += 1,
                    ProfileKind::Device => devices += 1,
                }
                parsed.profiles.push(found);
            }
        }
        if devices != 1 {
            self.fail("/profiles", "Must hold exactly one device profile.");
        }
        if people == 0 {
            self.fail("/profiles", "Must hold at least one person profile.");
        }
        if people > PROFILE_LIMIT {
            self.fail(
                "/profiles",
                format!("Must hold at most {PROFILE_LIMIT} person profiles."),
            );
        }
        if self.errors.is_empty() {
            Ok(parsed)
        } else {
            Err(Problem::invalid_body(self.errors))
        }
    }

    fn settings(&mut self, given: &api::BackupSettings) -> Explicit {
        let mut unsigned = |name: &str, value: Option<i64>| {
            value.and_then(|value| match u64::try_from(value) {
                Ok(value) => Some(value),
                Err(_) => {
                    self.errors.push(InvalidValue::pointer(
                        format!("/settings/{name}"),
                        "Must not be negative.",
                    ));
                    None
                }
            })
        };
        let explicit = Explicit {
            piece_wait_timeout_seconds: unsigned(
                "piece_wait_timeout_seconds",
                given.piece_wait_timeout_seconds.map(i64::from),
            ),
            idle_reader_timeout_seconds: unsigned(
                "idle_reader_timeout_seconds",
                given.idle_reader_timeout_seconds.map(i64::from),
            ),
            torrent_idle_reader_limit: unsigned(
                "torrent_idle_reader_limit",
                given.torrent_idle_reader_limit.map(i64::from),
            ),
            idle_reader_limit: unsigned(
                "idle_reader_limit",
                given.idle_reader_limit.map(i64::from),
            ),
            shutdown_drain_seconds: unsigned(
                "shutdown_drain_seconds",
                given.shutdown_drain_seconds.map(i64::from),
            ),
            torrent_peer_limit: unsigned(
                "torrent_peer_limit",
                given.torrent_peer_limit.map(i64::from),
            ),
            cache_capacity_bytes: unsigned("cache_capacity_bytes", given.cache_capacity_bytes),
            memory_torrent_idle_timeout_seconds: unsigned(
                "memory_torrent_idle_timeout_seconds",
                given.memory_torrent_idle_timeout_seconds.map(i64::from),
            ),
            temporary_torrent_idle_timeout_seconds: unsigned(
                "temporary_torrent_idle_timeout_seconds",
                given.temporary_torrent_idle_timeout_seconds.map(i64::from),
            ),
            temporary_torrent_grace_seconds: unsigned(
                "temporary_torrent_grace_seconds",
                given.temporary_torrent_grace_seconds.map(i64::from),
            ),
            temporary_torrent_limit: unsigned(
                "temporary_torrent_limit",
                given.temporary_torrent_limit.map(i64::from),
            ),
            temporary_torrent_progress_retention_seconds: unsigned(
                "temporary_torrent_progress_retention_seconds",
                given
                    .temporary_torrent_progress_retention_seconds
                    .map(i64::from),
            ),
            background_downloads_enabled: given.background_downloads_enabled,
            dlna_enabled: given.dlna_enabled,
            dlna_name: given.dlna_name.clone(),
            dht_enabled: given.dht_enabled,
            additional_trackers: given.additional_trackers.clone().unwrap_or_default(),
            log_level: given
                .log_level
                .as_ref()
                .and_then(|level| LogLevel::parse(level.as_str())),
        };
        if let Err(invalid) = explicit.validate() {
            for invalid in invalid {
                self.fail(format!("/settings/{}", invalid.name), invalid.detail);
            }
        }
        explicit
    }

    /// Reads the file `name` an entry of the document names, at most
    /// `bound` bytes, failing at `pointer` if it is missing or too large.
    fn file(&mut self, pointer: &str, name: &str, bound: u64) -> Option<Vec<u8>> {
        if !self.names.contains(name) {
            self.fail(pointer, format!("Names {name}, which the archive lacks."));
            return None;
        }
        match entry(self.archive, name, bound) {
            Ok(Some(bytes)) => Some(bytes),
            Ok(None) => {
                self.fail(pointer, format!("Names {name}, which the archive lacks."));
                None
            }
            Err(detail) => {
                self.fail(pointer, detail);
                None
            }
        }
    }

    /// Checks an image's description against its file's bytes.
    fn image(
        &mut self,
        pointer: &str,
        name: &str,
        media_type: &api::ImageMediaType,
        size_bytes: i64,
        updated_at: DateTime<Utc>,
    ) -> Option<ImageInfo> {
        let bytes = self.file(pointer, name, IMAGE_MAX_BYTES as u64)?;
        let image_type = ImageType::parse(media_type.as_str())?;
        if u64::try_from(size_bytes).ok() != Some(bytes.len() as u64) {
            self.fail(
                format!("{pointer}/size_bytes"),
                format!("Is not the size of {name}, {} bytes.", bytes.len()),
            );
            return None;
        }
        if !image_type.matches(&bytes) {
            self.fail(
                format!("{pointer}/media_type"),
                format!("Is not the type of {name}."),
            );
            return None;
        }
        Some(ImageInfo::of(image_type, &bytes, updated_at.into()))
    }

    fn torrent(&mut self, pointer: &str, given: api::BackupTorrent) -> Option<ParsedTorrent> {
        let id = TorrentId::from_stored(&given.id);
        if id.is_none() {
            self.fail(format!("{pointer}/id"), "Is not a torrent ID.");
        }
        let info_hash = InfoHashV1::from_hex(&given.info_hash.value);
        if info_hash.is_none() {
            self.fail(
                format!("{pointer}/info_hash/value"),
                "Is not a v1 info hash.",
            );
        }
        let library = self.library(&format!("{pointer}/configuration"), &given.configuration);
        let (id, info_hash, library) = (id?, info_hash?, library?);
        if let Some(uri) = &given.magnet_uri
            && let Err(detail) = crate::torrents::check_magnet_length(uri)
        {
            self.fail(format!("{pointer}/magnet_uri"), detail);
            return None;
        }
        let metainfo = if self.names.contains(&metainfo_entry(&id)) || given.magnet_uri.is_none() {
            Some(self.file(pointer, &metainfo_entry(&id), METAINFO_MAX_BYTES as u64)?)
        } else {
            None
        };
        let poster = match &given.poster {
            Some(poster) => Some(self.image(
                &format!("{pointer}/poster"),
                &poster_entry(&id),
                &poster.media_type,
                poster.size_bytes,
                poster.updated_at,
            )?),
            None => None,
        };
        Some(ParsedTorrent {
            pointer: pointer.to_owned(),
            id,
            info_hash,
            created_at: given.created_at.into(),
            desired_state: DesiredState::parse(given.configuration.desired_state.as_str())?,
            storage_mode: StorageMode::parse(given.configuration.storage_mode.as_str())?,
            library,
            magnet_uri: given.magnet_uri,
            metainfo,
            poster,
        })
    }

    /// Normalizes library members as a write does.
    fn library(
        &mut self,
        pointer: &str,
        given: &api::BackupTorrentConfiguration,
    ) -> Option<Library> {
        let errors = self.errors.len();
        let mut text =
            |name: &str,
             value: &Option<String>,
             normalize: fn(&str) -> Result<String, library::TextError>| {
                value.as_deref().and_then(|value| match normalize(value) {
                    Ok(text) => Some(text),
                    Err(error) => {
                        self.errors.push(InvalidValue::pointer(
                            format!("{pointer}/{name}"),
                            error.to_string(),
                        ));
                        None
                    }
                })
            };
        let title = text("title", &given.title, library::normalize_title);
        let description = text(
            "description",
            &given.description,
            library::normalize_description,
        );
        let mut labels = |name: &str, values: &[String]| {
            library::normalize_labels(values.iter().map(String::as_str))
                .map_err(|error| {
                    self.errors.push(InvalidValue::pointer(
                        format!("{pointer}/{name}"),
                        error.to_string(),
                    ));
                })
                .unwrap_or_default()
        };
        let categories = labels("categories", &given.categories);
        let genres = labels("genres", &given.genres);
        let year = given.year.and_then(|year| {
            let year = u16::try_from(year)
                .ok()
                .filter(|year| library::YEARS.contains(year));
            if year.is_none() {
                self.fail(
                    format!("{pointer}/year"),
                    format!(
                        "Must be from {} to {}.",
                        library::YEARS.start(),
                        library::YEARS.end()
                    ),
                );
            }
            year
        });
        if let Some(imdb_id) = &given.imdb_id
            && !library::is_imdb_id(imdb_id)
        {
            self.fail(format!("{pointer}/imdb_id"), "Is not an IMDb title ID.");
        }
        (self.errors.len() == errors).then(|| Library {
            title,
            kind: given
                .kind
                .as_ref()
                .and_then(|kind| Kind::parse(kind.as_str())),
            year,
            imdb_id: given.imdb_id.clone(),
            description,
            categories,
            genres,
        })
    }

    fn progress(&mut self, pointer: &str, position: f64, duration: f64) -> Option<(u64, u64)> {
        let milliseconds = |seconds: f64| {
            let milliseconds = (seconds * 1000.0).round();
            (seconds.is_finite() && seconds >= 0.0 && milliseconds <= DURATION_MAX_MS as f64)
                .then_some(milliseconds as u64)
        };
        let duration = milliseconds(duration).filter(|&duration| duration > 0);
        if duration.is_none() {
            self.fail(
                format!("{pointer}/duration_seconds"),
                "Must be a number above 0, to the millisecond, and at most 1000000.",
            );
        }
        let position =
            milliseconds(position).filter(|&position| duration.is_none_or(|d| position <= d));
        if position.is_none() {
            self.fail(
                format!("{pointer}/position_seconds"),
                "Must be a number from 0 to the duration.",
            );
        }
        Some((position?, duration?))
    }

    fn profile(
        &mut self,
        pointer: &str,
        given: api::BackupProfile,
        torrents: &HashSet<TorrentId>,
        parsed: &mut Parsed,
    ) -> Option<Profile> {
        let id = ProfileId::from_stored(&given.id);
        if id.is_none() {
            self.fail(format!("{pointer}/id"), "Is not a profile ID.");
        }
        let name = match profiles::normalize_profile_name(&given.name) {
            Ok(name) => Some(name),
            Err(error) => {
                self.fail(format!("{pointer}/name"), error.to_string());
                None
            }
        };
        let (id, name) = (id?, name?);
        let avatar = match &given.avatar {
            Some(avatar) => Some(self.image(
                &format!("{pointer}/avatar"),
                &avatar_entry(&id),
                &avatar.media_type,
                avatar.size_bytes,
                avatar.updated_at,
            )?),
            None => None,
        };
        for (index, given) in given.progress.iter().enumerate() {
            let at = format!("{pointer}/progress/{index}");
            let torrent =
                TorrentId::from_stored(&given.torrent_id).filter(|id| torrents.contains(id));
            if torrent.is_none() {
                self.fail(
                    format!("{at}/torrent_id"),
                    "Names no torrent of the backup.",
                );
            }
            let file = FileId::from_stored(&given.file_id);
            if file.is_none() {
                self.fail(format!("{at}/file_id"), "Is not a file ID.");
            }
            if let (Some(torrent), Some(file), Some((position_ms, duration_ms))) = (
                torrent,
                file,
                self.progress(&at, given.position_seconds, given.duration_seconds),
            ) {
                parsed.progress.push((
                    format!("{at}/file_id"),
                    StoredProgress {
                        profile: id.clone(),
                        torrent,
                        file,
                        progress: Progress {
                            position_ms,
                            duration_ms,
                            viewed_at: given.viewed_at.map(Into::into),
                            updated_at: given.updated_at.into(),
                        },
                    },
                ));
            }
        }
        if given.title_progress.len() > TITLE_PROGRESS_LIMIT {
            self.fail(
                format!("{pointer}/title_progress"),
                format!("Must hold at most {TITLE_PROGRESS_LIMIT} titles."),
            );
        }
        for (index, given) in given.title_progress.iter().enumerate() {
            let at = format!("{pointer}/title_progress/{index}");
            let key = TitleKey::parse(&given.title_key);
            if key.is_none() {
                self.fail(format!("{at}/title_key"), "Is not a title key.");
            }
            let played = match (&given.torrent_id, &given.file_id) {
                (None, None) => Some(None),
                (Some(torrent), Some(file)) => {
                    match (TorrentId::from_stored(torrent), FileId::from_stored(file)) {
                        (Some(torrent), Some(file)) => Some(Some((torrent, file))),
                        _ => {
                            self.fail(format!("{at}/file_id"), "Is not a torrent's file ID.");
                            None
                        }
                    }
                }
                _ => {
                    self.fail(
                        format!("{at}/file_id"),
                        "Must be null exactly when torrent_id is.",
                    );
                    None
                }
            };
            if let (Some(key), Some(played), Some((position_ms, duration_ms))) = (
                key,
                played,
                self.progress(&at, given.position_seconds, given.duration_seconds),
            ) {
                parsed.titles.push(StoredTitleProgress {
                    profile: id.clone(),
                    key,
                    progress: TitleProgress {
                        progress: Progress {
                            position_ms,
                            duration_ms,
                            viewed_at: given.viewed_at.map(Into::into),
                            updated_at: given.updated_at.into(),
                        },
                        played,
                    },
                });
            }
        }
        for (index, given) in given.temporary_progress.iter().enumerate() {
            let at = format!("{pointer}/temporary_progress/{index}");
            let info_hash = InfoHashV1::from_hex(&given.info_hash.value);
            if info_hash.is_none() {
                self.fail(format!("{at}/info_hash/value"), "Is not a v1 info hash.");
            }
            let file = FileId::from_stored(&given.file_id);
            if file.is_none() {
                self.fail(format!("{at}/file_id"), "Is not a file ID.");
            }
            if let (Some(info_hash), Some(file), Some((position_ms, duration_ms))) = (
                info_hash,
                file,
                self.progress(&at, given.position_seconds, given.duration_seconds),
            ) {
                parsed.temporary_progress.push(StoredTemporaryProgress {
                    profile: id.clone(),
                    info_hash,
                    file,
                    progress: Progress {
                        position_ms,
                        duration_ms,
                        viewed_at: given.viewed_at.map(Into::into),
                        updated_at: given.updated_at.into(),
                    },
                });
            }
        }
        for (index, given) in given.dismissals.iter().enumerate() {
            let at = format!("{pointer}/dismissals/{index}");
            let entry = UpNextEntryId::from_stored(&given.up_next_entry_id);
            if entry.is_none() {
                self.fail(
                    format!("{at}/up_next_entry_id"),
                    "Is not an up next entry ID.",
                );
            }
            let torrent =
                TorrentId::from_stored(&given.torrent_id).filter(|id| torrents.contains(id));
            if torrent.is_none() {
                self.fail(
                    format!("{at}/torrent_id"),
                    "Names no torrent of the backup.",
                );
            }
            if let (Some(entry), Some(torrent)) = (entry, torrent) {
                parsed.dismissals.push(StoredDismissal {
                    profile: id.clone(),
                    entry,
                    torrent,
                    at: given.dismissed_at.into(),
                });
            }
        }
        Some(Profile {
            id,
            name,
            kind: ProfileKind::from_stored(given.kind.as_str())?,
            created_at: given.created_at.into(),
            avatar,
        })
    }
}

/// Inspect both stored sources. Metainfo supplies the file list, but a
/// retained magnet must independently identify the same torrent.
fn sources(parsed: &Parsed) -> impl Iterator<Item = (usize, Source)> + '_ {
    parsed
        .torrents
        .iter()
        .enumerate()
        .flat_map(|(index, torrent)| {
            torrent
                .metainfo
                .iter()
                .cloned()
                .map(Source::Metainfo)
                .chain(torrent.magnet_uri.iter().cloned().map(Source::MagnetUri))
                .map(move |source| (index, source))
        })
}

struct SourceCheck {
    index: usize,
    magnet: bool,
    result: Result<Inspection, EngineError>,
}

fn check_mobile_sources<E: Engine>(parsed: Parsed, budget_mib: usize) -> Result<Restored, Problem> {
    let mut remaining = budget_mib << 20;
    let mut inspections = Vec::with_capacity(parsed.torrents.len());
    for (index, source) in sources(&parsed) {
        inspections.push(SourceCheck {
            index,
            magnet: matches!(source, Source::MagnetUri(_)),
            result: E::inspect_offline(&source, &mut remaining).map_err(|limit| {
                if limit == InspectionCapacity::Path {
                    return capacity("torrentPath");
                }
                capacity(match budget_mib {
                    128 => "inspection128",
                    64 => "inspection64",
                    32 => "inspection32",
                    _ => "inspection16",
                })
            })?,
        });
    }
    check_sources(parsed, inspections)
}

/// Checks each torrent's source by its inspection, as a creation would,
/// and each file progress names against the torrent's files where its
/// metadata is known. `inspections` follow [`sources`].
fn check_sources(parsed: Parsed, inspections: Vec<SourceCheck>) -> Result<Restored, Problem> {
    let mut errors = Vec::new();
    let mut files: HashMap<TorrentId, HashSet<FileId>> = HashMap::new();
    for SourceCheck {
        index,
        magnet,
        result: inspection,
    } in inspections
    {
        let torrent = &parsed.torrents[index];
        let pointer = if !magnet {
            torrent.pointer.clone()
        } else {
            format!("{}/magnet_uri", torrent.pointer)
        };
        match inspection {
            Ok(inspection) if inspection.info_hash != torrent.info_hash => errors.push(
                InvalidValue::pointer(pointer, "Names another info hash than info_hash."),
            ),
            Ok(inspection) => {
                if let Some(metadata) = inspection
                    .metadata
                    .and_then(|reported| Metadata::identify(&reported).ok())
                {
                    files.insert(
                        torrent.id.clone(),
                        metadata
                            .files()
                            .iter()
                            .map(|file| file.id().clone())
                            .collect(),
                    );
                }
            }
            Err(EngineError::Rejected(rejection)) => {
                errors.push(InvalidValue::pointer(pointer, rejection.to_string()));
            }
            Err(error) => return Err(Problem::from(error)),
        }
    }
    let mut progress = Vec::new();
    for (pointer, stored) in parsed.progress {
        if files
            .get(&stored.torrent)
            .is_some_and(|files| !files.contains(&stored.file))
        {
            errors.push(InvalidValue::pointer(
                pointer,
                "Names no file of the torrent.",
            ));
        } else {
            progress.push(stored);
        }
    }
    if !errors.is_empty() {
        return Err(Problem::invalid_body(errors));
    }
    Ok(Restored {
        torrents: parsed
            .torrents
            .into_iter()
            .map(|torrent| RestoredTorrent {
                id: torrent.id,
                info_hash: torrent.info_hash,
                created_at: torrent.created_at,
                desired_state: torrent.desired_state,
                storage_mode: torrent.storage_mode,
                library: torrent.library,
                magnet_uri: torrent.magnet_uri,
                metainfo: torrent.metainfo,
                poster: torrent.poster,
            })
            .collect(),
        explicit: parsed.explicit,
        profiles: parsed.profiles,
        progress,
        titles: parsed.titles,
        temporary_progress: parsed.temporary_progress,
        dismissals: parsed.dismissals,
    })
}

/// The stored torrents of `torrents`, their configurations at `version`.
pub(crate) fn stored_torrents(
    torrents: Vec<RestoredTorrent>,
    version: u64,
) -> Result<Vec<StoredTorrent>, Problem> {
    torrents
        .into_iter()
        .map(|torrent| {
            let configuration = Configuration::from_stored(
                torrent.desired_state,
                torrent.storage_mode,
                torrent.library,
                version,
            )
            .ok_or_else(Problem::internal)?;
            Ok(StoredTorrent {
                id: torrent.id,
                info_hash: torrent.info_hash,
                created_at: torrent.created_at,
                configuration,
                storage_mode: torrent.storage_mode,
                magnet_uri: torrent.magnet_uri,
                metainfo: torrent.metainfo,
                poster: torrent.poster,
            })
        })
        .collect()
}

/// What [`create_backup`] wrote or [`restore_backup`] restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackupCounts {
    /// The persisted torrents.
    pub torrents: usize,
    /// The profiles.
    pub profiles: usize,
}

/// Why [`create_backup`] or [`restore_backup`] failed: the problem `GET` or
/// `PUT /api/v1/backup` would answer with, whose display lists each invalid
/// value on a line of its own.
#[derive(Debug)]
pub struct BackupError(Problem);

impl BackupError {
    /// Whether the archive is one a restore refuses, rather than one that
    /// could not be read or written.
    pub fn is_invalid_archive(&self) -> bool {
        self.0.problem_type() == ProblemType::ValidationFailed
    }
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.errors().is_empty() {
            return f.write_str(self.0.detail());
        }
        // The detail of a problem with invalid values speaks of a request
        // body.
        f.write_str("The backup is invalid:")?;
        for error in self.0.errors() {
            match &error.location {
                Location::Pointer(pointer) => write!(f, "\n  {pointer}: {}", error.detail)?,
                Location::Parameter(name) => write!(f, "\n  {name}: {}", error.detail)?,
            }
        }
        Ok(())
    }
}

impl std::error::Error for BackupError {}

impl From<Problem> for BackupError {
    fn from(problem: Problem) -> Self {
        Self(problem)
    }
}

/// Writes a backup of `store`, a stopped application's, to `out`, a new
/// file, as `GET /api/v1/backup` would at `now`.
pub async fn create_backup(
    store: &Store,
    out: File,
    now: SystemTime,
) -> Result<BackupCounts, BackupError> {
    let snapshot = TemporaryFile::new(&data_directory(store)?)?;
    store.snapshot(&snapshot.path).await.map_err(store_failed)?;
    let written = Written {
        application_version: env!("CARGO_PKG_VERSION"),
        created_at: now,
    };
    Ok(blocking(move || {
        write_archive(&snapshot.path, out, &written)?;
        let (_, contents) = Snapshot::open(&snapshot.path).map_err(store_failed)?;
        Ok::<_, Problem>(BackupCounts {
            torrents: contents.torrents.len(),
            profiles: contents.profiles.len(),
        })
    })
    .await??)
}

/// Restores `archive` into the stopped application's `store`. It checks
/// the entire archive, using `inspect` for each torrent's source, before
/// replacing the stored records in one transaction. On the next start,
/// the application attempts to remove orphaned disk data and adds the
/// restored torrents.
pub async fn restore_backup(
    store: &Store,
    stored: &Contents,
    archive: &Path,
    inspect: impl Fn(&Source) -> Result<Inspection, EngineError>,
) -> Result<BackupCounts, BackupError> {
    let path = archive.to_owned();
    let parsed = blocking(move || read_archive(&path)).await??;
    let inspections = sources(&parsed)
        .map(|(index, source)| SourceCheck {
            index,
            magnet: matches!(source, Source::MagnetUri(_)),
            result: inspect(&source),
        })
        .collect();
    let restored = check_sources(parsed, inspections)?;
    let counts = BackupCounts {
        torrents: restored.torrents.len(),
        profiles: restored.profiles.len(),
    };
    // New versions differ from every ETag issued before.
    let version = stored
        .torrents
        .iter()
        .map(|torrent| torrent.configuration.version())
        .max()
        .unwrap_or(0)
        + 1;
    store
        .replace(restored.replacement(archive, (version, stored.settings.version + 1))?)
        .await
        .map_err(store_failed)?;
    Ok(counts)
}

/// The data directory of `store`, which holds the temporary files.
fn data_directory(store: &Store) -> Result<PathBuf, Problem> {
    store
        .path()
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(Problem::internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disconnected_archive_keeps_admission_until_worker_exits() {
        let lane = Arc::new(tokio::sync::Mutex::new(()));
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let handler = tokio::spawn(archive_work(lane.clone().lock_owned().await, move || {
            entered.send(()).unwrap();
            wait.blocking_recv().unwrap();
            Ok(())
        }));
        started.await.unwrap();
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled());
        assert!(lane.try_lock().is_err());
        release.send(()).unwrap();
        let _retry = tokio::time::timeout(Duration::from_secs(2), lane.lock())
            .await
            .unwrap();
    }

    fn library_record(bytes: usize) -> StoredTorrent {
        StoredTorrent {
            id: TorrentId::from_random_bytes([1; 16]),
            info_hash: InfoHashV1::from_bytes([1; 20]),
            created_at: SystemTime::UNIX_EPOCH,
            configuration: Configuration::new(DesiredState::Started),
            storage_mode: StorageMode::Memory,
            metainfo: Some(vec![0; bytes]),
            magnet_uri: None,
            poster: None,
        }
    }

    #[tokio::test]
    async fn restore_validates_magnets_even_with_metainfo() {
        use torrplay_engine::{EngineConfig, LibrqbitEngine, NetworkConfig};
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().join("engine"),
            NetworkConfig::isolated(vec![]),
        ));
        let app = Arc::new(App::new(engine.clone(), store));
        app.restore(vec![]).await.unwrap();
        engine.start().await.unwrap();
        let versions = app.restore_versions();
        let fixture = torrplay_fixtures::catalog::single_small().metainfo();
        let hash = InfoHashV1::from_bytes(fixture.info_hash);
        for (uri, file) in [
            (
                format!("magnet:?xt=urn:btih:{hash}&dn={}", "x".repeat(9000)),
                false,
            ),
            (
                format!("magnet:?xt=urn:btih:{}", InfoHashV1::from_bytes([2; 20])),
                true,
            ),
            ("invalid".into(), true),
        ] {
            let origin = tempfile::tempdir().unwrap();
            let (source, _) = Store::open(origin.path()).unwrap();
            for profile in app.viewing().unwrap().profiles() {
                source.insert_profile(&profile).await.unwrap();
            }
            let mut record = library_record(0);
            record.info_hash = hash;
            record.metainfo = file.then(|| fixture.bytes.clone());
            record.magnet_uri = Some(uri);
            source.insert(record).await.unwrap();
            let zip = tempfile::NamedTempFile::new().unwrap();
            create_backup(&source, zip.reopen().unwrap(), SystemTime::now())
                .await
                .unwrap();
            source.close().await.unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
            let body = Body::from(std::fs::read(zip.path()).unwrap());
            let response = set(State(app.clone()), headers, body).await.into_response();
            assert_eq!(response.status(), 422);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&bytes).contains("/magnet_uri"),
                "{bytes:?}"
            );
            assert_eq!(app.restore_versions(), versions);
            assert_eq!(app.store().backup_usage().await.unwrap().torrents, 0);
        }
        engine.shutdown().await.unwrap();
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn mobile_export_checks_rebuilt_pages_without_changing_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let snapshot = directory.path().join("snapshot");
        store.snapshot(&snapshot).await.unwrap();
        store.close().await.unwrap();
        let before = Snapshot::usage(&snapshot).unwrap().live_bytes;
        let library = |count: u8| Restored {
            torrents: (0..count)
                .map(|index| RestoredTorrent {
                    id: TorrentId::from_random_bytes([index; 16]),
                    info_hash: InfoHashV1::from_bytes([index; 20]),
                    created_at: SystemTime::UNIX_EPOCH,
                    desired_state: DesiredState::Started,
                    storage_mode: StorageMode::Memory,
                    library: Library::default(),
                    magnet_uri: None,
                    metainfo: Some(vec![0; 512 * 1024]),
                    poster: None,
                })
                .collect(),
            explicit: Explicit::default(),
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
        };
        let archive = directory.path().join("no-images");
        assert!(check_replacement(&snapshot, &archive, library(15), (256, 2)).is_ok());
        let error = check_replacement(&snapshot, &archive, library(16), (256, 2)).unwrap_err();
        assert_eq!(
            error.into_response().headers()["x-torrplay-capacity"],
            "replacementDatabase"
        );
        let mut usage = Snapshot::usage(&snapshot).unwrap();
        usage.rows = 4097;
        assert_eq!(replacement_limit(usage), Err("replacementRows"));
        assert_eq!(Snapshot::usage(&snapshot).unwrap().live_bytes, before);
        assert!(Snapshot::open(&snapshot).unwrap().1.torrents.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn deferred_final_write_failure_reports_no_space_before_sync() {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .await
            .unwrap();
        file.write_all(b"last chunk").await.unwrap();
        let response = finish_upload(file).await.unwrap_err().into_response();
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
    }

    #[tokio::test]
    async fn mobile_capacity_refusal_drains_chunked_upload_without_staging() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("unused");
        for error in [capacity("database"), insufficient_storage(200, 100)] {
            let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = count.clone();
            let stream = futures_util::stream::iter(0..4).then(move |_| {
                let observed = observed.clone();
                async move {
                    tokio::task::yield_now().await;
                    observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<_, io::Error>(bytes::Bytes::from(vec![0; 65536]))
                }
            });
            let response = receive(
                Body::from_stream(stream),
                &path,
                Duration::from_secs(1),
                true,
                Err(error),
            )
            .await
            .unwrap_err()
            .into_response();
            assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 4);
            assert!(!path.exists());
            if response.status() != StatusCode::INSUFFICIENT_STORAGE {
                assert_eq!(response.headers()["x-torrplay-capacity"], "database");
            }
        }
    }

    #[test]
    fn mobile_complexity_ignores_punctuation_and_escaped_quotes_in_strings() {
        let text = r#",[{\\"#.repeat(1024);
        let json = serde_json::to_vec(&vec![text; 8]).unwrap();
        assert!(within_structure_limit(&json));
        assert!(within_structure_limit(
            &serde_json::to_vec(&vec![0; 16384]).unwrap()
        ));
        assert!(!within_structure_limit(
            &serde_json::to_vec(&vec![0; 16385]).unwrap()
        ));
    }

    #[test]
    fn mobile_inspection_applies_only_supported_memory_tiers() {
        use torrplay_engine::LibrqbitEngine;
        let mut headers = HeaderMap::new();
        assert_eq!(inspection_budget(&headers), 16);
        // Each synthetic malformed file still spends its byte allowance
        // before validation can report a bad source.
        let file = Source::Metainfo(vec![0; 512 * 1024]);
        for (value, files) in [
            ("16", 4),
            ("32", 8),
            ("64", 16),
            ("128", 32),
            ("256", 4),
            ("invalid", 4),
        ] {
            headers.insert("x-torrplay-inspection-mib", HeaderValue::from_static(value));
            let mut remaining = inspection_budget(&headers) << 20;
            for _ in 0..files {
                assert!(LibrqbitEngine::inspect_offline(&file, &mut remaining).is_ok());
            }
            assert!(LibrqbitEngine::inspect_offline(&file, &mut remaining).is_err());
        }
    }

    #[test]
    fn mobile_preflight_rejects_oversized_directory_and_stops_before_overflow() {
        let mut file = tempfile::tempfile().unwrap();
        let mut directory = [0u8; 22];
        directory[..4].copy_from_slice(b"PK\x05\x06");
        directory[8..12].copy_from_slice(&[1, 2, 1, 2]);
        file.write_all(&directory).unwrap();
        let failure = check_directory(&mut file).unwrap_err().into_response();
        assert_eq!(failure.headers()["x-torrplay-capacity"], "entries");
        file.set_len(MOBILE_ZIP + 1).unwrap();
        let failure = check_directory(&mut file).unwrap_err().into_response();
        assert_eq!(failure.headers()["x-torrplay-capacity"], "zip");
        let mut output = Vec::new();
        let mut sink = DocumentWriter {
            output: &mut output,
            total: 0,
            limit: 4,
        };
        sink.write_all(b"1234").unwrap();
        assert!(sink.write_all(b"5").is_err());
        assert_eq!(output, b"1234");
    }

    /// BAK-10: the temporary files a crash left go at startup, and nothing
    /// else in the data directory does.
    #[test]
    fn startup_deletes_only_backups_temporary_files() {
        let directory = tempfile::TempDir::new().unwrap();
        for name in [
            "backup-1.tmp",
            "backup-2.tmp",
            "torrplay.db",
            "backup.tmp",
            "a.tmp",
        ] {
            std::fs::write(directory.path().join(name), b"").unwrap();
        }
        std::fs::create_dir(directory.path().join("backup-3.tmp")).unwrap();
        let mut deleted: Vec<_> = delete_temporary_files(directory.path())
            .unwrap()
            .into_iter()
            .map(|path| path.file_name().unwrap().to_owned())
            .collect();
        deleted.sort();
        assert_eq!(deleted, ["backup-1.tmp", "backup-2.tmp"]);
        let mut left: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["a.tmp", "backup-3.tmp", "backup.tmp", "torrplay.db"]);
        assert_eq!(
            delete_temporary_files(&directory.path().join("missing")).unwrap(),
            Vec::<PathBuf>::new(),
            "a data directory not created yet holds none"
        );
    }

    #[test]
    fn archives_are_named_after_their_time_in_utc() {
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_793_391_300);
        assert_eq!(file_name(at), "torrplay-backup-20261030T201500Z.zip");
    }
}
