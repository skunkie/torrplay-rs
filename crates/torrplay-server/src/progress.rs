// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A profile's progress of a torrent's files. Progress lives in the store
//! and needs no engine, only the torrent's metadata for its file IDs. A
//! temporary torrent's progress is kept by its info hash, so it outlives
//! the torrent.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};
use torrplay_api as api;
use torrplay_core::engine::Engine;
use torrplay_core::id::{FileId, InfoHashV1, TorrentId};
use torrplay_core::metadata::Metadata;
use torrplay_core::pagination::{
    CURSOR_PARAMETER, FileSortKey, FilterFingerprint, PAGE_SIZE_PARAMETER, PageRequest, paginate,
};
use torrplay_core::profiles::{
    self, DURATION_MAX_MS, Profile, ProfileKind, Progress, ProgressUpdate,
};
use torrplay_store::{
    ProgressReceipt, ProgressRevisionKey, ProgressSave, ProgressSaveResult, StoreError,
    StoredProgress, StoredTemporaryProgress,
};

use crate::app::{App, store_failed};
use crate::body::{JSON_MAX_BYTES, read_limited};
use crate::files::with_metadata;
use crate::headers::{EntityTags, MediaType, negotiate};
use crate::problem::{InvalidValue, Problem, ProblemType};
use crate::profiles as profile_routes;
use crate::query::{Paging, Query, page_error, reject};
use crate::representation::{
    self, JSON, NO_CACHE, NO_STORE, file_progress_path, json, progress_path,
};
use crate::torrents::{self, not_modified, object, parse_json, unknown_member, with_etag};

/// Maps a store failure, where an unknown profile or torrent was deleted
/// meanwhile.
pub(crate) fn stored(error: StoreError) -> Problem {
    match error {
        StoreError::UnknownProfile => profile_routes::not_found(),
        StoreError::UnknownTorrent => torrents::not_found(),
        error => store_failed(error),
    }
}

fn no_progress() -> Problem {
    Problem::not_found("The profile has no progress of this file.")
}

/// A torrent whose progress an operation reads or changes.
struct Resolved {
    profile: Profile,
    torrent: TorrentId,
    metadata: Arc<Metadata>,
    /// The info hash its progress is kept by, while it is temporary.
    temporary: Option<InfoHashV1>,
}

impl Resolved {
    fn revision_key(&self, info_hash: InfoHashV1, file: &FileId) -> ProgressRevisionKey {
        ProgressRevisionKey {
            profile: self.profile.id.clone(),
            info_hash,
            file: file.clone(),
            torrent: self.torrent.clone(),
        }
    }

    fn person(&self) -> Result<(), Problem> {
        if self.profile.kind == ProfileKind::Device {
            return Err(profile_routes::device_conflict());
        }
        Ok(())
    }

    fn snapshot(
        &self,
        file: &FileId,
        revision: String,
        progress: Option<Progress>,
    ) -> api::FileProgressSnapshot {
        let path = file_progress_path(&self.profile.id, &self.torrent, file);
        api::FileProgressSnapshot {
            revision,
            progress: progress
                .as_ref()
                .map(|sample| representation::progress(&self.profile, &self.torrent, file, sample)),
            links: api::FileProgressSnapshotLinks {
                self_field: format!("{path}/snapshot"),
                save: format!("{path}/saves/{{save_id}}"),
                progress: path,
            },
        }
    }

    /// Refreshes the write target inside the write lane after resolving metadata.
    fn refresh<E: Engine>(&mut self, app: &App<E>) -> Result<InfoHashV1, Problem> {
        let record = app
            .registry()?
            .get(self.torrent.as_str())
            .ok_or_else(torrents::not_found)?;
        self.temporary = app
            .temporaries()
            .contains(&record.id)
            .then_some(record.info_hash);
        Ok(record.info_hash)
    }

    /// The profile's saved progress of the torrent's files.
    fn saved<E: Engine>(&self, app: &App<E>) -> Result<BTreeMap<FileId, Progress>, Problem> {
        let viewing = app.viewing()?;
        Ok(match &self.temporary {
            Some(info_hash) => viewing.temporary_progress(&self.profile.id, info_hash),
            None => viewing.torrent_progress(&self.profile.id, &self.torrent),
        })
    }
}

/// The profile, the torrent, and its metadata, which must be available.
async fn resolve<E: Engine>(
    app: &App<E>,
    profile: &str,
    torrent: &str,
) -> Result<Resolved, Problem> {
    let profile = profile_routes::find(app, profile)?;
    let (view, metadata) = with_metadata(app, torrent).await?;
    let temporary = app
        .temporaries()
        .contains(&view.record.id)
        .then_some(view.record.info_hash);
    Ok(Resolved {
        profile,
        torrent: view.record.id,
        metadata,
        temporary,
    })
}

/// The file with the ID, which must be in the metadata.
fn file(metadata: &Metadata, id: &str) -> Result<FileId, Problem> {
    metadata
        .file(id)
        .map(|(_, file)| file.id().clone())
        .ok_or_else(|| Problem::not_found("The torrent has no file with this ID."))
}

pub(crate) async fn list<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, torrent)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let query = Query::parse(uri.query());
    let parameters = [PAGE_SIZE_PARAMETER, CURSOR_PARAMETER];
    let mut errors = query.unexpected(&parameters, &parameters);
    let paging = Paging::parse(&query, &mut errors);
    reject(errors)?;
    let request =
        PageRequest::<FileSortKey>::new(paging.page_size, paging.cursor, FilterFingerprint::none())
            .map_err(|error| Problem::malformed(vec![page_error(error)]))?;
    let resolved = resolve(&app, &profile, &torrent).await?;
    let saved = resolved.saved(&app)?;
    let Resolved {
        profile,
        torrent,
        metadata,
        ..
    } = resolved;
    let page = paginate(
        metadata
            .files()
            .iter()
            .enumerate()
            .filter_map(|(position, file)| {
                saved
                    .get(file.id())
                    .map(|progress| (position, file.id(), *progress))
            }),
        |(position, _, _)| FileSortKey(*position as u64),
        &request,
    );
    let path = progress_path(&profile.id, &torrent);
    let body = api::ProgressPage {
        items: page
            .items
            .iter()
            .map(|(_, file, progress)| representation::progress(&profile, &torrent, file, progress))
            .collect(),
        links: api::ProgressPageLinks {
            next: page
                .next_cursor
                .as_deref()
                .map(|cursor| paging.link(&path, &[], Some(cursor))),
            self_field: paging.link(&path, &[], paging.cursor),
        },
    };
    let mut response = json(StatusCode::OK, &body)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

pub(crate) async fn get<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, torrent, file_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let resolved = resolve(&app, &profile, &torrent).await?;
    let file = file(&resolved.metadata, &file_id)?;
    let Some(progress) = resolved.saved(&app)?.get(&file).copied() else {
        let problem = no_progress();
        if resolved.profile.kind != ProfileKind::Person {
            return Err(problem);
        }
        let snapshot =
            representation::progress_snapshot_path(&resolved.profile.id, &resolved.torrent, &file);
        let link = HeaderValue::try_from(format!(
            "<{snapshot}>; rel=\"tag:skunkie.github.io,2026:torrplay/relations/progress-snapshot\""
        ))
        .map_err(|_| Problem::internal())?;
        return Err(problem
            .with_header(header::LINK, link)
            .with_header(header::CACHE_CONTROL, NO_CACHE));
    };
    let body = representation::progress(&resolved.profile, &resolved.torrent, &file, &progress);
    let etag = representation::body_etag("progress", &body)?;
    let mut response = match not_modified(&headers, &etag) {
        Some(response) => response,
        None => with_etag(json(StatusCode::OK, &body)?, &etag)?,
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

fn require_write_preconditions(
    request: &HeaderMap,
    resolved: &Resolved,
    file: &FileId,
    previous: Option<&Progress>,
) -> Result<(), Problem> {
    if !request.contains_key(header::IF_MATCH) && !request.contains_key(header::IF_NONE_MATCH) {
        return Ok(());
    }
    let current = previous
        .map(|progress| {
            let body =
                representation::progress(&resolved.profile, &resolved.torrent, file, progress);
            representation::body_etag("progress", &body)
        })
        .transpose()?;
    for (name, strong) in [(header::IF_MATCH, true), (header::IF_NONE_MATCH, false)] {
        let Some(tags) = EntityTags::parse(request, &name) else {
            continue;
        };
        let tags = tags.map_err(|()| {
            Problem::new(
                ProblemType::MalformedRequest,
                format!("The {name} header is not a valid entity-tag condition."),
            )
        })?;
        let matches = current.as_ref().is_some_and(|current| {
            if strong {
                tags.matches_strongly(current.opaque())
            } else {
                tags.matches_weakly(current.opaque())
            }
        });
        if matches != strong {
            return Err(Problem::new(
                ProblemType::PreconditionFailed,
                "The file's progress does not satisfy the write precondition.",
            ));
        }
    }
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SaveRequest {
    expected_revision: String,
    progress: Value,
}

const SAVE_WINDOW_MS: i64 = 86_400_000;
const SAVE_CLOCK_SKEW_MS: i64 = 300_000;

fn progress_hex(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn save_timestamp(id: &str) -> Result<i64, Problem> {
    if let Some((stamp, random)) = id.split_once('-')
        && progress_hex(stamp, 12)
        && progress_hex(random, 32)
        && let Ok(stamp) = i64::from_str_radix(stamp, 16)
    {
        return Ok(stamp);
    }
    Err(Problem::new(
        ProblemType::MalformedRequest,
        "The progress save ID is invalid.",
    ))
}

fn milliseconds_since_epoch(now: SystemTime) -> Result<i64, Problem> {
    now.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .ok_or_else(Problem::internal)
}

// Persist the saved values without public URLs. Temporary torrent
// re-addition can change the registration used to address a receipt.
#[derive(serde::Deserialize, serde::Serialize)]
struct RecordedSnapshot {
    revision: String,
    progress: Option<RecordedSample>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct RecordedSample {
    position_ms: u64,
    duration_ms: u64,
    viewed_at: Option<SystemTime>,
    updated_at: SystemTime,
}

impl From<Progress> for RecordedSample {
    fn from(value: Progress) -> Self {
        Self {
            position_ms: value.position_ms,
            duration_ms: value.duration_ms,
            viewed_at: value.viewed_at,
            updated_at: value.updated_at,
        }
    }
}

impl From<RecordedSample> for Progress {
    fn from(value: RecordedSample) -> Self {
        Self {
            position_ms: value.position_ms,
            duration_ms: value.duration_ms,
            viewed_at: value.viewed_at,
            updated_at: value.updated_at,
        }
    }
}

fn receipt_response(
    status: StatusCode,
    receipt: ProgressReceipt,
    resolved: &Resolved,
    file: &FileId,
    save_id: &str,
) -> Result<Response, Problem> {
    let recorded: RecordedSnapshot =
        serde_json::from_slice(&receipt.body).map_err(|_| Problem::internal())?;
    let snapshot = resolved.snapshot(file, recorded.revision, recorded.progress.map(Into::into));
    let body = api::ProgressSaveReceipt {
        applied: receipt.applied,
        links: api::ProgressSaveReceiptLinks {
            self_field: format!("{}/saves/{save_id}", snapshot.links.progress),
            snapshot: snapshot.links.self_field.clone(),
        },
        snapshot,
    };
    let mut response = progress_response(status, &body)?;
    if status == StatusCode::CREATED {
        let location =
            HeaderValue::try_from(&body.links.self_field).map_err(|_| Problem::internal())?;
        response.headers_mut().insert(header::LOCATION, location);
    }
    Ok(response)
}

fn progress_response(
    status: StatusCode,
    body: &impl serde::Serialize,
) -> Result<Response, Problem> {
    let mut response = json(status, body)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_STORE);
    Ok(response)
}

pub(crate) async fn snapshot<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, torrent, file_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    let mut resolved = resolve(&app, &profile, &torrent).await?;
    resolved.person()?;
    let file = file(&resolved.metadata, &file_id)?;
    let _restore = app.mutation(generation)?;
    let _lane = app.write_lane().await;
    let info_hash = resolved.refresh(&app)?;
    let key = resolved.revision_key(info_hash, &file);
    let revision = app.store().progress_revision(key).await.map_err(stored)?;
    let progress = resolved.saved(&app)?.get(&file).copied();
    progress_response(
        StatusCode::OK,
        &resolved.snapshot(&file, revision, progress),
    )
}

pub(crate) async fn get_save<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, torrent, file_id, save_id)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    async {
        let generation = app.restore_generation();
        negotiate(&headers, JSON)?;
        save_timestamp(&save_id)?;
        let mut resolved = resolve(&app, &profile, &torrent).await?;
        resolved.person()?;
        let file = file(&resolved.metadata, &file_id)?;
        let _restore = app.mutation(generation)?;
        let _lane = app.write_lane().await;
        let info_hash = resolved.refresh(&app)?;
        let receipt = app
            .store()
            .progress_receipt(resolved.revision_key(info_hash, &file), save_id.clone())
            .await
            .map_err(stored)?
            .ok_or_else(|| {
                Problem::new(
                    ProblemType::NotFound,
                    "The progress save receipt was not found.",
                )
            })?;
        receipt_response(StatusCode::OK, receipt, &resolved, &file, &save_id)
    }
    .await
    .map_err(|problem: Problem| problem.with_header(header::CACHE_CONTROL, NO_STORE))
}

pub(crate) async fn put_save<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, torrent, file_id, save_id)): Path<(String, String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    let issued_at_ms = save_timestamp(&save_id)?;
    let mut resolved = resolve(&app, &profile, &torrent).await?;
    resolved.person()?;
    let file = file(&resolved.metadata, &file_id)?;
    if MediaType::of_request(&headers).is_none_or(|media| media.essence != JSON) {
        return Err(Problem::new(
            ProblemType::UnsupportedMediaType,
            "The operation accepts application/json.",
        )
        .with_header(header::ACCEPT, HeaderValue::from_static(JSON)));
    }
    let bytes = read_limited(
        &headers,
        body,
        JSON_MAX_BYTES,
        JSON_MAX_BYTES as u64,
        app.body_timeout(),
    )
    .await?;
    let request: SaveRequest = serde_json::from_slice(&bytes).map_err(|_| {
        Problem::new(
            ProblemType::MalformedRequest,
            "A revision and progress sample are required.",
        )
    })?;
    if !progress_hex(&request.expected_revision, 32) {
        return Err(Problem::new(
            ProblemType::MalformedRequest,
            "The expected progress revision is invalid.",
        ));
    }
    let input = serde_json::to_vec(&request).map_err(|_| Problem::internal())?;
    let update = update(request.progress)?;
    let mutation = app.mutation(generation)?;
    tokio::spawn(async move {
        let _mutation = mutation;
        let _lane = app.write_lane().await;
        app.require_running()?;
        let info_hash = resolved.refresh(&app)?;
        let now = app.now();
        let now_ms = milliseconds_since_epoch(now)?;
        let viewing = app.viewing()?;
        let before = resolved.saved(&app)?.get(&file).copied();
        let key = resolved.revision_key(info_hash, &file);
        let revision = app
            .store()
            .progress_revision(resolved.revision_key(info_hash, &file))
            .await
            .map_err(stored)?;
        let new_revision = torrplay_core::id::random_uuid()
            .map_err(|_| Problem::internal())?
            .replace('-', "");
        let progress = profiles::apply_update(before.as_ref(), update, now);
        let encode = |revision, progress: Option<Progress>| {
            serde_json::to_vec(&RecordedSnapshot {
                revision,
                progress: progress.map(Into::into),
            })
            .map_err(|_| Problem::internal())
        };
        let applied_body = encode(new_revision.clone(), Some(progress))?;
        let stale_body = encode(revision, before)?;
        let outcome = app
            .store()
            .save_progress_once(
                key,
                ProgressSave {
                    id: save_id.clone(),
                    input,
                    expected_revision: request.expected_revision,
                    new_revision,
                    temporary: resolved.temporary.is_some(),
                    progress,
                    applied_body,
                    stale_body,
                    now_ms,
                    expires_at_ms: issued_at_ms + SAVE_WINDOW_MS,
                    issued_in_future: issued_at_ms > now_ms.saturating_add(SAVE_CLOCK_SKEW_MS),
                },
            )
            .await
            .map_err(stored)?;
        match outcome {
            ProgressSaveResult::Recorded(receipt) if receipt.applied => {
                if resolved.temporary.is_some() {
                    viewing.set_temporary_progress(
                        &resolved.profile.id,
                        info_hash,
                        &file,
                        progress,
                    );
                } else {
                    viewing.set_progress(&resolved.profile.id, &resolved.torrent, &file, progress);
                }
                crate::titles::file_progress_changed(&app, &resolved.profile.id, info_hash, &file);
                receipt_response(StatusCode::CREATED, receipt, &resolved, &file, &save_id)
            }
            ProgressSaveResult::Repeated(receipt) if receipt.applied => {
                receipt_response(StatusCode::OK, receipt, &resolved, &file, &save_id)
            }
            ProgressSaveResult::Repeated(_) | ProgressSaveResult::Recorded(_) => Err(Problem::new(
                ProblemType::StaleProgressSave,
                "Another client changed the saved playback progress.",
            )),
            ProgressSaveResult::ReusedId => Err(Problem::new(
                ProblemType::ProgressSaveIdReused,
                "This save ID already belongs to a different request.",
            )),
            ProgressSaveResult::FromFuture => Err(Problem::new(
                ProblemType::ProgressSaveIdFromFuture,
                "The progress save ID is more than five minutes ahead of the server clock.",
            )),
            ProgressSaveResult::Expired => Err(Problem::new(
                ProblemType::ProgressSaveExpired,
                "This save ID has expired.",
            )),
            ProgressSaveResult::Capacity => Err(Problem::new(
                ProblemType::ProgressReceiptCapacity,
                "Too many progress save receipts are still retained.",
            )),
        }
    })
    .await
    .map_err(|_| Problem::internal())?
}

/// Converts seconds to whole milliseconds, if they are a number within
/// bounds.
fn milliseconds(value: &Value) -> Option<u64> {
    let seconds = value
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)?;
    let milliseconds = (seconds * 1000.0).round();
    (milliseconds <= DURATION_MAX_MS as f64).then_some(milliseconds as u64)
}

/// Reads a progress update: a position, a duration, and a viewed mark.
fn update(value: Value) -> Result<ProgressUpdate, Problem> {
    let members = object(value)?;
    let mut errors = Vec::new();
    match update_of(&members, &[], &mut errors) {
        Some(update) if errors.is_empty() => Ok(update),
        _ => Err(Problem::invalid_body(errors)),
    }
}

/// Reads a progress update from `members`, adding what is invalid to
/// `errors`; the members in `other` are the caller's to read.
pub(crate) fn update_of(
    members: &Map<String, Value>,
    other: &[&str],
    errors: &mut Vec<InvalidValue>,
) -> Option<ProgressUpdate> {
    let (mut position, mut duration, mut viewed) = (None, None, None);
    for (member, value) in members {
        match member.as_str() {
            "position_seconds" => match milliseconds(value) {
                Some(found) => position = Some(found),
                None => errors.push(InvalidValue::pointer(
                    "/position_seconds",
                    "Must be a number from 0 to 1000000.",
                )),
            },
            "duration_seconds" => match milliseconds(value).filter(|&found| found > 0) {
                Some(found) => duration = Some(found),
                None => errors.push(InvalidValue::pointer(
                    "/duration_seconds",
                    "Must be a number above 0, to the millisecond, and at most 1000000.",
                )),
            },
            "viewed" => match value.as_bool() {
                Some(found) => viewed = Some(found),
                None => errors.push(InvalidValue::pointer("/viewed", "Must be true or false.")),
            },
            member if other.contains(&member) => {}
            member => errors.push(unknown_member(member)),
        }
    }
    for (member, found) in [
        ("position_seconds", position.is_some()),
        ("duration_seconds", duration.is_some()),
        ("viewed", viewed.is_some()),
    ] {
        if !found && !members.contains_key(member) {
            errors.push(InvalidValue::pointer(format!("/{member}"), "Is required."));
        }
    }
    if let (Some(position), Some(duration)) = (position, duration)
        && position > duration
    {
        errors.push(InvalidValue::pointer(
            "/position_seconds",
            "Must not exceed the duration.",
        ));
    }
    match (position, duration, viewed) {
        (Some(position_ms), Some(duration_ms), Some(viewed)) => Some(ProgressUpdate {
            position_ms,
            duration_ms,
            viewed,
        }),
        _ => None,
    }
}

pub(crate) async fn set<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, torrent, file_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    let mut resolved = resolve(&app, &profile, &torrent).await?;
    let file = file(&resolved.metadata, &file_id)?;
    if resolved.profile.kind == ProfileKind::Device {
        return Err(profile_routes::device_conflict());
    }
    if MediaType::of_request(&headers).is_none_or(|media| media.essence != JSON) {
        return Err(Problem::new(
            ProblemType::UnsupportedMediaType,
            "The operation accepts application/json.",
        )
        .with_header(header::ACCEPT, HeaderValue::from_static(JSON)));
    }
    let bytes = read_limited(
        &headers,
        body,
        JSON_MAX_BYTES,
        JSON_MAX_BYTES as u64,
        app.body_timeout(),
    )
    .await?;
    let update = update(parse_json(&bytes)?)?;
    let mutation = app.mutation(generation)?;
    // Once accepted, finish updating both the store and the in-memory view
    // even if the HTTP client disconnects before receiving its response.
    let (resolved, file, progress, created) = tokio::spawn(async move {
        let _mutation = mutation;
        let _lane = app.write_lane().await;
        app.require_running()?;
        // The torrent can be removed or promoted while the body is arriving.
        // Use the same progress identity for the check and the update.
        let info_hash = resolved.refresh(&app)?;
        let viewing = app.viewing()?;
        let previous = resolved.saved(&app)?.get(&file).copied();
        require_write_preconditions(&headers, &resolved, &file, previous.as_ref())?;
        let progress = profiles::apply_update(previous.as_ref(), update, app.now());
        let (profile, torrent) = (&resolved.profile, &resolved.torrent);
        match resolved.temporary {
            Some(info_hash) => {
                app.store()
                    .set_temporary_progress(&StoredTemporaryProgress {
                        profile: profile.id.clone(),
                        info_hash,
                        file: file.clone(),
                        progress,
                    })
                    .await
                    .map_err(stored)?;
                viewing.set_temporary_progress(&profile.id, info_hash, &file, progress);
            }
            None => {
                app.store()
                    .set_progress(&StoredProgress {
                        profile: profile.id.clone(),
                        torrent: torrent.clone(),
                        file: file.clone(),
                        progress,
                    })
                    .await
                    .map_err(stored)?;
                viewing.set_progress(&profile.id, torrent, &file, progress);
            }
        }
        crate::titles::file_progress_changed(&app, &profile.id, info_hash, &file);
        Ok::<_, Problem>((resolved, file, progress, previous.is_none()))
    })
    .await
    .map_err(|_| Problem::internal())??;
    let body = representation::progress(&resolved.profile, &resolved.torrent, &file, &progress);
    if !created {
        return json(StatusCode::OK, &body);
    }
    let location =
        HeaderValue::try_from(body.links.self_field.clone()).map_err(|_| Problem::internal())?;
    let mut response = json(StatusCode::CREATED, &body)?;
    response.headers_mut().insert(header::LOCATION, location);
    Ok(response)
}

pub(crate) async fn delete<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, torrent, file_id)): Path<(String, String, String)>,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    let mutation = app.mutation(generation)?;
    let mut resolved = resolve(&app, &profile, &torrent).await?;
    let file = file(&resolved.metadata, &file_id)?;
    let (profile, torrent) = (resolved.profile.clone(), resolved.torrent.clone());
    app.complete_write(move |app, lane| async move {
        let _mutation = mutation;
        let _lane = lane;
        let info_hash = resolved.refresh(&app)?;
        let viewing = app.viewing()?;
        if !resolved.saved(&app)?.contains_key(&file) {
            return Err(no_progress());
        }
        match &resolved.temporary {
            Some(info_hash) => {
                app.store()
                    .delete_temporary_progress(&profile.id, info_hash, &file, app.now())
                    .await
                    .map_err(stored)?;
                viewing.remove_temporary_progress(&profile.id, info_hash, &file);
            }
            None => {
                app.store()
                    .delete_progress(&profile.id, &torrent, &file, app.now())
                    .await
                    .map_err(stored)?;
                viewing.remove_progress(&profile.id, &torrent, &file);
            }
        }
        crate::titles::file_progress_changed(&app, &profile.id, info_hash, &file);
        // A viewing of the file stops inferring until the renderer plays it
        // again.
        if profile.kind == ProfileKind::Device {
            app.inference().forget(&(torrent, file));
        }
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn updates_round_to_milliseconds_and_name_each_invalid_member() {
        assert_eq!(
            update(json!({ "position_seconds": 1.2345, "duration_seconds": 10, "viewed": false }))
                .unwrap(),
            ProgressUpdate {
                position_ms: 1235,
                duration_ms: 10_000,
                viewed: false
            }
        );
        let pointers = |value| {
            update(value)
                .unwrap_err()
                .pointers()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pointers(json!({ "position_seconds": 11, "duration_seconds": 10, "viewed": false })),
            ["/position_seconds"]
        );
        assert_eq!(
            pointers(
                json!({ "position_seconds": -1, "duration_seconds": 0, "viewed": "no", "x": 1 })
            ),
            ["/duration_seconds", "/position_seconds", "/viewed", "/x"]
        );
        assert_eq!(
            pointers(json!({ "duration_seconds": 0.0001 })),
            ["/duration_seconds", "/position_seconds", "/viewed"]
        );
    }
}
