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

use crate::app::{App, require_active_archive_owner};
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

// A killed export can leave SQLite sidecars even after the snapshot itself
// is gone. Only claim sidecars of the UUIDv4 names TemporaryFile generates.
fn snapshot_sidecar(name: &str) -> bool {
    let Some((snapshot, suffix)) = name.rsplit_once(".tmp-") else {
        return false;
    };
    let Some(id) = snapshot.strip_prefix(TEMPORARY_PREFIX) else {
        return false;
    };
    matches!(suffix, "journal" | "wal" | "shm")
        && id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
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
                (name.starts_with(TEMPORARY_PREFIX) && name.ends_with(TEMPORARY_SUFFIX))
                    || snapshot_sidecar(name)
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
#[derive(Debug)]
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

fn unknown_storage() -> Problem {
    Problem::new(
        ProblemType::InsufficientStorage,
        "Free space in the data directory could not be determined.",
    )
}

fn storage_full() -> Problem {
    Problem::new(
        ProblemType::InsufficientStorage,
        "The data directory ran out of space for the backup.",
    )
}

pub(crate) fn store_failed(error: torrplay_store::StoreError) -> Problem {
    match error {
        torrplay_store::StoreError::BackupCapacity {
            reason,
            limit,
            observed,
        } => exceeded(reason, limit, observed),
        other if other.is_storage_full() => storage_full(),
        other => crate::app::store_failed(other),
    }
}

fn io_failed(error: &io::Error) -> Problem {
    if error.kind() == io::ErrorKind::StorageFull {
        storage_full()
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
        let unknown = futures_util::stream::empty::<Result<axum::body::Bytes, io::Error>>();
        return Ok(Response::from_parts(parts, Body::from_stream(unknown)));
    }
    let directory = app.data_directory();
    let (policy, writing, local_export) = if let Some(service) = app.mobile_services() {
        let (memory, writing) = mobile_archive_slot(&app, service.clone()).await?;
        let free = app.data_free_bytes();
        let limits = AndroidLimits::select(memory, free)?;
        let usage = app.store().backup_usage().await.map_err(store_failed)?;
        check_library(usage, LibraryStage::Current, limits).map_err(store_failed)?;
        let local = torrplay_core::engine::TransferOwner::current().is_none();
        (
            ArchivePolicy::Android(limits),
            writing,
            free.filter(|_| local).map(|free| (free, usage)),
        )
    } else {
        let writing = app.backup_lane().await;
        let database_bytes = tokio::fs::metadata(app.store().path())
            .await
            .map_or(0, |metadata| metadata.len());
        require_room(&app, database_bytes.saturating_mul(2))?;
        (ArchivePolicy::Standard, writing, None)
    };
    let (snapshot, writing) = take_snapshot(app.store(), writing).await?;
    let archive = TemporaryFile::new(&directory)?;
    let written = Written {
        application_version: env!("CARGO_PKG_VERSION"),
        created_at: now,
    };
    let versions = policy.mobile().then(|| app.restore_versions());
    let ((archive, length), _writing) = archive_work(writing, move || {
        let file = File::create_new(&archive.path).map_err(|error| io_failed(&error))?;
        let length = write_archive(&snapshot.path, file, &written, policy)?;
        if let (Some(versions), ArchivePolicy::Android(limits)) = (versions, policy) {
            limits.recheck_memory(&app)?;
            let verify = |tier| {
                let restored = read_mobile_archive::<E>(&archive.path, tier)?;
                check_replacement(&snapshot.path, &archive.path, restored, versions, tier)
            };
            verify(limits)?;
            if let Some((free, usage)) = local_export {
                // The picker may save to the data volume. Check eligibility
                // for a subsequent restore without changing this transfer's tier.
                let projected = limits.after_save(free, length)?;
                if projected != limits {
                    let snapshot_usage = Snapshot::usage(&snapshot.path).map_err(store_failed)?;
                    check_library(usage, LibraryStage::Current, projected)
                        .and_then(|()| {
                            check_library(snapshot_usage, LibraryStage::Snapshot, projected)
                        })
                        .map_err(store_failed)
                        .and_then(|()| verify(projected))
                        .map_err(|error| {
                            if error.problem_type() == ProblemType::BackupCapacityExceeded {
                                insufficient_storage(limits.storage() + length, free)
                            } else {
                                error
                            }
                        })?;
                }
                // After the snapshot is gone the staged ZIP stands in for the
                // destination, including the filesystem's allocation rounding.
                drop(snapshot);
                let remaining = app.data_free_bytes().ok_or_else(unknown_storage)?;
                if remaining < projected.storage() {
                    return Err(insufficient_storage(projected.storage(), remaining));
                }
            }
        }
        Ok::<_, Problem>((archive, length))
    })
    .await?;
    let file = tokio::fs::File::open(&archive.path)
        .await
        .map_err(|error| io_failed(&error))?;
    let stream = tokio_util::io::ReaderStream::new(file).map(move |chunk| {
        let _owned = &archive;
        chunk
    });
    let body = if policy.mobile() {
        mobile_download(stream, _writing)
    } else {
        Body::from_stream(stream)
    };
    let (parts, _) = headers(&name, Some(length))?.into_parts();
    Ok(Response::from_parts(parts, body))
}

// The shared slot covers staging or delivery, never a restore commit deadline.
const MOBILE_TRANSFER_MAX: Duration = Duration::from_secs(5 * 60);

fn mobile_download(
    stream: impl futures_util::Stream<Item = io::Result<bytes::Bytes>> + Send + Unpin + 'static,
    slot: tokio::sync::OwnedMutexGuard<()>,
) -> Body {
    // A backpressured connection can stop polling the body altogether.
    // The timer must be able to drop both the file and permit independently.
    let deadline = tokio::time::Instant::now() + MOBILE_TRANSFER_MAX;
    let delivery = Arc::new(std::sync::Mutex::new(Some((stream, slot))));
    let pending = Arc::downgrade(&delivery);
    let reader = Arc::new(futures_util::task::AtomicWaker::new());
    let wake = reader.clone();
    let timer = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        if let Some(delivery) = pending.upgrade() {
            let expired = delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(expired);
            wake.wake();
        }
    }));
    let mut finished = false;
    Body::from_stream(futures_util::stream::poll_fn(move |cx| {
        use std::task::Poll;
        let _timer = &timer;
        if finished {
            return Poll::Ready(None);
        }
        reader.register(cx.waker());
        let mut delivery = delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((stream, _)) = delivery.as_mut()
            && tokio::time::Instant::now() < deadline
        {
            let result = stream.poll_next_unpin(cx);
            if matches!(result, Poll::Ready(Some(Ok(_))) | Poll::Pending) {
                return result;
            }
            finished = true;
            delivery.take();
            return result;
        }
        finished = true;
        delivery.take();
        Poll::Ready(Some(Err(io::ErrorKind::TimedOut.into())))
    }))
}

async fn take_snapshot<G: Send + 'static>(
    store: &Store,
    permit: G,
) -> Result<(TemporaryFile, G), Problem> {
    let snapshot = TemporaryFile::new(&data_directory(store)?)?;
    store
        .snapshot_with_guard(snapshot.path.clone(), (snapshot, permit))
        .await
        .map_err(store_failed)
}

fn check_replacement(
    snapshot: &Path,
    archive: &Path,
    restored: Restored,
    versions: (u64, u64),
    limits: AndroidLimits,
) -> Result<(), Problem> {
    let replacement = restored.replacement(archive, versions)?;
    let usage = Snapshot::replacement_usage(snapshot, replacement).map_err(store_failed)?;
    check_library(usage, LibraryStage::Replacement, limits).map_err(store_failed)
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

// Base tier in ADR 20. The current and restored libraries each need to fit.
const MOBILE_DB: u64 = 8 << 20;
const MOBILE_ZIP: u64 = 12 << 20;
const MOBILE_JSON: u64 = 256 << 10;
const SCALES: [u64; 4] = [8, 4, 2, 1];

// Android queries the system memory service over Binder. Keep the slot
// with the worker on disconnect and return raw headroom so restore can
// drain a rejected upload before sending the capacity reason.
async fn mobile_archive_slot<E: Engine>(
    app: &App<E>,
    service: Arc<dyn crate::MobileServices>,
) -> Result<(Option<usize>, tokio::sync::OwnedMutexGuard<()>), Problem> {
    require_active_archive_owner()?;
    let permit = tokio::time::timeout(app.body_timeout(), app.backup_lane())
        .await
        .map_err(|_| {
            Problem::engine_unavailable("Another archive transfer is in progress.", None)
        })?;
    require_active_archive_owner()?;
    let slot = archive_work(permit, move || Ok(service.backup_headroom_mib())).await?;
    require_active_archive_owner()?;
    Ok(slot)
}

/// Hold the transfer lane through replacement and engine recovery.
pub(crate) struct RestoreAdmission {
    pub(crate) limits: AndroidLimits,
    pub(crate) _permit: tokio::sync::OwnedMutexGuard<()>,
}

/// Absolute picker ceiling. The server enforces the smaller admitted tier.
pub const ANDROID_MAX_BACKUP_BYTES: u64 = MOBILE_ZIP * SCALES[0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AndroidLimits {
    scale: u64,
}

impl AndroidLimits {
    pub(crate) const BASE: Self = Self { scale: 1 };

    fn zip(self) -> u64 {
        MOBILE_ZIP * self.scale
    }
    fn database(self) -> u64 {
        MOBILE_DB * self.scale
    }
    fn json(self) -> u64 {
        MOBILE_JSON * self.scale
    }
    fn metainfo(self) -> u64 {
        512 * 1024 * self.scale
    }
    fn entries(self) -> u64 {
        512 * self.scale
    }
    fn torrents(self) -> u64 {
        256 * self.scale
    }
    fn inspection_mib(self) -> usize {
        16 * self.scale as usize
    }
    fn headroom_mib(self) -> usize {
        self.inspection_mib() * 4
    }
    fn storage(self) -> u64 {
        self.database() + 2 * self.zip()
    }

    fn select(memory: Option<usize>, storage: Option<u64>) -> Result<Self, Problem> {
        let memory = memory.unwrap_or_default();
        if memory < Self::BASE.headroom_mib() {
            return Err(capacity("memory"));
        }
        let free = storage.ok_or_else(unknown_storage)?;
        for scale in SCALES {
            let limits = Self { scale };
            if memory >= limits.headroom_mib() && free >= limits.storage() {
                return Ok(limits);
            }
        }
        Err(insufficient_storage(Self::BASE.storage(), free))
    }

    fn after_save(self, free: u64, length: u64) -> Result<Self, Problem> {
        let remaining = free.saturating_sub(length);
        if remaining < Self::BASE.storage() {
            return Err(insufficient_storage(Self::BASE.storage() + length, free));
        }
        Self::select(Some(self.headroom_mib()), Some(remaining))
    }

    fn recheck_memory<E: Engine>(self, app: &App<E>) -> Result<(), Problem> {
        let available = app
            .mobile_services()
            .and_then(|s| s.backup_headroom_mib())
            .unwrap_or_default();
        if available < self.headroom_mib() {
            return Err(capacity("memory"));
        }
        Ok(())
    }

    pub(crate) fn replacement_check(self) -> torrplay_store::CheckReplacement {
        Box::new(move |stage, usage| {
            let stage = match stage {
                torrplay_store::ReplacementStage::Current => LibraryStage::Current,
                torrplay_store::ReplacementStage::Replacement => LibraryStage::Replacement,
            };
            check_library(usage, stage, self)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchivePolicy {
    Standard,
    Android(AndroidLimits),
}

impl ArchivePolicy {
    fn mobile(self) -> bool {
        matches!(self, Self::Android(_))
    }

    fn open_zip(self, file: File) -> zip::result::ZipResult<ZipArchive<File>> {
        // Offset detection indexes candidate headers even inside payloads.
        // Honor the absolute offset checked on Android, including on reopen.
        let config = if self.mobile() {
            zip::read::Config {
                archive_offset: zip::read::ArchiveOffset::Known(0),
            }
        } else {
            zip::read::Config::default()
        };
        ZipArchive::with_config(config, file)
    }
}

// Only the private Android bridge receives the reason and, where available,
// the limit and the amount already observed (possibly a partial count).
fn capacity(reason: &'static str) -> Problem {
    capacity_problem(HeaderValue::from_static(reason))
}

fn capacity_header(reason: &'static str, limit: u64, observed: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("{reason}:{limit}:{observed}"))
        .unwrap_or_else(|_| HeaderValue::from_static("unknown"))
}

fn exceeded(reason: &'static str, limit: u64, observed: u64) -> Problem {
    capacity_problem(capacity_header(reason, limit, observed))
}

fn capacity_problem(reason: HeaderValue) -> Problem {
    Problem::new(
        ProblemType::BackupCapacityExceeded,
        "The backup exceeds this device's capacity.",
    )
    .with_header(
        header::HeaderName::from_static("x-torrplay-capacity"),
        reason,
    )
}

#[derive(PartialEq, Eq)]
enum LibraryStage {
    Current,
    Snapshot,
    Replacement,
}

fn check_library(
    usage: BackupUsage,
    stage: LibraryStage,
    limits: AndroidLimits,
) -> Result<(), torrplay_store::StoreError> {
    let replacement = stage == LibraryStage::Replacement;
    let check = |reason, limit: u64, observed: i64| {
        if observed > limit as i64 {
            return Err(torrplay_store::StoreError::BackupCapacity {
                reason,
                limit,
                observed: observed as u64,
            });
        }
        Ok(())
    };
    check(
        if replacement {
            "replacementDatabase"
        } else {
            "database"
        },
        limits.database(),
        usage.live_bytes,
    )?;
    check(
        if replacement {
            "replacementRows"
        } else {
            "rows"
        },
        4096 * limits.scale,
        usage.rows,
    )?;
    check(
        if replacement {
            "torrents"
        } else {
            "currentTorrents"
        },
        limits.torrents(),
        usage.torrents,
    )?;
    if stage != LibraryStage::Current {
        // The archive also contains backup.json.
        check("entries", limits.entries(), usage.blobs.saturating_add(1))?;
        check("metainfo", limits.metainfo(), usage.largest_metainfo)?;
    }
    Ok(())
}

// Bound the directory before the ZIP reader builds its index. Mobile
// exports need neither ZIP64 nor a self-extracting prefix.
fn check_directory(file: &mut File, limits: AndroidLimits) -> Result<(), Problem> {
    use std::io::{Seek, SeekFrom};
    let len = file.metadata().map_err(|e| io_failed(&e))?.len();
    if len > limits.zip() {
        return Err(exceeded("zip", limits.zip(), len));
    }
    // Cover zip's full search window (64 KiB plus its in-memory end
    // structure and signature), including room for a preceding ZIP64 locator.
    const SEARCH_BYTES: u64 = (1 << 16) + 64;
    let mut tail = vec![0; len.min(SEARCH_BYTES) as usize];
    file.seek(SeekFrom::End(-(tail.len() as i64)))
        .and_then(|_| file.read_exact(&mut tail))
        .map_err(|e| io_failed(&e))?;
    let Some(offset) = tail.windows(4).rposition(|w| w == b"PK\x05\x06") else {
        return Err(invalid_archive("Missing ZIP directory."));
    };
    // If parsing fails, zip retries earlier end records, whose directory
    // limits we have not verified. Require a single unambiguous signature.
    if tail[..offset].windows(4).any(|w| w == b"PK\x05\x06") {
        return Err(capacity("directory"));
    }
    let end = &tail[offset..];
    if end.len() < 22 {
        return Err(invalid_archive("Truncated ZIP directory."));
    }
    let short = |i| u16::from_le_bytes([end[i], end[i + 1]]);
    let long = |i| u32::from_le_bytes([end[i], end[i + 1], end[i + 2], end[i + 3]]) as u64;
    if u64::from(short(10)) > limits.entries() {
        return Err(exceeded("entries", limits.entries(), u64::from(short(10))));
    }
    if long(12) > limits.json() {
        return Err(exceeded("directory", limits.json(), long(12)));
    }
    if short(8) != short(10)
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
fn write_archive(
    snapshot: &Path,
    file: File,
    written: &Written,
    policy: ArchivePolicy,
) -> Result<u64, Problem> {
    if let ArchivePolicy::Android(limits) = policy {
        check_library(
            Snapshot::usage(snapshot).map_err(store_failed)?,
            LibraryStage::Snapshot,
            limits,
        )
        .map_err(store_failed)?;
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
    let limit = if let ArchivePolicy::Android(limits) = policy {
        limits.json()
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
            return Err(if policy.mobile() {
                exceeded("json", limit, sink.total)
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
        if let ArchivePolicy::Android(limits) = policy
            && total > limits.database()
        {
            return Err(exceeded("inflated", limits.database(), total));
        }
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
    let (admission, slot, mobile_zip) = if let Some(service) = app.mobile_services() {
        let (memory, permit) = mobile_archive_slot(&app, service.clone()).await?;
        let selected = AndroidLimits::select(memory, app.data_free_bytes());
        // Reject declared oversize before staging. Other capacity refusals
        // drain a bounded body so the sender can finish the request.
        // No tier means a resource refusal up to the absolute picker ceiling.
        // Keep the selected ceiling even when the current library fails admission.
        let limit = selected
            .as_ref()
            .map_or(ANDROID_MAX_BACKUP_BYTES, |limits| limits.zip());
        check_upload_size(declared.unwrap_or_default(), Some(limit))?;
        let admission = match selected {
            Ok(limits) => check_library(
                app.store().backup_usage().await.map_err(store_failed)?,
                LibraryStage::Current,
                limits,
            )
            .map_err(store_failed)
            .map(|()| ArchivePolicy::Android(limits)),
            Err(error) => Err(error),
        };
        (admission, Some(permit), Some(limit))
    } else {
        if let Some(length) = declared {
            check_upload_size(length, None)?;
            require_room(&app, length)?;
        }
        (Ok(ArchivePolicy::Standard), None, None)
    };
    let upload = TemporaryFile::new(&app.data_directory())?;
    let staging = receive(body, upload, app.body_timeout(), mobile_zip, admission);
    let (upload, policy) = if mobile_zip.is_some() {
        tokio::time::timeout(MOBILE_TRANSFER_MAX, staging)
            .await
            .map_err(|_| {
                Problem::new(
                    ProblemType::RequestTimeout,
                    "The backup upload exceeded five minutes.",
                )
                .with_header(header::CONNECTION, HeaderValue::from_static("close"))
            })??
    } else {
        staging.await?
    };
    let path = upload.path.clone();
    let (mut restored, permit) =
        if let (Some(permit), ArchivePolicy::Android(limits)) = (slot, policy) {
            require_active_archive_owner()?;
            app.require_engine()?;
            let inspecting = app.clone();
            let (restored, permit) = archive_work(permit, move || {
                inspect_mobile_archive(&inspecting, &path, limits)
            })
            .await?;
            (
                restored,
                Some(RestoreAdmission {
                    limits,
                    _permit: permit,
                }),
            )
        } else {
            let parsed = blocking(move || read_archive(&path, ArchivePolicy::Standard)).await??;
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
    if policy.mobile() && restored.explicit.dlna_enabled == Some(true) {
        restored.explicit.dlna_enabled = Some(false);
    }
    app.restore_backup(restored, images(path, Some(upload), policy), permit)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Reads the posters and avatars of the archive at `path` as a replacement
/// writes them, keeping `upload`, the archive's temporary file, until then.
fn images(path: PathBuf, upload: Option<TemporaryFile>, policy: ArchivePolicy) -> ImageReader {
    let mut archive = None;
    Box::new(move |owner: ImageOwner<'_>| {
        let _owned = &upload;
        let archive = match &mut archive {
            Some(archive) => archive,
            None => archive.insert(
                policy
                    .open_zip(File::open(&path)?)
                    .map_err(io::Error::other)?,
            ),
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

fn check_upload_size(length: u64, mobile: Option<u64>) -> Result<(), Problem> {
    let limit = mobile.unwrap_or(BACKUP_MAX_BYTES);
    if length <= limit {
        return Ok(());
    }
    let problem = Problem::new(
        ProblemType::ContentTooLarge,
        format!("The request body exceeds {limit} bytes."),
    );
    Err(if mobile.is_some() {
        problem
            .with_header(
                header::HeaderName::from_static("torrplay-backup-limit-bytes"),
                HeaderValue::from(limit),
            )
            .with_header(
                header::HeaderName::from_static("x-torrplay-capacity"),
                capacity_header("zip", limit, length),
            )
    } else {
        problem
    })
}

/// Writes the body to `upload` as it arrives, refusing one that grows past
/// [`BACKUP_MAX_BYTES`] or stops arriving for the request body timeout.
async fn receive(
    body: Body,
    upload: TemporaryFile,
    timeout: Duration,
    mobile_zip: Option<u64>,
    admission: Result<ArchivePolicy, Problem>,
) -> Result<(TemporaryFile, ArchivePolicy), Problem> {
    // Android reads the response only after closing its chunked request.
    // Stop staging at the selected ceiling. Drain up to the absolute picker
    // ceiling within the upload timeout so the client can read the refusal.
    let mobile = mobile_zip.is_some();
    let ceiling = mobile_zip.unwrap_or(BACKUP_MAX_BYTES);
    let drain_limit = if mobile {
        ANDROID_MAX_BACKUP_BYTES
    } else {
        ceiling
    };
    let mut output = match admission {
        // Cancellation cannot stop a queued blocking open. Keep the cleanup
        // guard with it until the file exists, even if the caller has left.
        Ok(policy) => {
            blocking(move || {
                File::create_new(&upload.path)
                    .map(|file| (tokio::fs::File::from_std(file), upload, policy))
                    .map_err(|error| io_failed(&error))
            })
            .await?
        }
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
            if received > drain_limit {
                check_upload_size(received, mobile_zip)?;
            }
            if received > ceiling {
                continue;
            }
            if let Ok((file, _, _)) = &mut output
                && let Err(error) = file.write_all(&data).await
            {
                if !mobile {
                    return Err(io_failed(&error));
                }
                output = Err(io_failed(&error));
            }
        }
    }
    check_upload_size(received, mobile_zip)?;
    let (file, upload, policy) = output?;
    finish_upload(file).await?;
    Ok((upload, policy))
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
            images: images(archive.to_owned(), None, ArchivePolicy::Standard),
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
    policy: ArchivePolicy,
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
    let bound = if policy.mobile() { declared } else { bound };
    let mut bytes = Vec::new();
    file.by_ref()
        .take(bound + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Its entry {name} cannot be read: {error}."))?;
    if bytes.len() as u64 > bound || (policy.mobile() && bytes.len() as u64 != declared) {
        return Err(format!("Its entry {name} inflates past {bound} bytes."));
    }
    Ok(Some(bytes))
}

/// Reads and checks the archive at `path`: its entries, `backup.json`, and
/// every rule a restore holds it to that needs no engine.
fn read_archive(path: &Path, policy: ArchivePolicy) -> Result<Parsed, Problem> {
    let mut file = File::open(path).map_err(|error| io_failed(&error))?;
    if let ArchivePolicy::Android(limits) = policy {
        check_directory(&mut file, limits)?;
    }
    let mut archive = policy
        .open_zip(file)
        .map_err(|_| invalid_archive("The backup is not a zip archive."))?;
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
        if let ArchivePolicy::Android(limits) = policy {
            if total > limits.database() {
                return Err(exceeded("inflated", limits.database(), total));
            }
            if name.len() > 256 {
                return Err(capacity("filename"));
            }
            if name == DOCUMENT && file.size() > limits.json() {
                return Err(exceeded("json", limits.json(), file.size()));
            }
            if name.starts_with("metainfo/") && file.size() > limits.metainfo() {
                return Err(exceeded("metainfo", limits.metainfo(), file.size()));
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
    let document = entry(&mut archive, DOCUMENT, DOCUMENT_MAX_BYTES, policy)
        .map_err(invalid_archive)?
        .ok_or_else(|| invalid_archive("The archive holds no backup.json."))?;
    let (backup, mut errors) = if let ArchivePolicy::Android(limits) = policy {
        mobile_document(&document, limits)?
    } else {
        let value: Value = serde_json::from_slice(&document)
            .map_err(|error| invalid_archive(format!("Its backup.json is not JSON: {error}.")))?;

        check_version(value.get("format_version").and_then(Value::as_i64))?;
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
        policy,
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
fn within_structure_limit(limits: AndroidLimits, bytes: &[u8]) -> bool {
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
                if tokens > 16384 * limits.scale {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn check_version(version: Option<i64>) -> Result<(), Problem> {
    if version.is_some_and(|v| v > i64::from(FORMAT_VERSION)) {
        return Err(Problem::invalid_body(vec![InvalidValue::pointer(
            "/format_version",
            format!("Is a later format than {FORMAT_VERSION}, which this release reads."),
        )]));
    }
    Ok(())
}

// Borrow the arrays from the bounded document. Check members one record
// at a time so the typed archive never coexists with two full JSON trees.
fn mobile_document(
    bytes: &[u8],
    limits: AndroidLimits,
) -> Result<(api::Backup, Vec<InvalidValue>), Problem> {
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
        limits: AndroidLimits,
        mut at: String,
        errors: &mut Vec<InvalidValue>,
    ) -> Result<T, Problem> {
        if raw.get().len() > 128 * 1024 * limits.scale as usize {
            return Err(exceeded(
                "record",
                128 * 1024 * limits.scale,
                raw.get().len() as u64,
            ));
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
    if !within_structure_limit(limits, bytes) {
        return Err(capacity("complexity"));
    }
    let input: Input = match serde_json::from_slice(bytes) {
        Ok(input) => input,
        Err(_) => {
            // Diagnose a rejected envelope without materializing its records.
            let invalid = || invalid_archive("Invalid backup.json.");
            let fields: std::collections::BTreeMap<String, &RawValue> =
                serde_json::from_slice(bytes).map_err(|_| invalid())?;
            check_version(
                fields
                    .get("format_version")
                    .and_then(|v| serde_json::from_str(v.get()).ok()),
            )?;
            let mut errors = Vec::new();
            for (key, value) in fields {
                if !matches!(
                    key.as_str(),
                    "format_version"
                        | "created_at"
                        | "application_version"
                        | "settings"
                        | "profiles"
                        | "torrents"
                ) {
                    errors.push(unknown_member(
                        format!("/{}", escape_pointer(&key)),
                        value.get() == "null",
                    ));
                }
            }
            return Err(if errors.is_empty() {
                invalid()
            } else {
                Problem::invalid_body(errors)
            });
        }
    };
    check_version(Some(input.format_version.into()))?;
    if input.torrents.len() > limits.torrents() as usize {
        return Err(exceeded(
            "torrents",
            limits.torrents(),
            input.torrents.len() as u64,
        ));
    }
    if input.profiles.len() > PROFILE_LIMIT + 1 {
        return Err(capacity("profiles"));
    }
    let mut errors = Vec::new();
    let backup = api::Backup {
        format_version: input.format_version,
        application_version: input.application_version,
        created_at: input.created_at,
        settings: record(input.settings, limits, "/settings".into(), &mut errors)?,
        profiles: input
            .profiles
            .into_iter()
            .enumerate()
            .map(|(i, r)| record(r, limits, format!("/profiles/{i}"), &mut errors))
            .collect::<Result<_, _>>()?,
        torrents: input
            .torrents
            .into_iter()
            .enumerate()
            .map(|(i, r)| record(r, limits, format!("/torrents/{i}"), &mut errors))
            .collect::<Result<_, _>>()?,
    };
    Ok((backup, errors))
}

fn escape_pointer(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

fn unknown_member(pointer: String, null: bool) -> InvalidValue {
    InvalidValue::pointer(
        pointer,
        if null {
            "Must not be null."
        } else {
            "Is not a member a backup has."
        },
    )
}

/// Adds a pointer for each member of `given` that the typed document left
/// out, since the generated types ignore members they do not know.
fn unknown_members(given: &Value, typed: &Value, at: &mut String, errors: &mut Vec<InvalidValue>) {
    match (given, typed) {
        (Value::Object(given), Value::Object(typed)) => {
            for (name, value) in given {
                let length = at.len();
                at.push('/');
                at.push_str(&escape_pointer(name));
                match typed.get(name) {
                    Some(typed) => unknown_members(value, typed, at, errors),
                    None => errors.push(unknown_member(at.clone(), value.is_null())),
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
    policy: ArchivePolicy,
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
            // As with torrents, charge an avatar once even if its first
            // declaration fails validation after reading the image.
            if let Some(id) = ProfileId::from_stored(&profile.id)
                && !profile_ids.insert(id)
            {
                self.fail(format!("{pointer}/id"), "Repeats an earlier profile's ID.");
                continue;
            }
            if let Some(found) = self.profile(&pointer, profile, &ids, &mut parsed) {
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
        match entry(self.archive, name, bound, self.policy) {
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

fn inspect_mobile_archive<E: Engine>(
    app: &App<E>,
    path: &Path,
    limits: AndroidLimits,
) -> Result<Restored, Problem> {
    limits.recheck_memory(app)?;
    read_mobile_archive::<E>(path, limits)
}

fn read_mobile_archive<E: Engine>(path: &Path, limits: AndroidLimits) -> Result<Restored, Problem> {
    let parsed = read_archive(path, ArchivePolicy::Android(limits))?;
    check_mobile_sources::<E>(parsed, limits.inspection_mib())
}

fn check_mobile_sources<E: Engine>(parsed: Parsed, budget_mib: usize) -> Result<Restored, Problem> {
    if !crate::torrents::mobile_labels_fit(parsed.torrents.iter().map(|t| &t.library)) {
        return Err(capacity("labels"));
    }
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
    let (snapshot, ()) = take_snapshot(store, ()).await?;
    let written = Written {
        application_version: env!("CARGO_PKG_VERSION"),
        created_at: now,
    };
    Ok(blocking(move || {
        write_archive(&snapshot.path, out, &written, ArchivePolicy::Standard)?;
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
    let parsed = blocking(move || read_archive(&path, ArchivePolicy::Standard)).await??;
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
    #[test]
    fn sqlite_space_failures_after_backup_admission_report_insufficient_storage() {
        use rusqlite::ffi;
        let problem =
            |code| store_failed(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None).into());
        assert_eq!(
            problem(ffi::SQLITE_FULL).problem_type(),
            ProblemType::InsufficientStorage
        );
        assert_eq!(
            problem(ffi::SQLITE_CORRUPT).problem_type(),
            ProblemType::InternalError
        );
    }

    #[test]
    fn duplicate_profiles_are_rejected_before_reading_their_avatar_again() {
        let person = ProfileId::from_random_bytes([1; 16]);
        let device = ProfileId::from_random_bytes([2; 16]);
        let profile = |id: &ProfileId, kind, size: Option<i64>| api::BackupProfile {
            id: id.to_string(),
            name: id.to_string(),
            kind,
            created_at: time(SystemTime::UNIX_EPOCH),
            avatar: size.map(|size_bytes| api::BackupProfileAvatar {
                media_type: api::ImageMediaType::ImageGif,
                size_bytes,
                updated_at: time(SystemTime::UNIX_EPOCH),
            }),
            dismissals: vec![],
            progress: vec![],
            temporary_progress: vec![],
            title_progress: vec![],
        };
        let backup = api::Backup {
            application_version: "1".into(),
            format_version: FORMAT_VERSION,
            created_at: time(SystemTime::UNIX_EPOCH),
            profiles: vec![
                profile(&device, api::ProfileKind::Device, None),
                profile(&person, api::ProfileKind::Person, Some(6)),
                profile(&person, api::ProfileKind::Person, Some(7)),
            ],
            settings: settings(&Explicit::default()),
            torrents: vec![],
        };
        let archive = tempfile::NamedTempFile::new().unwrap();
        let mut zip = ZipWriter::new(archive.reopen().unwrap());
        zip.start_file(DOCUMENT, SimpleFileOptions::default())
            .unwrap();
        serde_json::to_writer(&mut zip, &backup).unwrap();
        zip.start_file(avatar_entry(&person), SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"GIF89a").unwrap();
        zip.finish().unwrap();
        let error = read_archive(archive.path(), ArchivePolicy::Android(AndroidLimits::BASE))
            .err()
            .unwrap();
        assert_eq!(error.pointers(), ["/profiles/2/id"]);
    }

    #[test]
    fn mobile_envelope_errors_name_the_offending_members() {
        for (bytes, pointer) in [
            (
                r#"{"format_version":2147483648,"future":true}"#,
                "/format_version",
            ),
            (r#"{"format_version":1,"extra/~":true}"#, "/extra~1~0"),
        ] {
            let error = mobile_document(bytes.as_bytes(), AndroidLimits::BASE).unwrap_err();
            assert_eq!(error.pointers(), [pointer]);
        }
    }

    #[derive(Default)]
    struct Device {
        tier: std::sync::atomic::AtomicUsize,
    }
    impl crate::MobileServices for Device {
        fn backup_headroom_mib(&self) -> Option<usize> {
            Some(self.tier.load(std::sync::atomic::Ordering::Relaxed) * 4)
        }
        fn multicast(&self, _: bool) -> bool {
            false
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_delivery_releases_an_unpolled_download_even_after_progress() {
        let lane = Arc::new(tokio::sync::Mutex::new(()));
        let stream = futures_util::stream::repeat(bytes::Bytes::from_static(b"data")).map(Ok);
        let mut body = mobile_download(stream, lane.clone().lock_owned().await);
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(60)).await;
            assert!(body.frame().await.unwrap().is_ok());
            assert!(lane.try_lock().is_err());
        }
        tokio::time::advance(Duration::from_secs(61)).await;
        let _new = tokio::time::timeout(Duration::from_secs(1), lane.lock())
            .await
            .unwrap();
        assert!(body.frame().await.unwrap().is_err());
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_delivery_wakes_a_reader_waiting_for_a_chunk() {
        let lane = Arc::new(tokio::sync::Mutex::new(()));
        let mut body = mobile_download(
            futures_util::stream::pending(),
            lane.clone().lock_owned().await,
        );
        let frame =
            tokio::time::timeout(MOBILE_TRANSFER_MAX + Duration::from_secs(1), body.frame())
                .await
                .unwrap();
        assert!(frame.unwrap().is_err());
        assert!(lane.try_lock().is_ok());
    }

    #[tokio::test]
    async fn slow_mobile_uploads_release_the_slot_before_validation_even_when_draining() {
        use std::sync::atomic::Ordering;
        use torrplay_core::fake::FakeEngine;
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device::default());
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device.clone()))
                .with_body_timeout(Duration::from_secs(30)),
        );
        app.restore(vec![]).await.unwrap();
        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
        let versions = app.restore_versions();
        for tier in [16, 0] {
            device.tier.store(tier, Ordering::Relaxed);
            let chunks = futures_util::stream::iter(0..20).then(|_| async {
                tokio::time::sleep(Duration::from_secs(20)).await;
                Ok::<_, io::Error>(bytes::Bytes::from_static(b"x"))
            });
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
            tokio::time::pause();
            let started = tokio::time::Instant::now();
            let response = set(State(app.clone()), headers, Body::from_stream(chunks))
                .await
                .into_response();
            let elapsed = started.elapsed();
            tokio::time::resume();
            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
            assert_eq!(response.headers()[header::CONNECTION], "close");
            assert!(
                elapsed >= MOBILE_TRANSFER_MAX
                    && elapsed < MOBILE_TRANSFER_MAX + Duration::from_secs(20),
                "{elapsed:?}"
            );
            assert_eq!(app.restore_versions(), versions);
            assert!(delete_temporary_files(directory.path()).unwrap().is_empty());
            let _available = tokio::time::timeout(Duration::from_secs(1), app.backup_lane())
                .await
                .unwrap();
        }
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn canceled_export_keeps_its_slot_and_cleans_up_a_queued_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let paused = store.pause_next_write();
        let mut write = std::pin::pin!(store.record_clean_shutdown());
        assert!(futures_util::poll!(&mut write).is_pending());
        let resume = paused.await.unwrap();
        let slot = Arc::new(tokio::sync::Mutex::new(()));
        {
            let mut snapshot =
                std::pin::pin!(take_snapshot(&store, slot.clone().lock_owned().await));
            assert!(futures_util::poll!(&mut snapshot).is_pending());
            // The caller leaves before the worker can create the file.
        }
        assert!(slot.try_lock().is_err());
        resume.send(()).unwrap();
        write.await.unwrap();
        // The store processes this read after the snapshot command.
        store.backup_usage().await.unwrap();
        assert!(slot.try_lock().is_ok());
        assert!(delete_temporary_files(directory.path()).unwrap().is_empty());
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn mobile_memory_lookup_leaves_the_runtime_free_and_holds_the_slot_on_disconnect() {
        use std::sync::Mutex;
        use tokio::sync::oneshot;
        use torrplay_core::fake::FakeEngine;

        struct DeviceLookup {
            entered: oneshot::Sender<std::thread::ThreadId>,
            release: oneshot::Receiver<()>,
        }
        struct StalledDevice(Mutex<Option<DeviceLookup>>);

        impl crate::MobileServices for StalledDevice {
            fn backup_headroom_mib(&self) -> Option<usize> {
                let lookup = self.0.lock().unwrap().take().unwrap();
                lookup.entered.send(std::thread::current().id()).unwrap();
                lookup.release.blocking_recv().unwrap();
                Some(64)
            }

            fn multicast(&self, _: bool) -> bool {
                false
            }
        }

        for method in [Method::GET, Method::PUT] {
            let directory = tempfile::tempdir().unwrap();
            let (store, _) = Store::open(directory.path()).unwrap();
            let (entered, started) = oneshot::channel();
            let (resume, release) = oneshot::channel();
            let lookup = DeviceLookup { entered, release };
            let device = Arc::new(StalledDevice(Mutex::new(Some(lookup))));
            let app = Arc::new(
                App::new(Arc::new(FakeEngine::new()), store)
                    .with_platform(crate::Platform::Android(device)),
            );
            app.restore(vec![]).await.unwrap();
            let state = State(app.clone());
            let handler = tokio::spawn(async move {
                if method == Method::GET {
                    get(state, method, HeaderMap::new()).await
                } else {
                    let mut headers = HeaderMap::new();
                    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
                    set(state, headers, Body::empty()).await
                }
            });
            assert_ne!(started.await.unwrap(), std::thread::current().id());
            handler.abort();
            assert!(handler.await.unwrap_err().is_cancelled());
            let mut retry = std::pin::pin!(app.backup_lane());
            assert!(futures_util::poll!(&mut retry).is_pending());
            resume.send(()).unwrap();
            drop(
                tokio::time::timeout(Duration::from_secs(2), retry)
                    .await
                    .unwrap(),
            );
            app.close_store().await.unwrap();
        }
    }

    #[tokio::test]
    async fn retired_archive_waiter_releases_the_slot_without_reading_the_body() {
        use torrplay_core::{engine::TransferOwner, fake::FakeEngine};
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Device::default()))),
        );
        app.restore(vec![]).await.unwrap();
        let slot = app.backup_lane().await;
        let owner = TransferOwner::default();
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
        let body = Body::from_stream(futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<axum::body::Bytes, io::Error>>> {
                panic!("retired upload polled the body")
            },
        ));
        let mut attempt = std::pin::pin!(owner.scope(set(State(app.clone()), headers, body)));
        assert!(futures_util::poll!(&mut attempt).is_pending());
        owner.retire();
        drop(slot);
        assert_eq!(
            attempt.await.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(
            tokio::time::timeout(Duration::from_secs(1), app.backup_lane())
                .await
                .unwrap(),
        );
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn mobile_archive_rechecks_memory_after_staging_before_inspection() {
        use std::sync::atomic::Ordering;
        use torrplay_core::fake::FakeEngine;

        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device::default());
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device.clone())),
        );
        app.restore(vec![]).await.unwrap();
        let export = || get(State(app.clone()), Method::GET, HeaderMap::new());
        let assert_refused = |response: Response| {
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(response.headers()["x-torrplay-capacity"], "memory");
            assert!(delete_temporary_files(directory.path()).unwrap().is_empty());
        };
        // Memory pressure begins between admission and snapshot creation.
        device.tier.store(128, Ordering::Relaxed);
        let pressure = device.clone();
        app.set_data_free_bytes(Some(Arc::new(move || {
            pressure.tier.store(16, Ordering::Relaxed);
            1 << 30
        })));
        assert_refused(export().await.into_response());

        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
        let response = export().await.unwrap();
        let archive = axum::body::to_bytes(response.into_body(), MOBILE_ZIP as usize)
            .await
            .unwrap();
        let versions = app.restore_versions();
        for remaining in [16, 0] {
            device.tier.store(128, Ordering::Relaxed);
            let pressure = device.clone();
            let bytes = archive.clone();
            let body = Body::from_stream(futures_util::stream::once(async move {
                pressure.tier.store(remaining, Ordering::Relaxed);
                Ok::<_, io::Error>(bytes)
            }));
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
            assert_refused(set(State(app.clone()), headers, body).await.into_response());
            assert_eq!(app.restore_versions(), versions);
        }
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn mobile_archive_policy_is_shared_and_resets_discovery_on_remote_restore() {
        use axum::{extract::ConnectInfo, http::Request};
        use torrplay_core::fake::FakeEngine;
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        store.set_settings(contents.settings.clone()).await.unwrap();
        let device = Arc::new(Device::default());
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device.clone()))
                .with_settings(contents.settings)
                .with_body_timeout(Duration::from_millis(100)),
        );
        app.restore(vec![]).await.unwrap();
        let address = "192.168.1.7:8642".parse::<std::net::SocketAddr>().unwrap();
        let private = crate::private_router(app.clone());
        let lan = crate::lan_router(
            app.clone(),
            crate::LanBinding {
                address,
                hosts: Default::default(),
                owner: Default::default(),
            },
        );
        let request = |method: Method| {
            Request::builder()
                .method(method)
                .uri("/api/v1/backup")
                .extension(ConnectInfo(address))
                .header("host", address.to_string())
                .header("content-type", ZIP)
                .header("x-torrplay-inspection-mib", "128")
        };
        for (router, private_reason) in [(&lan, false), (&private, true)] {
            for method in [Method::GET, Method::PUT] {
                let denied = router
                    .clone()
                    .oneshot(request(method).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(denied.status(), 500);
                assert_eq!(
                    denied.headers().contains_key("x-torrplay-capacity"),
                    private_reason
                );
                let body = axum::body::to_bytes(denied.into_body(), 4096)
                    .await
                    .unwrap();
                let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    problem["type"],
                    "tag:skunkie.github.io,2026:torrplay/problems/backup-capacity-exceeded"
                );
                assert!(!problem.to_string().contains("memory"));
            }
        }
        for (tier, free, size_mib, status, limit) in [
            (0, 1 << 30, 96, 500, None),
            (0, 1 << 30, 97, 413, Some("100663296")),
            (16, 0, 13, 507, None),
            (16, 0, 96, 507, None),
            (16, 0, 97, 413, Some("100663296")),
            (16, 1 << 30, 13, 413, Some("12582912")),
        ] {
            device
                .tier
                .store(tier, std::sync::atomic::Ordering::Relaxed);
            app.set_data_free_bytes(Some(Arc::new(move || free)));
            for declared in [true, false] {
                let mut upload = request(Method::PUT);
                if declared {
                    upload = upload.header("content-length", size_mib << 20);
                }
                let chunk = bytes::Bytes::from(vec![0; 1 << 20]);
                let chunks = futures_util::stream::iter(
                    (0..size_mib).map(move |_| Ok::<_, io::Error>(chunk.clone())),
                );
                let response = lan
                    .clone()
                    .oneshot(upload.body(Body::from_stream(chunks)).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), status);
                assert_eq!(
                    response
                        .headers()
                        .get("torrplay-backup-limit-bytes")
                        .map(HeaderValue::as_bytes),
                    limit.map(str::as_bytes)
                );
                assert!(!response.headers().contains_key("x-torrplay-capacity"));
            }
        }
        assert!(delete_temporary_files(directory.path()).unwrap().is_empty());
        assert!(app.settings().explicit.effective().dlna_enabled);
        let response = private
            .oneshot(request(Method::GET).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let blocked = lan
            .clone()
            .oneshot(request(Method::PUT).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(blocked.status(), 503);
        let archive = axum::body::to_bytes(response.into_body(), MOBILE_ZIP as usize)
            .await
            .unwrap();
        // Change just the envelope of a real device export. A rejected
        // upload must leave the lane available for the original archive.
        let mut export = ZipArchive::new(io::Cursor::new(&archive)).unwrap();
        let original: Value = serde_json::from_reader(export.by_name(DOCUMENT).unwrap()).unwrap();
        for (name, value) in [("format_version", 2), ("extra", 1)] {
            let mut modified = original.clone();
            modified[name] = value.into();
            let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
            zip.start_file(DOCUMENT, SimpleFileOptions::default())
                .unwrap();
            serde_json::to_writer(&mut zip, &modified).unwrap();
            let body = Body::from(zip.finish().unwrap().into_inner());
            let rejected = lan
                .clone()
                .oneshot(request(Method::PUT).body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(rejected.status(), 422);
            let body = axum::body::to_bytes(rejected.into_body(), 4096)
                .await
                .unwrap();
            let problem: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(problem["errors"][0]["pointer"], format!("/{name}"));
        }
        drop(export);
        let restored = lan
            .oneshot(request(Method::PUT).body(Body::from(archive)).unwrap())
            .await
            .unwrap();
        assert_eq!(restored.status(), 204);
        app.settle_lifecycle().await;
        assert!(!app.settings().explicit.effective().dlna_enabled);
        app.close_store().await.unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        assert_eq!(contents.settings.explicit.dlna_enabled, Some(false));
        store.close().await.unwrap();
    }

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
        assert!(
            check_replacement(
                &snapshot,
                &archive,
                library(15),
                (256, 2),
                AndroidLimits::BASE
            )
            .is_ok()
        );
        let error = check_replacement(
            &snapshot,
            &archive,
            library(16),
            (256, 2),
            AndroidLimits::BASE,
        )
        .unwrap_err();
        assert!(
            error.into_response().headers()["x-torrplay-capacity"]
                .as_bytes()
                .starts_with(b"replacementDatabase:8388608:")
        );
        let higher = AndroidLimits { scale: 2 };
        check_replacement(&snapshot, &archive, library(16), (256, 2), higher).unwrap();
        let mut usage = Snapshot::usage(&snapshot).unwrap();
        usage.rows = 4097;
        higher.replacement_check()(torrplay_store::ReplacementStage::Replacement, usage).unwrap();
        assert!(matches!(
            check_library(usage, LibraryStage::Replacement, AndroidLimits::BASE),
            Err(torrplay_store::StoreError::BackupCapacity {
                reason: "replacementRows",
                limit: 4096,
                observed: 4097
            })
        ));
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
    async fn mobile_restore_validates_magnets_even_with_metainfo() {
        use torrplay_engine::{EngineConfig, LibrqbitEngine, NetworkConfig};
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device::default());
        device.tier.store(32, std::sync::atomic::Ordering::Relaxed);
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().join("engine"),
            NetworkConfig::isolated(vec![]),
        ));
        let app = Arc::new(
            App::new(engine.clone(), store).with_platform(crate::Platform::Android(device)),
        );
        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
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
    async fn growth_while_uploading_cannot_bypass_the_current_library_limit() {
        use torrplay_core::fake::FakeEngine;
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device::default());
        device.tier.store(16, std::sync::atomic::Ordering::Relaxed);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device)),
        );
        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
        app.restore(vec![]).await.unwrap();
        let backup = get(State(app.clone()), Method::GET, HeaderMap::new())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(backup.into_body(), MOBILE_ZIP as usize)
            .await
            .unwrap();
        let writer = app.clone();
        let body = Body::from_stream(futures_util::stream::once(async move {
            writer
                .store()
                .insert(library_record(8 << 20))
                .await
                .unwrap();
            Ok::<_, io::Error>(bytes)
        }));
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
        let versions = app.restore_versions();
        let response = set(State(app.clone()), headers, body).await.into_response();
        assert_eq!(response.status(), 500);
        assert!(
            response.headers()["x-torrplay-capacity"]
                .as_bytes()
                .starts_with(b"database:8388608:")
        );
        assert_eq!(app.restore_versions(), versions);
        assert_eq!(app.store().backup_usage().await.unwrap().torrents, 1);
        app.require_engine().unwrap();
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn picker_export_reserves_a_saved_copy_and_lan_does_not() {
        use torrplay_core::engine::TransferOwner;
        use torrplay_engine::{EngineConfig, LibrqbitEngine, NetworkConfig};
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device::default());
        device.tier.store(32, std::sync::atomic::Ordering::Relaxed);
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().join("engine"),
            NetworkConfig::isolated(vec![]),
        ));
        let app = Arc::new(
            App::new(engine.clone(), store).with_platform(crate::Platform::Android(device)),
        );
        app.restore(vec![]).await.unwrap();
        let export = || get(State(app.clone()), Method::GET, HeaderMap::new());
        app.set_data_free_bytes(Some(Arc::new(|| 32 << 20)));
        assert_eq!(export().await.into_response().status(), 507);
        assert!(delete_temporary_files(directory.path()).unwrap().is_empty());
        let owner = TransferOwner::default();
        let remote = owner.scope(export()).await.unwrap();
        assert_eq!(remote.status(), 200);
        drop(remote);
        app.set_data_free_bytes(Some(Arc::new(|| 64 << 20)));
        // A tiny backup still fits the tier below the admission tier.
        drop(export().await.unwrap());
        for index in 0..257u32 {
            let mut hash = [0; 20];
            hash[..4].copy_from_slice(&index.to_le_bytes());
            let mut record = library_record(0);
            record.id = TorrentId::from_random_bytes(u128::from(index).to_le_bytes());
            record.info_hash = InfoHashV1::from_bytes(hash);
            record.metainfo = None;
            record.magnet_uri = Some(format!("magnet:?xt=urn:btih:{}", record.info_hash));
            app.store().insert(record).await.unwrap();
        }
        assert_eq!(export().await.into_response().status(), 507);
        drop(owner.scope(export()).await.unwrap());
        // Another writer can consume the reserve after admission. The
        // staged ZIP is still present when the snapshot has been released.
        let first = std::sync::atomic::AtomicBool::new(true);
        app.set_data_free_bytes(Some(Arc::new(move || {
            if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                65 << 20
            } else {
                63 << 20
            }
        })));
        assert_eq!(export().await.into_response().status(), 507);
        assert!(delete_temporary_files(directory.path()).unwrap().is_empty());
        app.set_data_free_bytes(Some(Arc::new(|| 65 << 20)));
        drop(export().await.unwrap());
        app.close_store().await.unwrap();
        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn current_library_refusal_preserves_upload_limit_for_both_framings() {
        use torrplay_core::fake::FakeEngine;
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device::default());
        device.tier.store(16, std::sync::atomic::Ordering::Relaxed);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device)),
        );
        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
        app.restore(vec![]).await.unwrap();
        app.store().insert(library_record(8 << 20)).await.unwrap();
        for size in [1, 13, 97] {
            for declared in [true, false] {
                let mut headers = HeaderMap::new();
                headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
                if declared {
                    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size << 20));
                }
                let chunk = bytes::Bytes::from(vec![0; 1 << 20]);
                let chunks = futures_util::stream::iter(
                    (0..size).map(move |_| Ok::<_, io::Error>(chunk.clone())),
                );
                let response = set(State(app.clone()), headers, Body::from_stream(chunks))
                    .await
                    .into_response();
                if size == 1 {
                    assert_eq!(response.status(), 500);
                    assert!(
                        response.headers()["x-torrplay-capacity"]
                            .as_bytes()
                            .starts_with(b"database:")
                    );
                } else {
                    assert_eq!(response.status(), 413);
                    assert_eq!(
                        response.headers()["torrplay-backup-limit-bytes"],
                        "12582912"
                    );
                }
            }
        }
        assert!(delete_temporary_files(directory.path()).unwrap().is_empty());
        app.close_store().await.unwrap();
    }

    #[test]
    fn current_torrent_count_is_distinct_from_incoming_torrents() {
        let usage = BackupUsage {
            live_bytes: 1,
            torrents: 257,
            rows: 1,
            blobs: 0,
            largest_metainfo: 0,
        };
        for (stage, reason) in [
            (LibraryStage::Current, "currentTorrents:256:257"),
            (LibraryStage::Snapshot, "currentTorrents:256:257"),
            (LibraryStage::Replacement, "torrents:256:257"),
        ] {
            let error = check_library(usage, stage, AndroidLimits::BASE).unwrap_err();
            assert_eq!(
                store_failed(error).into_response().headers()["x-torrplay-capacity"],
                reason
            );
        }
    }

    #[test]
    fn cancelled_upload_cleans_up_a_queued_file_open() {
        let directory = tempfile::tempdir().unwrap();
        let upload = TemporaryFile::new(directory.path()).unwrap();
        let path = upload.path.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, wait) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || wait.recv().unwrap());
            let mut staging = Box::pin(receive(
                Body::empty(),
                upload,
                Duration::from_secs(1),
                Some(MOBILE_ZIP),
                Ok(ArchivePolicy::Android(AndroidLimits { scale: 1 })),
            ));
            assert!(futures_util::poll!(&mut staging).is_pending());
            drop(staging);
            release.send(()).unwrap();
            worker.await.unwrap();
            // Pass the queued open on the same single-worker pool.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
        });
        drop(runtime);
        assert!(!path.exists());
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
                TemporaryFile { path: path.clone() },
                Duration::from_secs(1),
                Some(MOBILE_ZIP),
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
        assert!(within_structure_limit(AndroidLimits::BASE, &json));
        assert!(within_structure_limit(
            AndroidLimits::BASE,
            &serde_json::to_vec(&vec![0; 16384]).unwrap()
        ));
        assert!(!within_structure_limit(
            AndroidLimits::BASE,
            &serde_json::to_vec(&vec![0; 16385]).unwrap()
        ));
    }

    #[test]
    fn higher_tier_allows_larger_entries_but_still_validates_the_document() {
        for (name, size, reason) in [
            (DOCUMENT, 262145, "json:262144:262145"),
            ("metainfo/source.torrent", 524289, "metainfo:524288:524289"),
            ("extra", 8388609, "inflated:8388608:8388609"),
        ] {
            let archive = tempfile::NamedTempFile::new().unwrap();
            let mut zip = ZipWriter::new(archive.as_file());
            zip.start_file(
                name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .unwrap();
            zip.write_all(&vec![0; size]).unwrap();
            zip.finish().unwrap();
            let refusal = |limits| {
                read_archive(archive.path(), ArchivePolicy::Android(limits))
                    .err()
                    .unwrap()
                    .into_response()
            };
            let base = refusal(AndroidLimits::BASE);
            assert_eq!(base.headers()["x-torrplay-capacity"], reason);
            assert_eq!(refusal(AndroidLimits { scale: 2 }).status(), 422);
        }
    }

    #[tokio::test]
    async fn staging_cannot_upgrade_an_admitted_tier() {
        use std::sync::atomic::Ordering;
        use torrplay_core::fake::FakeEngine;

        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device::default());
        device.tier.store(16, Ordering::Relaxed);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device.clone())),
        );
        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
        app.restore(vec![]).await.unwrap();
        let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
        zip.start_file(DOCUMENT, SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&vec![0; MOBILE_JSON as usize + 1]).unwrap();
        let bytes = bytes::Bytes::from(zip.finish().unwrap().into_inner());
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(ZIP));
        let first = bytes.clone();
        let body = Body::from_stream(futures_util::stream::once(async move {
            device.tier.store(128, Ordering::Relaxed);
            Ok::<_, io::Error>(first)
        }));
        let response = set(State(app.clone()), headers.clone(), body)
            .await
            .into_response();
        assert_eq!(
            response.headers()["x-torrplay-capacity"],
            "json:262144:262145"
        );
        let retry = set(State(app.clone()), headers, Body::from(bytes))
            .await
            .into_response();
        assert_eq!(retry.status(), 422);
        app.close_store().await.unwrap();
    }

    #[test]
    fn android_admission_uses_the_lower_of_memory_and_storage() {
        for scale in [1, 2, 4, 8] {
            let ram = Some(64 * scale as usize);
            let disk = Some((32 << 20) * scale);
            let limits = AndroidLimits::select(ram, disk).unwrap();
            assert_eq!(limits.scale, scale);
            check_upload_size(MOBILE_ZIP * scale, Some(limits.zip())).unwrap();
            let oversized = check_upload_size(limits.zip() + 1, Some(limits.zip()))
                .unwrap_err()
                .into_response();
            assert_eq!(oversized.status(), 413);
            assert_eq!(
                oversized.headers()["torrplay-backup-limit-bytes"],
                limits.zip().to_string()
            );
            for (memory, space) in [
                (ram.map(|n| n - 1), Some(u64::MAX)),
                (Some(usize::MAX), disk.map(|n| n - 1)),
            ] {
                assert_eq!(
                    AndroidLimits::select(memory, space).ok().map(|l| l.scale),
                    (scale > 1).then_some(scale / 2)
                );
            }
        }
        assert_eq!(
            AndroidLimits::select(Some(usize::MAX), Some(u64::MAX))
                .unwrap()
                .zip(),
            ANDROID_MAX_BACKUP_BYTES
        );
        let unknown = AndroidLimits::select(Some(512), None).unwrap_err();
        assert!(unknown.detail().contains("could not be determined"));
        assert!(
            AndroidLimits::select(Some(512), Some(0))
                .unwrap_err()
                .detail()
                .contains("has 0 free")
        );
        assert_eq!(
            AndroidLimits::select(Some(512), None)
                .unwrap_err()
                .into_response()
                .status(),
            507
        );
    }

    #[tokio::test]
    async fn chunked_upload_stops_writing_at_admission_limit_and_drains_to_eof() {
        let directory = tempfile::tempdir().unwrap();
        for scale in [1, 2] {
            let path = directory.path().join(scale.to_string());
            let chunk = bytes::Bytes::from(vec![0; 1 << 20]);
            let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let read = count.clone();
            let stream = futures_util::stream::iter((0..14).map(move |_| {
                read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok::<_, io::Error>(chunk.clone())
            }));
            let policy = ArchivePolicy::Android(AndroidLimits { scale });
            let result = receive(
                Body::from_stream(stream),
                TemporaryFile { path: path.clone() },
                Duration::from_secs(5),
                Some(MOBILE_ZIP * scale),
                Ok(policy),
            )
            .await;
            assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 14);
            if scale == 1 {
                let response = result.unwrap_err().into_response();
                assert_eq!(response.status(), 413);
                assert_eq!(
                    response.headers()["torrplay-backup-limit-bytes"],
                    "12582912"
                );
                assert!(!path.exists());
            } else {
                let (_upload, received) = result.unwrap();
                assert_eq!(received, policy);
                assert_eq!(path.metadata().unwrap().len(), 14 << 20);
            }
        }
    }

    #[test]
    fn mobile_restore_checks_all_labels_before_inspecting_sources() {
        let parsed = Parsed {
            explicit: Default::default(),
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
            torrents: (0..128_u8)
                .map(|i| ParsedTorrent {
                    pointer: format!("/torrents/{i}"),
                    id: TorrentId::from_random_bytes([i; 16]),
                    info_hash: InfoHashV1::from_bytes([i; 20]),
                    created_at: SystemTime::UNIX_EPOCH,
                    desired_state: DesiredState::Paused,
                    storage_mode: StorageMode::Memory,
                    library: Library {
                        categories: (0..16)
                            .map(|j| format!("{i}-{j}{}", "🎬".repeat(120)))
                            .collect(),
                        ..Default::default()
                    },
                    magnet_uri: None,
                    metainfo: Some(vec![0]),
                    poster: None,
                })
                .collect(),
        };
        let error = check_mobile_sources::<torrplay_core::fake::FakeEngine>(parsed, 16)
            .err()
            .unwrap();
        assert_eq!(
            error.into_response().headers()["x-torrplay-capacity"],
            "labels"
        );
    }

    #[test]
    fn mobile_inspection_applies_only_supported_memory_tiers() {
        use torrplay_engine::LibrqbitEngine;
        for invalid in [None, Some(0), Some(63)] {
            assert!(AndroidLimits::select(invalid, Some(u64::MAX)).is_err());
        }
        // Each synthetic malformed file still spends its byte allowance
        // before validation can report a bad source.
        let file = Source::Metainfo(vec![0; 512 * 1024]);
        for (tier, files) in [(16, 4), (32, 8), (64, 16), (128, 32)] {
            let limits = AndroidLimits::select(Some(tier * 4), Some(u64::MAX)).unwrap();
            let budget = limits.inspection_mib();
            assert_eq!(budget, tier);
            let mut remaining = budget << 20;
            for _ in 0..files {
                assert!(LibrqbitEngine::inspect_offline(&file, &mut remaining).is_ok());
            }
            assert!(LibrqbitEngine::inspect_offline(&file, &mut remaining).is_err());
        }
    }

    #[test]
    fn mobile_preflight_rejects_ambiguous_end_records_and_zip64_before_maximum_comment() {
        let mut end = [0u8; 22];
        end[..4].copy_from_slice(b"PK\x05\x06");
        for comment_len in [0, u16::MAX] {
            for prefix in [&b""[..], &b"PK\x05\x06"[..], &b"PK\x06\x07"[..]] {
                let mut file = tempfile::tempfile().unwrap();
                let mut preceding = [0u8; 20];
                preceding[..prefix.len()].copy_from_slice(prefix);
                file.write_all(&preceding).unwrap();
                end[16] = 20;
                end[20..].copy_from_slice(&comment_len.to_le_bytes());
                file.write_all(&end).unwrap();
                file.write_all(&vec![0; usize::from(comment_len)]).unwrap();
                let result = check_directory(&mut file, AndroidLimits::BASE);
                if prefix.is_empty() {
                    result.unwrap();
                } else {
                    let failure = result.unwrap_err().into_response();
                    assert_eq!(failure.headers()["x-torrplay-capacity"], "directory");
                }
            }
        }
    }

    #[test]
    fn mobile_preflight_requires_absolute_directory_offsets_and_no_zip64_locator() {
        let mut end = [0u8; 22];
        end[..4].copy_from_slice(b"PK\x05\x06");
        let mut zip64 = [0u8; 76];
        zip64[..4].copy_from_slice(b"PK\x06\x06");
        zip64[4] = 44;
        zip64[12] = 45;
        zip64[14] = 45;
        zip64[56..60].copy_from_slice(b"PK\x06\x07");
        zip64[72] = 1;
        for (prefix, offset, accepted) in [
            (&b""[..], 0u32, true),
            (&b"stub"[..], 0, false),
            (&b"stub"[..], 4, true),
            (&zip64[..], 0, false),
            (&zip64[..], 76, false),
        ] {
            let mut file = tempfile::tempfile().unwrap();
            end[16..20].copy_from_slice(&offset.to_le_bytes());
            file.write_all(prefix).unwrap();
            file.write_all(&end).unwrap();
            let result = check_directory(&mut file, AndroidLimits::BASE);
            if accepted {
                result.unwrap();
            } else {
                let failure = result.unwrap_err().into_response();
                assert_eq!(failure.headers()["x-torrplay-capacity"], "directory");
            }
        }
    }

    #[test]
    fn mobile_preflight_rejects_oversized_directory_and_stops_before_overflow() {
        let mut file = tempfile::tempfile().unwrap();
        let mut directory = [0u8; 22];
        directory[..4].copy_from_slice(b"PK\x05\x06");
        directory[8..12].copy_from_slice(&[1, 2, 1, 2]);
        file.write_all(&directory).unwrap();
        let failure = check_directory(&mut file, AndroidLimits::BASE)
            .unwrap_err()
            .into_response();
        assert_eq!(failure.headers()["x-torrplay-capacity"], "entries:512:513");
        file.set_len(MOBILE_ZIP + 1).unwrap();
        let failure = check_directory(&mut file, AndroidLimits::BASE)
            .unwrap_err()
            .into_response();
        assert_eq!(
            failure.headers()["x-torrplay-capacity"],
            "zip:12582912:12582913"
        );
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

    #[test]
    fn startup_removes_only_generated_snapshot_sidecars() {
        let directory = tempfile::tempdir().unwrap();
        let snapshot = format!("backup-{}.tmp", random_uuid().unwrap());
        let mut expected = Vec::new();
        for suffix in ["journal", "wal", "shm"] {
            let path = directory.path().join(format!("{snapshot}-{suffix}"));
            std::fs::write(&path, b"library data").unwrap();
            expected.push(path);
        }
        let unrelated = [
            "torrplay.db-wal",
            "backup-notes.tmp-journal",
            "backup-00000000-0000-0000-0000-000000000000.tmp-shm",
            &format!("{snapshot}-journal.old"),
        ];
        for name in unrelated {
            std::fs::write(directory.path().join(name), b"keep").unwrap();
        }
        let mut deleted = delete_temporary_files(directory.path()).unwrap();
        deleted.sort();
        expected.sort();
        assert_eq!(deleted, expected);
        assert!(deleted.iter().all(|path| !path.exists()));
        assert!(
            unrelated
                .iter()
                .all(|name| directory.path().join(name).exists())
        );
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

#[cfg(all(test, target_os = "linux"))]
mod benchmark;
