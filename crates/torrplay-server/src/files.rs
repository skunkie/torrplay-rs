// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A torrent's files and their content.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::TryStreamExt;
use tokio_util::io::ReaderStream;
use torrplay_api as api;
use torrplay_core::engine::{ByteRange, Engine};
use torrplay_core::id::TorrentId;
use torrplay_core::lifecycle::{EntityTag, ObservedState};
use torrplay_core::metadata::Metadata;
use torrplay_core::pagination::{
    CURSOR_PARAMETER, FileSortKey, FilterFingerprint, PAGE_SIZE_PARAMETER, PageRequest,
};

use crate::app::{App, TorrentView};
use crate::content::{RangeRequest, disposition, media_type, range_request};
use crate::headers::{EntityTags, negotiate};
use crate::inference::{Owner, WatchedBody};
use crate::problem::{Problem, ProblemType};
use crate::query::{Paging, Query, page_error, reject};
use crate::representation::{self, JSON, NO_CACHE, cached, torrent_path};
use crate::retention::ActiveBody;
use crate::torrents::{self, not_modified};

/// The chunk size of content streams.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

fn metadata_unavailable() -> Problem {
    Problem::new(
        ProblemType::LifecycleConflict,
        "The torrent's metadata is still being retrieved.",
    )
}

fn unknown_file() -> Problem {
    Problem::not_found("The torrent has no file with this ID.")
}

pub(crate) fn unknown_viewing() -> Problem {
    Problem::not_found("The file has no viewing with this ID.")
}

/// Whose viewing a stream of a file's content feeds.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Watcher<'a> {
    /// No viewing's.
    Nobody,
    /// The device profile's, as for DLNA media renderers, which report no
    /// progress.
    Device,
    /// The application viewing with this ID, which must be one of the file.
    App(&'a str),
}

/// Returns the torrent `id` and its metadata, which must be available.
pub(crate) async fn with_metadata<E: Engine>(
    app: &App<E>,
    id: &str,
) -> Result<(TorrentView, Arc<Metadata>), Problem> {
    let record = app.registry()?.get(id).ok_or_else(torrents::not_found)?;
    let view = app.observe(record).await?;
    let metadata = view
        .record
        .metadata
        .clone()
        .ok_or_else(metadata_unavailable)?;
    Ok((view, metadata))
}

pub(crate) async fn list<E: Engine>(
    State(app): State<Arc<App<E>>>,
    mobile: Option<axum::Extension<crate::MobileFileLists>>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let query = Query::parse(uri.query());
    let mut errors = query.unexpected(
        &[PAGE_SIZE_PARAMETER, CURSOR_PARAMETER],
        &[PAGE_SIZE_PARAMETER, CURSOR_PARAMETER],
    );
    let paging = Paging::parse(&query, &mut errors);
    reject(errors)?;
    let request =
        PageRequest::<FileSortKey>::new(paging.page_size, paging.cursor, FilterFingerprint::none())
            .map_err(|error| Problem::malformed(vec![page_error(error)]))?;
    let (view, metadata) = with_metadata(&app, &id).await?;
    let (items, next_cursor) = file_page(&view.record.id, &metadata, &request, mobile.is_some());
    let path = format!("{}/files", torrent_path(&view.record.id));
    let body = api::TorrentFilePage {
        items,
        links: api::TorrentFilePageLinks {
            next: next_cursor
                .as_deref()
                .map(|cursor| paging.link(&path, &[], Some(cursor))),
            self_field: paging.link(&path, &[], paging.cursor),
        },
    };
    Ok(cached(
        representation::json(StatusCode::OK, &body)?,
        NO_CACHE,
    ))
}

// Metadata is already in cursor order. Build only the requested slice,
// and resume after the last returned file even on a byte-limited page.
fn file_page(
    id: &TorrentId,
    metadata: &Metadata,
    request: &PageRequest<FileSortKey>,
    mobile: bool,
) -> (Vec<api::TorrentFile>, Option<String>) {
    let start = request.after().map_or(0, |key| {
        usize::try_from(key.0)
            .unwrap_or(usize::MAX)
            .saturating_add(1)
    });
    let mut items = Vec::new();
    let mut budget = representation::JsonBudget::new(2 * 1024 * 1024);
    for (index, file) in metadata.files().iter().enumerate().skip(start) {
        if items.len() < request.page_size().get() {
            let item = representation::file(id, file);
            // One admitted file always fits the bridge, even if larger
            // than the target for a batch. Never return an empty next page.
            if !mobile || budget.item(&item, items.is_empty()) || items.is_empty() {
                items.push(item);
                continue;
            }
        }
        return (
            items,
            Some(request.cursor_after(&FileSortKey((index - 1) as u64))),
        );
    }
    (items, None)
}

pub(crate) async fn get<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((id, file_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let (view, metadata) = with_metadata(&app, &id).await?;
    let (_, file) = metadata.file(&file_id).ok_or_else(unknown_file)?;
    Ok(cached(
        representation::json(StatusCode::OK, &representation::file(&view.record.id, file))?,
        NO_CACHE,
    ))
}

pub(crate) async fn get_content<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((id, file_id)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    // Other parameters, such as a playback token, are not the operation's
    // to judge.
    let query = Query::parse(uri.query());
    let watcher = query
        .first("viewing_id")
        .map_or(Watcher::Nobody, Watcher::App);
    content(&app, &id, &file_id, &headers, true, watcher).await
}

/// HEAD answers as GET would, from the application's records, without
/// opening a reader.
pub(crate) async fn head_content<E: Engine>(
    State(app): State<Arc<App<E>>>,
    Path((id, file_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    content(&app, &id, &file_id, &headers, false, Watcher::Nobody).await
}

/// A file's content, streamed when `stream`, feeding `watcher`'s viewing.
/// HEAD feeds none.
pub(crate) async fn content<E: Engine>(
    app: &Arc<App<E>>,
    id: &str,
    file_id: &str,
    headers: &HeaderMap,
    stream: bool,
    watcher: Watcher<'_>,
) -> Result<Response, Problem> {
    let gate = stream.then(|| app.lifecycle()).transpose()?;
    let (view, metadata) = with_metadata(app, id).await?;
    let (position, file) = metadata.file(file_id).ok_or_else(unknown_file)?;
    let key = (view.record.id.clone(), file.id().clone());
    let watcher = if stream { watcher } else { Watcher::Nobody };
    let owner = match watcher {
        Watcher::Nobody => None,
        // Temporary torrents take no device progress.
        Watcher::Device => (!app.temporaries().contains(&view.record.id)).then_some(Owner::Device),
        Watcher::App(viewing) => Some(Owner::App(
            app.inference()
                .app_viewing(viewing, &key, app.now())
                .ok_or_else(unknown_viewing)?,
        )),
    };
    if view.observed_state() == ObservedState::Failed
        || (view.record.configuration.desired_state()
            == torrplay_core::lifecycle::DesiredState::Paused
            && (stream || !view.in_grace))
    {
        return Err(Problem::new(
            ProblemType::LifecycleConflict,
            "The torrent is not started; start it to stream its files.",
        ));
    }
    let name = representation::file_name(file);
    let (media_type, inline) = media_type(&name);
    negotiate(headers, media_type)?;
    let length = file.size_bytes();
    if stream && length > 0 {
        app.require_engine()?;
    }
    // Info hash and position identify the file's bytes, which never change.
    let etag = EntityTag::new(format!("sha1-{}-{position}", view.record.info_hash));
    if let Some(response) = not_modified(headers, &etag) {
        return Ok(response);
    }
    let mut request = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map_or(RangeRequest::Full, |value| range_request(value, length));
    if request != RangeRequest::Full
        && let Some(if_range) = EntityTags::parse(headers, &header::IF_RANGE)
    {
        // A date, `*`, or another tag does not identify these bytes, so the
        // whole file is sent instead.
        let current = matches!(&if_range, Ok(EntityTags::List(_)))
            && if_range.is_ok_and(|tags| tags.matches_strongly(etag.opaque()));
        if !current {
            request = RangeRequest::Full;
        }
    }
    let (status, range) = match request {
        RangeRequest::Full => (StatusCode::OK, ByteRange::new(0, length)),
        RangeRequest::Partial(range) => (StatusCode::PARTIAL_CONTENT, Some(range)),
        RangeRequest::Unsatisfiable => {
            let content_range = HeaderValue::try_from(format!("bytes */{length}"))
                .map_err(|_| Problem::internal())?;
            return Err(Problem::new(
                ProblemType::RangeNotSatisfiable,
                "The range starts after the end of the file.",
            )
            .with_header(header::CONTENT_RANGE, content_range));
        }
    };
    let range = range.ok_or_else(Problem::internal)?;

    let mut activity = None;
    let mut viewing_admission = None;
    // An empty file needs neither a live registration nor a viewing.
    let body = if let Some(gate) = gate.filter(|_| !range.is_empty()) {
        let playback = app
            .begin_playback(&view.record.id, gate, || {
                if let Some(Owner::App(id)) = &owner {
                    viewing_admission = Some(
                        app.inference()
                            .claim_app(id, &key, app.now())
                            .ok_or_else(unknown_viewing)?,
                    );
                }
                Ok(())
            })
            .await?;
        let reader = app
            .engine()
            .open_reader(&view.record.id, file.index(), range)
            .await?;
        activity = Some(playback);
        // A read failure after the headers ends the stream; it never
        // becomes a second response.
        let streamed = app.telemetry().streamed();
        Body::from_stream(
            ReaderStream::with_capacity(reader, STREAM_CHUNK_BYTES)
                .inspect_ok(move |chunk| {
                    streamed.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                })
                .map_err(StreamEnded::from),
        )
    } else {
        Body::empty()
    };
    // Only media plays.
    let played =
        !range.is_empty() && (media_type.starts_with("video/") || media_type.starts_with("audio/"));
    let watched = owner.filter(|_| played).and_then(|owner| {
        app.inference().begin(
            owner,
            key,
            file.index(),
            name.clone(),
            length,
            range.start(),
            app.clock(),
        )
    });
    drop(viewing_admission);
    let body = match watched {
        Some(watched) => Body::new(WatchedBody::new(body, watched)),
        None if played && matches!(watcher, Watcher::App(_)) => return Err(unknown_viewing()),
        None => body,
    };
    let body = match activity.and_then(crate::app::Playback::admit_stream) {
        Some(activity) => Body::new(ActiveBody::new(body, activity)),
        None => body,
    };
    let mut response = (status, body).into_response();
    let values = response.headers_mut();
    let header_value = |text: String| HeaderValue::try_from(text).map_err(|_| Problem::internal());
    values.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    values.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    values.insert(header::CONTENT_LENGTH, HeaderValue::from(range.len_bytes()));
    if status == StatusCode::PARTIAL_CONTENT {
        values.insert(
            header::CONTENT_RANGE,
            header_value(format!(
                "bytes {}-{}/{length}",
                range.start(),
                range.end() - 1
            ))?,
        );
    }
    values.insert(
        header::CONTENT_DISPOSITION,
        header_value(disposition(&name, inline))?,
    );
    values.insert(header::ETAG, header_value(etag.to_string())?);
    values.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    values.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    Ok(response)
}

/// Why a content stream ended early. Over HTTP/2, hyper resets the stream
/// with the `h2` reason it finds among an error's sources, so a stream the
/// engine canceled or whose piece did not arrive is reset with `CANCEL`;
/// other failures keep hyper's `INTERNAL_ERROR`. Over HTTP/1.1 the
/// connection closes either way.
#[derive(Debug)]
struct StreamEnded {
    error: std::io::Error,
    reason: Option<h2::Error>,
}

impl From<std::io::Error> for StreamEnded {
    fn from(error: std::io::Error) -> Self {
        let canceled = matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::TimedOut
        );
        Self {
            reason: canceled.then(|| h2::Reason::CANCEL.into()),
            error,
        }
    }
}

impl std::fmt::Display for StreamEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the content stream ended early: {}", self.error)
    }
}

impl std::error::Error for StreamEnded {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.reason {
            Some(reason) => Some(reason),
            None => Some(&self.error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torrplay_core::metadata::{ReportedFile, ReportedMetadata};
    use torrplay_core::pagination::PageSize;

    #[test]
    fn mobile_pages_resume_after_the_last_encoded_path() {
        let name = vec![b'"'; 48 * 1024];
        let metadata = Metadata::identify(&ReportedMetadata {
            files: (0..200)
                .map(|index| ReportedFile {
                    path: vec![name.clone(), format!("{index}.mkv").into_bytes()],
                    size_bytes: 1,
                    padding: false,
                })
                .collect(),
            name,
        })
        .unwrap();
        let id = TorrentId::from_random_bytes([0; 16]);
        let mut cursor: Option<String> = None;
        let mut seen = 0;
        loop {
            let request = PageRequest::new(
                PageSize::new(200).unwrap(),
                cursor.as_deref(),
                FilterFingerprint::none(),
            )
            .unwrap();
            let (items, next) = file_page(&id, &metadata, &request, true);
            assert!(!items.is_empty());
            assert!(serde_json::to_vec(&items).unwrap().len() < 8 * 1024 * 1024);
            for item in items {
                assert_eq!(item.id, metadata.files()[seen].id().to_string());
                seen += 1;
            }
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, 200);
    }
}
