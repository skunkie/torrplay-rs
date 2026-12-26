// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Torrent previews: what adding an uploaded torrent file would create,
//! computed without adding it. Nothing is stored and no peer is contacted;
//! the engine only parses the file.

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use torrplay_api::types as api;
use torrplay_core::engine::{Engine, Source};
use url::Url;

use crate::app::App;
use crate::body::parse_form;
use crate::headers::{MediaType, negotiate};
use crate::problem::{InvalidValue, Problem, ProblemType};
use crate::representation::{self, JSON, NO_STORE, count, info_hashes, preview_file, torrent_path};
use crate::torrents::{
    form_boundary, identify, metainfo_part, pointer, read_form, source_problem, unknown_member,
};

const FORM_DATA: &str = "multipart/form-data";

/// How many files a preview lists.
const FILE_LIMIT: usize = 1000;

pub(crate) async fn create<E: Engine>(
    State(app): State<Arc<App<E>>>,
    mobile: Option<axum::Extension<crate::MobileFileLists>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let media_type = MediaType::of_request(&headers);
    if media_type.as_ref().map(|media| media.essence.as_str()) != Some(FORM_DATA) {
        return Err(Problem::new(
            ProblemType::UnsupportedMediaType,
            "The operation accepts multipart/form-data.",
        )
        .with_header(header::ACCEPT, HeaderValue::from_static(FORM_DATA)));
    }
    let boundary = form_boundary(media_type.as_ref())?;
    let (bytes, _upload) = read_form(&app, &headers, body).await?;
    let source = Source::Metainfo(form_metainfo(&bytes, &boundary)?.to_vec());
    drop(bytes);

    app.require_engine()?;
    let inspection = app
        .engine()
        .inspect(&source)
        .await
        .map_err(|error| source_problem(error, &source))?;
    // A torrent file always carries its metadata.
    let reported = inspection.metadata.ok_or_else(Problem::internal)?;
    let metadata = identify(&reported, &source)?;
    let existing = app
        .registry()?
        .list()
        .into_iter()
        .find(|record| record.info_hash == inspection.info_hash)
        .map(|record| torrent_path(&record.id));
    let files = metadata.files();
    let mut preview = api::TorrentPreview {
        info_hashes: info_hashes(&inspection.info_hash),
        name: metadata.display_name(),
        size_bytes: count(metadata.size_bytes()),
        file_count: count(files.len() as u64),
        files: Vec::new(),
        files_truncated: false,
        trackers: tracker_origins(&inspection.trackers),
        links: api::TorrentPreviewLinks { torrent: existing },
    };
    let listed = files.iter().take(FILE_LIMIT).map(preview_file);
    if mobile.is_some() {
        mobile_files(&mut preview, listed)?;
    } else {
        preview.files.extend(listed);
        preview.files_truncated = files.len() > preview.files.len();
    }
    let mut response = representation::json(StatusCode::OK, &preview)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_STORE);
    Ok(response)
}

// Repeated root names can exceed the WebView response limit even for a
// tiny upload. Count escaped JSON bytes before retaining each display path.
// Leave room for the bridge's Base64 and string copies.
const MOBILE_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

fn mobile_files(
    preview: &mut api::TorrentPreview,
    files: impl Iterator<Item = api::PreviewFile>,
) -> Result<(), Problem> {
    let mut remaining = representation::JsonBudget::new(MOBILE_PREVIEW_BYTES);
    // A nonfinal prefix uses "true". Only the complete list needs the
    // extra byte for "false". The empty array already includes the brackets.
    preview.files_truncated = preview.file_count > 0;
    serde_json::to_writer(&mut remaining, &*preview).map_err(|_| {
        Problem::new(
            ProblemType::UnsupportedTorrent,
            "The torrent preview exceeds this device's capacity.",
        )
    })?;
    for file in files {
        if !remaining.item(&file, preview.files.is_empty()) {
            break;
        }
        let last = preview.file_count == count(preview.files.len() as u64 + 1);
        if last && remaining.remaining() == 0 {
            break;
        }
        preview.files.push(file);
        preview.files_truncated = !last;
    }
    Ok(())
}

/// The form's one part, `metainfo`.
fn form_metainfo(bytes: &Bytes, boundary: &str) -> Result<Bytes, Problem> {
    let parts = parse_form(bytes, boundary).map_err(|_| {
        Problem::new(
            ProblemType::MalformedRequest,
            "The body is not a valid multipart form.",
        )
    })?;
    let mut errors = Vec::new();
    let mut metainfo = None;
    for part in parts {
        match part.name.as_str() {
            "metainfo" if metainfo.is_some() => {
                errors.push(InvalidValue::pointer(
                    pointer(&part.name),
                    "Must appear once.",
                ));
            }
            "metainfo" => metainfo = Some(metainfo_part(part.data)?),
            other => errors.push(unknown_member(other)),
        }
    }
    if metainfo.is_none() {
        errors.push(InvalidValue::pointer("/metainfo", "Is required."));
    }
    match metainfo {
        Some(file) if errors.is_empty() => Ok(file),
        _ => Err(Problem::invalid_body(errors)),
    }
}

/// Each tracker URL reduced to its scheme, host, and port, in order and
/// each once. The path, query, and credentials may carry a passkey.
fn tracker_origins(trackers: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut origins = Vec::new();
    for tracker in trackers {
        let Ok(url) = Url::parse(tracker) else {
            continue;
        };
        let Some(host) = url.host_str() else {
            continue;
        };
        let origin = match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        };
        if seen.insert(origin.clone()) {
            origins.push(origin);
        }
    }
    origins
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_preview_reserves_the_extra_byte_only_for_the_complete_list() {
        for (file_count, spare, expected) in [(2, 0, 1), (1, 0, 0), (1, 1, 1)] {
            let mut preview = api::TorrentPreview {
                file_count,
                files: vec![api::PreviewFile {
                    id: "0".into(),
                    path: vec![String::new()],
                    media_type: "video/mp4".into(),
                    size_bytes: 1,
                    episode: None,
                }],
                files_truncated: true,
                name: "sample".into(),
                size_bytes: file_count,
                trackers: vec![],
                links: api::TorrentPreviewLinks::default(),
                info_hashes: info_hashes(&torrplay_core::id::InfoHashV1::from_bytes([1; 20])),
            };
            let padding =
                MOBILE_PREVIEW_BYTES - serde_json::to_vec(&preview).unwrap().len() - spare;
            let mut file = preview.files.pop().unwrap();
            file.path[0] = "x".repeat(padding);
            preview.files_truncated = false;
            mobile_files(&mut preview, std::iter::repeat_n(file, file_count as usize)).unwrap();
            assert_eq!(preview.files.len(), expected);
            assert_eq!(preview.files_truncated, file_count != expected as i64);
            if expected == 1 {
                assert_eq!(
                    serde_json::to_vec(&preview).unwrap().len(),
                    MOBILE_PREVIEW_BYTES
                );
            }
        }
    }

    #[test]
    fn mobile_preview_bounds_repeated_paths_after_json_escaping() {
        let mut preview = api::TorrentPreview {
            file_count: 1000,
            files: vec![],
            files_truncated: false,
            name: "n".repeat(9216),
            size_bytes: 1000,
            trackers: vec![],
            links: api::TorrentPreviewLinks::default(),
            info_hashes: info_hashes(&torrplay_core::id::InfoHashV1::from_bytes([1; 20])),
        };
        let root = preview.name.clone();
        let files = (0..1000).map(|i| api::PreviewFile {
            id: i.to_string(),
            path: vec![root.clone(), format!("{i}\".mkv")],
            media_type: "video/x-matroska".into(),
            size_bytes: 1,
            episode: None,
        });
        mobile_files(&mut preview, files).unwrap();
        assert!(preview.files_truncated);
        assert_eq!(preview.file_count, 1000);
        assert_eq!(preview.files[0].id, "0");
        assert!(serde_json::to_vec(&preview).unwrap().len() <= MOBILE_PREVIEW_BYTES);
        preview.files.clear();
        preview.name = "x".repeat(MOBILE_PREVIEW_BYTES);
        assert!(mobile_files(&mut preview, std::iter::empty()).is_err());
    }

    #[test]
    fn wide_preview_keeps_the_first_origin_across_distinct_tracker_paths() {
        let origins: Vec<_> = (0..20_000)
            .rev()
            .map(|id| format!("https://t{id}.test"))
            .collect();
        let urls: Vec<_> = origins
            .iter()
            .flat_map(|origin| [format!("{origin}/a"), format!("{origin}/b")])
            .collect();
        assert_eq!(tracker_origins(&urls), origins);
    }

    #[test]
    fn trackers_lose_their_paths_queries_and_credentials() {
        let trackers = [
            "http://user:secret@tracker.test/announce?passkey=abc",
            "http://tracker.test/other",
            "udp://tracker.test:6969/announce",
            "https://[2001:db8::1]:8443/a/b/c/passkey/announce",
            "not a url",
            "magnet:?xt=urn:btih:x",
        ]
        .map(String::from);
        assert_eq!(
            tracker_origins(&trackers),
            [
                "http://tracker.test",
                "udp://tracker.test:6969",
                "https://[2001:db8::1]:8443",
            ]
        );
    }
}
