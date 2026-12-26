// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A profile's progress of a torrent's files. Progress lives in the store
//! and needs no engine, only the torrent's metadata for its file IDs. A
//! temporary torrent's progress is kept by its info hash, so it outlives
//! the torrent.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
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
use torrplay_store::{ProgressRevisionKey, StoreError, StoredProgress, StoredTemporaryProgress};

use crate::app::{App, store_failed};
use crate::body::{JSON_MAX_BYTES, read_limited};
use crate::files::with_metadata;
use crate::headers::{EntityTags, MediaType, negotiate};
use crate::problem::{InvalidValue, Location, Problem, ProblemType};
use crate::profiles as profile_routes;
use crate::query::{Paging, Query, page_error, reject};
use crate::representation::{
    self, JSON, NO_CACHE, NO_STORE, file_progress_path, json, progress_path,
};
use crate::torrents::{self, not_modified, parse_json, unknown_member, with_etag};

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
            temporary: self.temporary.is_some(),
            progress: progress
                .as_ref()
                .map(|sample| representation::progress(&self.profile, &self.torrent, file, sample)),
            links: api::FileProgressSnapshotLinks {
                self_field: format!("{path}/snapshot"),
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
        // The registry exposes uploaded metadata before the engine accepts
        // the add. Never consume a receipt or publish a revision in that gap.
        // The write lane prevents a new registration after this check.
        let _admitted = app.add_lanes.try_claim(&record.info_hash).ok_or_else(|| {
            Problem::new(
                ProblemType::LifecycleConflict,
                "The torrent is still being registered.",
            )
        })?;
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

fn invalid_checkpoint(path: &str, detail: &str) -> Problem {
    Problem::invalid_body(vec![InvalidValue::pointer(path, detail)])
}

fn checkpoint_hex(value: &Value, path: &str) -> Result<String, Problem> {
    value
        .as_str()
        .filter(|text| progress_hex(text, 32))
        .map(str::to_owned)
        .ok_or_else(|| invalid_checkpoint(path, "Must be 32 lowercase hexadecimal digits."))
}

fn checkpoint_sample(mut value: Value) -> Result<(String, ProgressUpdate), Problem> {
    let members = value
        .as_object_mut()
        .ok_or_else(|| invalid_checkpoint("", "Must be an object."))?;
    let id = checkpoint_hex(
        &members.remove("checkpoint_id").unwrap_or_default(),
        "/checkpoint_id",
    )?;
    let sample = update_at(members.remove("progress").unwrap_or_default(), "/progress")?;
    if let Some(extra) = members.keys().next() {
        return Err(invalid_checkpoint(
            &torrents::pointer(extra),
            "Unknown member.",
        ));
    }
    Ok((id, sample))
}

// Hash the checkpoint so an identical retry can be recognized while it is current.
fn checkpoint_revision(base: &str, id: &str, sample: &ProgressUpdate) -> String {
    let digest = Sha256::new()
        .chain_update(b"torrplay-progress-checkpoint")
        .chain_update(base.as_bytes())
        .chain_update(id.as_bytes())
        .chain_update(sample.position_ms.to_be_bytes())
        .chain_update(sample.duration_ms.to_be_bytes())
        .chain_update([u8::from(sample.viewed)])
        .finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn progress_hex(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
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
    let _restore = app.lifecycle()?;
    if generation != app.restore_generation() {
        return Err(crate::app::lifecycle_busy());
    }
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

/// Converts seconds to whole milliseconds, if they are a number within
/// bounds.
fn milliseconds(value: &Value) -> Option<u64> {
    let seconds = value.as_f64()?;
    (0.0..=DURATION_MAX_MS as f64 / 1000.0)
        .contains(&seconds)
        .then(|| (seconds * 1000.0).round() as u64)
}

/// Reads a progress update: a position, a duration, and a viewed mark.
fn update(value: Value) -> Result<ProgressUpdate, Problem> {
    update_at(value, "")
}

fn update_at(value: Value, prefix: &str) -> Result<ProgressUpdate, Problem> {
    let Value::Object(members) = value else {
        return Err(Problem::invalid_body(vec![InvalidValue::pointer(
            prefix,
            "Must be an object.",
        )]));
    };
    let mut errors = Vec::new();
    let update = update_of(&members, &[], &mut errors);
    if let Some(update) = update
        && errors.is_empty()
    {
        return Ok(update);
    }
    if !prefix.is_empty() {
        for error in &mut errors {
            if let Location::Pointer(pointer) = &mut error.location {
                pointer.insert_str(0, prefix);
            }
        }
    }
    Err(Problem::invalid_body(errors))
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
                    "Must be a number from 0.0005 to 1000000.",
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
    resolved.person()?;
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
    let mut value = parse_json(&bytes)?;
    let (checkpoint, update) = if let Some(fields) = value.as_object_mut()
        && ["expected_revision", "checkpoint_id", "progress"]
            .iter()
            .any(|field| fields.contains_key(*field))
    {
        if headers.contains_key(header::IF_MATCH) || headers.contains_key(header::IF_NONE_MATCH) {
            return Err(Problem::new(
                ProblemType::MalformedRequest,
                "Use only expected_revision for a checkpoint.",
            ));
        }
        let base = checkpoint_hex(
            &fields.remove("expected_revision").unwrap_or_default(),
            "/expected_revision",
        )?;
        let (id, sample) = checkpoint_sample(value)?;
        let revision = checkpoint_revision(&base, &id, &sample);
        (Some((base, revision)), sample)
    } else {
        (None, update(value)?)
    };
    let mutation = app.mutation(generation)?;
    // Once accepted, finish updating both the store and the in-memory view
    // even if the HTTP client disconnects before receiving its response.
    let (resolved, file, progress, created, revision) = crate::request_task::spawn(async move {
        let _mutation = mutation;
        let _lane = app.write_lane().await;
        app.require_running()?;
        // The torrent can be removed or promoted while the body is arriving.
        // Use the same progress identity for the check and the update.
        let info_hash = resolved.refresh(&app)?;
        let viewing = app.viewing()?;
        let previous = resolved.saved(&app)?.get(&file).copied();
        require_write_preconditions(&headers, &resolved, &file, previous.as_ref())?;
        let revision = if let Some((expected, revision)) = checkpoint {
            let current = app
                .store()
                .progress_revision(resolved.revision_key(info_hash, &file))
                .await
                .map_err(stored)?;
            if current == revision
                && let Some(progress) = previous
            {
                return Ok((resolved, file, progress, false, Some(revision)));
            }
            if current != expected {
                if resolved.temporary.is_none()
                    && let Some(retained) = app
                        .store()
                        .retained_temporary_revision(resolved.revision_key(info_hash, &file))
                        .await
                        .map_err(stored)?
                    && (retained == expected || retained == revision)
                {
                    return Err(Problem::new(
                        ProblemType::LifecycleConflict,
                        "This checkpoint belongs to a separate temporary torrent.",
                    ));
                }
                return Err(Problem::new(
                    ProblemType::StaleProgressSave,
                    "The expected playback progress revision is no longer current.",
                ));
            }
            Some(revision)
        } else {
            None
        };
        let progress = profiles::apply_update(previous.as_ref(), update, app.now());
        let (profile, torrent) = (&resolved.profile, &resolved.torrent);
        match resolved.temporary {
            Some(info_hash) => {
                app.store()
                    .set_temporary_progress_at_revision(
                        &StoredTemporaryProgress {
                            profile: profile.id.clone(),
                            info_hash,
                            file: file.clone(),
                            progress,
                        },
                        revision.clone(),
                    )
                    .await
                    .map_err(stored)?;
                viewing.set_temporary_progress(&profile.id, info_hash, &file, progress);
            }
            None => {
                app.store()
                    .set_progress_at_revision(
                        &StoredProgress {
                            profile: profile.id.clone(),
                            torrent: torrent.clone(),
                            file: file.clone(),
                            progress,
                        },
                        revision.clone(),
                    )
                    .await
                    .map_err(stored)?;
                viewing.set_progress(&profile.id, torrent, &file, progress);
            }
        }
        crate::titles::file_progress_changed(&app, &profile.id, info_hash, &file);
        Ok::<_, Problem>((resolved, file, progress, previous.is_none(), revision))
    })
    .await
    .map_err(|_| Problem::internal())??;
    let mut body = representation::progress(&resolved.profile, &resolved.torrent, &file, &progress);
    body.revision = revision;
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
