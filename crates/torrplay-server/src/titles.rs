// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A profile's title progress: progress of titles and episodes in external
//! catalogs, named by title keys, which outlives the torrents that played
//! them. It lives in the store and needs no engine.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use torrplay_api as api;
use torrplay_core::engine::Engine;
use torrplay_core::id::{FileId, InfoHashV1, ProfileId, TorrentId, random_torrent_id_bytes};
use torrplay_core::lifecycle::EntityTag;
use torrplay_core::pagination::{
    CURSOR_PARAMETER, FilterFingerprint, PAGE_SIZE_PARAMETER, PageRequest, TitleProgressSortKey,
    paginate,
};
use torrplay_core::profiles::{self, Profile, ProfileKind, TitleKey, TitleProgress};
use torrplay_store::StoredTitleProgress;

use crate::app::App;
use crate::body::{JSON_MAX_BYTES, read_limited};
use crate::headers::{EntityTags, MediaType, negotiate};
use crate::problem::{InvalidValue, Problem, ProblemType};
use crate::profiles as profile_routes;
use crate::progress::{stored, update_of};
use crate::query::{Paging, Query, page_error, reject};
use crate::representation::{
    JSON, NO_CACHE, NO_STORE, body_etag, json, profile_path, torrent_path,
};
use crate::torrents::{object, parse_json, with_etag};

/// The query parameter that narrows the listing to keys with a prefix.
const PREFIX_PARAMETER: &str = "title_key_prefix";

/// The longest prefix the listing takes.
const PREFIX_MAX_CHARS: usize = 64;

fn titles_path(profile: &ProfileId) -> String {
    format!("{}/title-progress", profile_path(profile))
}

fn no_progress() -> Problem {
    Problem::not_found("The profile has no progress of this title.")
}

/// The path's title key, which must follow the pattern.
fn key(text: &str) -> Result<TitleKey, Problem> {
    TitleKey::parse(text).ok_or_else(|| {
        Problem::malformed(vec![InvalidValue::parameter(
            "title_key",
            "Must be a title key: tmdb-movie-{id}, tmdb-tv-{id}-s{season}e{episode}, \
             imdb-{IMDb ID}, or imdb-{IMDb ID}-s{season}e{episode}.",
        )])
    })
}

/// Whether the torrent is registered with the file in its metadata.
fn file_exists<E: Engine>(app: &App<E>, torrent: &str, file: &str) -> bool {
    app.registry()
        .ok()
        .and_then(|registry| registry.get(torrent))
        .is_some_and(|record| {
            record
                .metadata
                .as_deref()
                .is_some_and(|metadata| metadata.file(file).is_some())
        })
}

fn representation<E: Engine>(
    app: &App<E>,
    profile: &ProfileId,
    key: &TitleKey,
    title: &TitleProgress,
) -> api::TitleProgress {
    let value = &title.progress;
    let file = title
        .played
        .as_ref()
        .filter(|(torrent, file)| file_exists(app, torrent.as_str(), file.as_str()))
        .map(|(torrent, file)| format!("{}/files/{file}", torrent_path(torrent)));
    api::TitleProgress {
        title_key: key.to_string(),
        position_seconds: value.position_ms as f64 / 1000.0,
        duration_seconds: value.duration_ms as f64 / 1000.0,
        completion_ratio: value.completion_ratio(),
        viewed: value.viewed(),
        viewed_at: value.viewed_at.map(Into::into),
        updated_at: value.updated_at.into(),
        torrent_id: title
            .played
            .as_ref()
            .map(|(torrent, _)| torrent.to_string()),
        file_id: title.played.as_ref().map(|(_, file)| file.to_string()),
        links: api::TitleProgressLinks {
            self_field: format!("{}/{key}", titles_path(profile)),
            profile: profile_path(profile),
            content: file.as_ref().map(|file| format!("{file}/content")),
            file,
        },
    }
}

pub(crate) async fn list<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(profile): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let query = Query::parse(uri.query());
    let parameters = [PAGE_SIZE_PARAMETER, CURSOR_PARAMETER, PREFIX_PARAMETER];
    let mut errors = query.unexpected(&parameters, &parameters);
    let paging = Paging::parse(&query, &mut errors);
    let prefix = query.first(PREFIX_PARAMETER);
    if prefix.is_some_and(|prefix| prefix.is_empty() || prefix.chars().count() > PREFIX_MAX_CHARS) {
        errors.push(InvalidValue::parameter(
            PREFIX_PARAMETER,
            format!("Must have 1 to {PREFIX_MAX_CHARS} characters."),
        ));
    }
    reject(errors)?;
    let filters: Vec<(&str, &str)> = prefix
        .map(|prefix| (PREFIX_PARAMETER, prefix))
        .into_iter()
        .collect();
    let fingerprint = if filters.is_empty() {
        FilterFingerprint::none()
    } else {
        FilterFingerprint::of(filters.iter().copied())
    };
    let request =
        PageRequest::<TitleProgressSortKey>::new(paging.page_size, paging.cursor, fingerprint)
            .map_err(|error| Problem::malformed(vec![page_error(error)]))?;
    let profile = profile_routes::find(&app, &profile)?;
    let titles = app.viewing()?.titles(&profile.id);
    let page = paginate(
        titles
            .iter()
            .filter(|(key, _)| prefix.is_none_or(|prefix| key.as_str().starts_with(prefix))),
        |(key, title)| TitleProgressSortKey::of(key.as_str(), title.progress.updated_at),
        &request,
    );
    let path = titles_path(&profile.id);
    let body = api::TitleProgressPage {
        items: page
            .items
            .iter()
            .map(|(key, title)| representation(&app, &profile.id, key, title))
            .collect(),
        links: api::TitleProgressPageLinks {
            next: page
                .next_cursor
                .as_deref()
                .map(|cursor| paging.link(&path, &filters, Some(cursor))),
            self_field: paging.link(&path, &filters, paging.cursor),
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
    Path((profile, title)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let key = key(&title)?;
    let profile = profile_routes::find(&app, &profile)?;
    let title = app
        .viewing()?
        .title(&profile.id, key.as_str())
        .ok_or_else(no_progress)?;
    let mut response = json(
        StatusCode::OK,
        &representation(&app, &profile.id, &key, &title),
    )?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

/// Reads a title progress update: a file's progress update, and optionally
/// the file that played, which must exist.
fn update<E: Engine>(
    app: &App<E>,
    value: Value,
) -> Result<(profiles::ProgressUpdate, Option<(TorrentId, FileId)>), Problem> {
    let members = object(value)?;
    let mut errors = Vec::new();
    let update = update_of(&members, &["torrent_id", "file_id"], &mut errors);
    let text = |member: &str| members.get(member).map(Value::as_str);
    let played = match (text("torrent_id"), text("file_id")) {
        (None, None) => None,
        (Some(Some(torrent)), Some(Some(file))) => {
            if file_exists(app, torrent, file) {
                TorrentId::from_stored(torrent).zip(FileId::from_stored(file))
            } else {
                errors.push(InvalidValue::pointer(
                    "/file_id",
                    "Must name a file of the torrent torrent_id names.",
                ));
                None
            }
        }
        (torrent, file) => {
            for (member, value) in [("torrent_id", torrent), ("file_id", file)] {
                if !matches!(value, Some(Some(_))) {
                    errors.push(InvalidValue::pointer(
                        format!("/{member}"),
                        "Must be a string, given with torrent_id and file_id together.",
                    ));
                }
            }
            None
        }
    };
    match update {
        Some(update) if errors.is_empty() => Ok((update, played)),
        _ => Err(Problem::invalid_body(errors)),
    }
}

pub(crate) async fn set<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, title)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    let key = key(&title)?;
    let profile = profile_routes::find(&app, &profile)?;
    if profile.kind == ProfileKind::Device {
        return Err(profile_routes::device_conflict());
    }
    let value = read_update(&app, &headers, body).await?;
    let mutation = app.mutation(generation)?;
    let (title, created, profile, key) = app
        .complete_write(move |app, lane| async move {
            let _mutation = mutation;
            let _lane = lane;
            let (update, played) = update(&app, value)?;
            let (title, created) = save(&app, &profile, &key, update, played).await?;
            Ok((title, created, profile, key))
        })
        .await?;
    let body = representation(&app, &profile.id, &key, &title);
    if !created {
        return json(StatusCode::OK, &body);
    }
    let location =
        HeaderValue::try_from(body.links.self_field.clone()).map_err(|_| Problem::internal())?;
    let mut response = json(StatusCode::CREATED, &body)?;
    response.headers_mut().insert(header::LOCATION, location);
    Ok(response)
}

async fn read_update<E: Engine>(
    app: &App<E>,
    headers: &HeaderMap,
    body: Body,
) -> Result<Value, Problem> {
    if MediaType::of_request(headers).is_none_or(|media| media.essence != JSON) {
        return Err(Problem::new(
            ProblemType::UnsupportedMediaType,
            "The operation accepts application/json.",
        )
        .with_header(header::ACCEPT, HeaderValue::from_static(JSON)));
    }
    let bytes = read_limited(
        headers,
        body,
        JSON_MAX_BYTES,
        JSON_MAX_BYTES as u64,
        app.body_timeout(),
    )
    .await?;
    parse_json(&bytes)
}

/// Saves title progress while the caller holds the write lane.
async fn save<E: Engine>(
    app: &App<E>,
    profile: &Profile,
    key: &TitleKey,
    update: profiles::ProgressUpdate,
    played: Option<(TorrentId, FileId)>,
) -> Result<(TitleProgress, bool), Problem> {
    let viewing = app.viewing()?;
    let previous = viewing.title(&profile.id, key.as_str());
    let title = TitleProgress {
        progress: profiles::apply_update(
            previous.as_ref().map(|previous| &previous.progress),
            update,
            SystemTime::now(),
        ),
        played,
    };
    let replaced = viewing.title_to_make_room(&profile.id, key.as_str());
    app.store()
        .set_title_progress(
            &StoredTitleProgress {
                profile: profile.id.clone(),
                key: key.clone(),
                progress: title.clone(),
            },
            replaced.as_ref(),
        )
        .await
        .map_err(stored)?;
    if let Some(replaced) = replaced {
        viewing.remove_title(&profile.id, replaced.as_str());
        title_progress_changed(app, &profile.id, &replaced);
    }
    viewing.set_title(&profile.id, key.clone(), title.clone());
    title_progress_changed(app, &profile.id, key);
    Ok((title, previous.is_none()))
}

/// Tracks only records that an estimate has already observed. Clearing a full
/// table invalidates its outstanding tags instead of reusing their revisions.
const ESTIMATE_REVISION_LIMIT: usize = 16_384;

#[derive(Default)]
pub(crate) struct EstimateRevisions {
    nonce: Option<[u8; torrplay_core::id::TORRENT_ID_RANDOM_BYTES]>,
    next: u64,
    revisions: HashMap<EstimateRecord, u64>,
}

#[derive(Eq, Hash, PartialEq)]
enum EstimateRecord {
    Title(ProfileId, TitleKey),
    File(ProfileId, InfoHashV1, FileId),
}

impl EstimateRevisions {
    fn allocate(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn track(&mut self, key: EstimateRecord) -> u64 {
        if let Some(&revision) = self.revisions.get(&key) {
            return revision;
        }
        let revision = self.allocate();
        self.revisions.insert(key, revision);
        revision
    }

    fn changed(&mut self, key: &EstimateRecord) {
        if self.revisions.contains_key(key) {
            let revision = self.allocate();
            if let Some(saved) = self.revisions.get_mut(key) {
                *saved = revision;
            }
        }
    }
}

fn title_progress_changed<E: Engine>(app: &App<E>, profile: &ProfileId, title: &TitleKey) {
    app.estimate_revisions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .changed(&EstimateRecord::Title(profile.clone(), title.clone()));
}

pub(crate) fn file_progress_changed<E: Engine>(
    app: &App<E>,
    profile: &ProfileId,
    info_hash: InfoHashV1,
    file: &FileId,
) {
    app.estimate_revisions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .changed(&EstimateRecord::File(
            profile.clone(),
            info_hash,
            file.clone(),
        ));
}

struct EstimateTarget {
    profile: Profile,
    title: TitleKey,
    info_hash: InfoHashV1,
    file: FileId,
}

impl EstimateTarget {
    fn resolve<E: Engine>(
        app: &App<E>,
        ids: (String, String, String, String),
    ) -> Result<Self, Problem> {
        let (profile, title, info_hash, file) = ids;
        let profile = profile_routes::find(app, &profile)?;
        if profile.kind == ProfileKind::Device {
            return Err(Problem::new(
                ProblemType::LifecycleConflict,
                "Title estimates are available only for person profiles.",
            ));
        }
        let title = key(&title)?;
        let info_hash = InfoHashV1::from_hex(&info_hash).ok_or_else(|| {
            Problem::malformed(vec![InvalidValue::parameter(
                "info_hash",
                "Must be a v1 info hash.",
            )])
        })?;
        let file = FileId::from_stored(&file).ok_or_else(|| {
            Problem::malformed(vec![InvalidValue::parameter(
                "file_id",
                "Must be a file ID.",
            )])
        })?;
        Ok(Self {
            profile,
            title,
            info_hash,
            file,
        })
    }

    /// Computes the selected representation's tag while holding the write lane.
    fn etag<E: Engine>(&self, app: &App<E>, observe: bool) -> Result<Option<EntityTag>, Problem> {
        let title = EstimateRecord::Title(self.profile.id.clone(), self.title.clone());
        let file = EstimateRecord::File(self.profile.id.clone(), self.info_hash, self.file.clone());
        let mut revisions = app
            .estimate_revisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (title_revision, file_revision) = if observe {
            if revisions.revisions.len() + 2 > ESTIMATE_REVISION_LIMIT
                && (!revisions.revisions.contains_key(&title)
                    || !revisions.revisions.contains_key(&file))
            {
                revisions.revisions.clear();
            }
            (revisions.track(title), revisions.track(file))
        } else {
            let (Some(&title_revision), Some(&file_revision)) = (
                revisions.revisions.get(&title),
                revisions.revisions.get(&file),
            ) else {
                return Ok(None);
            };
            (title_revision, file_revision)
        };
        let nonce = match revisions.nonce {
            Some(nonce) => nonce,
            None => {
                let nonce = random_torrent_id_bytes().map_err(|_| Problem::internal())?;
                revisions.nonce = Some(nonce);
                nonce
            }
        };
        body_etag(
            "estimate",
            &(
                nonce,
                app.restore_generation(),
                title_revision,
                file_revision,
            ),
        )
        .map(Some)
    }

    fn with_metadata(&self, response: Response, etag: &EntityTag) -> Result<Response, Problem> {
        let mut response = with_etag(response, etag)?;
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, NO_STORE);
        let location = format!(
            "{}/{}/estimates/{}/{}",
            titles_path(&self.profile.id),
            self.title,
            self.info_hash,
            self.file
        );
        response.headers_mut().insert(
            header::CONTENT_LOCATION,
            HeaderValue::from_str(&location).map_err(|_| Problem::internal())?,
        );
        Ok(response)
    }
}

fn estimate_progress(title: &TitleProgress) -> api::TitleEstimateProgress {
    let value = &title.progress;
    api::TitleEstimateProgress {
        completion_ratio: value.completion_ratio(),
        duration_seconds: value.duration_ms as f64 / 1000.0,
        position_seconds: value.position_ms as f64 / 1000.0,
        updated_at: value.updated_at.into(),
        viewed: value.viewed(),
    }
}

fn estimate_condition(
    headers: &HeaderMap,
    name: header::HeaderName,
) -> Result<Option<EntityTags>, Problem> {
    EntityTags::parse(headers, &name).transpose().map_err(|()| {
        Problem::new(
            ProblemType::MalformedRequest,
            format!("The {name} header is not a valid entity-tag condition."),
        )
    })
}

fn stale_estimate() -> Problem {
    Problem::new(
        ProblemType::PreconditionFailed,
        "The estimate ETag is no longer current.",
    )
}

pub(crate) async fn get_estimate<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(ids): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    let _mutation = app.mutation(generation)?;
    let _lane = app.write_lane().await;
    app.require_running()?;
    let target = EstimateTarget::resolve(&app, ids)?;
    let etag = target.etag(&app, true)?.ok_or_else(Problem::internal)?;
    if estimate_condition(&headers, header::IF_MATCH)?
        .is_some_and(|tags| !tags.matches_strongly(etag.opaque()))
    {
        return Err(stale_estimate());
    }
    if estimate_condition(&headers, header::IF_NONE_MATCH)?
        .is_some_and(|tags| tags.matches_weakly(etag.opaque()))
    {
        return target.with_metadata(StatusCode::NOT_MODIFIED.into_response(), &etag);
    }
    let title = app
        .viewing()?
        .title(&target.profile.id, target.title.as_str());
    let body = api::TitleEstimateState {
        progress: title.as_ref().map(estimate_progress),
    };
    target.with_metadata(json(StatusCode::OK, &body)?, &etag)
}

pub(crate) async fn save_estimate<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(ids): Path<(String, String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    let tags = match EntityTags::parse(&headers, &header::IF_MATCH) {
        Some(Ok(tags @ EntityTags::List(_))) => tags,
        _ => {
            return Err(Problem::new(
                ProblemType::MalformedRequest,
                "If-Match must specify an estimate ETag.",
            ));
        }
    };
    let members = object(read_update(&app, &headers, body).await?)?;
    let mut errors = Vec::new();
    let progress = match update_of(&members, &[], &mut errors) {
        Some(progress) if errors.is_empty() => progress,
        _ => return Err(Problem::invalid_body(errors)),
    };
    let mutation = app.mutation(generation)?;
    app.complete_write(move |app, lane| async move {
        let _mutation = mutation;
        let _lane = lane;
        let target = EstimateTarget::resolve(&app, ids)?;
        let etag = target
            .etag(&app, false)?
            .filter(|etag| tags.matches_strongly(etag.opaque()))
            .ok_or_else(stale_estimate)?;
        if estimate_condition(&headers, header::IF_NONE_MATCH)?
            .is_some_and(|tags| tags.matches_weakly(etag.opaque()))
        {
            return Err(Problem::new(
                ProblemType::PreconditionFailed,
                "The current estimate state matches If-None-Match.",
            ));
        }
        let played = app
            .registry()?
            .get_by_info_hash(&target.info_hash)
            .filter(|record| {
                record
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.file(target.file.as_str()).is_some())
            })
            .map(|record| (record.id, target.file.clone()));
        let (title, created) = save(&app, &target.profile, &target.title, progress, played).await?;
        let etag = target.etag(&app, false)?.ok_or_else(Problem::internal)?;
        let body = api::SavedTitleEstimateState {
            progress: estimate_progress(&title),
        };
        let mut response = target.with_metadata(json(StatusCode::OK, &body)?, &etag)?;
        if created {
            let location = format!("{}/{}", titles_path(&target.profile.id), target.title);
            *response.status_mut() = StatusCode::CREATED;
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&location).map_err(|_| Problem::internal())?,
            );
        }
        Ok(response)
    })
    .await
}

pub(crate) async fn delete<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((profile, title)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    let key = key(&title)?;
    let profile = profile_routes::find(&app, &profile)?;
    let mutation = app.mutation(generation)?;
    app.complete_write(move |app, lane| async move {
        let _mutation = mutation;
        let _lane = lane;
        let viewing = app.viewing()?;
        if viewing.title(&profile.id, key.as_str()).is_none() {
            return Err(no_progress());
        }
        app.store()
            .delete_title_progress(&profile.id, &key)
            .await
            .map_err(stored)?;
        viewing.remove_title(&profile.id, key.as_str());
        title_progress_changed(&app, &profile.id, &key);
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_keys_outside_the_pattern_are_malformed() {
        assert_eq!(
            key("tmdb-tv-1399-s1e2").unwrap().as_str(),
            "tmdb-tv-1399-s1e2"
        );
        for invalid in ["tmdb-tv-1399", "tmdb-movie-0603", "imdb-603"] {
            assert_eq!(
                key(invalid).unwrap_err().pointers(),
                Vec::<&str>::new(),
                "a parameter, not a body member: {invalid}"
            );
        }
    }
}
