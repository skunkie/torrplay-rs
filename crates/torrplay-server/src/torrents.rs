// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The torrents collection, torrents, their configuration, and their
//! statistics.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Map, Value};
use torrplay_api as api;
use torrplay_core::engine::{Engine, EngineError, Source, SourceRejection};
use torrplay_core::id::{InfoHashV1, TorrentId};
use torrplay_core::library::{self as core_library, Kind, Library, TextError};
use torrplay_core::lifecycle::{DesiredState, EntityTag, ObservedState, Retention, StorageMode};
use torrplay_core::metadata::{Metadata, ReportedMetadata};
use torrplay_core::pagination::{
    CURSOR_PARAMETER, Matched, PAGE_SIZE_PARAMETER, PageRequest, SearchSortKey, SortKey,
    TorrentFilter, TorrentSortKey, paginate,
};
use torrplay_core::registry::{
    ConfigurationError, ConfigurationUpdate, NewTorrent, Prepared, TorrentRecord,
};
use torrplay_core::search::{Query as SearchQuery, SEARCH_MAX_CHARS};
use torrplay_store::StoredTorrent;

use crate::app::{App, LIFECYCLE_WAIT_MAX, TorrentView, lifecycle_busy, store_failed};
use crate::body::{FORM_MAX_BYTES, JSON_MAX_BYTES, METAINFO_MAX_BYTES, parse_form, read_limited};
use crate::headers::{EntityTags, MediaType, negotiate};
use crate::library::{self, LibraryPatch};
use crate::problem::{InvalidValue, Problem, ProblemType};
use crate::query::{Paging, Query, page_error, reject};
use crate::representation::{
    self, JSON, NO_CACHE, configuration_etag, json, torrent_etag, torrent_path, torrents_path,
};

/// The query parameter that filters torrents by observed state.
const OBSERVED_STATE_PARAMETER: &str = "observed_state";

/// The query parameter that filters torrents by retention.
const RETENTION_PARAMETER: &str = "retention";

/// The query parameters that filter torrents by library members and info
/// hash, in the order links carry them.
const CATEGORY_PARAMETER: &str = "category";
const UNCATEGORIZED_PARAMETER: &str = "uncategorized";
const GENRE_PARAMETER: &str = "genre";
const KIND_PARAMETER: &str = "kind";
const INFO_HASH_PARAMETER: &str = "info_hash";

/// The query parameters of a search and its typo tolerance.
const SEARCH_PARAMETER: &str = "search";
const FUZZY_PARAMETER: &str = "fuzzy";

/// The filter parameters, in the order links carry them.
const FILTER_PARAMETERS: [&str; 7] = [
    RETENTION_PARAMETER,
    OBSERVED_STATE_PARAMETER,
    CATEGORY_PARAMETER,
    UNCATEGORIZED_PARAMETER,
    GENRE_PARAMETER,
    KIND_PARAMETER,
    INFO_HASH_PARAMETER,
];

/// The longest magnet URI accepted, in characters.
const MAGNET_URI_MAX_CHARS: usize = 8192;

pub(crate) fn check_magnet_length(uri: &str) -> Result<(), &'static str> {
    if uri.chars().nth(MAGNET_URI_MAX_CHARS).is_some() {
        return Err("Must be at most 8192 characters.");
    }
    Ok(())
}

/// The media type of merge patches (RFC 7396).
pub(crate) const MERGE_PATCH: &str = "application/merge-patch+json";

/// The media type of torrent file uploads.
const FORM_DATA: &str = "multipart/form-data";

pub(crate) fn not_found() -> Problem {
    Problem::not_found("No torrent has this ID.")
}

pub(crate) async fn list<E: Engine>(
    State(app): State<Arc<App<E>>>,
    mobile: Option<axum::Extension<crate::MobileFileLists>>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let query = Query::parse(uri.query());
    let mut allowed = vec![
        PAGE_SIZE_PARAMETER,
        CURSOR_PARAMETER,
        SEARCH_PARAMETER,
        FUZZY_PARAMETER,
    ];
    allowed.extend(FILTER_PARAMETERS);
    let mut errors = query.unexpected(
        &allowed,
        &[
            PAGE_SIZE_PARAMETER,
            CURSOR_PARAMETER,
            UNCATEGORIZED_PARAMETER,
            SEARCH_PARAMETER,
            FUZZY_PARAMETER,
            RETENTION_PARAMETER,
        ],
    );
    let paging = Paging::parse(&query, &mut errors);
    let filter = torrent_filter(&query, &mut errors);
    let search = search_query(&query, &mut errors);
    reject(errors)?;
    let fingerprint = filter.fingerprint(
        search
            .as_ref()
            .map(|(text, query)| (text.as_str(), query.typos())),
    );

    // The facets' torrents, in creation order, with their representations,
    // which the version digests.
    let mut base = Vec::new();
    for record in app.registry()?.list() {
        let view = app.observe(record).await?;
        let record = &view.record;
        let kind = representation::reported_kind(
            record.configuration.library(),
            record.metadata.as_deref(),
        );
        let matched = Matched {
            record,
            observed_state: view.observed_state(),
            kind,
        };
        if filter.matches_facet_base(matched) {
            let listed = filter.matches(matched);
            base.push((view, kind, listed));
        }
    }
    let represented: Vec<api::Torrent> = base
        .iter()
        .map(|(view, _, _)| representation::torrent(view))
        .collect();
    let facets = facets(&base, &represented)?;
    let etag = representation::listing_etag(&facets.listing_version, &query);
    if let Some(response) = not_modified(&headers, &etag) {
        return Ok(response);
    }

    let mut parameters: Vec<(&str, &str)> = FILTER_PARAMETERS
        .iter()
        .chain(&[SEARCH_PARAMETER, FUZZY_PARAMETER])
        .flat_map(|&name| query.all(name).map(move |value| (name, value)))
        .collect();
    parameters.sort_by_key(|&(name, _)| {
        FILTER_PARAMETERS
            .iter()
            .chain(&[SEARCH_PARAMETER, FUZZY_PARAMETER])
            .position(|&known| known == name)
    });
    let path = torrents_path();
    let self_link = paging.link(&path, &parameters, paging.cursor);
    let budget = if mobile.is_some() {
        // Both links repeat the percent-encoded filters. Reserve the cursor
        // (at most 1024 ASCII bytes), envelope and total count separately.
        let overhead = self_link.len() * 2 + 2048;
        let mut budget =
            representation::JsonBudget::new((8_usize * 1024 * 1024).saturating_sub(overhead));
        if !budget.item(&facets, true) {
            return Err(Problem::internal());
        }
        Some(budget)
    } else {
        None
    };
    let listed = base
        .iter()
        .zip(&represented)
        .filter(|((_, _, listed), _)| *listed)
        .map(|((view, _, _), torrent)| (view, torrent));
    let (total, items, next_cursor): (usize, Vec<&api::Torrent>, _) = match &search {
        None => {
            let request =
                PageRequest::<TorrentSortKey>::new(paging.page_size, paging.cursor, fingerprint)
                    .map_err(|error| Problem::malformed(vec![page_error(error)]))?;
            torrent_page(
                listed
                    .map(|(view, torrent)| (TorrentSortKey::of(&view.record), torrent))
                    .collect(),
                &request,
                budget,
            )?
        }
        Some((_, search)) => {
            let request =
                PageRequest::<SearchSortKey>::new(paging.page_size, paging.cursor, fingerprint)
                    .map_err(|error| Problem::malformed(vec![page_error(error)]))?;
            let ranked: Vec<_> = listed
                .filter_map(|(view, torrent)| {
                    let title = torrent.title.as_deref();
                    let name = torrent.name.as_deref();
                    search
                        .rank(title.into_iter().chain(name))
                        .map(|rank| (SearchSortKey::of(rank, &view.record), torrent))
                })
                .collect();
            torrent_page(ranked, &request, budget)?
        }
    };
    let body = api::TorrentPage {
        items: items.into_iter().cloned().collect(),
        total_count: representation::count(total as u64),
        facets,
        links: api::TorrentPageLinks {
            next: next_cursor
                .as_deref()
                .map(|cursor| paging.link(&path, &parameters, Some(cursor))),
            self_field: self_link,
        },
    };
    let mut response = with_etag(json(StatusCode::OK, &body)?, &etag)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

// Both search and creation order must resume at the last item actually
// delivered, even if count-based pagination would have ended the listing.
fn torrent_page<'a, K: SortKey + Clone>(
    matches: Vec<(K, &'a api::Torrent)>,
    request: &PageRequest<K>,
    budget: Option<representation::JsonBudget>,
) -> Result<(usize, Vec<&'a api::Torrent>, Option<String>), Problem> {
    let total = matches.len();
    let mut page = paginate(matches, |(key, _)| key.clone(), request);
    if let Some(mut budget) = budget {
        budget.limit_page(&mut page, request)?;
    }
    Ok((
        total,
        page.items.into_iter().map(|(_, torrent)| torrent).collect(),
        page.next_cursor,
    ))
}

/// Reads the search parameters: the search's text and the parsed query, or
/// `None` without a search or for a blank one.
fn search_query(query: &Query, errors: &mut Vec<InvalidValue>) -> Option<(String, SearchQuery)> {
    let typos = match query.first(FUZZY_PARAMETER) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            errors.push(InvalidValue::parameter(
                FUZZY_PARAMETER,
                "Must be true or false.",
            ));
            false
        }
    };
    let text = query.first(SEARCH_PARAMETER)?;
    if text.chars().count() > SEARCH_MAX_CHARS {
        errors.push(InvalidValue::parameter(
            SEARCH_PARAMETER,
            format!("Must be at most {SEARCH_MAX_CHARS} characters."),
        ));
        return None;
    }
    let parsed = SearchQuery::new(text, typos);
    (!parsed.is_blank()).then(|| (text.to_owned(), parsed))
}

// Every listing repeats both global menus, even on a one-item search page.
// Reserve the rest of the bridge envelope for links and a JSON-escaped name.
pub(crate) fn mobile_labels_fit<'a>(libraries: impl Iterator<Item = &'a Library>) -> bool {
    let mut seen = std::collections::HashSet::new();
    let mut remaining = 1024_usize * 1024;
    for library in libraries {
        for (kind, labels) in [&library.categories, &library.genres]
            .into_iter()
            .enumerate()
        {
            for label in labels {
                if !seen.insert((kind, label.as_str())) {
                    continue;
                }
                let Some(bytes) = remaining.checked_sub(64) else {
                    return false;
                };
                let mut budget = representation::JsonBudget::new(bytes);
                if !budget.item(label, true) {
                    return false;
                }
                remaining = budget.remaining();
            }
        }
    }
    true
}

// Serialize only additions to the mobile menus, from validation through
// registry publication. No general write lock is held across engine work.
// Removals can only free space. Claimed victims cannot change under us.
async fn reserve_mobile_labels<'a, E: Engine>(
    app: &'a App<E>,
    next: &Library,
    replaced: impl Fn(&TorrentId) -> bool,
) -> Result<Option<tokio::sync::MutexGuard<'a, ()>>, Problem> {
    if app.mobile_services().is_none() || (next.categories.is_empty() && next.genres.is_empty()) {
        return Ok(None);
    }
    let guard = tokio::time::timeout(LIFECYCLE_WAIT_MAX, app.mobile_label_growth.lock())
        .await
        .map_err(|_| lifecycle_busy())?;
    let records = app.registry()?.list();
    let others = records
        .iter()
        .filter(|r| !replaced(&r.id))
        .map(|r| r.configuration.library());
    if mobile_labels_fit(others.chain(std::iter::once(next))) {
        return Ok(Some(guard));
    }
    Err(Problem::new(
        ProblemType::LibraryLabelLimitExceeded,
        "The library's categories and genres exceed the Android listing limit of 1 MiB.",
    ))
}

/// Counts the categories and genres of the facets' torrents, given in
/// creation order with their representations, and digests those into the
/// listing version.
fn facets(
    base: &[(TorrentView, Option<Kind>, bool)],
    represented: &[api::Torrent],
) -> Result<api::TorrentFacets, Problem> {
    let mut categories: BTreeMap<&str, u64> = BTreeMap::new();
    let mut genres: BTreeMap<&str, u64> = BTreeMap::new();
    let mut uncategorized_count = 0;
    for (view, _, _) in base {
        let library = view.record.configuration.library();
        if library.categories.is_empty() {
            uncategorized_count += 1;
        }
        for category in &library.categories {
            *categories.entry(category).or_default() += 1;
        }
        for genre in &library.genres {
            *genres.entry(genre).or_default() += 1;
        }
    }
    let counts = |labels: BTreeMap<&str, u64>| {
        labels
            .into_iter()
            .map(|(name, torrent_count)| api::LabelCount {
                name: name.to_owned(),
                torrent_count: representation::count(torrent_count),
            })
            .collect()
    };
    let torrents: Vec<&api::Torrent> = represented.iter().collect();
    Ok(api::TorrentFacets {
        total_count: representation::count(base.len() as u64),
        uncategorized_count: representation::count(uncategorized_count),
        categories: counts(categories),
        genres: counts(genres),
        listing_version: representation::listing_version(&torrents)?,
    })
}

/// Reads the filter parameters of the torrents collection, adding an error
/// for each invalid value.
fn torrent_filter(query: &Query, errors: &mut Vec<InvalidValue>) -> TorrentFilter {
    let mut states = Vec::new();
    for value in query.all(OBSERVED_STATE_PARAMETER) {
        match ObservedState::parse(value) {
            Some(state) => states.push(state),
            None => errors.push(InvalidValue::parameter(
                OBSERVED_STATE_PARAMETER,
                format!(
                    "Must be one of {}.",
                    ObservedState::ALL.map(ObservedState::as_str).join(", ")
                ),
            )),
        }
    }
    let mut filter = TorrentFilter::new(states);
    match query.first(RETENTION_PARAMETER) {
        None | Some("persisted") => {}
        Some("temporary") => filter.retention = Some(Retention::Temporary),
        Some("any") => filter.retention = None,
        Some(_) => errors.push(InvalidValue::parameter(
            RETENTION_PARAMETER,
            "Must be persisted, temporary, or any.",
        )),
    }
    for (name, values) in [
        (CATEGORY_PARAMETER, &mut filter.categories),
        (GENRE_PARAMETER, &mut filter.genres),
    ] {
        for value in query.all(name) {
            match core_library::normalize_label(value) {
                Ok(label) => {
                    values.insert(label);
                }
                Err(TextError::Empty) => errors.push(InvalidValue::parameter(
                    name,
                    "Must not be empty or only whitespace.",
                )),
                Err(error) => errors.push(InvalidValue::parameter(name, error.to_string())),
            }
        }
    }
    if let Some(value) = query.first(UNCATEGORIZED_PARAMETER) {
        if value == "true" {
            filter.uncategorized = true;
        } else {
            errors.push(InvalidValue::parameter(
                UNCATEGORIZED_PARAMETER,
                "Must be true.",
            ));
        }
    }
    for value in query.all(KIND_PARAMETER) {
        match Kind::parse(value) {
            Some(kind) => {
                filter.kinds.insert(kind);
            }
            None => errors.push(InvalidValue::parameter(
                KIND_PARAMETER,
                "Must be movie, series, or other.",
            )),
        }
    }
    for value in query.all(INFO_HASH_PARAMETER) {
        match InfoHashV1::from_hex(value) {
            Some(hash) => {
                filter.info_hashes.insert(hash);
            }
            None => errors.push(InvalidValue::parameter(
                INFO_HASH_PARAMETER,
                "Must be 40 hexadecimal digits.",
            )),
        }
    }
    filter
}

pub(crate) async fn create<E: Engine>(
    State(app): State<Arc<App<E>>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    let media_type = MediaType::of_request(&headers);
    let (creation, upload) = match media_type.as_ref().map(|media| media.essence.as_str()) {
        Some(JSON) => {
            let bytes = read_limited(
                &headers,
                body,
                JSON_MAX_BYTES,
                JSON_MAX_BYTES as u64,
                app.body_timeout(),
            )
            .await?;
            (creation_from_json(&bytes)?, None)
        }
        Some(FORM_DATA) => {
            let boundary = form_boundary(media_type.as_ref())?;
            let (bytes, upload) = read_form(&app, &headers, body).await?;
            (creation_from_form(&bytes, &boundary)?, upload)
        }
        _ => {
            return Err(Problem::new(
                ProblemType::UnsupportedMediaType,
                "The operation accepts application/json and multipart/form-data.",
            )
            .with_header(
                header::ACCEPT,
                HeaderValue::from_static("application/json, multipart/form-data"),
            ));
        }
    };

    let gate = app.mutation(generation)?;
    app.require_engine()?;
    let inspection = app
        .engine()
        .inspect(&creation.source)
        .await
        .map_err(|error| source_problem(error, &creation.source))?;
    let metadata = inspection
        .metadata
        .map(|reported| identify(&reported, &creation.source).map(Arc::new))
        .transpose()?;
    let hash = inspection.info_hash;
    let piece_length = inspection.piece_length;
    let hash_lane =
        tokio::time::timeout(LIFECYCLE_WAIT_MAX, app.add_lanes.lane(&hash).lock_owned())
            .await
            .map_err(|_| lifecycle_busy())?;
    crate::request_task::spawn(async move {
        let (_gate, _hash, _upload) = (gate, hash_lane, upload);
        register_torrent(&app, creation, hash, metadata, piece_length).await
    })
    .await
    .map_err(|_| Problem::internal())?
}

async fn register_torrent<E: Engine>(
    app: &Arc<App<E>>,
    creation: Creation,
    hash: InfoHashV1,
    metadata: Option<Arc<Metadata>>,
    piece_length: Option<u32>,
) -> Result<Response, Problem> {
    let Creation {
        source,
        desired_state,
        storage_mode,
        retention,
        library,
    } = creation;
    let duplicate = {
        let _lane = app.write_lane().await;
        if app.cleaning(&hash) {
            return Err(lifecycle_busy());
        }
        app.registry()?.contains_info_hash(&hash)
    };
    let new_temporary = retention == Retention::Temporary && !duplicate;
    let _memory = if new_temporary {
        piece_length
            .map(|length| app.engine().reserve_memory(length))
            .transpose()
            .map_err(|error| source_problem(error, &source))?
    } else {
        None
    };
    let _capacity = if new_temporary {
        let capacity = tokio::time::timeout(LIFECYCLE_WAIT_MAX, app.temporary_adds.lock())
            .await
            .map_err(|_| lifecycle_busy())?;
        Some(capacity)
    } else {
        None
    };
    let labels = if duplicate {
        None
    } else if new_temporary {
        make_room_for_temporary(app, &library).await?
    } else {
        reserve_mobile_labels(app, &library, |_| false).await?
    };
    let new = NewTorrent {
        info_hash: hash,
        metadata: metadata.clone(),
        desired_state,
        storage_mode,
        retention,
        library,
        created_at: SystemTime::now(),
    };
    let (record, _torrent_lane) = {
        let _lane = app.write_lane().await;
        if app.cleaning(&hash) {
            return Err(lifecycle_busy());
        }
        let prepared = app.registry()?.prepare(new).map_err(|error| {
            tracing::error!(%error, "a torrent could not be registered");
            Problem::internal()
        })?;
        match prepared {
            Prepared::Duplicate {
                existing,
                supplies_metadata,
            } => {
                drop(_lane);
                if supplies_metadata
                    && let (Source::Metainfo(bytes), Some(metadata)) = (&source, &metadata)
                {
                    let _torrent = app.torrent_lane(&existing).await?;
                    if app.cleaning(&hash) {
                        return Err(lifecycle_busy());
                    }
                    let current = app
                        .registry()?
                        .get(existing.as_str())
                        .filter(|record| record.info_hash == hash)
                        .ok_or_else(lifecycle_busy)?;
                    if current.metadata.is_none() {
                        app.engine()
                            .supply_metadata(&existing, bytes)
                            .await
                            .map_err(|error| source_problem(error, &source))?;
                        let _lane = app.write_lane().await;
                        if !app.temporaries().record_metainfo(&existing, bytes.clone()) {
                            app.store()
                                .set_metainfo(&existing, bytes.clone())
                                .await
                                .map_err(store_failed)?;
                        }
                        if app
                            .registry()?
                            .record_metadata(existing.as_str(), Arc::clone(metadata))
                            .map_err(|_| lifecycle_busy())?
                        {
                            app.reset_idle(&existing);
                        }
                    }
                }
                return Err(Problem::duplicate(torrent_path(&existing)));
            }
            Prepared::New(_) if duplicate && app.mobile_services().is_some() => {
                return Err(lifecycle_busy());
            }
            Prepared::New(record) if retention == Retention::Temporary => {
                // A concurrent creation may have taken the room made above.
                if _capacity.is_none()
                    || app.temporary_count() >= app.effective_settings().temporary_torrent_limit
                {
                    return Err(lifecycle_busy());
                }
                let lane = app
                    .try_torrent_lane(&record.id)
                    .ok_or_else(lifecycle_busy)?;
                app.store()
                    .register_temporary_progress(hash)
                    .await
                    .map_err(store_failed)?;
                app.temporaries()
                    .insert(record.id.clone(), source.clone(), app.now());
                app.registry()?.insert(record.clone()).map_err(|error| {
                    app.temporaries().remove(&record.id);
                    tracing::error!(%error, "a temporary torrent could not be registered");
                    Problem::internal()
                })?;
                (record, lane)
            }
            Prepared::New(record) => {
                let lane = app
                    .try_torrent_lane(&record.id)
                    .ok_or_else(lifecycle_busy)?;
                app.store()
                    .insert(stored(&record, &source))
                    .await
                    .map_err(store_failed)?;
                app.registry()?.insert(record.clone()).map_err(|error| {
                    tracing::error!(%error, "a stored torrent could not be registered");
                    Problem::internal()
                })?;
                (record, lane)
            }
        }
    };
    drop(labels);
    if let Err(error) = app
        .engine()
        .add_in(&record.id, &source, desired_state, storage_mode)
        .await
    {
        let _lane = app.write_lane().await;
        if app.temporaries().remove(&record.id).is_none()
            && let Err(error) = app.store().delete(&record.id).await
        {
            // The next start restores the torrent, and its engine refusal
            // with it, until it is deleted.
            tracing::error!(%error, torrent_id = %record.id, "a refused torrent could not be unstored");
        }
        app.registry()?.remove(record.id.as_str());
        return Err(source_problem(error, &source));
    }
    app.reset_idle(&record.id);
    let view = TorrentView {
        record,
        failure: None,
        in_grace: false,
        idle: false,
        transition: None,
        storage_failure: None,
    };
    let location = torrent_path(&view.record.id);
    let mut response = json(StatusCode::CREATED, &representation::torrent(&view))?;
    let location = HeaderValue::try_from(location).map_err(|_| Problem::internal())?;
    response.headers_mut().insert(header::LOCATION, location);
    Ok(response)
}

/// Claims enough idle victims before removing any.
async fn make_room_for_temporary<'a, E: Engine>(
    app: &'a Arc<App<E>>,
    library: &Library,
) -> Result<Option<tokio::sync::MutexGuard<'a, ()>>, Problem> {
    let limit = app.effective_settings().temporary_torrent_limit;
    let needed = (app.temporary_count() + 1).saturating_sub(limit);
    if needed == 0 {
        return reserve_mobile_labels(app, library, |_| false).await;
    }
    let victims: Vec<_> = app
        .temporaries()
        .eviction_order()
        .into_iter()
        .filter_map(|id| {
            let lane = app.try_torrent_lane(&id)?;
            app.temporaries().is_idle(&id).then_some((id, lane))
        })
        .take(needed)
        .collect();
    if victims.len() != needed {
        return Err(too_many_temporary(app));
    }
    let labels = reserve_mobile_labels(app, library, |id| {
        victims.iter().any(|(victim, _)| victim == id)
    })
    .await?;
    for (id, _lane) in victims {
        app.remove_claimed(&id, None).await?;
    }
    if app.temporary_count() >= limit {
        return Err(lifecycle_busy());
    }
    Ok(labels)
}

fn too_many_temporary<E: Engine>(app: &App<E>) -> Problem {
    let limit = app.effective_settings().temporary_torrent_limit;
    Problem::new(
        ProblemType::TooManyTemporaryTorrents,
        format!(
            "There is no room within the temporary torrent limit of {limit}. Remove a \
             temporary torrent or add this one to the library."
        ),
    )
}

/// The record to store for a new torrent from `source`.
fn stored(record: &TorrentRecord, source: &Source) -> StoredTorrent {
    let (magnet_uri, metainfo) = match source {
        Source::Metainfo(bytes) => (None, Some(bytes.clone())),
        Source::MagnetUri(uri) => (Some(uri.clone()), None),
    };
    StoredTorrent {
        id: record.id.clone(),
        info_hash: record.info_hash,
        created_at: record.created_at,
        configuration: record.configuration.clone(),
        storage_mode: record.storage_mode,
        magnet_uri,
        metainfo,
        poster: None,
    }
}

/// The boundary of a multipart form's media type.
pub(crate) fn form_boundary(media_type: Option<&MediaType>) -> Result<String, Problem> {
    media_type
        .and_then(|media| media.parameter("boundary"))
        .map(str::to_owned)
        .ok_or_else(|| Problem::new(ProblemType::MalformedRequest, "The form has no boundary."))
}

/// Keep the upload slot with the caller through inspection and registration.
pub(crate) async fn read_form<E: Engine>(
    app: &App<E>,
    headers: &HeaderMap,
    body: Body,
) -> Result<(Bytes, Option<tokio::sync::OwnedMutexGuard<()>>), Problem> {
    let upload = match app.admit_torrent_upload() {
        Ok(slot) => slot,
        Err(busy) => {
            crate::body::discard_form(headers, body, app.body_timeout()).await?;
            return Err(busy);
        }
    };
    let bytes = read_limited(
        headers,
        body,
        FORM_MAX_BYTES,
        METAINFO_MAX_BYTES as u64,
        app.body_timeout(),
    )
    .await?;
    Ok((bytes, upload))
}

/// A torrent file part, refused when it exceeds the limit.
pub(crate) fn metainfo_part(data: Bytes) -> Result<Bytes, Problem> {
    if data.len() > METAINFO_MAX_BYTES {
        return Err(Problem::new(
            ProblemType::ContentTooLarge,
            format!("The torrent file exceeds {METAINFO_MAX_BYTES} bytes."),
        ));
    }
    Ok(data)
}

/// Identifies a source's metadata, refusing metadata the server cannot serve
/// as an invalid source.
pub(crate) fn identify(reported: &ReportedMetadata, source: &Source) -> Result<Metadata, Problem> {
    Metadata::identify(reported).map_err(|error| {
        Problem::invalid_body(vec![InvalidValue::pointer(
            source.pointer(),
            error.to_string(),
        )])
    })
}

/// Maps an engine failure about a source, naming the request member that
/// carried an invalid one.
pub(crate) fn source_problem(error: EngineError, source: &Source) -> Problem {
    match error {
        EngineError::Rejected(SourceRejection::Invalid { detail }) => {
            Problem::invalid_body(vec![InvalidValue::pointer(source.pointer(), detail)])
        }
        error => error.into(),
    }
}

/// Escapes a member name as a JSON Pointer reference token (RFC 6901).
pub(crate) fn pointer(member: &str) -> String {
    format!("/{}", member.replace('~', "~0").replace('/', "~1"))
}

pub(crate) fn parse_json(bytes: &Bytes) -> Result<Value, Problem> {
    serde_json::from_slice(bytes)
        .map_err(|_| Problem::new(ProblemType::MalformedRequest, "The body is not valid JSON."))
}

pub(crate) fn object(value: Value) -> Result<Map<String, Value>, Problem> {
    match value {
        Value::Object(members) => Ok(members),
        _ => Err(Problem::invalid_body(vec![InvalidValue::pointer(
            "",
            "Must be an object.",
        )])),
    }
}

pub(crate) fn unknown_member(member: &str) -> InvalidValue {
    InvalidValue::pointer(pointer(member), "Not a writable member of the request.")
}

fn parse_desired_state(value: &Value, errors: &mut Vec<InvalidValue>) -> Option<DesiredState> {
    let state = value.as_str().and_then(DesiredState::parse);
    if state.is_none() {
        errors.push(InvalidValue::pointer(
            "/desired_state",
            "Must be started or paused.",
        ));
    }
    state
}

fn parse_storage_mode(value: &Value, errors: &mut Vec<InvalidValue>) -> Option<StorageMode> {
    let mode = value.as_str().and_then(StorageMode::parse);
    if mode.is_none() {
        errors.push(InvalidValue::pointer(
            "/storage_mode",
            "Must be memory or disk.",
        ));
    }
    mode
}

fn parse_retention(value: &Value, errors: &mut Vec<InvalidValue>) -> Option<Retention> {
    let retention = value.as_str().and_then(Retention::parse);
    if retention.is_none() {
        errors.push(InvalidValue::pointer(
            "/retention",
            "Must be persisted or temporary.",
        ));
    }
    retention
}

/// Refuses disk storage for a temporary torrent.
fn check_temporary(
    retention: Retention,
    storage_mode: StorageMode,
    errors: &mut Vec<InvalidValue>,
) {
    if retention == Retention::Temporary && storage_mode == StorageMode::Disk {
        errors.push(InvalidValue::pointer(
            "/storage_mode",
            "Must be memory for a temporary torrent.",
        ));
    }
}

/// What a creation request asks for.
#[derive(Debug)]
struct Creation {
    source: Source,
    desired_state: DesiredState,
    storage_mode: StorageMode,
    retention: Retention,
    library: Library,
}

fn creation_from_json(bytes: &Bytes) -> Result<Creation, Problem> {
    let members = object(parse_json(bytes)?)?;
    let mut errors = Vec::new();
    let mut magnet_uri = None;
    let mut desired_state = DesiredState::Started;
    let mut storage_mode = StorageMode::Memory;
    let mut retention = Retention::Persisted;
    let mut library = LibraryPatch::default();
    for (member, value) in &members {
        match member.as_str() {
            member if library::is_member(member) => library.read(member, value, &mut errors),
            "magnet_uri" => match value {
                Value::String(uri) => match check_magnet_length(uri) {
                    Ok(()) => magnet_uri = Some(uri.clone()),
                    Err(detail) => errors.push(InvalidValue::pointer("/magnet_uri", detail)),
                },
                _ => errors.push(InvalidValue::pointer("/magnet_uri", "Must be a string.")),
            },
            "desired_state" => {
                if let Some(state) = parse_desired_state(value, &mut errors) {
                    desired_state = state;
                }
            }
            "storage_mode" => {
                if let Some(mode) = parse_storage_mode(value, &mut errors) {
                    storage_mode = mode;
                }
            }
            "retention" => {
                if let Some(value) = parse_retention(value, &mut errors) {
                    retention = value;
                }
            }
            other => errors.push(unknown_member(other)),
        }
    }
    if !members.contains_key("magnet_uri") {
        errors.push(InvalidValue::pointer("/magnet_uri", "Is required."));
    }
    check_temporary(retention, storage_mode, &mut errors);
    match magnet_uri {
        Some(uri) if errors.is_empty() => Ok(Creation {
            source: Source::MagnetUri(uri),
            desired_state,
            storage_mode,
            retention,
            library: library.apply(&Library::default()),
        }),
        _ => Err(Problem::invalid_body(errors)),
    }
}

fn creation_from_form(bytes: &Bytes, boundary: &str) -> Result<Creation, Problem> {
    let parts = parse_form(bytes, boundary).map_err(|_| {
        Problem::new(
            ProblemType::MalformedRequest,
            "The body is not a valid multipart form.",
        )
    })?;
    let mut errors = Vec::new();
    let mut metainfo = None;
    let mut desired_state = None;
    let mut storage_mode = None;
    let mut retention = None;
    let mut library_members = Map::new();
    let mut seen = Vec::new();
    for part in parts {
        let text = || Value::String(String::from_utf8_lossy(&part.data).into_owned());
        // Categories and genres take one part per value.
        if let "categories" | "genres" = part.name.as_str() {
            if let Value::Array(values) = library_members
                .entry(part.name.clone())
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                values.push(text());
            }
            continue;
        }
        if seen.contains(&part.name) {
            errors.push(InvalidValue::pointer(
                pointer(&part.name),
                "Must appear once.",
            ));
            continue;
        }
        seen.push(part.name.clone());
        match part.name.as_str() {
            "metainfo" => {
                metainfo = Some(metainfo_part(part.data)?);
            }
            "desired_state" => {
                let value = Value::String(String::from_utf8_lossy(&part.data).into_owned());
                desired_state = parse_desired_state(&value, &mut errors);
            }
            "storage_mode" => {
                let value = Value::String(String::from_utf8_lossy(&part.data).into_owned());
                storage_mode = parse_storage_mode(&value, &mut errors);
            }
            "retention" => {
                retention = parse_retention(&text(), &mut errors);
            }
            "year" => {
                // A decimal integer, or text the member's own check refuses.
                let value = text();
                let year = value
                    .as_str()
                    .filter(|year| year.bytes().all(|byte| byte.is_ascii_digit()))
                    .and_then(|year| year.parse::<u64>().ok())
                    .map_or(value, Value::from);
                library_members.insert(part.name.clone(), year);
            }
            member if library::is_member(member) => {
                library_members.insert(part.name.clone(), text());
            }
            other => errors.push(unknown_member(other)),
        }
    }
    let mut library = LibraryPatch::default();
    for (member, value) in &library_members {
        library.read(member, value, &mut errors);
    }
    if !seen.iter().any(|name| name == "metainfo") {
        errors.push(InvalidValue::pointer("/metainfo", "Is required."));
    }
    let retention = retention.unwrap_or(Retention::Persisted);
    let storage_mode = storage_mode.unwrap_or(StorageMode::Memory);
    check_temporary(retention, storage_mode, &mut errors);
    match metainfo {
        Some(file) if errors.is_empty() => Ok(Creation {
            source: Source::Metainfo(file.to_vec()),
            desired_state: desired_state.unwrap_or(DesiredState::Started),
            storage_mode,
            retention,
            library: library.apply(&Library::default()),
        }),
        _ => Err(Problem::invalid_body(errors)),
    }
}

/// Answers `304` with `etag` if `If-None-Match` matches it.
pub(crate) fn not_modified(headers: &HeaderMap, etag: &EntityTag) -> Option<Response> {
    let tags = EntityTags::parse(headers, &header::IF_NONE_MATCH)?.ok()?;
    tags.matches_weakly(etag.opaque()).then(|| {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(value) = HeaderValue::try_from(etag.to_string()) {
            response.headers_mut().insert(header::ETAG, value);
        }
        response
    })
}

pub(crate) fn with_etag(mut response: Response, etag: &EntityTag) -> Result<Response, Problem> {
    let value = HeaderValue::try_from(etag.to_string()).map_err(|_| Problem::internal())?;
    response.headers_mut().insert(header::ETAG, value);
    Ok(response)
}

pub(crate) async fn get<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let record = app.registry()?.get(&id).ok_or_else(not_found)?;
    let view = app.observe(record).await?;
    let torrent = representation::torrent(&view);
    let etag = torrent_etag(&torrent)?;
    if let Some(response) = not_modified(&headers, &etag) {
        return Ok(response);
    }
    let mut response = with_etag(json(StatusCode::OK, &torrent)?, &etag)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

pub(crate) async fn delete<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(id): Path<String>,
) -> Result<Response, Problem> {
    let record = app.registry()?.get(&id).ok_or_else(not_found)?;
    app.require_engine()?;
    app.remove_torrent(&record.id).await.map_err(|problem| {
        // Deleted meanwhile.
        if problem.problem_type() == ProblemType::NotFound {
            not_found()
        } else {
            problem
        }
    })?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) async fn get_configuration<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let record = app.registry()?.get(&id).ok_or_else(not_found)?;
    let etag = configuration_etag(&record.configuration);
    if let Some(response) = not_modified(&headers, &etag) {
        return Ok(response);
    }
    let body = representation::configuration(&record.id, &record.configuration);
    let mut response = with_etag(json(StatusCode::OK, &body)?, &etag)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

pub(crate) async fn update_configuration<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
    app.registry()?.get(&id).ok_or_else(not_found)?;
    if MediaType::of_request(&headers).is_none_or(|media| media.essence != MERGE_PATCH) {
        return Err(Problem::new(
            ProblemType::UnsupportedMediaType,
            "The operation accepts application/merge-patch+json.",
        )
        .with_header(
            HeaderName::from_static("accept-patch"),
            HeaderValue::from_static(MERGE_PATCH),
        ));
    }
    let Some(if_match) = EntityTags::parse(&headers, &header::IF_MATCH) else {
        return Err(Problem::new(
            ProblemType::PreconditionRequired,
            "Send If-Match with the configuration's current ETag.",
        ));
    };
    let bytes = read_limited(
        &headers,
        body,
        JSON_MAX_BYTES,
        JSON_MAX_BYTES as u64,
        app.body_timeout(),
    )
    .await?;
    let patch = configuration_patch(parse_json(&bytes)?)?;
    let gate = app.mutation(generation)?;
    let record = app.registry()?.get(&id).ok_or_else(not_found)?;
    let validate_etag = |record: &TorrentRecord| {
        let current = configuration_etag(&record.configuration);
        if if_match
            .as_ref()
            .is_ok_and(|tags| tags.matches_strongly(current.opaque()))
        {
            Ok(())
        } else {
            Err(stale_configuration())
        }
    };
    let preflight_promotion = record.configuration.retention() == Retention::Temporary
        && patch.retention == Some(Retention::Persisted)
        && patch.storage_mode == Some(StorageMode::Disk);
    // Expiry may win during preflight. Check the record and ETag under
    // its lane before using the result.
    let promotion_preflight = if preflight_promotion {
        validate_etag(&record)?;
        app.require_engine()?;
        Some(check_storage_mode(app.engine(), &record.id, StorageMode::Disk).await)
    } else {
        None
    };
    // Repeating Started can accompany a library edit. It must not queue
    // for activation or inherit a concurrent playback failure.
    let (torrent_lane, slot) = if (patch.desired_state == Some(DesiredState::Started)
        && record.configuration.desired_state() == DesiredState::Paused)
        || (patch.storage_mode == Some(StorageMode::Disk)
            && record.configuration.storage_mode() != StorageMode::Disk)
    {
        app.activation_lane(&record.id).await?
    } else {
        (app.torrent_lane(&record.id).await?, None)
    };
    let record = app.registry()?.get(&id).ok_or_else(not_found)?;
    validate_etag(&record)?;
    if app.pending_stage_rollback(&record.id).is_some() {
        return Err(lifecycle_busy());
    }
    crate::request_task::spawn(async move {
        let (_gate, _torrent_lane) = (gate, torrent_lane);
        let temporary = record.configuration.retention() == Retention::Temporary;
        if !temporary && patch.retention == Some(Retention::Temporary) {
            return Err(Problem::invalid_body(vec![InvalidValue::pointer(
                "/retention",
                "Must be persisted; a persisted torrent cannot become temporary.",
            )]));
        }
        let persist = temporary && patch.retention == Some(Retention::Persisted);
        if temporary && !persist && patch.storage_mode == Some(StorageMode::Disk) {
            return Err(Problem::new(
                ProblemType::LifecycleConflict,
                "The torrent is temporary; set its retention to persisted to use disk storage.",
            ));
        }
        let labels = if patch.library.categories.is_some() || patch.library.genres.is_some() {
            let next = patch.library.apply(record.configuration.library());
            reserve_mobile_labels(&app, &next, |id| *id == record.id).await?
        } else {
            None
        };
        // Library members need no engine, so they change in any lifecycle
        // state; the desired state and storage mode go through the engine.
        if patch.desired_state.is_some() || patch.storage_mode.is_some() {
            app.require_engine()?;
            if let Some(refusal) = &record.restore_failure {
                if refusal.insufficient_storage
                    && record.storage_mode == StorageMode::Disk
                    && patch.storage_mode == Some(StorageMode::Memory)
                {
                    return switch_unopened_disk_to_memory(&app, record, patch).await;
                }
                let advice = if refusal.insufficient_storage {
                    "Switch to memory storage or free disk space and restart."
                } else {
                    "Delete it."
                };
                return Err(Problem::new(
                    ProblemType::LifecycleConflict,
                    format!(
                        "The torrent could not be restored: {} {advice}",
                        refusal.failure.detail
                    ),
                ));
            }
        } else {
            app.require_running()?;
        }

        let previous = record.configuration.desired_state();
        let desired_state = patch.desired_state.unwrap_or(previous);
        let deferred = app.engine().is_deferred(&record.id);
        let resuming = previous == DesiredState::Paused && desired_state == DesiredState::Started;
        if patch.storage_mode == Some(StorageMode::Disk)
            && (app.desired_state_failed(&record.id)
                || (deferred && !resuming && app.metadata_failed(&record.id)))
        {
            return Err(Problem::new(
                ProblemType::LifecycleConflict,
                "Start the failed torrent successfully before moving it to disk storage.",
            ));
        }
        let new_storage_mode = patch
            .storage_mode
            .filter(|&mode| mode != record.configuration.storage_mode());
        let stage = deferred && (new_storage_mode.is_some() || resuming);
        if new_storage_mode.is_some() && app.in_transition(&record.id) {
            return Err(Problem::new(
                ProblemType::LifecycleConflict,
                "The torrent's storage mode transition is in progress.",
            ));
        }
        let apply_deferred_state = deferred && (stage || desired_state != previous);
        let staged = stage.then(|| app.stage_registration(&record.id));
        let (_gate, _torrent_lane) = if stage {
            // A wildcard or multi-tag If-Match can still match after a
            // concurrent pause turns a no-op into a real resume.
            let permit = match slot {
                Some(permit) => permit,
                None => app.activation_slot()?,
            };
            app.activate_claimed(
                &record.id,
                DesiredState::Paused,
                _gate,
                _torrent_lane,
                Some(permit),
            )
            .await?
        } else {
            (_gate, _torrent_lane)
        };
        if let Some(mode) = new_storage_mode {
            match promotion_preflight.filter(|_| persist) {
                Some(result) => result?,
                None => {
                    if let Err(problem) = check_storage_mode(app.engine(), &record.id, mode).await {
                        if stage {
                            app.rollback_stage(&record.id, previous).await;
                        }
                        return Err(problem);
                    }
                }
            }
        }

        // The engine takes the change before it is stored, so a change the
        // engine refuses leaves the configuration and its ETag untouched.
        let in_grace = app.temporaries().in_grace(&record.id);
        if desired_state != previous && !in_grace && !deferred {
            app.engine()
                .set_desired_state(&record.id, desired_state)
                .await?;
        }
        // This task already owns the lifecycle and torrent lanes across
        // cancellation. Route shutdown at write admission through rollback too.
        let lane = app.write_lane().await;
        let update = match store_configuration(
            &app,
            &id,
            Change {
                desired_state,
                storage_mode: new_storage_mode,
                persist,
                library: &patch.library,
            },
            &record.configuration.etag(),
        )
        .await
        {
            Ok(update) => update,
            Err(error) => {
                drop(lane);
                // Restore the engine state if this request changed it before
                // a concurrent write won or the store failed.
                if stage {
                    app.rollback_stage(&record.id, previous).await;
                }
                if desired_state != previous
                    && !deferred
                    && !in_grace
                    && let Ok(registry) = app.registry()
                    && let Some(current) = registry.get(&id)
                {
                    let _ = app
                        .engine()
                        .apply_persisted_state(&record.id, current.configuration.desired_state())
                        .await;
                }
                if persist
                    && in_grace
                    && app.temporaries().is_expired(
                        &record.id,
                        app.now(),
                        app.effective_settings().temporary_torrent_idle_timeout,
                    )
                {
                    let _ = app.remove_claimed(&record.id, None).await;
                }
                return Err(match error {
                    Stored::Registry(ConfigurationError::NotFound) => not_found(),
                    Stored::Registry(ConfigurationError::PreconditionFailed { .. }) => {
                        stale_configuration()
                    }
                    Stored::Failed(problem) => problem,
                });
            }
        };
        drop(labels);
        drop(staged);
        let restarting = update.changed && !in_grace && resuming;
        let desired_state_failed = app.desired_state_failed(&record.id);
        if (in_grace && persist) || (restarting && desired_state_failed) || apply_deferred_state {
            drop(lane);
        }
        if restarting || persist {
            app.reset_idle(&record.id);
        }
        let engine_applied = if apply_deferred_state {
            if let Err(error) = app
                .engine()
                .apply_persisted_state(&record.id, desired_state)
                .await
            {
                app.record_desired_state_failure(&record.id, new_storage_mode, error)
                    .await;
                false
            } else {
                true
            }
        } else if in_grace && persist {
            let result = match desired_state {
                DesiredState::Started => app.engine().promote_from_grace(&record.id).await,
                DesiredState::Paused => app.engine().pause_for_grace(&record.id).await,
            };
            if let Err(error) = result {
                app.record_desired_state_failure(&record.id, new_storage_mode, error)
                    .await;
                false
            } else {
                true
            }
        } else {
            true
        };
        let recovered_state = if !engine_applied {
            false
        } else if restarting && desired_state_failed {
            if app
                .engine()
                .status(&record.id)
                .await
                .is_ok_and(|status| status.failure.is_none())
            {
                app.clear_start_failure(&record.id);
                true
            } else {
                false
            }
        } else {
            if restarting {
                app.clear_start_failure(&record.id);
            }
            false
        };
        let target = update.configuration.storage_mode();
        if engine_applied
            && (new_storage_mode == Some(target)
                || (recovered_state && target != record.storage_mode))
        {
            app.start_transition(record.id.clone(), target);
        }
        // A failed start can roll back the storage mode after the initial commit.
        let configuration = if !engine_applied && new_storage_mode.is_some() {
            app.registry()?
                .get(record.id.as_str())
                .ok_or_else(not_found)?
                .configuration
                .clone()
        } else {
            update.configuration
        };
        let body = representation::configuration(&record.id, &configuration);
        with_etag(
            json(StatusCode::OK, &body)?,
            &configuration_etag(&configuration),
        )
    })
    .await
    .map_err(|_| Problem::internal())?
}

/// A disk space refusal happens before the engine registers the torrent.
/// There is no live handle to transition and no disk data to copy.
async fn switch_unopened_disk_to_memory<E: Engine>(
    app: &Arc<App<E>>,
    record: TorrentRecord,
    patch: ConfigurationPatch,
) -> Result<Response, Problem> {
    let id = record.id;
    let bytes = app
        .store()
        .metainfo(&id)
        .await
        .map_err(|error| {
            tracing::error!(%error, torrent_id = %id, "could not read stored metainfo");
            Problem::internal()
        })?
        .ok_or_else(Problem::internal)?;
    let mut configuration = record.configuration;
    configuration.set_storage_mode(StorageMode::Memory);
    if let Some(state) = patch.desired_state {
        configuration.set_desired_state(state);
    }
    configuration.set_library(patch.library.apply(configuration.library()));
    app.finish_memory_rollback(&id).await?;
    app.engine()
        .add_in(
            &id,
            &Source::Metainfo(bytes),
            configuration.desired_state(),
            StorageMode::Memory,
        )
        .await?;

    // The caller holds the torrent lane. Keep engine work outside the
    // global write lane and undo the addition if the write is refused.
    let saved = app
        .complete_write({
            let id = id.clone();
            move |app, _lane| async move {
                let registry = app.registry()?;
                app.store()
                    .set_applied_configuration(&id, &configuration)
                    .await
                    .map_err(store_failed)?;
                registry
                    .set_applied_configuration(id.as_str(), configuration.clone())
                    .map_err(|_| not_found())?;
                Ok(configuration)
            }
        })
        .await;
    let configuration = match saved {
        Ok(configuration) => configuration,
        Err(problem) => {
            app.undo_memory_switch(&id).await;
            return Err(problem);
        }
    };
    app.reset_idle(&id);
    with_etag(
        json(
            StatusCode::OK,
            &representation::configuration(&id, &configuration),
        )?,
        &configuration_etag(&configuration),
    )
}

fn stale_configuration() -> Problem {
    Problem::new(
        ProblemType::PreconditionFailed,
        "The configuration changed since the ETag was issued.",
    )
}

async fn check_storage_mode(
    engine: &impl Engine,
    id: &TorrentId,
    mode: StorageMode,
) -> Result<(), Problem> {
    engine
        .check_storage_mode(id, mode)
        .await
        .map_err(|error| match error {
            EngineError::Rejected(SourceRejection::Unsupported { detail }) => {
                Problem::new(ProblemType::UnsupportedTorrent, detail)
            }
            error => error.into(),
        })
}

/// Why a desired state was not stored.
enum Stored {
    Registry(ConfigurationError),
    Failed(Problem),
}

/// What a configuration patch changes, once the engine took its desired
/// state.
struct Change<'a> {
    desired_state: DesiredState,
    storage_mode: Option<StorageMode>,
    /// Whether a temporary torrent becomes persisted.
    persist: bool,
    library: &'a LibraryPatch,
}

/// Sets and stores a change if `expected` is still the current entity tag,
/// under the write lane: the store first, then the registry.
async fn store_configuration<E: Engine>(
    app: &App<E>,
    id: &str,
    change: Change<'_>,
    expected: &EntityTag,
) -> Result<ConfigurationUpdate, Stored> {
    app.require_running().map_err(Stored::Failed)?;
    let registry = app.registry().map_err(Stored::Failed)?;
    let current = registry
        .get(id)
        .ok_or(Stored::Registry(ConfigurationError::NotFound))?;
    let etag = current.configuration.etag();
    if &etag != expected {
        return Err(Stored::Registry(ConfigurationError::PreconditionFailed {
            current: etag,
        }));
    }
    let mut configuration = current.configuration.clone();
    let library = change.library.apply(configuration.library());
    let mut changed = configuration.set_desired_state(change.desired_state);
    if let Some(mode) = change.storage_mode {
        changed |= configuration.set_storage_mode(mode);
    }
    changed |= configuration.set_library(library);
    if change.persist {
        changed |= configuration.persist();
    }
    if changed {
        if current.configuration.retention() == Retention::Temporary {
            if change.persist {
                let source = app
                    .temporaries()
                    .source(&current.id)
                    .ok_or(Stored::Registry(ConfigurationError::NotFound))?;
                let record = TorrentRecord {
                    configuration: configuration.clone(),
                    ..current.clone()
                };
                let poster = app
                    .temporaries()
                    .poster(&current.id)
                    .map(|(image, bytes)| (image, bytes.to_vec()));
                // Keep the poster and transfer progress from the info hash in the same write.
                app.store()
                    .promote(stored(&record, &source), poster)
                    .await
                    .map_err(|error| Stored::Failed(store_failed(error)))?;
                app.temporaries().remove(&current.id);
                if let Ok(viewing) = app.viewing() {
                    viewing.adopt_temporary_progress(&current.info_hash, &current.id);
                }
            }
        } else {
            app.store()
                .set_configuration(&current.id, &configuration)
                .await
                .map_err(|error| Stored::Failed(store_failed(error)))?;
        }
        registry
            .set_configuration(id, configuration.clone())
            .map_err(|_| Stored::Registry(ConfigurationError::NotFound))?;
    }
    Ok(ConfigurationUpdate {
        configuration,
        changed,
    })
}

/// The members a configuration merge patch sets.
#[derive(Debug, PartialEq, Eq)]
struct ConfigurationPatch {
    desired_state: Option<DesiredState>,
    storage_mode: Option<StorageMode>,
    retention: Option<Retention>,
    library: LibraryPatch,
}

/// Reads a configuration merge patch. It must set at least one member, and
/// only library members can be removed with `null`, which returns them to
/// their defaults.
fn configuration_patch(value: Value) -> Result<ConfigurationPatch, Problem> {
    let members = object(value)?;
    let mut errors = Vec::new();
    let mut patch = ConfigurationPatch {
        desired_state: None,
        storage_mode: None,
        retention: None,
        library: LibraryPatch::default(),
    };
    for (member, value) in &members {
        match member.as_str() {
            member if library::is_member(member) => patch.library.read(member, value, &mut errors),
            "desired_state" if value.is_null() => errors.push(InvalidValue::pointer(
                "/desired_state",
                "Cannot be removed; must be started or paused.",
            )),
            "desired_state" => patch.desired_state = parse_desired_state(value, &mut errors),
            "storage_mode" if value.is_null() => errors.push(InvalidValue::pointer(
                "/storage_mode",
                "Cannot be removed; must be memory or disk.",
            )),
            "storage_mode" => patch.storage_mode = parse_storage_mode(value, &mut errors),
            "retention" if value.is_null() => errors.push(InvalidValue::pointer(
                "/retention",
                "Cannot be removed; must be persisted.",
            )),
            "retention" => patch.retention = parse_retention(value, &mut errors),
            other => errors.push(unknown_member(other)),
        }
    }
    if members.is_empty() {
        errors.push(InvalidValue::pointer("", "Must set at least one member."));
    }
    if errors.is_empty() {
        Ok(patch)
    } else {
        Err(Problem::invalid_body(errors))
    }
}

pub(crate) async fn get_statistics<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let record = app.registry()?.get(&id).ok_or_else(not_found)?;
    app.require_engine_ready()?;
    let statistics = match app.temporaries().grace_statistics(&record.id) {
        Some(held) => held,
        None => app.engine().torrent_statistics(&record.id).await?,
    };
    // Only readers need the file IDs, and a torrent with readers has metadata.
    let metadata = if statistics.readers.is_empty() {
        None
    } else {
        crate::files::with_metadata(&app, &id)
            .await
            .ok()
            .map(|(_, metadata)| metadata)
    };
    let body = representation::torrent_statistics(&record.id, &statistics, |file| {
        metadata
            .as_ref()?
            .files()
            .iter()
            .find(|held| held.index() == file)
            .map(|held| held.id().as_str().to_owned())
    });
    let mut response = json(StatusCode::OK, &body)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

pub(crate) async fn get_cache_statistics<E: Engine>(
    State(app): State<Arc<App<E>>>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let statistics = app.cache_statistics().await?;
    let mut response = json(
        StatusCode::OK,
        &representation::cache_statistics(&statistics),
    )?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_CACHE);
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Waker};
    use std::time::Duration;

    use serde_json::json;
    use torrplay_core::fake::FakeEngine;
    use torrplay_store::Store;

    use super::*;

    fn pointers(problem: Problem) -> Vec<String> {
        problem.pointers().into_iter().map(str::to_owned).collect()
    }

    fn bytes(value: Value) -> Bytes {
        Bytes::from(serde_json::to_vec(&value).unwrap())
    }

    #[tokio::test]
    async fn android_listeners_share_one_upload_slot_through_registration() {
        use axum::{extract::ConnectInfo, http::Request};
        use torrplay_fixtures::catalog;
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::with_catalog()), store).with_platform(
                crate::Platform::Android(Arc::new(crate::discovery::tests::Blocked)),
            ),
        );
        app.restore(contents.torrents).await.unwrap();
        let address = "192.168.1.2:8642".parse::<std::net::SocketAddr>().unwrap();
        let local = crate::private_router(app.clone());
        let lan = crate::lan_router(
            app.clone(),
            crate::LanBinding {
                address,
                hosts: Default::default(),
                owner: Default::default(),
            },
        );
        let post = |path: &str| {
            Request::post(path)
                .header(header::HOST, "localhost")
                .extension(ConnectInfo(address))
        };
        let upload = |path: &str, body: Body| {
            post(path)
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=test")
                .body(body)
                .unwrap()
        };
        let form = || {
            let mut data =
                b"--test\r\nContent-Disposition: form-data; name=\"metainfo\"\r\n\r\n".to_vec();
            data.extend(catalog::single_small().metainfo().bytes);
            data.extend_from_slice(b"\r\n--test--\r\n");
            Body::from(data)
        };
        let preview = "/api/v1/torrent-previews";
        let register = "/api/v1/torrents";
        let pending =
            Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
        let mut stalled = Box::pin(local.clone().oneshot(upload(preview, pending)));
        assert!(futures_util::poll!(&mut stalled).is_pending());
        let refused = lan
            .clone()
            .oneshot(upload(register, Body::empty()))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = axum::body::to_bytes(refused.into_body(), 4096)
            .await
            .unwrap();
        let problem: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            problem["type"]
                .as_str()
                .unwrap()
                .ends_with("torrent-upload-busy")
        );

        let other = catalog::multi_boundary();
        let magnet = post(register)
            .header(header::CONTENT_TYPE, JSON)
            .body(Body::from(bytes(json!({
                "magnet_uri": other.magnet_uri(&other.metainfo().info_hash)
            }))))
            .unwrap();
        assert_eq!(
            lan.clone().oneshot(magnet).await.unwrap().status(),
            StatusCode::CREATED
        );
        drop(stalled);

        // The upload has been parsed and inspected. Registration still owns
        // the metainfo while waiting for the library write lane.
        let lane = app.write_lane().await;
        let mut registering = Box::pin(lan.oneshot(upload(register, form())));
        assert!(futures_util::poll!(&mut registering).is_pending());
        let refused = local
            .clone()
            .oneshot(upload(preview, form()))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(lane);
        assert_eq!(registering.await.unwrap().status(), StatusCode::CREATED);
        let accepted = local.oneshot(upload(preview, form())).await.unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
        app.close_store().await.unwrap();
    }

    #[test]
    fn mobile_label_budget_counts_distinct_escaped_names_across_both_fields() {
        // 62 bytes of text + JSON quotes + 64 bytes of framing = 128.
        let mut libraries: Vec<_> = (0..512)
            .map(|i| Library {
                categories: (0..16).map(|j| format!("{:062}", i * 16 + j)).collect(),
                ..Default::default()
            })
            .collect();
        assert!(mobile_labels_fit(libraries.iter()));
        libraries.push(libraries[0].clone());
        assert!(mobile_labels_fit(libraries.iter()));
        let duplicate = libraries[0].categories[0].clone();
        libraries[512].genres.push(duplicate);
        assert!(!mobile_labels_fit(libraries.iter()));
        libraries.pop();
        libraries[0].categories[0] = "\"".repeat(32);
        assert!(!mobile_labels_fit(libraries.iter()));
    }

    #[tokio::test]
    async fn mobile_label_refusal_precedes_eviction_and_engine_changes() {
        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.temporary_torrent_limit = Some(1);
        let engine = Arc::new(FakeEngine::with_catalog());
        let app = Arc::new(
            App::new(engine.clone(), store)
                .with_settings(contents.settings)
                .with_platform(crate::Platform::Android(Arc::new(
                    crate::discovery::tests::Blocked,
                ))),
        );
        app.restore(contents.torrents).await.unwrap();
        let create_temporary = |spec: torrplay_fixtures::FixtureSpec, categories: Vec<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(JSON));
            create(
                State(app.clone()),
                headers,
                Body::from(bytes(json!({
                    "magnet_uri": spec.magnet_uri(&spec.metainfo().info_hash),
                    "retention":"temporary", "desired_state":"paused", "categories":categories
                }))),
            )
        };
        let created = create_temporary(torrplay_fixtures::catalog::single_small(), vec![])
            .await
            .unwrap();
        let id = created.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        let registry = app.registry().unwrap();
        for i in 0..512_u32 {
            let mut hash = [0; 20];
            hash[..4].copy_from_slice(&i.to_le_bytes());
            registry
                .register(NewTorrent {
                    info_hash: InfoHashV1::from_bytes(hash),
                    metadata: None,
                    desired_state: DesiredState::Paused,
                    storage_mode: StorageMode::Memory,
                    retention: Retention::Persisted,
                    created_at: SystemTime::UNIX_EPOCH,
                    library: Library {
                        categories: (0..16).map(|j| format!("{:062}", i * 16 + j)).collect(),
                        ..Default::default()
                    },
                })
                .unwrap();
        }
        let mut other = torrplay_fixtures::catalog::single_small();
        other.torrent_name = "Elsewhere.mkv".to_owned();
        engine.add_fixture(&other);
        let refused = create_temporary(other, vec!["extra"]).await.unwrap_err();
        assert_eq!(
            refused.problem_type(),
            ProblemType::LibraryLabelLimitExceeded
        );
        let existing = registry.get(id).unwrap();
        assert_eq!(app.temporary_count(), 1);
        engine.fail_next_start();
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(MERGE_PATCH));
        headers.insert(header::IF_MATCH, HeaderValue::from_static("*"));
        let refused = update_configuration(
            State(app.clone()),
            Path(id.to_owned()),
            headers,
            Body::from(r#"{"desired_state":"started","genres":["extra"]}"#),
        )
        .await
        .unwrap_err();
        assert_eq!(
            refused.problem_type(),
            ProblemType::LibraryLabelLimitExceeded
        );
        assert_eq!(
            registry.get(id).unwrap().configuration,
            existing.configuration
        );
        assert_eq!(
            engine.desired_state(&existing.id),
            Some(DesiredState::Paused)
        );
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn mobile_torrent_lists_resume_after_the_last_encoded_item() {
        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let engine = Arc::new(FakeEngine::new());
        let app = Arc::new(App::new(Arc::clone(&engine), store));
        app.restore(contents.torrents).await.unwrap();
        for index in 0..9 {
            let mut spec = torrplay_fixtures::catalog::single_small();
            spec.torrent_name = format!("sample {index} {}.mkv", "x".repeat(950 * 1024));
            let hash = engine.add_fixture(&spec);
            engine.set_metadata_retrievable(hash, true);
            let magnet =
                torrplay_fixtures::catalog::single_small().magnet_uri(&spec.metainfo().info_hash);
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(JSON));
            create(
                State(app.clone()),
                headers,
                Body::from(bytes(json!({
                    "magnet_uri": magnet, "retention": "temporary"
                }))),
            )
            .await
            .unwrap();
        }
        for query in ["page_size=60", "page_size=24&search=sample"] {
            let mut next = Some(format!("/api/v1/torrents?retention=any&{query}"));
            let mut ids = std::collections::HashSet::new();
            let mut pages = 0;
            while let Some(link) = next {
                let response = list(
                    State(app.clone()),
                    Some(axum::Extension(crate::MobileFileLists)),
                    link.parse().unwrap(),
                    HeaderMap::new(),
                )
                .await
                .unwrap();
                let data = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
                    .await
                    .unwrap();
                let page: api::TorrentPage = serde_json::from_slice(&data).unwrap();
                assert_eq!(page.total_count, 9);
                assert_eq!(page.facets.total_count, 9);
                assert!(!page.items.is_empty());
                for torrent in page.items {
                    assert!(ids.insert(torrent.id));
                }
                next = page.links.next;
                pages += 1;
            }
            assert!(pages > 1);
            assert_eq!(ids.len(), 9);
        }
        let viewing = app.viewing().unwrap();
        let profile = torrplay_core::id::ProfileId::from_random_bytes([1; 16]);
        viewing.set_profile(torrplay_core::profiles::Profile {
            id: profile.clone(),
            name: "Sample".into(),
            kind: Default::default(),
            created_at: std::time::SystemTime::now(),
            avatar: None,
        });
        for record in app.registry().unwrap().list() {
            let file = record.metadata.as_ref().unwrap().files()[0].id();
            viewing.set_progress(
                &profile,
                &record.id,
                file,
                torrplay_core::profiles::Progress {
                    position_ms: 1500,
                    duration_ms: 5000,
                    viewed_at: None,
                    updated_at: std::time::SystemTime::now(),
                },
            );
        }
        let mut next = Some(format!("/api/v1/profiles/{profile}/up-next?page_size=20"));
        let mut ids = std::collections::HashSet::new();
        let mut pages = 0;
        while let Some(link) = next {
            let response = crate::up_next::list(
                State(app.clone()),
                Path(profile.to_string()),
                Some(axum::Extension(crate::MobileFileLists)),
                link.parse().unwrap(),
                HeaderMap::new(),
            )
            .await
            .unwrap();
            let data = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
                .await
                .unwrap();
            let page: api::UpNextPage = serde_json::from_slice(&data).unwrap();
            if page.links.next.is_none() {
                let body: Value = serde_json::from_slice(&data).unwrap();
                assert!(body["links"].get("next").is_none());
            }
            assert!(!page.items.is_empty());
            for entry in page.items {
                assert!(ids.insert(entry.id));
            }
            next = page.links.next;
            pages += 1;
        }
        assert!(pages > 1);
        assert_eq!(ids.len(), 9);
    }

    #[tokio::test]
    async fn an_interrupted_seek_index_read_stays_pending_for_retry() {
        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let engine = Arc::new(FakeEngine::with_catalog());
        let app = App::new(Arc::clone(&engine), store);
        app.restore(contents.torrents).await.unwrap();
        let fixture = torrplay_fixtures::catalog::single_small();
        let app = Arc::new(app);
        let hash = fixture.metainfo().info_hash;
        engine.set_metadata_retrievable(InfoHashV1::from_bytes(hash), true);
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(JSON));
        let created = create(
            State(app.clone()),
            headers,
            Body::from(bytes(json!({
                "magnet_uri": fixture.magnet_uri(&hash), "retention": "temporary"
            }))),
        )
        .await
        .unwrap();
        let path = created.headers()[header::LOCATION].to_str().unwrap();
        let (view, _) = crate::files::with_metadata(&app, path.rsplit('/').next().unwrap())
            .await
            .unwrap();
        let id = view.record.id.clone();
        let size = fixture.total_size_bytes();
        let key = (id, torrplay_core::id::FileId::derive(&["Fixture.mkv"]));
        let stream = app
            .inference()
            .begin(
                crate::inference::Owner::Device,
                key,
                torrplay_core::metadata::FileIndex(0),
                "Fixture.mkv".into(),
                size,
                0,
                app.clock(),
            )
            .unwrap();

        engine.inject_fault(Some("the seek reader was interrupted"));
        app.infer_progress().await;
        assert_eq!(app.inference().pending_indexes().len(), 1);

        engine.inject_fault(None);
        app.infer_progress().await;
        assert!(
            app.inference().pending_indexes().is_empty(),
            "the returned bytes have no index"
        );
        drop(stream);
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn an_application_viewing_deleted_while_queued_cannot_resume_grace() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let engine = Arc::new(FakeEngine::with_catalog());
        let offset = Arc::new(AtomicU64::new(0));
        let now = SystemTime::now();
        let clock = {
            let offset = Arc::clone(&offset);
            Arc::new(move || now + Duration::from_secs(offset.load(Ordering::Relaxed)))
        };
        let app = Arc::new(App::new(Arc::clone(&engine), store).with_clock(clock));
        app.restore(contents.torrents).await.unwrap();
        let fixture = torrplay_fixtures::catalog::media_names();
        let hash = fixture.metainfo().info_hash;
        engine.set_metadata_retrievable(InfoHashV1::from_bytes(hash), true);
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(JSON));
        let created = create(
            State(Arc::clone(&app)),
            headers,
            Body::from(bytes(json!({
                "magnet_uri": fixture.magnet_uri(&hash),
                "retention": "temporary"
            }))),
        )
        .await
        .unwrap();
        let (_, torrent) = created.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .rsplit_once('/')
            .unwrap();
        let (view, metadata) = crate::files::with_metadata(&app, torrent).await.unwrap();
        let file = metadata
            .files()
            .iter()
            .find(|file| representation::file_name(file).ends_with(".mkv"))
            .unwrap();
        let file_id = file.id().as_str();
        offset.store(601, Ordering::Relaxed);
        app.expire_temporaries().await;
        assert!(app.temporaries().in_grace(&view.record.id));

        let created = crate::viewings::create(
            State(Arc::clone(&app)),
            Path((torrent.to_owned(), file_id.to_owned())),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        let (_, id) = created.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .rsplit_once('/')
            .unwrap();
        let lane = app.torrent_lane(&view.record.id).await.unwrap();
        let mut removal = pin!(crate::viewings::delete(
            State(Arc::clone(&app)),
            Path((torrent.to_owned(), file_id.to_owned(), id.to_owned())),
        ));
        let headers = HeaderMap::new();
        let mut stream = pin!(crate::files::content(
            &app,
            torrent,
            file_id,
            &headers,
            true,
            crate::files::Watcher::App(id),
        ));
        assert!(
            removal
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(
            stream
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        // A resume after the viewing disappears would fail and remove the
        // torrent instead of returning the viewing's 404.
        engine
            .inject_failure(&view.record.id, "a resume would fail")
            .unwrap();
        drop(lane);
        assert_eq!(removal.await.unwrap().status(), StatusCode::NO_CONTENT);
        assert_eq!(
            stream.await.unwrap_err().into_response().status(),
            StatusCode::NOT_FOUND
        );
        assert!(app.temporaries().in_grace(&view.record.id));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_patch_with_a_pending_body_cannot_change_a_restored_torrent() {
        use axum::http::Method;
        use axum::response::IntoResponse;

        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let app = Arc::new(App::new(Arc::new(FakeEngine::with_catalog()), store));
        app.restore(contents.torrents).await.unwrap();
        let fixture = torrplay_fixtures::catalog::single_small();
        let headers = |media_type| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
            headers
        };
        let created = create(
            State(Arc::clone(&app)),
            headers(JSON),
            Body::from(bytes(json!({
                "magnet_uri": fixture.magnet_uri(&fixture.metainfo().info_hash),
                "title": "Saved title"
            }))),
        )
        .await
        .unwrap();
        let (_, id) = created.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .rsplit_once('/')
            .unwrap();
        let backup = crate::backup::get(State(Arc::clone(&app)), Method::GET, HeaderMap::new())
            .await
            .unwrap();

        let (send, receive) = tokio::sync::oneshot::channel();
        let body = Body::from_stream(futures_util::stream::once(receive));
        let mut patch_headers = headers(MERGE_PATCH);
        patch_headers.insert(header::IF_MATCH, HeaderValue::from_static("*"));
        let mut patch = pin!(update_configuration(
            State(Arc::clone(&app)),
            Path(id.to_owned()),
            patch_headers,
            body,
        ));
        assert!(
            patch
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        crate::backup::set(
            State(Arc::clone(&app)),
            headers("application/zip"),
            backup.into_body(),
        )
        .await
        .unwrap();
        // Wait for the replacement to be usable so only its generation
        // rejects the request.
        tokio::time::timeout(Duration::from_secs(2), async {
            while app.require_engine().is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        send.send(bytes(json!({ "title": "Stale title" }))).unwrap();
        let status = match patch.await {
            Ok(response) => response.status(),
            Err(problem) => problem.into_response().status(),
        };
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let record = app.registry().unwrap().get(id).unwrap();
        assert_eq!(
            record.configuration.library().title.as_deref(),
            Some("Saved title")
        );
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn canceled_promotion_persists_later_poster_updates_and_starts_the_transition() {
        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let engine = Arc::new(FakeEngine::with_catalog());
        let app = Arc::new(App::new(Arc::clone(&engine), store));
        app.restore(contents.torrents).await.unwrap();
        let fixture = torrplay_fixtures::catalog::single_small();
        let magnet_uri = fixture.magnet_uri(&fixture.metainfo().info_hash);
        let content_type = |value| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(value));
            headers
        };
        let created = create(
            State(Arc::clone(&app)),
            content_type(JSON),
            Body::from(bytes(
                json!({ "magnet_uri": magnet_uri, "retention": "temporary" }),
            )),
        )
        .await
        .unwrap();
        let (_, id) = created.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .rsplit_once('/')
            .unwrap();
        let upload = |media_type, body| {
            crate::posters::set(
                State(Arc::clone(&app)),
                Path(id.to_owned()),
                content_type(media_type),
                Body::from(body),
            )
        };
        let png = b"\x89PNG\r\n\x1a\n".as_slice();
        let jpeg = b"\xff\xd8\xff\xd9".as_slice();
        assert_eq!(
            upload("image/png", png).await.unwrap().status(),
            StatusCode::CREATED
        );
        let record = app.registry().unwrap().get(id).unwrap();
        let mut headers = content_type(MERGE_PATCH);
        headers.insert(
            header::IF_MATCH,
            configuration_etag(&record.configuration)
                .to_string()
                .parse()
                .unwrap(),
        );
        let transition = engine.hold_transitions();
        {
            let mut request = pin!(update_configuration(
                State(Arc::clone(&app)),
                Path(id.to_owned()),
                headers,
                Body::from(bytes(
                    json!({ "retention": "persisted", "storage_mode": "disk" })
                )),
            ));
            // Simulate a disconnect while the handler is waiting for the write.
            assert!(
                request
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        assert_eq!(
            upload("image/jpeg", jpeg).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        tokio::time::timeout(Duration::from_secs(5), engine.wait_for_transition())
            .await
            .expect("the accepted promotion starts its storage transition");
        transition.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            while app.in_transition(&record.id) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        app.close_store().await.unwrap();

        let (store, contents) = Store::open(directory.path()).unwrap();
        let restored = App::new(Arc::new(FakeEngine::with_catalog()), store);
        restored.restore(contents.torrents).await.unwrap();
        let torrent = restored.registry().unwrap().get(id).unwrap();
        let poster = restored.store().poster(&torrent.id).await.unwrap().unwrap();
        restored.close_store().await.unwrap();
        assert_eq!(poster.1, jpeg, "the poster replacement survives restart");
        assert_eq!(torrent.configuration.retention(), Retention::Persisted);
        assert_eq!(torrent.storage_mode, StorageMode::Disk);
    }

    #[test]
    fn creation_bodies_name_each_invalid_member() {
        let problem = creation_from_json(&bytes(json!({
            "id": "trr_x",
            "desired_state": "stopped",
            "storage_mode": "tape",
            "a/b": 1,
        })))
        .unwrap_err();
        assert_eq!(
            pointers(problem),
            [
                "/a~1b",
                "/desired_state",
                "/id",
                "/storage_mode",
                "/magnet_uri"
            ]
        );
        let creation = creation_from_json(&bytes(json!({
            "magnet_uri": "magnet:?xt=urn:btih:00",
            "desired_state": "paused",
            "storage_mode": "disk",
        })))
        .unwrap();
        assert_eq!(
            creation.source,
            Source::MagnetUri("magnet:?xt=urn:btih:00".into())
        );
        assert_eq!(creation.desired_state, DesiredState::Paused);
        assert_eq!(creation.storage_mode, StorageMode::Disk);
        let defaults = creation_from_json(&bytes(json!({
            "magnet_uri": "magnet:?xt=urn:btih:00",
        })))
        .unwrap();
        assert_eq!(defaults.storage_mode, StorageMode::Memory);
    }

    #[test]
    fn long_magnet_uris_are_invalid() {
        let uri = format!("magnet:?{}", "a".repeat(MAGNET_URI_MAX_CHARS));
        let problem = creation_from_json(&bytes(json!({ "magnet_uri": uri }))).unwrap_err();
        assert_eq!(pointers(problem), ["/magnet_uri"]);
    }

    #[test]
    fn patches_must_set_a_writable_member() {
        let cases = [
            (json!(null), vec![""]),
            (json!([]), vec![""]),
            (json!({}), vec![""]),
            (json!({ "desired_state": null }), vec!["/desired_state"]),
            (
                json!({ "desired_state": "stopped" }),
                vec!["/desired_state"],
            ),
            (
                json!({ "desired_state": "paused", "observed_state": "paused" }),
                vec!["/observed_state"],
            ),
        ];
        for (patch, expected) in cases {
            let problem = configuration_patch(patch.clone()).unwrap_err();
            assert_eq!(pointers(problem), expected, "{patch}");
        }
        assert_eq!(
            configuration_patch(json!({ "desired_state": "paused" })).unwrap(),
            ConfigurationPatch {
                desired_state: Some(DesiredState::Paused),
                storage_mode: None,
                retention: None,
                library: LibraryPatch::default(),
            }
        );
        assert_eq!(
            configuration_patch(json!({ "storage_mode": "disk" })).unwrap(),
            ConfigurationPatch {
                desired_state: None,
                storage_mode: Some(StorageMode::Disk),
                retention: None,
                library: LibraryPatch::default(),
            }
        );
        assert_eq!(
            pointers(configuration_patch(json!({ "storage_mode": null })).unwrap_err()),
            ["/storage_mode"]
        );
        assert_eq!(
            configuration_patch(json!({ "retention": "persisted" }))
                .unwrap()
                .retention,
            Some(Retention::Persisted)
        );
        for invalid in [
            json!({ "retention": null }),
            json!({ "retention": "forever" }),
        ] {
            assert_eq!(
                pointers(configuration_patch(invalid.clone()).unwrap_err()),
                ["/retention"],
                "{invalid}"
            );
        }
    }

    #[test]
    fn forms_require_one_metainfo_part() {
        let form = |text: &'static str| Bytes::from_static(text.as_bytes());
        let problem = creation_from_form(
            &form("--b\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\n1\r\n--b--"),
            "b",
        )
        .unwrap_err();
        assert_eq!(pointers(problem), ["/x", "/metainfo"]);
        let problem = creation_from_form(
            &form(
                "--b\r\nContent-Disposition: form-data; name=\"metainfo\"\r\n\r\n1\r\n\
--b\r\nContent-Disposition: form-data; name=\"metainfo\"\r\n\r\n2\r\n--b--",
            ),
            "b",
        )
        .unwrap_err();
        assert_eq!(pointers(problem), ["/metainfo"]);
    }
}
