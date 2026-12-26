// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The API's behavior over the fake engine, with every exchange checked
//! against the contract. Each scenario starts its own server; the coverage
//! test runs them all in one process and requires every documented
//! response to have been produced.

// Scenarios and their helpers assert as tests do; clippy's test exemption
// covers only test functions.
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "api/backup.rs"]
mod backup;
// Each test binary uses only part of the shared harness.
#[allow(dead_code)]
mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::{
    BOUNDARY, Exchange, LogCapture, TestServer, film, film_indexes, form, form_request,
    json_request, request,
};
use http::{Method, StatusCode, header};
use serde_json::{Value, json};
use torrplay_core::engine::{
    CacheStatistics, ConnectionOutcomes, EngineStatistics, HashChecks, PeerConnections, PieceMap,
    Ratio, ReaderState, TorrentReader, TorrentStatistics,
};
use torrplay_core::id::FileId;
use torrplay_core::lifecycle::{Readiness, StorageMode};
use torrplay_core::metadata::FileIndex;
use torrplay_core::preload::PreloadState;
use torrplay_core::settings::{Explicit, LogLevel, LogOverride, Overrides, Settings};
use torrplay_fixtures::{FixtureSpec, catalog, generator, hex};
use torrplay_store::StoredSettings;

fn magnet(spec: &FixtureSpec) -> String {
    spec.magnet_uri(&spec.metainfo().info_hash)
}

/// A magnet URI with an info hash no fixture has.
fn unknown_magnet(n: u8) -> String {
    format!("magnet:?xt=urn:btih:{}", hex(&[n; 20]))
}

fn empty(method: Method, path: &str) -> http::Request<Vec<u8>> {
    request(method, path).body(Vec::new()).unwrap()
}

fn with_header(
    method: Method,
    path: &str,
    name: header::HeaderName,
    value: &str,
) -> http::Request<Vec<u8>> {
    request(method, path)
        .header(name, value)
        .body(Vec::new())
        .unwrap()
}

fn patch(
    path: &str,
    if_match: Option<&str>,
    body: &[u8],
    media_type: &str,
) -> http::Request<Vec<u8>> {
    let mut builder = request(Method::PATCH, path).header(header::CONTENT_TYPE, media_type);
    if let Some(tag) = if_match {
        builder = builder.header(header::IF_MATCH, tag);
    }
    builder.body(body.to_vec()).unwrap()
}

fn merge_patch(path: &str, if_match: &str, body: &Value) -> http::Request<Vec<u8>> {
    patch(
        path,
        Some(if_match),
        &serde_json::to_vec(body).unwrap(),
        "application/merge-patch+json",
    )
}

/// Polls torrent `path` until `done` holds for its representation.
async fn torrent_until(
    server: &TestServer,
    path: &str,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..500 {
        let torrent = server.get(path).await.json();
        if done(&torrent) {
            return torrent;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the torrent never showed {what}");
}

fn expected_bytes(spec: &FixtureSpec, index: usize, start: u64, end: u64) -> Vec<u8> {
    let mut bytes = vec![0; usize::try_from(end - start).unwrap()];
    generator::fill(spec.file_seed(index), start, &mut bytes);
    bytes
}

fn assert_problem(exchange: &Exchange, status: StatusCode, problem: &str) {
    assert_eq!(
        exchange.status,
        status,
        "{}",
        String::from_utf8_lossy(&exchange.body)
    );
    assert_eq!(exchange.problem(), problem);
}

fn errors(exchange: &Exchange, key: &str) -> Vec<String> {
    exchange.json()["errors"]
        .as_array()
        .map(|errors| {
            errors
                .iter()
                .map(|error| error[key].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// The torrent at `path` and its files, with metadata available.
async fn files_of(server: &TestServer, path: &str) -> Vec<Value> {
    let page = server.get(&format!("{path}/files?page_size=200")).await;
    assert_eq!(page.status, StatusCode::OK);
    page.json()["items"].as_array().unwrap().clone()
}

/// A poster upload of `bytes` as `media_type`.
fn put_poster(path: &str, media_type: &str, bytes: &[u8]) -> http::Request<Vec<u8>> {
    request(Method::PUT, path)
        .header(header::CONTENT_TYPE, media_type)
        .body(bytes.to_vec())
        .unwrap()
}

/// The start of a PNG image, which is all the server checks.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01";

/// The start of a JPEG image.
const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0];

/// The IDs of the torrents a listing at `path` returns, all pages followed.
async fn listed_ids(server: &TestServer, path: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut next = Some(path.to_owned());
    while let Some(path) = next {
        let page = server.get(&path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        let page = page.json();
        ids.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|torrent| torrent["id"].as_str().unwrap().to_owned()),
        );
        next = page["links"]["next"].as_str().map(str::to_owned);
    }
    ids
}

/// The IDs of every item a collection at `path` lists, all pages followed.
async fn listed_ids_of(server: &TestServer, path: &str) -> Vec<String> {
    listed_ids(server, path).await
}

/// A fixture whose video files name episodes, for an inferred series.
fn episodes() -> FixtureSpec {
    FixtureSpec {
        id: "episodes".into(),
        torrent_name: "Show".into(),
        seed: 40,
        piece_length: 16 * 1024,
        layout: torrplay_fixtures::Layout::MultiFile {
            files: ["Show.S01E01.mkv", "Show.S01E02.mkv", "notes.txt"]
                .into_iter()
                .map(|name| torrplay_fixtures::FileSpec {
                    path: vec![name.into()],
                    size_bytes: 20_000,
                })
                .collect(),
        },
    }
}

/// A fixture of a disc's `files`, all in `directory`.
fn disc(id: &str, seed: u64, directory: &str, files: &[&str]) -> FixtureSpec {
    FixtureSpec {
        id: id.into(),
        torrent_name: "Disc".into(),
        seed,
        piece_length: 16 * 1024,
        layout: torrplay_fixtures::Layout::MultiFile {
            files: files
                .iter()
                .map(|name| torrplay_fixtures::FileSpec {
                    path: vec![directory.into(), (*name).into()],
                    size_bytes: 20_000,
                })
                .collect(),
        },
    }
}

/// Creates a torrent from an unknown magnet URI with library `members`, and
/// returns its ID.
async fn create_with(server: &TestServer, n: u8, members: Value) -> String {
    let mut body = members;
    body["magnet_uri"] = json!(unknown_magnet(n));
    let created = server
        .send(json_request(Method::POST, "/api/v1/torrents", &body))
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    created.json()["id"].as_str().unwrap().to_owned()
}

/// The path of the first profile, the default one on a new data directory.
/// The path of the first listed profile of `kind`.
async fn profile_of_kind(server: &TestServer, kind: &str) -> String {
    let listed = server.get("/api/v1/profiles").await.json();
    listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == kind)
        .unwrap_or_else(|| panic!("a {kind} profile is listed"))["links"]["self"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn default_profile(server: &TestServer) -> String {
    profile_of_kind(server, "person").await
}

async fn device_profile(server: &TestServer) -> String {
    profile_of_kind(server, "device").await
}

/// A request to save progress at `path`.
fn put_progress(path: &str, position: f64, duration: f64, viewed: bool) -> http::Request<Vec<u8>> {
    json_request(
        Method::PUT,
        path,
        &json!({ "position_seconds": position, "duration_seconds": duration, "viewed": viewed }),
    )
}

/// A single file large enough that a stream of it outlasts the socket
/// buffers of a client that stops reading.
fn large(id: &str, seed: u64) -> FixtureSpec {
    FixtureSpec {
        id: id.into(),
        torrent_name: format!("{id}.mkv"),
        seed,
        piece_length: 1 << 20,
        layout: torrplay_fixtures::Layout::SingleFile {
            size_bytes: 48 << 20,
        },
    }
}

/// Creates a temporary torrent from `spec`'s magnet URI.
async fn create_temporary(server: &TestServer, spec: &FixtureSpec) -> Exchange {
    server
        .send(json_request(
            Method::POST,
            "/api/v1/torrents",
            &json!({ "magnet_uri": magnet(spec), "retention": "temporary" }),
        ))
        .await
}

/// A series whose episodes come out of order in its metadata.
fn series() -> FixtureSpec {
    FixtureSpec {
        id: "series".into(),
        torrent_name: "Series".into(),
        seed: 41,
        piece_length: 16 * 1024,
        layout: torrplay_fixtures::Layout::MultiFile {
            files: [
                "Series.S01E02.mkv",
                "Series.S01E01.mkv",
                "Series.S01E03.mkv",
                "notes.txt",
            ]
            .into_iter()
            .map(|name| torrplay_fixtures::FileSpec {
                path: vec![name.into()],
                size_bytes: 20_000,
            })
            .collect(),
        },
    }
}

/// A preview request with the given form parts.
fn preview(parts: &[(&str, Option<&str>, Vec<u8>)]) -> http::Request<Vec<u8>> {
    let mut request = form(parts);
    *request.uri_mut() = "/api/v1/torrent-previews".parse().unwrap();
    request
}

/// A preview request of `metainfo`.
fn preview_of(metainfo: &[u8]) -> http::Request<Vec<u8>> {
    preview(&[(
        "metainfo",
        Some("application/x-bittorrent"),
        metainfo.to_vec(),
    )])
}

/// The IDs of a torrent's files by name.
async fn file_ids(server: &TestServer, torrent: &str) -> std::collections::HashMap<String, String> {
    files_of(server, torrent)
        .await
        .iter()
        .map(|file| {
            (
                file["path"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
                file["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The password the authentication scenarios set.
const PASSWORD: &str = "correct horse battery staple";

/// A request builder that carries `secret` as a bearer token.
fn bearer(method: Method, path: &str, secret: &str) -> http::request::Builder {
    request(method, path).header(header::AUTHORIZATION, format!("Bearer {secret}"))
}

/// A request without a body that carries `secret` as a bearer token.
fn bearer_empty(method: Method, path: &str, secret: &str) -> http::Request<Vec<u8>> {
    bearer(method, path, secret).body(Vec::new()).unwrap()
}

/// A JSON request that carries `secret` as a bearer token.
fn bearer_json(method: Method, path: &str, secret: &str, body: &Value) -> http::Request<Vec<u8>> {
    bearer(method, path, secret)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(body).unwrap())
        .unwrap()
}

/// Sets the first password.
async fn set_first_password(server: &TestServer) {
    let set = server
        .send(json_request(
            Method::PUT,
            "/api/v1/password",
            &json!({ "password": PASSWORD }),
        ))
        .await;
    assert_eq!(set.status, StatusCode::CREATED, "{set:?}");
    assert_eq!(set.header(header::LOCATION), Some("/api/v1/password"));
}

/// Signs in with `scope`, returning the new token's ID and secret.
async fn sign_in(server: &TestServer, name: &str, scope: &str) -> (String, String) {
    let created = server
        .send(json_request(
            Method::POST,
            "/api/v1/access-tokens",
            &json!({ "password": PASSWORD, "name": name, "scope": scope }),
        ))
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    assert_eq!(created.header(header::CACHE_CONTROL), Some("no-store"));
    let body = created.json();
    (
        body["id"].as_str().unwrap().to_owned(),
        body["secret"].as_str().unwrap().to_owned(),
    )
}

/// Issues a playback token with `secret` for `torrent`, or for every
/// torrent.
async fn playback_token(server: &TestServer, secret: &str, torrent: Option<&str>) -> String {
    let issued = server
        .send(bearer_json(
            Method::POST,
            "/api/v1/playback-tokens",
            secret,
            &json!({ "torrent_id": torrent }),
        ))
        .await;
    assert_eq!(issued.status, StatusCode::OK, "{issued:?}");
    assert_eq!(issued.header(header::CACHE_CONTROL), Some("no-store"));
    assert_eq!(issued.json()["torrent_id"].as_str(), torrent);
    issued.json()["token"].as_str().unwrap().to_owned()
}

/// The content path of a torrent's first file, uploaded from `spec`.
async fn uploaded_content(server: &TestServer, spec: &FixtureSpec) -> (String, String) {
    let torrent = server.upload(&spec.metainfo().bytes, None).await.json();
    let path = torrent["links"]["self"].as_str().unwrap().to_owned();
    let file = files_of(server, &path).await[0]["links"]["self"]
        .as_str()
        .unwrap()
        .to_owned();
    (
        torrent["id"].as_str().unwrap().to_owned(),
        format!("{file}/content"),
    )
}

/// Asserts that `text` follows the Prometheus text exposition format: each
/// family's `HELP` and `TYPE` come once, before its samples, and each sample
/// is a name, optional labels, and a number.
fn assert_exposition(text: &str) {
    let mut typed = HashSet::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let (name, kind) = rest.split_once(' ').unwrap();
            assert!(["counter", "gauge", "histogram"].contains(&kind), "{line}");
            assert!(typed.insert(name.to_owned()), "{name} typed twice");
            continue;
        }
        if line.starts_with("# HELP ") {
            continue;
        }
        let (series, value) = line.rsplit_once(' ').unwrap();
        assert!(value.parse::<f64>().is_ok(), "{line}");
        let name = series.split('{').next().unwrap();
        assert!(
            name.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "{line}"
        );
        let family = ["_bucket", "_sum", "_count"]
            .iter()
            .find_map(|suffix| {
                name.strip_suffix(suffix)
                    .filter(|base| typed.contains(*base))
            })
            .unwrap_or(name);
        assert!(typed.contains(family), "{name} has no TYPE before it");
    }
}

/// Asserts a `401` whose challenge names `error`, if any.
fn assert_unauthenticated(exchange: &Exchange, error: Option<&str>) {
    assert_problem(
        exchange,
        StatusCode::UNAUTHORIZED,
        "authentication-required",
    );
    let challenge = exchange.header(header::WWW_AUTHENTICATE).unwrap();
    assert!(
        challenge.starts_with(r#"Bearer realm="TorrPlay""#),
        "{challenge}"
    );
    match error {
        Some(error) => assert!(
            challenge.ends_with(&format!(r#"error="{error}""#)),
            "{challenge}"
        ),
        None => assert!(!challenge.contains("error="), "{challenge}"),
    }
}

mod scenario {
    use super::*;

    pub use super::backup::{
        backups_hold_the_records, backups_restore_elsewhere, invalid_backups_change_nothing,
        mobile_archive_contention_and_discovery_conflict, restore_bounds,
        restore_preparation_gates_writes, restored_settings_apply_at_once,
        restores_keep_credentials_and_change_etags, restores_need_the_engine_and_a_write,
        restores_replace_what_the_backup_lacks,
    };

    /// API-01, API-02, API-19.
    pub async fn service_endpoints() {
        let server = TestServer::start().await;
        let entry = server.get("/api/v1").await;
        assert_eq!(entry.status, StatusCode::OK);
        assert_eq!(
            entry.json()["links"]["service-desc"],
            "/api/v1/openapi.yaml"
        );
        assert_eq!(entry.json()["links"]["service-doc"], "/api/v1/reference");
        let redirect = server.send_raw(empty(Method::GET, "/api/v1/")).await;
        assert_eq!(redirect.status, StatusCode::PERMANENT_REDIRECT);
        assert_eq!(redirect.header(header::LOCATION), Some("/api/v1"));
        let document = server.get("/api/v1/openapi.yaml").await;
        assert_eq!(
            document.header(header::CONTENT_TYPE),
            Some("application/yaml")
        );
        assert_eq!(document.body, torrplay_contract::DOCUMENT.as_bytes());
        for path in ["/livez", "/readyz"] {
            let health = server.get(path).await;
            assert_eq!(health.status, StatusCode::OK);
            assert_eq!(health.json(), json!({ "status": "ok" }));
        }
        let unknown = server.send_raw(empty(Method::GET, "/api/v2")).await;
        assert_eq!(unknown.status, StatusCode::NOT_FOUND);
        server.stop().await;
    }

    /// API-27: the API catalog (RFC 9727) links what the host serves, with
    /// the media types those resources are served as.
    pub async fn api_catalog() {
        let server = TestServer::start().await;
        let entry = server.get("/api/v1").await;
        assert_eq!(
            entry.json()["links"]["api-catalog"],
            "/.well-known/api-catalog"
        );
        let catalog = server.get("/.well-known/api-catalog").await;
        assert_eq!(catalog.status, StatusCode::OK);
        let media_type =
            r#"application/linkset+json; profile="https://www.rfc-editor.org/info/rfc9727""#;
        assert_eq!(catalog.header(header::CONTENT_TYPE), Some(media_type));
        assert_eq!(catalog.header(header::CACHE_CONTROL), Some("no-cache"));
        let body = catalog.json();
        let contexts = body["linkset"].as_array().unwrap();
        assert_eq!(contexts.len(), 1, "the host serves one API");
        assert_eq!(contexts[0]["anchor"], "/api/v1");
        for relation in ["service-desc", "service-doc", "status"] {
            for link in contexts[0][relation].as_array().unwrap() {
                let href = link["href"].as_str().unwrap();
                let target = server.get(href).await;
                assert_eq!(target.status, StatusCode::OK, "{relation} {href}");
                let served = target.header(header::CONTENT_TYPE).unwrap();
                assert_eq!(
                    served.split(';').next(),
                    link["type"].as_str(),
                    "{relation} {href} is served as its link says"
                );
            }
        }

        let head = server
            .send(empty(Method::HEAD, "/.well-known/api-catalog"))
            .await;
        assert_eq!(head.status, StatusCode::OK);
        assert_eq!(head.header(header::CONTENT_TYPE), Some(media_type));
        assert!(head.body.is_empty());
        let json_only = server
            .send(
                request(Method::GET, "/.well-known/api-catalog")
                    .header(header::ACCEPT, "application/json")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        assert_problem(&json_only, StatusCode::NOT_ACCEPTABLE, "not-acceptable");

        // Clients find the API before they have a credential.
        set_first_password(&server).await;
        assert_eq!(
            server.get("/.well-known/api-catalog").await.status,
            StatusCode::OK
        );
        server.stop().await;
    }

    /// API-22.
    pub async fn api_reference() {
        let server = TestServer::start().await;
        let page = server.get("/api/v1/reference").await;
        assert_eq!(page.status, StatusCode::OK);
        assert_eq!(
            page.header(header::CONTENT_TYPE),
            Some("text/html; charset=utf-8")
        );
        let policy = page.header(header::CONTENT_SECURITY_POLICY).unwrap();
        for directive in [
            "default-src 'none'",
            "script-src 'self'",
            "connect-src 'self'",
        ] {
            assert!(policy.contains(directive), "{directive}");
        }
        let html = String::from_utf8(page.body).unwrap();
        assert!(html.contains(r#"src="/api/v1/reference/scalar.js""#));

        let script = "/api/v1/reference/scalar.js";
        let compressed = server.get(script).await;
        assert_eq!(compressed.status, StatusCode::OK);
        assert_eq!(
            compressed.header(header::CONTENT_TYPE),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(compressed.header(header::CONTENT_ENCODING), Some("gzip"));
        assert_eq!(compressed.header(header::VARY), Some("Accept-Encoding"));
        let mut decompressed = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(compressed.body.as_slice()),
            &mut decompressed,
        )
        .expect("a gzip body");

        let identity = server
            .send(with_header(
                Method::GET,
                script,
                header::ACCEPT_ENCODING,
                "identity",
            ))
            .await;
        assert_eq!(identity.status, StatusCode::OK);
        assert_eq!(identity.header(header::CONTENT_ENCODING), None);
        assert_eq!(identity.body, decompressed, "one bundle in both codings");
        let gzip_tag = compressed.header(header::ETAG).unwrap();
        let identity_tag = identity.header(header::ETAG).unwrap();
        assert_ne!(gzip_tag, identity_tag, "codings have their own tags");

        let mut revalidation = with_header(Method::GET, script, header::IF_NONE_MATCH, gzip_tag);
        revalidation
            .headers_mut()
            .insert(header::ACCEPT_ENCODING, "gzip".parse().unwrap());
        let unchanged = server.send(revalidation).await;
        assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
        assert_eq!(unchanged.header(header::ETAG), Some(gzip_tag));
        assert!(unchanged.body.is_empty());
        let other_coding = server
            .send(with_header(
                Method::GET,
                script,
                header::IF_NONE_MATCH,
                identity_tag,
            ))
            .await;
        assert_eq!(
            other_coding.status,
            StatusCode::OK,
            "the identity tag does not match the gzip representation"
        );
        server.stop().await;
    }

    /// API-04, LIF-01: magnet torrents retrieve metadata in the background.
    pub async fn magnet_creation() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = server.create_magnet(&magnet(&spec)).await;
        let id = server.id_of(&created);
        let body = created.json();
        let path = body["links"]["self"].as_str().unwrap().to_owned();
        assert_eq!(created.header(header::LOCATION), Some(path.as_str()));
        assert_eq!(body["observed_state"], "retrieving_metadata");
        assert_eq!(body["name"], Value::Null);
        assert_eq!(
            body["info_hashes"][0]["value"],
            hex(&spec.metainfo().info_hash)
        );

        let files = server.get(&format!("{path}/files")).await;
        assert_problem(&files, StatusCode::CONFLICT, "lifecycle-conflict");
        let file = format!("{path}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_problem(
            &server.get(&file).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let content = format!("{file}/content");
        assert_problem(
            &server.get(&content).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let head = server.send(empty(Method::HEAD, &content)).await;
        assert_eq!(head.status, StatusCode::CONFLICT);
        assert!(head.body.is_empty());

        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
            true,
        );
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["observed_state"], "downloading");
        assert_eq!(torrent["name"], "single-small.bin");
        assert_eq!(torrent["file_count"], 1);
        assert_eq!(files_of(&server, &path).await.len(), 1);
        assert!(server.engine.desired_state(&id).is_some());
        server.stop().await;
    }

    /// API-04: uploaded metadata is used at once.
    pub async fn upload_creation() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = server.upload(&spec.metainfo().bytes, None).await;
        assert_eq!(created.status, StatusCode::CREATED);
        let body = created.json();
        assert_eq!(body["observed_state"], "downloading");
        assert_eq!(body["size_bytes"], 1_048_576);
        assert_eq!(
            created.header(header::LOCATION),
            body["links"]["self"].as_str()
        );
        let paused = server
            .upload(&catalog::multi_boundary().metainfo().bytes, Some("paused"))
            .await;
        assert_eq!(paused.json()["observed_state"], "paused");
        let magnet_paused = server
            .send(json_request(
                Method::POST,
                "/api/v1/torrents",
                &json!({ "magnet_uri": unknown_magnet(1), "desired_state": "paused" }),
            ))
            .await;
        assert_eq!(magnet_paused.json()["observed_state"], "paused");
        server.stop().await;
    }

    /// DSK-01 and DSK-05 at creation: a torrent created in disk storage
    /// reports it, in the torrent and its configuration, and keeps it across
    /// a restart; too little free space is `507`, and nothing is created.
    pub async fn disk_creation() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = server
            .send(form(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    spec.metainfo().bytes,
                ),
                ("storage_mode", None, b"disk".to_vec()),
            ]))
            .await;
        assert_eq!(created.status, StatusCode::CREATED);
        assert_eq!(created.json()["storage_mode"], "disk");
        assert_eq!(created.json()["storage_transition"], Value::Null);
        let id = server.id_of(&created);
        assert_eq!(server.engine.storage_mode(&id), Some(StorageMode::Disk));
        let path = created.json()["links"]["configuration"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(server.get(&path).await.json()["storage_mode"], "disk");

        let magnet = server
            .send(json_request(
                Method::POST,
                "/api/v1/torrents",
                &json!({ "magnet_uri": unknown_magnet(1), "storage_mode": "disk" }),
            ))
            .await;
        assert_eq!(magnet.json()["storage_mode"], "disk");
        let invalid = server
            .send_unchecked(json_request(
                Method::POST,
                "/api/v1/torrents",
                &json!({ "magnet_uri": unknown_magnet(2), "storage_mode": "tape" }),
            ))
            .await;
        assert_eq!(errors(&invalid, "pointer"), ["/storage_mode"]);

        server.engine.set_disk_free_bytes(1);
        let full = server
            .send(form(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    catalog::multi_boundary().metainfo().bytes,
                ),
                ("storage_mode", None, b"disk".to_vec()),
            ]))
            .await;
        assert_problem(
            &full,
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient-storage",
        );
        assert_eq!(listed_len(&server).await, 2, "nothing was created");

        let server = server.restart().await;
        assert_eq!(server.get(&path).await.json()["storage_mode"], "disk");
        assert_eq!(
            server.engine.storage_mode(&id),
            Some(StorageMode::Disk),
            "restored in disk storage"
        );
        server.stop().await;
    }

    /// DSK-02, DSK-03, and DSK-05 through the API: a change of storage mode
    /// is answered at once and completes in the background; one in
    /// progress shows in the torrent and refuses another; one that fails
    /// reverts the configuration with a new ETag and reports
    /// `storage_failure`; too little free space is `507`.
    pub async fn storage_transitions() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = server.upload(&spec.metainfo().bytes, None).await;
        let id = server.id_of(&created);
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let configuration = format!("{path}/configuration");
        let tag = |exchange: &Exchange| exchange.header(header::ETAG).unwrap().to_owned();
        let current = tag(&server.get(&configuration).await);

        let disk = server
            .send(merge_patch(
                &configuration,
                &current,
                &json!({ "storage_mode": "disk" }),
            ))
            .await;
        assert_eq!(disk.status, StatusCode::OK);
        assert_eq!(disk.json()["storage_mode"], "disk");
        let torrent = torrent_until(&server, &path, "disk storage", |torrent| {
            torrent["storage_mode"] == "disk"
        })
        .await;
        assert_eq!(torrent["storage_transition"], Value::Null);
        assert_eq!(server.engine.storage_mode(&id), Some(StorageMode::Disk));

        server.engine.fail_transitions(Some("The disk filled up."));
        let failing = server
            .send(merge_patch(
                &configuration,
                &tag(&disk),
                &json!({ "storage_mode": "memory" }),
            ))
            .await;
        assert_eq!(failing.json()["storage_mode"], "memory");
        let torrent = torrent_until(&server, &path, "a storage failure", |torrent| {
            !torrent["storage_failure"].is_null()
        })
        .await;
        assert_eq!(
            torrent["storage_failure"],
            json!({ "target_storage_mode": "memory", "detail": "The disk filled up." })
        );
        assert_eq!(torrent["storage_mode"], "disk");
        let reverted = server.get(&configuration).await;
        assert_eq!(
            reverted.json()["storage_mode"],
            "disk",
            "the configuration reverts"
        );
        assert_ne!(tag(&reverted), tag(&failing), "with a new ETag");
        server.engine.fail_transitions(None);

        let gate = server.engine.hold_transitions();
        let held = server
            .send(merge_patch(
                &configuration,
                &tag(&reverted),
                &json!({ "storage_mode": "memory" }),
            ))
            .await;
        assert_eq!(held.status, StatusCode::OK);
        let torrent = server.get(&path).await.json();
        assert_eq!(
            torrent["storage_transition"],
            json!({ "target_storage_mode": "memory" })
        );
        assert_eq!(
            torrent["storage_mode"], "disk",
            "the mode in effect until it completes"
        );
        assert_eq!(
            torrent["storage_failure"],
            Value::Null,
            "a new change clears the failure"
        );
        assert_problem(
            &server
                .send(merge_patch(
                    &configuration,
                    &tag(&held),
                    &json!({ "storage_mode": "disk" }),
                ))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        gate.notify_one();
        torrent_until(&server, &path, "memory storage", |torrent| {
            torrent["storage_mode"] == "memory" && torrent["storage_transition"].is_null()
        })
        .await;

        server.engine.set_disk_free_bytes(1);
        let full = server
            .send(merge_patch(
                &configuration,
                &tag(&held),
                &json!({ "storage_mode": "disk" }),
            ))
            .await;
        assert_problem(
            &full,
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient-storage",
        );
        assert_eq!(
            server.get(&configuration).await.json()["storage_mode"],
            "memory"
        );
        server.stop().await;
    }

    /// API-05, and a duplicate upload supplying metadata to a magnet
    /// torrent.
    pub async fn duplicates() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = server.create_magnet(&magnet(&spec)).await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let again = server.create_magnet(&magnet(&spec)).await;
        assert_problem(&again, StatusCode::CONFLICT, "duplicate-torrent");
        assert_eq!(again.json()["torrent"], path.as_str());
        let upload = server.upload(&spec.metainfo().bytes, None).await;
        assert_problem(&upload, StatusCode::CONFLICT, "duplicate-torrent");
        assert_eq!(upload.json()["torrent"], path.as_str());
        let torrent = server.get(&path).await.json();
        assert_eq!(
            torrent["name"], "single-small.bin",
            "the upload's metadata is used"
        );
        assert_eq!(torrent["observed_state"], "downloading");

        // A torrent created from an upload is a duplicate by either input,
        // and duplicates leave it unchanged.
        let other = catalog::multi_boundary();
        let uploaded = server.upload(&other.metainfo().bytes, Some("paused")).await;
        let uploaded_path = uploaded.json()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        for duplicate in [
            server.upload(&other.metainfo().bytes, None).await,
            server.create_magnet(&magnet(&other)).await,
        ] {
            assert_problem(&duplicate, StatusCode::CONFLICT, "duplicate-torrent");
            assert_eq!(duplicate.json()["torrent"], uploaded_path.as_str());
        }
        let unchanged = server.get(&uploaded_path).await.json();
        assert_eq!(unchanged["observed_state"], "paused");
        let listed = server.get("/api/v1/torrents").await.json();
        assert_eq!(listed["items"].as_array().unwrap().len(), 2);
        server.stop().await;
    }

    /// API-23: a torrent's torrent file, which re-creates it after deletion
    /// with the same info hash and file IDs.
    pub async fn metainfo() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let uploaded = server.upload(&spec.metainfo().bytes, None).await.json();
        let path = uploaded["links"]["self"].as_str().unwrap().to_owned();
        let metainfo = format!("{path}/metainfo");
        assert_eq!(uploaded["links"]["metainfo"], metainfo.as_str());

        let file = server.get(&metainfo).await;
        assert_eq!(file.status, StatusCode::OK);
        assert_eq!(file.body, spec.metainfo().bytes, "the upload's own bytes");
        assert_eq!(
            file.header(header::CONTENT_TYPE),
            Some("application/x-bittorrent")
        );
        assert_eq!(
            file.header(header::CONTENT_DISPOSITION),
            Some("attachment; filename=\"single-small.bin.torrent\"")
        );
        assert_eq!(file.header(header::CACHE_CONTROL), Some("no-store"));
        let tag = file.header(header::ETAG).unwrap().to_owned();
        assert!(tag.starts_with("\"mti-"), "{tag}");
        let unchanged = server
            .send(with_header(
                Method::GET,
                &metainfo,
                header::IF_NONE_MATCH,
                &tag,
            ))
            .await;
        assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
        assert!(unchanged.body.is_empty());
        let unchanged_head = server
            .send(with_header(
                Method::HEAD,
                &metainfo,
                header::IF_NONE_MATCH,
                &tag,
            ))
            .await;
        assert_eq!(unchanged_head.status, StatusCode::NOT_MODIFIED);
        let head = server.send(empty(Method::HEAD, &metainfo)).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header(header::CONTENT_LENGTH),
            Some(spec.metainfo().bytes.len().to_string().as_str())
        );

        // A magnet URI's torrent file exists once its metadata is retrieved.
        let other = catalog::multi_boundary();
        let created = server.create_magnet(&magnet(&other)).await.json();
        let other_path = created["links"]["self"].as_str().unwrap().to_owned();
        let other_metainfo = format!("{other_path}/metainfo");
        assert_problem(
            &server.get(&other_metainfo).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let head = server.send(empty(Method::HEAD, &other_metainfo)).await;
        assert_eq!(head.status, StatusCode::CONFLICT);
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(other.metainfo().info_hash),
            true,
        );
        assert_eq!(
            server.get(&other_path).await.json()["observed_state"],
            "downloading"
        );
        let built = server.get(&other_metainfo).await;
        assert_eq!(built.status, StatusCode::OK);

        // Deleted, the torrent comes back from its file, with its info hash
        // and file IDs and without retrieving metadata.
        let ids = file_ids(&server, &other_path).await;
        assert_eq!(
            server.send(empty(Method::DELETE, &other_path)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_problem(
            &server.get(&other_metainfo).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let head = server.send(empty(Method::HEAD, &other_metainfo)).await;
        assert_eq!(head.status, StatusCode::NOT_FOUND);
        let again = server.upload(&built.body, None).await;
        assert_eq!(again.status, StatusCode::CREATED);
        let again = again.json();
        assert_ne!(again["id"], created["id"], "a new torrent ID");
        assert_eq!(again["info_hashes"], created["info_hashes"]);
        assert_eq!(again["observed_state"], "downloading");
        let again_path = again["links"]["self"].as_str().unwrap();
        assert_eq!(file_ids(&server, again_path).await, ids);

        // A temporary torrent's file is kept in memory.
        let temporary = catalog::many_files();
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(temporary.metainfo().info_hash),
            true,
        );
        let temporary_path = create_temporary(&server, &temporary).await.json()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        server.get(&temporary_path).await;
        let kept = server.get(&format!("{temporary_path}/metainfo")).await;
        assert_eq!(kept.status, StatusCode::OK);
        assert_eq!(kept.body, temporary.metainfo().bytes);
        server.stop().await;
    }

    pub async fn concurrent_mobile_uploads_receive_a_retryable_response() {
        use tower::ServiceExt;
        let server = TestServer::start_mobile(Duration::from_secs(30)).await;
        let pending = axum::body::Body::from_stream(futures_util::stream::pending::<
            Result<bytes::Bytes, std::io::Error>,
        >());
        let request = http::Request::post("/api/v1/torrent-previews")
            .header("host", "localhost")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=test")
            .extension(axum::extract::ConnectInfo(
                "127.0.0.1:1234".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(pending)
            .unwrap();
        let mut held =
            Box::pin(torrplay_server::private_router(server.app.clone()).oneshot(request));
        assert!(futures_util::poll!(&mut held).is_pending());
        for path in ["/api/v1/torrent-previews", "/api/v1/torrents"] {
            let response = server.upload_before_reading(path, 8 * 1024 * 1024).await;
            assert_problem(
                &response,
                StatusCode::TOO_MANY_REQUESTS,
                "torrent-upload-busy",
            );
        }
        drop(held);
        server.stop().await;
    }

    /// API-24: a preview reports what adding a torrent file would create,
    /// and adds nothing.
    pub async fn torrent_previews() {
        let server = TestServer::start().await;
        let spec = catalog::multi_boundary();
        let previewed = server.send(preview_of(&spec.metainfo().bytes)).await;
        assert_eq!(previewed.status, StatusCode::OK);
        assert_eq!(previewed.header(header::CACHE_CONTROL), Some("no-store"));
        let body = previewed.json();
        assert_eq!(
            body["info_hashes"][0]["value"],
            hex(&spec.metainfo().info_hash)
        );
        assert_eq!(body["name"], "multi-boundary");
        assert_eq!(body["file_count"], 5);
        assert_eq!(body["files_truncated"], false);
        assert_eq!(body["trackers"], json!([]));
        assert_eq!(body["links"], json!({}), "the library lacks it");
        assert!(
            listed_ids(&server, "/api/v1/torrents").await.is_empty(),
            "nothing is added"
        );

        // Adding it gives its files the previewed IDs, and a preview then
        // links the torrent.
        let created = server.upload(&spec.metainfo().bytes, None).await.json();
        let path = created["links"]["self"].as_str().unwrap();
        let listed: Vec<Value> = files_of(&server, path)
            .await
            .iter()
            .map(|file| {
                json!([
                    file["id"],
                    file["path"],
                    file["size_bytes"],
                    file["media_type"]
                ])
            })
            .collect();
        let previewed: Vec<Value> = body["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| {
                json!([
                    file["id"],
                    file["path"],
                    file["size_bytes"],
                    file["media_type"]
                ])
            })
            .collect();
        assert_eq!(previewed, listed);
        let again = server.send(preview_of(&spec.metainfo().bytes)).await.json();
        assert_eq!(again["links"]["torrent"], path);

        // Trackers keep their scheme, host, and port only.
        let announcing = catalog::single_small();
        let announce = "http://tracker.test:8642/announce?passkey=secret";
        server.engine.add_announcing(&announcing, announce);
        let previewed = server
            .send(preview_of(&announcing.metainfo_announcing(announce).bytes))
            .await;
        assert_eq!(
            previewed.json()["trackers"],
            json!(["http://tracker.test:8642"])
        );
        assert!(
            !String::from_utf8_lossy(&previewed.body).contains("secret"),
            "the passkey stays out"
        );

        // A torrent with more files than a preview lists.
        let many = FixtureSpec {
            id: "previewed-many".into(),
            torrent_name: "Many".into(),
            seed: 77,
            piece_length: 16 * 1024,
            layout: torrplay_fixtures::Layout::MultiFile {
                files: (0..1001)
                    .map(|n| torrplay_fixtures::FileSpec {
                        path: vec![format!("{n:04}.txt")],
                        size_bytes: 1,
                    })
                    .collect(),
            },
        };
        server.engine.add_fixture(&many);
        let truncated = server.send(preview_of(&many.metainfo().bytes)).await.json();
        assert_eq!(truncated["file_count"], 1001);
        assert_eq!(truncated["files"].as_array().unwrap().len(), 1000);
        assert_eq!(truncated["files_truncated"], true);

        // Refusals.
        let invalid = server.send(preview_of(b"not a torrent file")).await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(invalid.json()["errors"][0]["pointer"], "/metainfo");
        let unsupported = server
            .send(preview_of(&catalog::v2_only().v2_only_metainfo()))
            .await;
        assert_problem(
            &unsupported,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported-torrent",
        );
        let extra = server
            .send_unchecked(preview(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    spec.metainfo().bytes.clone(),
                ),
                ("desired_state", None, b"paused".to_vec()),
            ]))
            .await;
        assert_problem(
            &extra,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        let missing = server.send_unchecked(preview(&[])).await;
        assert_problem(
            &missing,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        let json_body = server
            .send_unchecked(json_request(
                Method::POST,
                "/api/v1/torrent-previews",
                &json!({ "magnet_uri": magnet(&spec) }),
            ))
            .await;
        assert_problem(
            &json_body,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        let mut malformed = preview_of(&spec.metainfo().bytes);
        malformed.headers_mut().insert(
            header::CONTENT_TYPE,
            http::HeaderValue::from_static("multipart/form-data"),
        );
        assert_problem(
            &server.send_unchecked(malformed).await,
            StatusCode::BAD_REQUEST,
            "malformed-request",
        );
        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        assert_problem(
            &server.send(preview_of(&spec.metainfo().bytes)).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        server.engine.set_readiness(Readiness::Ready);
        server.engine.inject_fault(Some("the engine failed"));
        assert_problem(
            &server.send(preview_of(&spec.metainfo().bytes)).await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        server.engine.inject_fault(None);
        server.stop().await;
    }

    /// API-06.
    pub async fn rejected_sources() {
        let server = TestServer::start().await;
        let invalid = server.upload(&catalog::invalid_metainfo(), None).await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&invalid, "pointer"), ["/metainfo"]);
        let magnet = server.create_magnet("magnet:?xt=urn:btih:zz").await;
        assert_problem(
            &magnet,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&magnet, "pointer"), ["/magnet_uri"]);
        let v2 = server
            .upload(&catalog::v2_only().v2_only_metainfo(), None)
            .await;
        assert_problem(&v2, StatusCode::UNPROCESSABLE_ENTITY, "unsupported-torrent");
        assert!(
            server.get("/api/v1/torrents").await.json()["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        server.stop().await;
    }

    /// API-07, API-08, and malformed and unsupported bodies.
    pub async fn invalid_creation_bodies() {
        let server = TestServer::start().await;
        let large_json = json!({ "magnet_uri": format!("magnet:?{}", "a".repeat(16_400)) });
        let too_large = server
            .send_unchecked(json_request(Method::POST, "/api/v1/torrents", &large_json))
            .await;
        assert_problem(
            &too_large,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );
        // A torrent file built from metadata peers sent may pass 10 MiB, so
        // an upload that large is read and judged as a torrent file.
        let large_file = vec![b'd'; 10 * 1024 * 1024 + 1];
        let invalid = server.send_unchecked(form_request(&large_file, None)).await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        let large_file = vec![b'd'; 33 * 1024 * 1024 + 1];
        let too_large = server.send_unchecked(form_request(&large_file, None)).await;
        assert_problem(
            &too_large,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );

        let members = server
            .send_unchecked(json_request(
                Method::POST,
                "/api/v1/torrents",
                &json!({ "magnet_uri": unknown_magnet(2), "id": "trr_x", "extra": 1 }),
            ))
            .await;
        assert_problem(
            &members,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&members, "pointer"), ["/extra", "/id"]);
        let form_member = server
            .send_unchecked(form(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    catalog::single_small().metainfo().bytes,
                ),
                ("name", None, b"x".to_vec()),
            ]))
            .await;
        assert_eq!(errors(&form_member, "pointer"), ["/name"]);

        let not_json = request(Method::POST, "/api/v1/torrents")
            .header(header::CONTENT_TYPE, "application/json")
            .body(b"{".to_vec())
            .unwrap();
        let malformed = server.send_unchecked(not_json).await;
        assert_problem(&malformed, StatusCode::BAD_REQUEST, "malformed-request");
        let not_a_form = request(Method::POST, "/api/v1/torrents")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(b"nothing".to_vec())
            .unwrap();
        assert_problem(
            &server.send_unchecked(not_a_form).await,
            StatusCode::BAD_REQUEST,
            "malformed-request",
        );
        let text = request(Method::POST, "/api/v1/torrents")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(b"magnet".to_vec())
            .unwrap();
        let unsupported = server.send_unchecked(text).await;
        assert_problem(
            &unsupported,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        assert_eq!(
            unsupported.header(header::ACCEPT),
            Some("application/json, multipart/form-data")
        );
        server.stop().await;
    }

    /// API-09 and API-10.
    pub async fn torrent_pages() {
        let server = TestServer::start().await;
        for n in 0..7 {
            server.create_magnet(&unknown_magnet(10 + n)).await;
        }
        for query in [
            "page_size=0",
            "page_size=201",
            "page_size=x",
            "sort=name",
            "cursor=AAAA",
            "observed_state=done",
        ] {
            let exchange = server
                .send_unchecked(empty(Method::GET, &format!("/api/v1/torrents?{query}")))
                .await;
            assert_problem(&exchange, StatusCode::BAD_REQUEST, "malformed-request");
            let parameter = query.split('=').next().unwrap();
            assert_eq!(errors(&exchange, "parameter"), [parameter], "{query}");
            if parameter == "observed_state" {
                let body = exchange.json();
                let detail = body["errors"][0]["detail"].as_str().unwrap();
                for state in torrplay_core::lifecycle::ObservedState::ALL {
                    assert!(detail.contains(state.as_str()), "{detail}");
                }
            }
        }

        let first = server.get("/api/v1/torrents?page_size=3").await.json();
        let next = first["links"]["next"].as_str().unwrap().to_owned();
        let cursor = next.split("cursor=").nth(1).unwrap().to_owned();
        let filtered = server
            .send_unchecked(empty(
                Method::GET,
                &format!("/api/v1/torrents?observed_state=paused&cursor={cursor}"),
            ))
            .await;
        assert_problem(&filtered, StatusCode::BAD_REQUEST, "malformed-request");
        assert_eq!(errors(&filtered, "parameter"), ["cursor"]);

        // Pages stay consistent while torrents are created and deleted.
        let mut seen: Vec<String> = Vec::new();
        let mut page = first;
        let mut deleted = HashSet::new();
        let mut round = 0;
        loop {
            for item in page["items"].as_array().unwrap() {
                seen.push(item["id"].as_str().unwrap().to_owned());
            }
            server.create_magnet(&unknown_magnet(100 + round)).await;
            if round == 0 {
                // Deletes a torrent not yet listed.
                let all = server.get("/api/v1/torrents?page_size=200").await.json();
                let last = all["items"].as_array().unwrap().last().unwrap().clone();
                let path = last["links"]["self"].as_str().unwrap();
                let removed = server.send(empty(Method::DELETE, path)).await;
                assert_eq!(removed.status, StatusCode::NO_CONTENT);
                deleted.insert(last["id"].as_str().unwrap().to_owned());
            }
            round += 1;
            let Some(next) = page["links"]["next"].as_str() else {
                break;
            };
            page = server.get(next).await.json();
        }
        let unique: HashSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), seen.len(), "no torrent repeats");
        assert_eq!(seen.len(), 6, "the seven originals but the deleted one");
        assert!(seen.iter().all(|id| !deleted.contains(id)));

        let paused = server
            .get("/api/v1/torrents?observed_state=paused")
            .await
            .json();
        assert!(paused["items"].as_array().unwrap().is_empty());
        assert_eq!(
            paused["links"]["self"],
            "/api/v1/torrents?observed_state=paused"
        );
        server.stop().await;
    }

    /// API-11, API-12, API-13, LIF-05.
    pub async fn configuration_changes() {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await;
        let id = server.id_of(&created);
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let configuration_path = format!("{path}/configuration");

        let torrent = server.get(&path).await;
        let state_tag = torrent.header(header::ETAG).unwrap().to_owned();
        let configuration = server.get(&configuration_path).await;
        let tag = configuration.header(header::ETAG).unwrap().to_owned();
        assert_eq!(
            configuration.header(header::CACHE_CONTROL),
            Some("no-cache")
        );
        for (resource, etag) in [(&path, &state_tag), (&configuration_path, &tag)] {
            let cached = server
                .send(with_header(
                    Method::GET,
                    resource,
                    header::IF_NONE_MATCH,
                    etag,
                ))
                .await;
            assert_eq!(cached.status, StatusCode::NOT_MODIFIED);
            assert_eq!(cached.header(header::ETAG), Some(etag.as_str()));
        }

        server
            .engine
            .inject_failure(&id, "A piece could not be written to storage.")
            .unwrap();
        let failed = server
            .send(with_header(
                Method::GET,
                &path,
                header::IF_NONE_MATCH,
                &state_tag,
            ))
            .await;
        assert_eq!(failed.status, StatusCode::OK, "the observed state changed");
        assert_eq!(failed.json()["observed_state"], "failed");
        let unchanged = server
            .send(with_header(
                Method::GET,
                &configuration_path,
                header::IF_NONE_MATCH,
                &tag,
            ))
            .await;
        assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);

        let pause = json!({ "desired_state": "paused" });
        let body = serde_json::to_vec(&pause).unwrap();
        let missing = server
            .send_unchecked(patch(
                &configuration_path,
                None,
                &body,
                "application/merge-patch+json",
            ))
            .await;
        assert_problem(
            &missing,
            StatusCode::PRECONDITION_REQUIRED,
            "precondition-required",
        );
        let stale = server
            .send(merge_patch(&configuration_path, "\"cfg-0\"", &pause))
            .await;
        assert_problem(
            &stale,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        let paused = server
            .send(merge_patch(&configuration_path, &tag, &pause))
            .await;
        assert_eq!(paused.status, StatusCode::OK);
        assert_eq!(paused.json()["desired_state"], "paused");
        let paused_tag = paused.header(header::ETAG).unwrap().to_owned();
        assert_ne!(paused_tag, tag);
        let again = server
            .send(merge_patch(&configuration_path, &paused_tag, &pause))
            .await;
        assert_eq!(
            again.header(header::ETAG),
            Some(paused_tag.as_str()),
            "LIF-05"
        );

        let start = json!({ "desired_state": "started" });
        let started = server
            .send(merge_patch(&configuration_path, &paused_tag, &start))
            .await;
        assert_eq!(started.status, StatusCode::OK);
        let torrent = server.get(&path).await.json();
        assert_eq!(
            torrent["observed_state"], "downloading",
            "starting clears the failure"
        );
        assert_eq!(torrent["failure"], Value::Null);
        let current = started.header(header::ETAG).unwrap().to_owned();

        // API-08: every unknown or read-only member is named.
        let read_only = json!({
            "desired_state": "paused",
            "links": { "self": "/x" },
            "observed_state": "paused",
        });
        for (body, pointers) in [
            (json!(null), vec![""]),
            (json!({}), vec![""]),
            (read_only, vec!["/links", "/observed_state"]),
        ] {
            let invalid = server
                .send_unchecked(merge_patch(&configuration_path, &current, &body))
                .await;
            assert_problem(
                &invalid,
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation-failed",
            );
            assert_eq!(errors(&invalid, "pointer"), pointers, "{body}");
        }
        let kept = server.get(&configuration_path).await;
        assert_eq!(
            kept.json()["desired_state"],
            "started",
            "invalid patches change nothing"
        );
        let as_json = server
            .send_unchecked(patch(
                &configuration_path,
                Some(&current),
                &body,
                "application/json",
            ))
            .await;
        assert_problem(
            &as_json,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        assert_eq!(
            as_json.header("accept-patch"),
            Some("application/merge-patch+json")
        );
        let not_json = server
            .send_unchecked(patch(
                &configuration_path,
                Some(&current),
                b"{",
                "application/merge-patch+json",
            ))
            .await;
        assert_problem(&not_json, StatusCode::BAD_REQUEST, "malformed-request");
        let large = vec![b' '; 16 * 1024 + 1];
        let too_large = server
            .send_unchecked(patch(
                &configuration_path,
                Some(&current),
                &large,
                "application/merge-patch+json",
            ))
            .await;
        assert_problem(
            &too_large,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );
        server.stop().await;
    }

    /// API-14 and API-15.
    pub async fn methods_and_media_types() {
        let server = TestServer::start().await;
        let put = server
            .send_unchecked(empty(Method::PUT, "/api/v1/torrents"))
            .await;
        assert_problem(&put, StatusCode::METHOD_NOT_ALLOWED, "method-not-allowed");
        let allow = put.header(header::ALLOW).unwrap();
        assert!(allow.contains("GET") && allow.contains("POST"), "{allow}");
        let text = server
            .send(with_header(
                Method::GET,
                "/api/v1",
                header::ACCEPT,
                "text/plain",
            ))
            .await;
        assert_problem(&text, StatusCode::NOT_ACCEPTABLE, "not-acceptable");
        let any = server
            .send(with_header(
                Method::GET,
                "/api/v1",
                header::ACCEPT,
                "text/plain, */*;q=0.1",
            ))
            .await;
        assert_eq!(any.status, StatusCode::OK);
        server.stop().await;
    }

    /// API-16, API-17.
    pub async fn file_pages() {
        let server = TestServer::start().await;
        let spec = catalog::many_files();
        let created = server.upload(&spec.metainfo().bytes, None).await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let mut listed = Vec::new();
        let mut next = Some(format!("{path}/files?page_size=150"));
        while let Some(link) = next {
            let page = server.get(&link).await.json();
            listed.extend(page["items"].as_array().unwrap().iter().cloned());
            next = page["links"]["next"].as_str().map(str::to_owned);
        }
        let expected = spec.files();
        assert_eq!(listed.len(), expected.len());
        for (file, spec_file) in listed.iter().zip(&expected) {
            assert_eq!(file["path"][1], spec_file.path[0].as_str());
            assert_eq!(file["size_bytes"], spec_file.size_bytes);
            assert_eq!(file["media_type"], "application/octet-stream");
        }
        // File IDs derive from the paths, so they are stable across
        // listings and match the manifest.
        let again = server
            .get(&format!("{path}/files?page_size=150"))
            .await
            .json();
        assert_eq!(again["items"].as_array().unwrap(), &listed[..150]);
        for (file, spec_file) in listed.iter().zip(&expected) {
            let components = [spec.torrent_name.as_str(), spec_file.path[0].as_str()];
            assert_eq!(file["id"], FileId::derive(&components).as_str());
        }
        let link = listed[42]["links"]["self"].as_str().unwrap();
        assert_eq!(server.get(link).await.json(), listed[42]);
        let missing = server
            .get(&format!("{path}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa"))
            .await;
        assert_problem(&missing, StatusCode::NOT_FOUND, "not-found");
        let bad_size = server
            .send_unchecked(empty(Method::GET, &format!("{path}/files?page_size=0")))
            .await;
        assert_problem(&bad_size, StatusCode::BAD_REQUEST, "malformed-request");
        server.stop().await;
    }

    /// STR-01 to STR-04, header parts.
    pub async fn content_ranges() {
        let server = TestServer::start().await;
        let spec = catalog::multi_boundary();
        let created = server.upload(&spec.metainfo().bytes, None).await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let files = files_of(&server, &path).await;
        for (index, file) in files.iter().enumerate() {
            let content = file["links"]["content"].as_str().unwrap();
            let size = spec.files()[index].size_bytes;
            let full = server.get(content).await;
            assert_eq!(full.status, StatusCode::OK);
            assert_eq!(
                full.body,
                expected_bytes(&spec, index, 0, size),
                "{content}"
            );
            assert_eq!(
                full.header(header::CONTENT_LENGTH),
                Some(size.to_string().as_str())
            );
            assert_eq!(full.header(header::ACCEPT_RANGES), Some("bytes"));
            let etag = full.header(header::ETAG).unwrap().to_owned();
            assert_eq!(
                etag,
                format!("\"sha1-{}-{index}\"", hex(&spec.metainfo().info_hash))
            );
        }

        let index = 2;
        let size = spec.files()[index].size_bytes;
        let content = files[index]["links"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let range = |value: &str| with_header(Method::GET, &content, header::RANGE, value);
        // The file starts inside a piece, so its first bytes share a piece
        // with the files before it; `boundary` is the offset, within the
        // file, of the next piece boundary.
        let piece = u64::from(spec.piece_length);
        let file_start: u64 = spec.files()[..index]
            .iter()
            .map(|file| file.size_bytes)
            .sum();
        let boundary = file_start.div_ceil(piece) * piece - file_start;
        assert!(boundary > 100 && boundary + 100 < size);
        let across = format!("bytes={}-{}", boundary - 100, boundary + 99);
        let cases = [
            ("bytes=0-99", 0, 100),
            (across.as_str(), boundary - 100, boundary + 100),
            ("bytes=500000-", 500_000, size),
            ("bytes=-10", size - 10, size),
            ("bytes=0-0", 0, 1),
            (&format!("bytes={}-{}", size - 1, size - 1), size - 1, size),
        ];
        for (value, start, end) in cases {
            let partial = server.send(range(value)).await;
            assert_eq!(partial.status, StatusCode::PARTIAL_CONTENT, "{value}");
            assert_eq!(
                partial.body,
                expected_bytes(&spec, index, start, end),
                "{value}"
            );
            assert_eq!(
                partial.header(header::CONTENT_RANGE),
                Some(format!("bytes {start}-{}/{size}", end - 1).as_str())
            );
        }
        let past_end = server.send(range(&format!("bytes={size}-"))).await;
        assert_problem(
            &past_end,
            StatusCode::RANGE_NOT_SATISFIABLE,
            "range-not-satisfiable",
        );
        assert_eq!(
            past_end.header(header::CONTENT_RANGE),
            Some(format!("bytes */{size}").as_str())
        );
        let multiple = server.send(range("bytes=0-1,10-20")).await;
        assert_eq!(multiple.status, StatusCode::OK);
        assert_eq!(multiple.body.len() as u64, size);

        let etag = multiple.header(header::ETAG).unwrap().to_owned();
        let conditional = |if_range: &str| {
            request(Method::GET, &content)
                .header(header::RANGE, "bytes=0-9")
                .header(header::IF_RANGE, if_range)
                .body(Vec::new())
                .unwrap()
        };
        assert_eq!(
            server.send(conditional(&etag)).await.status,
            StatusCode::PARTIAL_CONTENT
        );
        let stale = server.send(conditional("\"sha1-0-0\"")).await;
        assert_eq!(stale.status, StatusCode::OK);
        assert_eq!(stale.body.len() as u64, size);
        let cached = server
            .send(with_header(
                Method::GET,
                &content,
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(cached.status, StatusCode::NOT_MODIFIED);

        // HEAD answers as GET does, without a body.
        let head = server.send(empty(Method::HEAD, &content)).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header(header::CONTENT_LENGTH),
            Some(size.to_string().as_str())
        );
        let head_range = server
            .send(with_header(
                Method::HEAD,
                &content,
                header::RANGE,
                "bytes=0-9",
            ))
            .await;
        assert_eq!(head_range.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(head_range.header(header::CONTENT_LENGTH), Some("10"));
        let head_past = server
            .send(with_header(
                Method::HEAD,
                &content,
                header::RANGE,
                &format!("bytes={size}-"),
            ))
            .await;
        assert_eq!(head_past.status, StatusCode::RANGE_NOT_SATISFIABLE);
        let head_cached = server
            .send(with_header(
                Method::HEAD,
                &content,
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(head_cached.status, StatusCode::NOT_MODIFIED);
        let other = format!("{path}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa/content");
        assert_eq!(
            server.send(empty(Method::HEAD, &other)).await.status,
            StatusCode::NOT_FOUND
        );
        assert_problem(
            &server.get(&other).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        server.stop().await;
    }

    /// STR-06.
    pub async fn content_types() {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::media_names().metainfo().bytes, None)
            .await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let expected = [
            ("video.mkv", "video/x-matroska", "inline"),
            ("video.mp4", "video/mp4", "inline"),
            ("audio.mp3", "audio/mpeg", "inline"),
            ("subtitles.vtt", "text/vtt", "inline"),
            ("image.png", "image/png", "inline"),
            ("page.html", "application/octet-stream", "attachment"),
            ("image.svg", "application/octet-stream", "attachment"),
            ("program.exe", "application/octet-stream", "attachment"),
        ];
        for (file, (name, media_type, disposition)) in
            files_of(&server, &path).await.iter().zip(expected)
        {
            assert_eq!(file["media_type"], media_type, "{name}");
            let content = file["links"]["content"].as_str().unwrap();
            let response = server
                .send(with_header(
                    Method::GET,
                    content,
                    header::RANGE,
                    "bytes=0-0",
                ))
                .await;
            assert_eq!(
                response.header(header::CONTENT_TYPE),
                Some(media_type),
                "{name}"
            );
            assert_eq!(
                response.header(header::CONTENT_DISPOSITION),
                Some(format!("{disposition}; filename=\"{name}\"").as_str())
            );
            assert_eq!(
                response.header(header::X_CONTENT_TYPE_OPTIONS),
                Some("nosniff")
            );
            assert_eq!(
                response.header(header::CONTENT_SECURITY_POLICY),
                Some("sandbox")
            );
            let refused = server
                .send(with_header(
                    Method::GET,
                    content,
                    header::ACCEPT,
                    "application/json",
                ))
                .await;
            assert_problem(&refused, StatusCode::NOT_ACCEPTABLE, "not-acceptable");
        }
        server.stop().await;
    }

    /// LIF-09 and the shutdown hook.
    pub async fn engine_unavailable() {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let content = files_of(&server, &path).await[0]["links"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let tag = server
            .get(&format!("{path}/configuration"))
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();

        server.engine.set_readiness(Readiness::Unavailable {
            retry_after: Some(Duration::from_secs(5)),
        });
        let ready = server.get("/readyz").await;
        assert_problem(
            &ready,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        assert_eq!(ready.header(header::RETRY_AFTER), Some("5"));
        let refused = [
            server.create_magnet(&unknown_magnet(3)).await,
            server.send(empty(Method::DELETE, &path)).await,
            server
                .send(merge_patch(
                    &format!("{path}/configuration"),
                    &tag,
                    &json!({ "desired_state": "paused" }),
                ))
                .await,
            server.get(&content).await,
            server.get(&format!("{path}/statistics")).await,
        ];
        for exchange in refused {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
            assert_eq!(exchange.header(header::RETRY_AFTER), Some("5"));
        }
        let metainfo = format!("{path}/metainfo");
        for served in [
            "/api/v1/torrents",
            path.as_str(),
            metainfo.as_str(),
            "/api/v1/cache/statistics",
            "/livez",
        ] {
            assert_eq!(server.get(served).await.status, StatusCode::OK, "{served}");
        }
        assert_eq!(
            server.send(empty(Method::HEAD, &content)).await.status,
            StatusCode::OK
        );

        server.engine.set_readiness(Readiness::Ready);
        server.app.begin_shutdown();
        let ready = server.get("/readyz").await;
        assert_problem(
            &ready,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        assert_eq!(ready.header(header::RETRY_AFTER), None);
        let create = server.create_magnet(&unknown_magnet(4)).await;
        assert_problem(
            &create,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        assert_eq!(server.get(&path).await.status, StatusCode::OK);
        assert_eq!(
            server.get(&format!("{path}/statistics")).await.status,
            StatusCode::OK,
            "reads of engine state are served during shutdown"
        );
        server.stop().await;
    }

    /// LIF-08, LIF-11, and `not-found` for every torrent resource.
    pub async fn deletion() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = server.upload(&spec.metainfo().bytes, None).await;
        let first_id = created.json()["id"].as_str().unwrap().to_owned();
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let file = files_of(&server, &path).await[0]["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        let gone = [
            server.get(&path).await,
            server.send(empty(Method::DELETE, &path)).await,
            server.get(&format!("{path}/configuration")).await,
            server
                .send(merge_patch(
                    &format!("{path}/configuration"),
                    "\"cfg-1\"",
                    &json!({ "desired_state": "paused" }),
                ))
                .await,
            server.get(&format!("{path}/files")).await,
            server.get(&file).await,
            server.get(&format!("{file}/content")).await,
            server.get(&format!("{path}/statistics")).await,
        ];
        for exchange in gone {
            assert_problem(&exchange, StatusCode::NOT_FOUND, "not-found");
        }
        let again = server.upload(&spec.metainfo().bytes, None).await;
        assert_eq!(again.status, StatusCode::CREATED);
        assert_ne!(again.json()["id"], first_id.as_str(), "LIF-08: a new ID");
        server.stop().await;
    }

    /// Torrent and cache statistics.
    pub async fn statistics() {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await;
        let id = server.id_of(&created);
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        server
            .engine
            .set_torrent_statistics(
                &id,
                TorrentStatistics {
                    downloaded_bytes: 4096,
                    download_rate_bytes_per_second: 1024,
                    peer_count: 3,
                    completion_ratio: Ratio::new(0.25),
                    ..TorrentStatistics::default()
                },
            )
            .unwrap();
        let statistics = server.get(&format!("{path}/statistics")).await;
        assert_eq!(statistics.header(header::CACHE_CONTROL), Some("no-cache"));
        let body = statistics.json();
        assert_eq!(body["downloaded_bytes"], 4096);
        assert_eq!(body["completion_ratio"], 0.25);
        assert_eq!(body["uploaded_bytes"], 0);
        assert_eq!(body["pieces"], Value::Null, "the fake reports none");
        assert_eq!(body["readers"], json!([]));

        let files = server.get(&format!("{path}/files")).await.json();
        let file_id = files["items"][0]["id"].as_str().unwrap().to_owned();
        server
            .engine
            .set_torrent_statistics(
                &id,
                TorrentStatistics {
                    pieces: Some(PieceMap {
                        piece_count: 10,
                        verified: vec![0xf0, 0x00],
                        partial: vec![0x08, 0x40],
                    }),
                    readers: vec![
                        TorrentReader {
                            file_index: FileIndex(0),
                            offset_bytes: 1024,
                            piece_index: 4,
                            state: ReaderState::Active,
                        },
                        TorrentReader {
                            file_index: FileIndex(0),
                            offset_bytes: 0,
                            piece_index: 0,
                            state: ReaderState::Idle,
                        },
                        // A file the metadata does not name is left out.
                        TorrentReader {
                            file_index: FileIndex(99),
                            offset_bytes: 0,
                            piece_index: 0,
                            state: ReaderState::Active,
                        },
                    ],
                    ..TorrentStatistics::default()
                },
            )
            .unwrap();
        let mapped = server.get(&format!("{path}/statistics")).await.json();
        assert_eq!(
            mapped["pieces"],
            json!({ "piece_count": 10, "verified": "f000", "partial": "0840" }),
        );
        assert_eq!(
            mapped["readers"],
            json!([
                { "file_id": file_id, "offset_bytes": 1024, "piece_index": 4, "state": "active" },
                { "file_id": file_id, "offset_bytes": 0, "piece_index": 0, "state": "idle" },
            ]),
        );

        server.engine.set_cache_statistics(CacheStatistics {
            capacity_bytes: 1 << 28,
            usage_bytes: 1 << 20,
            resident_bytes: 1 << 19,
            pinned_bytes: 1 << 16,
            eviction_count: 2,
        });
        let cache = server.get("/api/v1/cache/statistics").await.json();
        assert_eq!(cache["usage_bytes"], 1 << 20);
        assert_eq!(cache["eviction_count"], 2);
        server.stop().await;
    }

    /// OBS-01 to OBS-05: the system resource, the statistics, the metrics,
    /// and request IDs.
    pub async fn observability() {
        let logs = LogCapture::start();
        let server = TestServer::start().await;
        let (_, content) = uploaded_content(&server, &catalog::single_small()).await;
        server
            .upload(&catalog::multi_boundary().metainfo().bytes, Some("paused"))
            .await;
        let streamed = server.get(&content).await;
        assert_eq!(streamed.status, StatusCode::OK);
        let mut totals = EngineStatistics {
            active_reader_count: 1,
            idle_reader_count: 2,
            peer_count: 7,
            downloaded_bytes: 1 << 30,
            download_rate_bytes_per_second: 1 << 20,
            peer_connections: PeerConnections {
                tcp: ConnectionOutcomes {
                    succeeded: 5,
                    failed: 3,
                },
                ..PeerConnections::default()
            },
            hash_checks: HashChecks {
                passed: 40,
                failed: 2,
            },
            ..EngineStatistics::default()
        };
        totals.piece_waits.waiting_reader_count = 1;
        server.engine.set_engine_statistics(totals);
        server.engine.set_cache_statistics(CacheStatistics {
            usage_bytes: 1 << 20,
            resident_bytes: 1 << 19,
            ..CacheStatistics::default()
        });

        // OBS-01: the system resource describes the run.
        let system = server.get("/api/v1/system").await;
        assert_eq!(system.header(header::CACHE_CONTROL), Some("no-cache"));
        let body = system.json();
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["os"], std::env::consts::OS);
        // Null outside a Git checkout, and then together.
        assert_eq!(body["commit"].is_null(), body["commit_date"].is_null());
        if let Some(date) = body["commit_date"].as_str() {
            assert_eq!(date.len(), "2026-11-07".len(), "a date, not a time");
        }
        assert!(body["run_id"].as_str().unwrap().starts_with("run_"));
        if cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "windows"
        )) {
            assert!(body["resident_memory_bytes"].as_u64().unwrap() > 0);
        }
        assert_eq!(body["links"]["metrics"], "/metrics");
        // OBS-11: a server not told where it listens lists no URLs.
        assert_eq!(body["urls"], serde_json::json!([]));

        // OBS-02: the statistics count torrents by state and the bytes
        // streamed.
        let statistics = server.get("/api/v1/statistics").await.json();
        assert_eq!(statistics["torrent_count"], 2);
        assert_eq!(
            statistics["torrent_counts_by_observed_state"],
            json!({
                "retrieving_metadata": 0,
                "downloading": 1,
                "in_grace": 0,
                "idle": 0,
                "paused": 1,
                "failed": 0,
            })
        );
        assert_eq!(
            statistics["streamed_bytes"],
            catalog::single_small().total_size_bytes(),
            "the whole file streamed"
        );
        assert_eq!(
            (
                &statistics["active_reader_count"],
                &statistics["idle_reader_count"],
                &statistics["waiting_reader_count"],
                &statistics["downloaded_bytes"],
            ),
            (&json!(1), &json!(2), &json!(1), &json!(1 << 30))
        );

        // OBS-03: the metrics are well-formed and count what was served.
        let metrics = server.get("/metrics").await;
        assert_eq!(
            metrics.header(header::CONTENT_TYPE),
            Some("text/plain; version=0.0.4; charset=utf-8")
        );
        let text = String::from_utf8(metrics.body.clone()).unwrap();
        assert_exposition(&text);
        for line in [
            format!("torrplay_build_info{{version=\"{}\"}} 1", env!("CARGO_PKG_VERSION")),
            "torrplay_torrents{observed_state=\"paused\"} 1".to_owned(),
            "torrplay_readers{state=\"idle\"} 2".to_owned(),
            "torrplay_waiting_readers 1".to_owned(),
            "torrplay_piece_hash_checks_total{result=\"failed\"} 2".to_owned(),
            "torrplay_peer_connections_total{transport=\"tcp\",outcome=\"failed\"} 3".to_owned(),
            "torrplay_downloaded_bytes_total 1073741824".to_owned(),
            "torrplay_piece_wait_seconds_count{outcome=\"ready\"} 0".to_owned(),
            "torrplay_cache_resident_bytes 524288".to_owned(),
            "torrplay_http_requests_total{method=\"GET\",route=\"/api/v1/system\",status=\"200\"} 1"
                .to_owned(),
            "torrplay_http_response_head_seconds_count{method=\"GET\",route=\"/api/v1/statistics\"} 1"
                .to_owned(),
        ] {
            assert!(text.lines().any(|candidate| candidate == line), "{line} in\n{text}");
        }
        assert!(text.contains("\nprocess_start_time_seconds "), "{text}");
        if cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "windows"
        )) {
            assert!(text.contains("\nprocess_resident_memory_bytes "), "{text}");
            assert!(text.contains("\nprocess_cpu_seconds_total "), "{text}");
        }
        assert!(!text.contains("trr_"), "no torrent IDs as labels");

        // OBS-04: a usable request ID is kept, another replaced, and a
        // problem and the request's log records name it.
        let kept = server
            .send(with_header(
                Method::GET,
                "/api/v1/system",
                header::HeaderName::from_static("x-request-id"),
                "proxy-7f3a.1",
            ))
            .await;
        assert_eq!(kept.header("x-request-id"), Some("proxy-7f3a.1"));
        let replaced = server
            .send(with_header(
                Method::GET,
                "/api/v1/system",
                header::HeaderName::from_static("x-request-id"),
                "two words",
            ))
            .await;
        assert!(
            replaced
                .header("x-request-id")
                .is_some_and(|id| id.starts_with("req_"))
        );
        let missing = server
            .get("/api/v1/torrents/trr_aaaaaaaaaaaaaaaaaaaaaaaaaa")
            .await;
        let request_id = missing.header("x-request-id").unwrap().to_owned();
        assert_eq!(missing.json()["request_id"], request_id.as_str());
        assert!(
            logs.text()
                .lines()
                .any(|line| line.contains(&request_id) && line.contains("status=404")),
            "{}",
            logs.text()
        );

        // OBS-05: without the engine, the statistics are unavailable and the
        // metrics keep the process; an engine fault fails both.
        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        assert_problem(
            &server.get("/api/v1/statistics").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        let unavailable = String::from_utf8(server.get("/metrics").await.body).unwrap();
        assert_exposition(&unavailable);
        assert!(unavailable.contains("process_start_time_seconds"));
        assert!(!unavailable.contains("torrplay_readers"), "{unavailable}");
        server.engine.set_readiness(Readiness::Ready);
        server.engine.inject_fault(Some("the engine failed"));
        for path in ["/api/v1/statistics", "/metrics"] {
            assert_problem(
                &server.get(path).await,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal-error",
            );
        }
        server.engine.inject_fault(None);
        server.stop().await;
    }

    /// OBS-08: the log records the log files hold, newest first, filtered,
    /// paged, across a restart, and a failed read.
    pub async fn log_records() {
        let server = TestServer::start().await;
        let empty = server.get("/api/v1/log-records").await.json();
        assert_eq!(
            empty,
            json!({
                "items": [],
                "oldest_sequence": null,
                "latest_sequence": null,
                "links": { "self": "/api/v1/log-records" },
            })
        );
        for (level, message, torrent) in [
            ("info", "added", Some("trr_7ndq4m2kzb6hxw3rjpt5yc4ula")),
            ("warn", "a peer stalled", None),
            ("error", "a piece could not be written", None),
            ("debug", "read waited for data", None),
            ("info", "response", None),
        ] {
            write_log_record(&server, level, message, torrent);
        }
        assert!(server.log_writer.flush(Duration::from_secs(5)));
        let (all, page) = record_sequences(&server, "/api/v1/log-records").await;
        assert_eq!(all, [5, 4, 3, 2, 1]);
        assert_eq!(
            (&page["oldest_sequence"], &page["latest_sequence"]),
            (&json!(1), &json!(5))
        );
        assert_eq!(
            page["items"][4]["fields"]["torrent_id"],
            "trr_7ndq4m2kzb6hxw3rjpt5yc4ula"
        );
        assert_eq!(
            record_sequences(&server, "/api/v1/log-records?min_level=warn")
                .await
                .0,
            [3, 2]
        );
        assert_eq!(
            record_sequences(&server, "/api/v1/log-records?contains=TRR_7NDQ")
                .await
                .0,
            [1],
            "fields match without regard to case"
        );
        assert_eq!(
            record_sequences(&server, "/api/v1/log-records?contains=req_hxw3")
                .await
                .0,
            [5],
            "so does the request ID"
        );
        assert_eq!(
            record_sequences(&server, "/api/v1/log-records?after_sequence=3")
                .await
                .0,
            [5, 4]
        );

        // Pages follow next links to the oldest record.
        let mut path = "/api/v1/log-records?min_level=debug&page_size=2".to_owned();
        let mut pages = Vec::new();
        loop {
            let (items, page) = record_sequences(&server, &path).await;
            pages.push(items);
            match page["links"]["next"].as_str() {
                Some(next) => path = next.to_owned(),
                None => break,
            }
        }
        assert_eq!(pages, [vec![5, 4], vec![3, 2], vec![1]]);
        let (_, first) = record_sequences(&server, "/api/v1/log-records?page_size=2").await;
        let next = first["links"]["next"].as_str().unwrap();
        let cursor = next.split("cursor=").nth(1).unwrap();
        for invalid in [
            format!("/api/v1/log-records?min_level=warn&cursor={cursor}"),
            "/api/v1/log-records?min_level=loud".to_owned(),
            format!("/api/v1/log-records?contains={}", "x".repeat(257)),
            "/api/v1/log-records?after_sequence=-1".to_owned(),
            "/api/v1/log-records?level=warn".to_owned(),
        ] {
            assert_problem(
                &server
                    .send_unchecked(request(Method::GET, &invalid).body(Vec::new()).unwrap())
                    .await,
                StatusCode::BAD_REQUEST,
                "malformed-request",
            );
        }
        let metrics = String::from_utf8(server.get("/metrics").await.body).unwrap();
        assert!(
            metrics
                .lines()
                .any(|line| line == "torrplay_log_records_dropped_total 0"),
            "{metrics}"
        );

        // A restart keeps the records and continues their sequence.
        let server = server.restart().await;
        write_log_record(&server, "info", "started", None);
        assert!(server.log_writer.flush(Duration::from_secs(5)));
        let (after, page) = record_sequences(&server, "/api/v1/log-records").await;
        assert_eq!(after, [6, 5, 4, 3, 2, 1]);
        assert_eq!(page["latest_sequence"], 6);

        // A file that cannot be read fails the read.
        let current = server.data_dir().join("logs").join("torrplay.jsonl");
        std::fs::remove_file(&current).unwrap();
        std::fs::create_dir(&current).unwrap();
        assert_problem(
            &server.get("/api/v1/log-records").await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        std::fs::remove_dir(&current).unwrap();
        server.stop().await;
    }

    /// The sequences of the page at `path`, and the page.
    async fn record_sequences(server: &TestServer, path: &str) -> (Vec<u64>, Value) {
        let page = server.get(path).await.json();
        let items = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["sequence"].as_u64().unwrap())
            .collect();
        (items, page)
    }

    fn write_log_record(server: &TestServer, level: &str, message: &str, torrent: Option<&str>) {
        let record = torrplay_server::log_files::LogRecord {
            sequence: server.log_files.next_sequence(),
            logged_at: "2026-10-30T09:15:02.481Z".into(),
            level: level.into(),
            run_id: "run_q4m2kzb6hxw3rjpt5yc4ula7na".into(),
            // A response's record names its request.
            request_id: (message == "response").then(|| "req_hxw3rjpt5yc4ula7ndq4m2kzb4".into()),
            target: "torrplay_server".into(),
            message: message.into(),
            fields: torrent
                .map(|torrent| ("torrent_id".to_owned(), torrent.to_owned()))
                .into_iter()
                .collect(),
        };
        server
            .log_writer
            .write(serde_json::to_string(&record).unwrap());
    }

    /// Failures: content of a failed or paused torrent is a conflict.
    pub async fn failures() {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, Some("paused"))
            .await;
        let id = server.id_of(&created);
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let content = files_of(&server, &path).await[0]["links"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_problem(
            &server.get(&content).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        server
            .engine
            .inject_failure(&id, "A piece could not be written to storage.")
            .unwrap();
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["observed_state"], "failed");
        assert_eq!(
            torrent["failure"]["detail"],
            "A piece could not be written to storage."
        );
        let failed = server
            .get("/api/v1/torrents?observed_state=failed")
            .await
            .json();
        assert_eq!(failed["items"].as_array().unwrap().len(), 1);
        server.stop().await;
    }

    /// API-21: a private tracker's passkey never appears in a response,
    /// across every operation and its errors. The server does not log.
    pub async fn passkey_redaction() {
        let logs = LogCapture::start();
        let server = TestServer::start().await;
        let secret = "s3cr3tpasskey";
        let uri = format!(
            "{}&tr=http%3A%2F%2Ftracker.test%2F{secret}%2Fannounce",
            magnet(&catalog::single_small())
        );
        let created = server.create_magnet(&uri).await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let configuration = format!("{path}/configuration");
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let file = format!("{path}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa");
        let mut exchanges = vec![
            created,
            server.create_magnet(&uri).await,
            server.create_magnet(&format!("{uri}&xt=urn:btih:zz")).await,
            server.get("/api/v1").await,
            server.get("/api/v1/torrents").await,
            server.get(&path).await,
            server.get(&configuration).await,
            server
                .send(merge_patch(
                    &configuration,
                    "\"cfg-0\"",
                    &json!({ "desired_state": "paused" }),
                ))
                .await,
            server
                .send(merge_patch(
                    &configuration,
                    &tag,
                    &json!({ "desired_state": "paused" }),
                ))
                .await,
            server.get(&format!("{path}/files")).await,
            server.get(&file).await,
            server.get(&format!("{file}/content")).await,
            server
                .send(empty(Method::HEAD, &format!("{file}/content")))
                .await,
            server.get(&format!("{path}/statistics")).await,
            server.get("/api/v1/cache/statistics").await,
            server.send(empty(Method::DELETE, &path)).await,
        ];
        exchanges.push(server.get(&path).await);
        // An engine failure that quotes the tracker URL is logged redacted.
        server.engine.inject_fault(Some(&format!(
            "announce to http://tracker.test/{secret}/announce failed"
        )));
        exchanges.push(server.get(&format!("{path}/statistics")).await);
        exchanges.push(server.get("/api/v1/cache/statistics").await);
        server.engine.inject_fault(None);
        for exchange in exchanges {
            let text = String::from_utf8_lossy(&exchange.body);
            assert!(!text.contains(secret), "{text}");
            for value in exchange.headers.values() {
                assert!(!value.to_str().unwrap_or("").contains(secret));
            }
        }
        server.stop().await;
        let logged = logs.text();
        assert!(logged.contains("the torrent engine failed"), "{logged}");
        assert!(logged.contains("http://tracker.test/…"), "{logged}");
        assert!(
            logged.contains("route=\"/api/v1/torrents/{torrent_id}\""),
            "{logged}"
        );
        assert!(!logged.contains(secret), "{logged}");
    }

    /// Unexpected engine failures are `internal-error`, and nothing they
    /// interrupt is left half applied.
    pub async fn engine_faults() {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let file = files_of(&server, &path).await[0]["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        let configuration = format!("{path}/configuration");
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();

        server.engine.inject_fault(Some("the engine failed"));
        let failed = [
            server.create_magnet(&unknown_magnet(6)).await,
            server.get("/api/v1/torrents").await,
            server.get(&path).await,
            server
                .send(merge_patch(
                    &configuration,
                    &tag,
                    &json!({ "desired_state": "paused" }),
                ))
                .await,
            server.get(&format!("{path}/files")).await,
            server.get(&file).await,
            server.get(&format!("{file}/content")).await,
            server
                .send(empty(Method::HEAD, &format!("{file}/content")))
                .await,
            server.get(&format!("{path}/statistics")).await,
            server.get("/api/v1/cache/statistics").await,
        ];
        for exchange in failed {
            assert_eq!(exchange.status, StatusCode::INTERNAL_SERVER_ERROR);
            if !exchange.body.is_empty() {
                assert_eq!(exchange.problem(), "internal-error");
                assert!(!String::from_utf8_lossy(&exchange.body).contains("the engine failed"));
            }
        }

        server.engine.inject_fault(None);
        let kept = server.get(&configuration).await;
        assert_eq!(
            kept.header(header::ETAG),
            Some(tag.as_str()),
            "the failed PATCH stored nothing"
        );
        assert_eq!(kept.json()["desired_state"], "started");
        let listed = server.get("/api/v1/torrents").await.json();
        assert_eq!(
            listed["items"].as_array().unwrap().len(),
            1,
            "nothing was created"
        );

        // A deletion is stored before the engine removes the torrent, so a
        // fault in the engine does not undo it.
        server.engine.inject_fault(Some("the engine failed"));
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        server.engine.inject_fault(None);
        assert_problem(&server.get(&path).await, StatusCode::NOT_FOUND, "not-found");
        server.stop().await;
    }

    /// API-07: oversized bodies are refused before they are fully sent.
    pub async fn bodies_refused_while_streaming() {
        let server = TestServer::start().await;
        let chunk = |data: Vec<u8>| {
            let mut chunk = format!("{:x}\r\n", data.len()).into_bytes();
            chunk.extend_from_slice(&data);
            chunk.extend_from_slice(b"\r\n");
            chunk
        };
        let chunked = ("Transfer-Encoding", "chunked");
        let torrents = "/api/v1/torrents";
        // Chunked bodies that cross their limit and never end.
        let json = server
            .send_before_body_ends(
                Method::POST,
                torrents,
                &[("Content-Type", "application/json"), chunked],
                chunk(vec![b' '; 20 * 1024]),
            )
            .await;
        assert_problem(&json, StatusCode::PAYLOAD_TOO_LARGE, "content-too-large");
        let form_type = format!("multipart/form-data; boundary={BOUNDARY}");
        let mut form =
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"metainfo\"\r\n\r\n")
                .into_bytes();
        form.resize(form.len() + 34 * 1024 * 1024, b'd');
        let upload = server
            .send_before_body_ends(
                Method::POST,
                torrents,
                &[("Content-Type", &form_type), chunked],
                chunk(form),
            )
            .await;
        assert_problem(&upload, StatusCode::PAYLOAD_TOO_LARGE, "content-too-large");
        let mut form =
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"metainfo\"\r\n\r\n")
                .into_bytes();
        form.resize(form.len() + 34 * 1024 * 1024, b'd');
        let previewed = server
            .send_before_body_ends(
                Method::POST,
                "/api/v1/torrent-previews",
                &[("Content-Type", &form_type), chunked],
                chunk(form),
            )
            .await;
        assert_problem(
            &previewed,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );
        // A declared length over the limit is refused before any body.
        let declared = server
            .send_before_body_ends(
                Method::POST,
                torrents,
                &[
                    ("Content-Type", "application/json"),
                    ("Content-Length", "20000"),
                ],
                Vec::new(),
            )
            .await;
        assert_problem(
            &declared,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );
        server.stop().await;
    }

    /// A body that stops arriving is `request-timeout`, and the server
    /// closes the connection.
    pub async fn slow_bodies_time_out() {
        let server = TestServer::start_with_body_timeout(Duration::from_millis(200)).await;
        let created = server.create_magnet(&unknown_magnet(5)).await;
        let configuration = format!(
            "{}/configuration",
            created.json()["links"]["self"].as_str().unwrap()
        );
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let settings_tag = server
            .get("/api/v1/settings")
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let profile = default_profile(&server).await;
        let profile_tag = server
            .get(&profile)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let small = catalog::single_small();
        let uploaded = server.upload(&small.metainfo().bytes, None).await.json();
        let uploaded_path = uploaded["links"]["self"].as_str().unwrap().to_owned();
        let file_id = files_of(&server, &uploaded_path).await[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let progress = format!(
            "{profile}/torrents/{}/progress/{file_id}",
            uploaded["id"].as_str().unwrap()
        );
        let partial = br#"{"desired_state":"#.to_vec();
        let length = (partial.len() + 10).to_string();
        let form_type = format!("multipart/form-data; boundary={BOUNDARY}");
        let requests = [
            (
                Method::POST,
                "/api/v1/torrent-previews".to_owned(),
                form_type.as_str(),
                None,
            ),
            (
                Method::POST,
                "/api/v1/torrents".to_owned(),
                "application/json",
                None,
            ),
            (
                Method::PATCH,
                configuration.clone(),
                "application/merge-patch+json",
                Some(tag.as_str()),
            ),
            (
                Method::PATCH,
                "/api/v1/settings".to_owned(),
                "application/merge-patch+json",
                Some(settings_tag.as_str()),
            ),
            (
                Method::POST,
                format!(
                    "{}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa/preloads",
                    created.json()["links"]["self"].as_str().unwrap()
                ),
                "application/json",
                None,
            ),
            (
                Method::PUT,
                format!(
                    "{}/poster",
                    created.json()["links"]["self"].as_str().unwrap()
                ),
                "image/png",
                None,
            ),
            (
                Method::POST,
                "/api/v1/profiles".to_owned(),
                "application/json",
                None,
            ),
            (
                Method::PATCH,
                profile.clone(),
                "application/merge-patch+json",
                Some(profile_tag.as_str()),
            ),
            (Method::PUT, format!("{profile}/avatar"), "image/png", None),
            (Method::PUT, progress.clone(), "application/json", None),
            (
                Method::PUT,
                format!("{profile}/title-progress/tmdb-movie-603"),
                "application/json",
                None,
            ),
            (
                Method::POST,
                format!(
                    "{profile}/title-progress/tmdb-movie-603/estimates/{}/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "a".repeat(40)
                ),
                "application/json",
                Some(profile_tag.as_str()),
            ),
        ];
        for (method, path, media_type, if_match) in requests {
            let mut headers = vec![
                ("Content-Type", media_type),
                ("Content-Length", length.as_str()),
            ];
            if let Some(tag) = if_match {
                headers.push(("If-Match", tag));
            }
            let timed_out = server
                .send_before_body_ends(method, &path, &headers, partial.clone())
                .await;
            assert_problem(&timed_out, StatusCode::REQUEST_TIMEOUT, "request-timeout");
            assert_eq!(timed_out.header(header::CONNECTION), Some("close"));
        }
        let kept = server.get(&configuration).await;
        assert_eq!(kept.header(header::ETAG), Some(tag.as_str()));
        server.stop().await;
    }

    /// LIF-11 and LIF-13: a restarted server keeps its torrents' IDs,
    /// creation times, order, configuration ETags, and recorded metadata;
    /// content URLs keep working, and deletion lasts.
    pub async fn restart() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let multi = catalog::multi_boundary();
        let many = catalog::many_files();
        let media = catalog::media_names();
        let upload = server.upload(&small.metainfo().bytes, None).await.json();
        let paused = server
            .upload(&multi.metainfo().bytes, Some("paused"))
            .await
            .json();
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(many.metainfo().info_hash),
            true,
        );
        let magnet_path = server.create_magnet(&magnet(&many)).await.json()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            !server.get(&magnet_path).await.json()["name"].is_null(),
            "the server records the retrieved metadata"
        );
        let deleted = server.upload(&media.metainfo().bytes, None).await.json();
        let deleted_path = deleted["links"]["self"].as_str().unwrap().to_owned();
        assert_eq!(
            server
                .send(empty(Method::DELETE, &deleted_path))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        let paused_configuration = format!(
            "{}/configuration",
            paused["links"]["self"].as_str().unwrap()
        );
        let etag = server
            .get(&paused_configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let upload_path = upload["links"]["self"].as_str().unwrap().to_owned();
        let content = format!(
            "{}/content",
            files_of(&server, &upload_path).await[0]["links"]["self"]
                .as_str()
                .unwrap()
        );
        let before = server.get("/api/v1/torrents").await.json()["items"].clone();
        assert_eq!(before.as_array().unwrap().len(), 3);

        let mut before = before;
        for item in before.as_array_mut().unwrap() {
            if item["observed_state"] == "downloading" {
                item["observed_state"] = json!("idle");
            }
        }
        // The new engine cannot retrieve the magnet torrent's metadata.
        let server = server.restart().await;
        assert_eq!(
            server.get("/api/v1/torrents").await.json()["items"],
            before,
            "the same torrents, in the same order, with their metadata"
        );
        assert_eq!(
            server.get(&paused_configuration).await.header(header::ETAG),
            Some(etag.as_str())
        );
        assert_eq!(
            server.send(empty(Method::HEAD, &content)).await.status,
            StatusCode::OK
        );
        assert_eq!(
            server.get(&upload_path).await.json()["observed_state"],
            "idle"
        );
        let streamed = server.get(&content).await;
        assert_eq!(streamed.status, StatusCode::OK);
        assert_eq!(
            server.get(&upload_path).await.json()["observed_state"],
            "downloading"
        );
        let size = small.total_size_bytes();
        assert_eq!(streamed.body, expected_bytes(&small, 0, 0, size));
        assert_problem(
            &server.get(&deleted_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let again = server.upload(&media.metainfo().bytes, None).await;
        assert_eq!(again.status, StatusCode::CREATED, "its info hash is free");
        server.stop().await;
    }

    pub async fn failed_stage_cleanup_preserves_torrent_and_listing_validators() {
        for paused in [false, true] {
            let server = TestServer::start().await;
            let spec = catalog::single_small();
            let created = server.upload(&spec.metainfo().bytes, None).await.json();
            let path = created["links"]["self"].as_str().unwrap();
            let cfg = format!("{path}/configuration");
            let server = server.restart().await;
            if paused {
                let current = server.get(&cfg).await;
                let tag = current.header(header::ETAG).unwrap();
                assert_eq!(
                    server
                        .send(merge_patch(&cfg, tag, &json!({"desired_state":"paused"})))
                        .await
                        .status,
                    StatusCode::OK
                );
            }
            let before = server.get(path).await;
            let listing = server.get("/api/v1/torrents").await;
            let config = server.get(&cfg).await;
            let tag = config.header(header::ETAG).unwrap();
            server.engine.fail_next_memory_cleanup();
            server.app.store().fail_writes(true);
            let disk = server
                .send(merge_patch(&cfg, tag, &json!({"storage_mode":"disk"})))
                .await;
            assert_eq!(disk.status, StatusCode::INTERNAL_SERVER_ERROR);
            server.app.store().fail_writes(false);
            for (url, original) in [
                (path, before),
                ("/api/v1/torrents", listing),
                (&cfg, config),
            ] {
                let after = server.get(url).await;
                assert_eq!(after.json(), original.json());
                assert_eq!(after.header(header::ETAG), original.header(header::ETAG));
            }
            server.stop().await;
        }
    }

    pub async fn idle_configuration() {
        empty_content_keeps_torrent_idle().await;
        idle_library_edit_without_engine().await;
        for preload in [false, true] {
            transient_activation_read_failure(preload).await;
            permanent_activation_failure(preload).await;
        }
        for switch_to_disk in [false, true] {
            failed_deferred_resume(switch_to_disk).await;
        }

        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = server.upload(&spec.metainfo().bytes, None).await.json();
        let path = created["links"]["self"].as_str().unwrap();
        let cfg = format!("{path}/configuration");
        let server = server.restart().await;
        let current = server.get(&cfg).await;
        let tag = current.header(header::ETAG).unwrap();
        let patch =
            |tag: &str, state: &str| merge_patch(&cfg, tag, &json!({"desired_state": state}));
        let noop = server.send(patch(tag, "started")).await;
        assert_eq!(noop.header(header::ETAG), Some(tag));
        assert_eq!(server.get(path).await.json()["observed_state"], "idle");

        server.app.store().fail_writes(true);
        let disk = server
            .send(merge_patch(&cfg, tag, &json!({"storage_mode":"disk"})))
            .await;
        assert_eq!(disk.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(server.get(path).await.json()["observed_state"], "idle");
        assert_eq!(server.get(&cfg).await.header(header::ETAG), Some(tag));
        server.app.store().fail_writes(false);

        let paused = server.send(patch(tag, "paused")).await;
        let new_tag = paused.header(header::ETAG).unwrap();
        assert_ne!(new_tag, tag);
        assert_eq!(server.get(path).await.json()["observed_state"], "paused");
        server.app.store().fail_writes(true);
        assert_eq!(
            server.send(patch(new_tag, "started")).await.status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(server.get(path).await.json()["observed_state"], "paused");
        assert_eq!(server.get(&cfg).await.header(header::ETAG), Some(new_tag));
        server.app.store().fail_writes(false);
        assert_eq!(
            server.send(patch(new_tag, "started")).await.status,
            StatusCode::OK
        );
        assert_eq!(
            server.get(path).await.json()["observed_state"],
            "downloading"
        );
        server.stop().await;
    }

    async fn empty_content_keeps_torrent_idle() {
        let mut spec = catalog::multi_boundary();
        let torrplay_fixtures::Layout::MultiFile { files } = &mut spec.layout else {
            unreachable!()
        };
        files[1].size_bytes = 0;
        files[1].path = vec!["empty.mp4".into()];
        let server = TestServer::start().await;
        server.engine.add_fixture(&spec);
        let created = server.upload(&spec.metainfo().bytes, None).await.json();
        let path = created["links"]["self"].as_str().unwrap();
        let engine = torrplay_core::fake::FakeEngine::with_catalog();
        engine.add_fixture(&spec);
        let server = server.restart_with(engine, true).await;
        let files = files_of(&server, path).await;
        let empty = files.iter().find(|file| file["size_bytes"] == 0).unwrap();
        let content = empty["links"]["content"].as_str().unwrap();
        let head = server
            .send(request(Method::HEAD, content).body(Vec::new()).unwrap())
            .await;
        let response = server.get(content).await;
        let range = server
            .send(
                request(Method::GET, content)
                    .header(header::RANGE, "bytes=0-")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        let offline = server.get(content).await;
        server.engine.set_readiness(Readiness::Ready);
        let state = server.get(path).await.json();
        server.stop().await;
        assert_eq!(response.status, StatusCode::OK);
        assert!(response.body.is_empty());
        assert_eq!(response.header(header::CONTENT_LENGTH), Some("0"));
        assert_eq!(response.header(header::ETAG), head.header(header::ETAG));
        assert_eq!(range.status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(range.header(header::CONTENT_RANGE), Some("bytes */0"));
        assert_eq!(offline.status, StatusCode::OK);
        assert_eq!(state["observed_state"], "idle");
    }

    async fn idle_library_edit_without_engine() {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await
            .json();
        let path = created["links"]["self"].as_str().unwrap();
        let cfg = format!("{path}/configuration");
        let server = server.restart().await;
        let current = server.get(&cfg).await;
        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        let edit = server
            .send(merge_patch(
                &cfg,
                current.header(header::ETAG).unwrap(),
                &json!({"title":"Summer Crossing"}),
            ))
            .await;
        assert_eq!(edit.status, StatusCode::OK);
        server.engine.set_readiness(Readiness::Ready);
        assert_eq!(server.get(&cfg).await.json()["title"], "Summer Crossing");
        assert_eq!(server.get(path).await.json()["observed_state"], "idle");
        let file = files_of(&server, path).await[0]["links"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(server.get(&file).await.status, StatusCode::OK);
        server.stop().await;
    }

    async fn permanent_activation_failure(preload: bool) {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await
            .json();
        let path = created["links"]["self"].as_str().unwrap();
        let file = files_of(&server, path).await[0]["links"].clone();
        let server = server.restart().await;
        server.engine.reject_next_activation();
        for request_preload in [preload, !preload] {
            let request = if request_preload {
                json_request(Method::POST, file["preloads"].as_str().unwrap(), &json!({}))
            } else {
                empty(Method::GET, file["content"].as_str().unwrap())
            };
            assert_problem(
                &server.send(request).await,
                StatusCode::CONFLICT,
                "lifecycle-conflict",
            );
            assert_eq!(server.get(path).await.json()["observed_state"], "failed");
        }
        let cfg = format!("{path}/configuration");
        for state in ["paused", "started"] {
            let current = server.get(&cfg).await;
            let response = server
                .send(merge_patch(
                    &cfg,
                    current.header(header::ETAG).unwrap(),
                    &json!({"desired_state":state}),
                ))
                .await;
            assert_eq!(response.status, StatusCode::OK);
        }
        assert_eq!(
            server.get(file["content"].as_str().unwrap()).await.status,
            StatusCode::OK
        );
        server.stop().await;
    }

    async fn transient_activation_read_failure(preload: bool) {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await
            .json();
        let path = created["links"]["self"].as_str().unwrap();
        let file = files_of(&server, path).await[0]["links"].clone();
        let server = server.restart().await;
        let request = || {
            if preload {
                json_request(Method::POST, file["preloads"].as_str().unwrap(), &json!({}))
            } else {
                empty(Method::GET, file["content"].as_str().unwrap())
            }
        };
        server.app.store().fail_reads(true);
        assert_problem(
            &server.send(request()).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        server.app.store().fail_reads(false);
        assert_eq!(server.get(path).await.json()["observed_state"], "idle");
        assert_eq!(
            server.send(request()).await.status,
            if preload {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            }
        );
        server.stop().await;
    }

    async fn failed_deferred_resume(switch_to_disk: bool) {
        let server = TestServer::start().await;
        let created = server
            .upload(&catalog::single_small().metainfo().bytes, None)
            .await
            .json();
        let path = created["links"]["self"].as_str().unwrap();
        let cfg = format!("{path}/configuration");
        let server = server.restart().await;
        let current = server.get(&cfg).await;
        let paused = server
            .send(merge_patch(
                &cfg,
                current.header(header::ETAG).unwrap(),
                &json!({"desired_state": "paused"}),
            ))
            .await;
        server.engine.fail_next_start();
        let mut patch = json!({"desired_state": "started"});
        if switch_to_disk {
            patch["storage_mode"] = json!("disk");
        }
        let response = server
            .send(merge_patch(
                &cfg,
                paused.header(header::ETAG).unwrap(),
                &patch,
            ))
            .await;
        assert_eq!(response.status, StatusCode::OK);
        let current = server.get(&cfg).await;
        assert_eq!(current.json()["storage_mode"], "memory");
        assert_eq!(response.json(), current.json());
        assert_eq!(response.header(header::ETAG), current.header(header::ETAG));
        let failed = server.get(path).await.json();
        assert_eq!(failed["observed_state"], "failed");
        assert_eq!(
            failed["failure"]["detail"],
            "The engine could not apply the requested torrent state."
        );
        let paused = server
            .send(merge_patch(
                &cfg,
                current.header(header::ETAG).unwrap(),
                &json!({"desired_state": "paused"}),
            ))
            .await;
        let resumed = server
            .send(merge_patch(
                &cfg,
                paused.header(header::ETAG).unwrap(),
                &json!({"desired_state": "started"}),
            ))
            .await;
        assert_eq!(resumed.status, StatusCode::OK);
        assert_eq!(
            server.get(path).await.json()["observed_state"],
            "downloading"
        );
        server.stop().await;
    }

    /// LIF-14 and LIF-19: a failed database write is an internal error and
    /// changes nothing, and the change succeeds once writes work again; a
    /// failed read of stored bytes is an internal error.
    pub async fn store_failures() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let created = server.upload(&small.metainfo().bytes, None).await.json();
        let path = created["links"]["self"].as_str().unwrap().to_owned();
        let configuration = format!("{path}/configuration");
        let etag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let listed = || async { server.get("/api/v1/torrents").await.json()["items"].clone() };
        let before = listed().await;

        server.app.store().fail_writes(true);
        let multi = catalog::multi_boundary();
        assert_problem(
            &server.upload(&multi.metainfo().bytes, None).await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        assert_problem(
            &server
                .send(merge_patch(
                    &configuration,
                    &etag,
                    &json!({ "desired_state": "paused" }),
                ))
                .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        assert_problem(
            &server.send(empty(Method::DELETE, &path)).await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        assert_eq!(listed().await, before, "nothing changed");
        assert_eq!(
            server.get(&configuration).await.header(header::ETAG),
            Some(etag.as_str())
        );

        server.app.store().fail_writes(false);
        let paused = server
            .send(merge_patch(
                &configuration,
                &etag,
                &json!({ "desired_state": "paused" }),
            ))
            .await;
        assert_eq!(paused.status, StatusCode::OK);
        let server = server.restart().await;
        assert_eq!(
            server.get(&configuration).await.json()["desired_state"],
            "paused",
            "the change that succeeded was stored"
        );
        assert_eq!(listed_len(&server).await, 1, "the failed creation was not");

        // LIF-19: a failed read of stored bytes is an internal error too.
        let poster = format!("{path}/poster");
        let put = server.send(put_poster(&poster, "image/png", PNG)).await;
        assert_eq!(put.status, StatusCode::CREATED);
        let profile = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "Alex" }),
            ))
            .await
            .json();
        let avatar = format!("{}/avatar", profile["links"]["self"].as_str().unwrap());
        let put = server.send(put_poster(&avatar, "image/png", PNG)).await;
        assert_eq!(put.status, StatusCode::CREATED);
        let metainfo = format!("{path}/metainfo");
        let reads = [
            empty(Method::GET, &poster),
            empty(Method::GET, &avatar),
            empty(Method::GET, &metainfo),
            empty(Method::HEAD, &metainfo),
        ];
        server.app.store().fail_reads(true);
        for read in reads {
            let path = read.uri().to_string();
            let failed = server.send(read).await;
            assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        }
        server.app.store().fail_reads(false);
        for read in [&poster, &avatar, &metainfo] {
            assert_eq!(server.get(read).await.status, StatusCode::OK, "{read}");
        }
        server.stop().await;
    }

    /// LIF-15: until the stored torrents are restored, the server is not
    /// ready and torrent operations are unavailable.
    pub async fn restoring() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let path = server.upload(&small.metainfo().bytes, None).await.json()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        let file = files_of(&server, &path).await[0]["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        let profile = default_profile(&server).await;
        let server = server
            .restart_with(torrplay_core::fake::FakeEngine::with_catalog(), false)
            .await;
        assert_eq!(
            server.get("/readyz").await.status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        for exchange in [
            server.get("/api/v1/torrents").await,
            server.get(&path).await,
            server.get(&format!("{path}/configuration")).await,
            server.get(&format!("{path}/files")).await,
            server.get(&file).await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
        }
        let head = server
            .send(empty(Method::HEAD, &format!("{file}/content")))
            .await;
        assert_eq!(head.status, StatusCode::SERVICE_UNAVAILABLE);
        let metainfo = format!("{path}/metainfo");
        assert_problem(
            &server.get(&metainfo).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        let head = server.send(empty(Method::HEAD, &metainfo)).await;
        assert_eq!(head.status, StatusCode::SERVICE_UNAVAILABLE);
        let poster = format!("{path}/poster");
        for exchange in [
            server.get(&poster).await,
            server.send(put_poster(&poster, "image/png", PNG)).await,
            server.send(empty(Method::DELETE, &poster)).await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
        }
        let head = server.send(empty(Method::HEAD, &poster)).await;
        assert_eq!(head.status, StatusCode::SERVICE_UNAVAILABLE);
        let torrent = path.rsplit('/').next().unwrap();
        let progress = format!("{profile}/torrents/{torrent}/progress");
        let file_id = file.rsplit('/').next().unwrap();
        let entry = format!("{profile}/up-next/upn_aaaaaaaaaaaaaaaaaaaaaaaaaa");
        let estimate = format!(
            "{profile}/title-progress/tmdb-movie-603/estimates/{}/{file_id}",
            "a".repeat(40)
        );
        for exchange in [
            server.get(&estimate).await,
            server
                .send(estimate_request(
                    &estimate,
                    "\"estimate-before\"",
                    &json!({ "position_seconds": 1.0, "duration_seconds": 10.0, "viewed": false }),
                ))
                .await,
            server.get("/api/v1/profiles").await,
            server
                .send(json_request(
                    Method::POST,
                    "/api/v1/profiles",
                    &json!({ "name": "Kim" }),
                ))
                .await,
            server.get(&profile).await,
            server
                .send(merge_patch(
                    &profile,
                    "\"prf-x\"",
                    &json!({ "name": "Kim" }),
                ))
                .await,
            server.send(empty(Method::DELETE, &profile)).await,
            server.get(&format!("{profile}/avatar")).await,
            server
                .send(put_poster(&format!("{profile}/avatar"), "image/png", PNG))
                .await,
            server
                .send(empty(Method::DELETE, &format!("{profile}/avatar")))
                .await,
            server.get(&progress).await,
            server.get(&format!("{progress}/{file_id}")).await,
            server
                .send(put_progress(
                    &format!("{progress}/{file_id}"),
                    1.0,
                    10.0,
                    false,
                ))
                .await,
            server
                .send(empty(Method::DELETE, &format!("{progress}/{file_id}")))
                .await,
            server.get(&format!("{profile}/up-next")).await,
            server.get(&entry).await,
            server.send(empty(Method::DELETE, &entry)).await,
            server.get(&format!("{profile}/title-progress")).await,
            server
                .get(&format!("{profile}/title-progress/tmdb-movie-603"))
                .await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
        }
        let head = server
            .send(empty(Method::HEAD, &format!("{profile}/avatar")))
            .await;
        assert_eq!(head.status, StatusCode::SERVICE_UNAVAILABLE);
        server.finish_restore().await;
        assert_eq!(server.get("/readyz").await.status, StatusCode::OK);
        assert_eq!(server.get(&path).await.status, StatusCode::OK);
        server.stop().await;
    }

    async fn unopened_disk_torrent() -> (TestServer, String, torrplay_core::id::TorrentId) {
        let engine = torrplay_core::fake::FakeEngine::with_catalog();
        engine.set_disk_free_bytes(1);
        refused_disk_torrent(catalog::single_small(), engine).await
    }

    async fn refused_disk_torrent(
        spec: FixtureSpec,
        engine: torrplay_core::fake::FakeEngine,
    ) -> (TestServer, String, torrplay_core::id::TorrentId) {
        let server = TestServer::start().await;
        server.engine.add_fixture(&spec);
        let created = server
            .send(form(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    spec.metainfo().bytes,
                ),
                ("storage_mode", None, b"disk".to_vec()),
            ]))
            .await;
        let id = server.id_of(&created);
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let server = server.restart_with(engine, true).await;
        assert_eq!(server.get(&path).await.json()["observed_state"], "failed");
        assert_eq!(server.engine.storage_mode(&id), None);
        (server, path, id)
    }

    pub async fn switch_disk_to_memory_without_free_space() {
        let (server, path, id) = unopened_disk_torrent().await;
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        let tag = config.header(header::ETAG).unwrap();
        let failure = server.get(&path).await.json()["failure"].clone();
        for state in ["paused", "started"] {
            assert_problem(
                &server
                    .send(merge_patch(
                        &configuration,
                        tag,
                        &json!({ "desired_state": state }),
                    ))
                    .await,
                StatusCode::CONFLICT,
                "lifecycle-conflict",
            );
            assert_eq!(server.get(&path).await.json()["failure"], failure);
            assert_eq!(
                server.get(&configuration).await.header(header::ETAG),
                Some(tag)
            );
        }
        let response = server
            .send(merge_patch(
                &configuration,
                tag,
                &json!({ "storage_mode": "memory" }),
            ))
            .await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.json()["desired_state"], "started");
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["storage_mode"], "memory");
        assert_eq!(torrent["failure"], Value::Null);
        assert_eq!(torrent["storage_transition"], Value::Null);
        assert_eq!(server.engine.storage_mode(&id), Some(StorageMode::Memory));
        server.stop().await;
    }

    pub async fn disk_to_memory_requires_a_space_refusal() {
        let spec = catalog::single_small();
        let (server, path, id) =
            refused_disk_torrent(spec.clone(), torrplay_core::fake::FakeEngine::new()).await;
        // Even if the engine now accepts the source, this was not a disk space refusal.
        server.engine.add_fixture(&spec);
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        let tag = config.header(header::ETAG).unwrap();
        assert_problem(
            &server
                .send(merge_patch(
                    &configuration,
                    tag,
                    &json!({ "storage_mode": "memory" }),
                ))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        assert_eq!(
            server.get(&configuration).await.header(header::ETAG),
            Some(tag)
        );
        assert_eq!(server.engine.storage_mode(&id), None);
        server.stop().await;
    }

    pub async fn disk_to_memory_retries_after_growing_the_cache() {
        let engine = torrplay_core::fake::FakeEngine::with_catalog();
        let spec = catalog::oversized_piece();
        engine.add_fixture(&spec);
        engine.set_disk_free_bytes(1);
        let (server, path, id) = refused_disk_torrent(spec, engine).await;
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        let tag = config.header(header::ETAG).unwrap();
        let switch = || merge_patch(&configuration, tag, &json!({ "storage_mode": "memory" }));
        let before = server.get(&path).await.json();
        let resize = async |capacity: u64| {
            let settings = server.get("/api/v1/settings").await;
            let updated = server
                .send(merge_patch(
                    "/api/v1/settings",
                    settings.header(header::ETAG).unwrap(),
                    &json!({ "cache_capacity_bytes": capacity }),
                ))
                .await;
            assert_eq!(updated.status, StatusCode::OK);
        };
        resize(8 << 20).await;
        assert_problem(
            &server.send(switch()).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported-torrent",
        );
        assert_eq!(server.engine.storage_mode(&id), None);
        assert_eq!(
            server.get(&configuration).await.header(header::ETAG),
            Some(tag)
        );
        assert_eq!(server.get(&path).await.json(), before);

        resize(64 << 20).await;
        assert_eq!(server.send(switch()).await.status, StatusCode::OK);
        assert_eq!(server.engine.storage_mode(&id), Some(StorageMode::Memory));
        server.stop().await;
    }

    async fn failed_memory_rollback() -> (TestServer, String, torrplay_core::id::TorrentId) {
        let (server, path, id) = unopened_disk_torrent().await;
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        server.app.store().fail_writes(true);
        server.engine.fail_removal(true);
        assert_problem(
            &server
                .send(merge_patch(
                    &configuration,
                    config.header(header::ETAG).unwrap(),
                    &json!({ "storage_mode": "memory" }),
                ))
                .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        server.app.store().fail_writes(false);
        server.engine.fail_removal(false);
        assert_eq!(
            server.engine.desired_state(&id),
            Some(torrplay_core::lifecycle::DesiredState::Paused)
        );
        assert_eq!(server.engine.storage_mode(&id), Some(StorageMode::Memory));
        assert_eq!(server.get(&path).await.json()["observed_state"], "failed");
        (server, path, id)
    }

    pub async fn disk_to_memory_cleanup_without_another_patch() {
        let (server, path, id) = failed_memory_rollback().await;
        // The first tick is immediate, as it is at application startup.
        let sweep = server.app.spawn_retention();
        let cleaned = tokio::time::timeout(Duration::from_secs(3), async {
            while server.engine.storage_mode(&id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        sweep.abort();
        assert!(sweep.await.unwrap_err().is_cancelled());
        let torrent = server.get(&path).await.json();
        server.stop().await;
        cleaned.expect("cleanup must not require another PATCH");
        assert_eq!(torrent["storage_mode"], "disk");
        assert_eq!(torrent["observed_state"], "failed");
    }

    pub async fn retry_disk_to_memory_after_failed_cleanup() {
        use torrplay_core::lifecycle::DesiredState;
        let (server, path, id) = failed_memory_rollback().await;
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        let response = server
            .send(merge_patch(
                &configuration,
                config.header(header::ETAG).unwrap(),
                &json!({ "storage_mode": "memory" }),
            ))
            .await;
        assert_eq!(response.status, StatusCode::OK);
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["storage_mode"], "memory");
        assert_eq!(torrent["failure"], Value::Null);
        assert_eq!(
            server.engine.desired_state(&id),
            Some(DesiredState::Started)
        );
        server.stop().await;
    }

    pub async fn retry_disk_to_memory_after_failed_read() {
        let logs = LogCapture::start();
        let (server, path, id) = unopened_disk_torrent().await;
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        let tag = config.header(header::ETAG).unwrap();
        let before = server.get(&path).await.json();
        let switch = || merge_patch(&configuration, tag, &json!({ "storage_mode": "memory" }));
        server.app.store().fail_reads(true);
        let failure = server.send(switch()).await;
        server.app.store().fail_reads(false);
        assert_problem(
            &failure,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        assert_eq!(server.engine.storage_mode(&id), None);
        assert_eq!(
            server.get(&configuration).await.header(header::ETAG),
            Some(tag)
        );
        assert_eq!(server.get(&path).await.json(), before);
        assert_eq!(server.send(switch()).await.status, StatusCode::OK);
        server.stop().await;
        assert!(logs.text().contains("could not read stored metainfo"));
    }

    pub async fn retry_disk_to_memory_after_failed_write() {
        let logs = LogCapture::start();
        let (server, path, id) = unopened_disk_torrent().await;
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        let tag = config.header(header::ETAG).unwrap();
        server.app.store().fail_writes(true);
        assert_problem(
            &server
                .send(merge_patch(
                    &configuration,
                    tag,
                    &json!({ "storage_mode": "memory" }),
                ))
                .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        server.app.store().fail_writes(false);
        assert!(logs.text().contains("a change could not be stored"));
        assert!(!logs.text().contains("could not read stored metainfo"));
        assert_eq!(server.engine.storage_mode(&id), None);
        assert_eq!(
            server
                .get(&configuration)
                .await
                .header(header::ETAG)
                .unwrap(),
            tag
        );
        let recovered = server
            .send(merge_patch(
                &configuration,
                tag,
                &json!({ "storage_mode": "memory", "desired_state": "paused", "title": "Recovered" }),
            ))
            .await;
        assert_eq!(recovered.status, StatusCode::OK);
        let updated_tag = recovered.header(header::ETAG).unwrap();
        assert_ne!(updated_tag, tag);
        assert_eq!(server.engine.storage_mode(&id), Some(StorageMode::Memory));
        assert_eq!(
            server.engine.desired_state(&id),
            Some(torrplay_core::lifecycle::DesiredState::Paused)
        );
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["observed_state"], "paused");
        assert_eq!(torrent["failure"], Value::Null);
        assert_eq!(torrent["storage_mode"], "memory");
        let server = server.restart().await;
        let saved = server.get(&configuration).await;
        assert_eq!(saved.header(header::ETAG), Some(updated_tag));
        assert_eq!(saved.json(), recovered.json());
        assert_eq!(saved.json()["storage_mode"], "memory");
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["storage_mode"], "memory");
        assert_eq!(torrent["title"], "Recovered");
        assert_eq!(torrent["observed_state"], "paused");
        assert_eq!(
            server.get(&format!("{path}/metainfo")).await.body,
            catalog::single_small().metainfo().bytes
        );
        server.stop().await;
    }

    /// LIF-16: a rejected source blocks content and desired state changes
    /// but still allows library edits and deletion.
    pub async fn refused_on_restore() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let created = server.upload(&small.metainfo().bytes, None).await.json();
        let path = created["links"]["self"].as_str().unwrap().to_owned();
        let content = format!(
            "{}/content",
            files_of(&server, &path).await[0]["links"]["self"]
                .as_str()
                .unwrap()
        );
        // An engine without the fixture rejects its torrent file.
        let server = server
            .restart_with(torrplay_core::fake::FakeEngine::new(), true)
            .await;
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["observed_state"], "failed");
        assert!(torrent["failure"]["detail"].is_string());
        assert_problem(
            &server.get(&content).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let configuration = format!("{path}/configuration");
        let etag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        assert_problem(
            &server
                .send(merge_patch(
                    &configuration,
                    &etag,
                    &json!({ "desired_state": "paused" }),
                ))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let retitled = server
            .send(merge_patch(
                &configuration,
                &etag,
                &json!({ "title": "Kept" }),
            ))
            .await;
        assert_eq!(
            retitled.status,
            StatusCode::OK,
            "library members need no engine"
        );
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(listed_len(&server).await, 0);
        server.stop().await;
    }

    /// TMP-05: grace records make room before idle torrents.
    pub async fn capacity_prefers_grace_over_an_idle_torrent() {
        let server = TestServer::start().await;
        let settings = server.get("/api/v1/settings").await;
        let limited = server
            .send(merge_patch(
                "/api/v1/settings",
                settings.header(header::ETAG).unwrap(),
                &json!({ "temporary_torrent_limit": 2 }),
            ))
            .await;
        assert_eq!(limited.status, StatusCode::OK);

        let upload = |spec: FixtureSpec| {
            form(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    spec.metainfo().bytes,
                ),
                ("retention", None, b"temporary".to_vec()),
            ])
        };
        let candidate = server.send(upload(catalog::multi_boundary())).await;
        assert_eq!(candidate.status, StatusCode::CREATED);
        let grace_path = candidate.header(header::LOCATION).unwrap();
        server.advance_clock(Duration::from_secs(601));
        server.app.expire_temporaries().await;
        assert_eq!(
            server.get(grace_path).await.json()["observed_state"],
            "in_grace"
        );

        let spec = film();
        server.engine.add_fixture(&spec);
        let idle = server.send(upload(spec)).await;
        assert_eq!(idle.status, StatusCode::CREATED);
        let idle_path = idle.header(header::LOCATION).unwrap();
        assert_eq!(
            server.get(idle_path).await.json()["observed_state"],
            "downloading"
        );

        let added = server.send(upload(catalog::single_small())).await;
        assert_eq!(added.status, StatusCode::CREATED);
        assert_problem(
            &server.get(grace_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_eq!(server.get(idle_path).await.status, StatusCode::OK);
        server.stop().await;
    }

    pub async fn rejected_temporary_upload_keeps_the_grace_torrent() {
        let server = TestServer::start().await;
        let settings = server.get("/api/v1/settings").await;
        let limited = server
            .send(merge_patch(
                "/api/v1/settings",
                settings.header(header::ETAG).unwrap(),
                &json!({ "temporary_torrent_limit": 1, "cache_capacity_bytes": 16 << 20 }),
            ))
            .await;
        assert_eq!(limited.status, StatusCode::OK);
        let spec = catalog::single_small();
        let created = create_temporary(&server, &spec).await;
        let path = created.header(header::LOCATION).unwrap();
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
            true,
        );
        assert_eq!(server.get(path).await.status, StatusCode::OK);
        server.advance_clock(Duration::from_secs(601));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(path).await.json()["observed_state"], "in_grace");

        let oversized = FixtureSpec {
            piece_length: 32 << 20,
            ..catalog::multi_boundary()
        };
        server.engine.add_fixture(&oversized);
        let refused = server
            .send(form(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    oversized.metainfo().bytes,
                ),
                ("retention", None, b"temporary".to_vec()),
            ]))
            .await;
        assert_problem(
            &refused,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported-torrent",
        );
        assert_eq!(server.get(path).await.json()["observed_state"], "in_grace");
        server.stop().await;
    }

    pub async fn failed_grace_promotion_blocks_disk_until_restart() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        let created = create_temporary(&server, &spec).await;
        let path = created.header(header::LOCATION).unwrap();
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
            true,
        );
        assert_eq!(server.get(path).await.status, StatusCode::OK);
        server.advance_clock(Duration::from_secs(601));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(path).await.json()["observed_state"], "in_grace");

        let id =
            torrplay_core::id::TorrentId::from_stored(path.rsplit('/').next().unwrap()).unwrap();
        server
            .engine
            .inject_failure(&id, "the paused registration failed")
            .unwrap();
        let configuration = format!("{path}/configuration");
        let patch = |value| merge_patch(&configuration, "*", &value);
        let promoted = server
            .send(patch(
                json!({"retention":"persisted","storage_mode":"disk"}),
            ))
            .await;
        assert_eq!(promoted.status, StatusCode::OK);
        let failed = server.get(path).await.json();
        assert_eq!(failed["retention"], "persisted");
        assert_eq!(failed["observed_state"], "failed");
        assert_eq!(failed["storage_mode"], "memory");
        assert_problem(
            &server.send(patch(json!({"storage_mode":"disk"}))).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );

        for desired in ["paused", "started"] {
            assert_eq!(
                server
                    .send(patch(json!({"desired_state":desired})))
                    .await
                    .status,
                StatusCode::OK,
            );
        }
        assert_ne!(server.get(path).await.json()["observed_state"], "failed");
        assert_eq!(
            server
                .send(patch(json!({"storage_mode":"disk"})))
                .await
                .status,
            StatusCode::OK
        );
        server.stop().await;
    }

    /// TMP-14 through TMP-16: admission resumes the same URL, and the
    /// retention sweep keeps the deadline captured when grace started.
    pub async fn temporary_torrent_grace() {
        let server = TestServer::start().await;
        let spec = catalog::single_small();
        server.engine.add_fixture(&spec);
        let created = create_temporary(&server, &spec).await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
            true,
        );
        let files = files_of(&server, &path).await;
        let content = files[0]["links"]["content"].as_str().unwrap();
        let configuration = format!("{path}/configuration");
        let config = server.get(&configuration).await;
        let read = || with_header(Method::GET, content, header::RANGE, "bytes=0-31");
        let played = server.send(read()).await;
        assert_eq!(played.status, StatusCode::PARTIAL_CONTENT);
        let tag = played.header(header::ETAG).unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(30)).await;
        server.advance_clock(Duration::from_secs(601));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(&path).await.json()["observed_state"], "in_grace");
        assert_eq!(
            server.get(&configuration).await.header(header::ETAG),
            config.header(header::ETAG),
        );
        assert_eq!(
            server.send(empty(Method::HEAD, content)).await.status,
            StatusCode::OK
        );
        assert_eq!(
            server
                .send(with_header(
                    Method::GET,
                    content,
                    header::IF_NONE_MATCH,
                    &tag
                ))
                .await
                .status,
            StatusCode::NOT_MODIFIED,
        );
        assert_eq!(
            server
                .send(with_header(
                    Method::GET,
                    content,
                    header::RANGE,
                    "bytes=9999999999-"
                ))
                .await
                .status,
            StatusCode::RANGE_NOT_SATISFIABLE,
        );
        let paused = server
            .send(merge_patch(
                &configuration,
                config.header(header::ETAG).unwrap(),
                &json!({"desired_state":"paused"}),
            ))
            .await;
        assert_eq!(paused.status, StatusCode::OK);
        assert_eq!(
            server.send(empty(Method::HEAD, content)).await.status,
            StatusCode::OK,
            "HEAD uses retained metadata even when GET is paused",
        );
        assert_problem(
            &server.send(read()).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let started = server
            .send(merge_patch(
                &configuration,
                paused.header(header::ETAG).unwrap(),
                &json!({"desired_state":"started"}),
            ))
            .await;
        assert_eq!(started.status, StatusCode::OK);
        assert_eq!(server.get(&path).await.json()["observed_state"], "in_grace");
        let reopened = server.send(read()).await;
        assert_eq!(reopened.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(reopened.body, played.body);
        assert_eq!(
            server.get(&path).await.json()["observed_state"],
            "downloading"
        );

        tokio::time::sleep(Duration::from_millis(30)).await;
        server.advance_clock(Duration::from_secs(601));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(&path).await.json()["observed_state"], "in_grace");
        let settings = "/api/v1/settings";
        let original = server.get(settings).await;
        let updated = server
            .send(merge_patch(
                settings,
                original.header(header::ETAG).unwrap(),
                &json!({"temporary_torrent_grace_seconds":0}),
            ))
            .await;
        assert_eq!(updated.json()["temporary_torrent_grace_seconds"], 0);
        server.advance_clock(Duration::from_secs(1799));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(&path).await.json()["observed_state"], "in_grace");
        server.advance_clock(Duration::from_secs(1));
        server.app.expire_temporaries().await;
        assert_problem(&server.get(&path).await, StatusCode::NOT_FOUND, "not-found");

        let created = create_temporary(&server, &spec).await;
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        server.advance_clock(Duration::from_secs(601));
        server.app.expire_temporaries().await;
        assert_problem(&server.get(&path).await, StatusCode::NOT_FOUND, "not-found");
        server.stop().await;
    }

    /// TMP-01 to TMP-07: a temporary torrent plays, stays out of the
    /// listing, refuses what only persisted torrents keep, expires once
    /// unwatched, makes room for another, and becomes persisted.
    pub async fn temporary_torrents() {
        let server = TestServer::start().await;
        let torrents = "/api/v1/torrents";
        let etag = |exchange: &Exchange| exchange.header(header::ETAG).unwrap().to_owned();
        let retrievable = |server: &TestServer, spec: &FixtureSpec| {
            server.engine.set_metadata_retrievable(
                torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
                true,
            );
        };

        // TMP-03: a temporary torrent cannot use disk storage.
        let small = catalog::single_small();
        let refused = server
            .send_unchecked(json_request(
                Method::POST,
                torrents,
                &json!({
                    "magnet_uri": magnet(&small),
                    "retention": "temporary",
                    "storage_mode": "disk",
                    "title": "Kept",
                }),
            ))
            .await;
        assert_problem(
            &refused,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&refused, "pointer"), ["/storage_mode"]);

        // TMP-01: it plays like any torrent.
        let created = create_temporary(&server, &small).await;
        assert_eq!(created.json()["retention"], "temporary");
        let path = created.json()["links"]["self"].as_str().unwrap().to_owned();
        retrievable(&server, &small);
        assert_eq!(server.get(&path).await.json()["name"], "single-small.bin");
        let configuration = server.get(&format!("{path}/configuration")).await;
        assert_eq!(configuration.json()["retention"], "temporary");
        let file_id = files_of(&server, &path).await[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let content = format!("{path}/files/{file_id}/content");
        assert_eq!(server.get(&content).await.status, StatusCode::OK);

        // TMP-02: listed only on request.
        let persisted = server.create_magnet(&magnet(&catalog::media_names())).await;
        let persisted_path = persisted.json()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        for (query, total) in [("", 1), ("?retention=temporary", 1), ("?retention=any", 2)] {
            let page = server.get(&format!("{torrents}{query}")).await.json();
            assert_eq!(page["total_count"], total, "{query}");
            assert_eq!(page["facets"]["total_count"], total, "{query}");
        }
        assert_eq!(
            server.get(torrents).await.json()["items"][0]["retention"],
            "persisted"
        );

        // TMP-03: it cannot switch to disk while temporary.
        let config_path = format!("{path}/configuration");
        let tag = etag(&configuration);
        assert_problem(
            &server
                .send(merge_patch(
                    &config_path,
                    &tag,
                    &json!({ "storage_mode": "disk" }),
                ))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let persisted_configuration = format!("{persisted_path}/configuration");
        let persisted_tag = etag(&server.get(&persisted_configuration).await);
        let demoted = server
            .send(merge_patch(
                &persisted_configuration,
                &persisted_tag,
                &json!({ "retention": "temporary" }),
            ))
            .await;
        assert_problem(
            &demoted,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&demoted, "pointer"), ["/retention"]);

        // TMP-04: idle time counts from the last stream.
        server.advance_clock(Duration::from_secs(500));
        assert_eq!(server.get(&content).await.status, StatusCode::OK);
        server.advance_clock(Duration::from_secs(200));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(&path).await.status, StatusCode::OK);
        server.advance_clock(Duration::from_secs(450));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(&path).await.json()["observed_state"], "in_grace");
        server.advance_clock(Duration::from_secs(1800));
        server.app.expire_temporaries().await;
        assert_problem(&server.get(&path).await, StatusCode::NOT_FOUND, "not-found");
        assert_eq!(server.get(&persisted_path).await.status, StatusCode::OK);

        // A stream in progress keeps it however long it lasts.
        let streamed = large("temporary-stream", 51);
        server.engine.add_fixture(&streamed);
        let watched = create_temporary(&server, &streamed).await;
        let watched_path = watched.json()["links"]["self"].as_str().unwrap().to_owned();
        retrievable(&server, &streamed);
        let watched_file = files_of(&server, &watched_path).await[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let stream = server
            .open_stream(&format!("{watched_path}/files/{watched_file}/content"))
            .await;
        server.advance_clock(Duration::from_secs(10_000));
        server.app.expire_temporaries().await;
        assert_eq!(server.get(&watched_path).await.status, StatusCode::OK);

        // TMP-05: with no grace records, the one idle longest makes room,
        // unless every torrent is streaming.
        let settings = server.get("/api/v1/settings").await;
        let limited = server
            .send(merge_patch(
                "/api/v1/settings",
                &etag(&settings),
                &json!({ "temporary_torrent_limit": 2 }),
            ))
            .await;
        assert_eq!(limited.status, StatusCode::OK);
        let idle = create_temporary(&server, &catalog::multi_boundary()).await;
        let idle_path = idle.json()["links"]["self"].as_str().unwrap().to_owned();
        server.advance_clock(Duration::from_secs(1));
        let newer = create_temporary(&server, &catalog::many_files()).await;
        assert_eq!(newer.status, StatusCode::CREATED);
        assert_problem(
            &server.get(&idle_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let newer_path = newer.json()["links"]["self"].as_str().unwrap().to_owned();
        let other = large("temporary-other", 52);
        server.engine.add_fixture(&other);
        let other_file = {
            retrievable(&server, &other);
            let other_created = create_temporary(&server, &other).await;
            assert_eq!(other_created.status, StatusCode::CREATED, "newer made room");
            let other_path = other_created.json()["links"]["self"]
                .as_str()
                .unwrap()
                .to_owned();
            let file = files_of(&server, &other_path).await[0]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            format!("{other_path}/files/{file}/content")
        };
        assert_problem(
            &server.get(&newer_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let second_stream = server.open_stream(&other_file).await;
        let full = create_temporary(&server, &catalog::single_small()).await;
        assert_problem(&full, StatusCode::CONFLICT, "too-many-temporary-torrents");
        drop((stream, second_stream));

        // TMP-06: persisting keeps it, with library members set at once.
        let watched_configuration = format!("{watched_path}/configuration");
        let watched_tag = etag(&server.get(&watched_configuration).await);
        let kept = server
            .send(merge_patch(
                &watched_configuration,
                &watched_tag,
                &json!({ "retention": "persisted", "title": "Kept" }),
            ))
            .await;
        assert_eq!(kept.status, StatusCode::OK);
        assert_eq!(kept.json()["retention"], "persisted");
        assert_eq!(kept.json()["title"], "Kept");

        // TMP-07: a restart forgets the temporary torrent, not the kept one.
        let forgotten_path = other_file.split("/files/").next().unwrap().to_owned();
        let server = server.restart().await;
        assert_problem(
            &server.get(&forgotten_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let restored = server.get(&watched_path).await.json();
        assert_eq!(restored["retention"], "persisted");
        assert_eq!(restored["title"], "Kept");
        server.stop().await;
    }

    /// TMP-13: artwork and library fields stay with the torrent when promoted.
    pub async fn temporary_artwork() {
        let server = TestServer::start().await;
        let created = server
            .send(json_request(
                Method::POST,
                "/api/v1/torrents",
                &json!({
                    "magnet_uri": magnet(&catalog::single_small()),
                    "retention": "temporary",
                    "title": "Harbor Lights",
                    "kind": "movie",
                    "year": 2024,
                    "genres": ["Drama"],
                }),
            ))
            .await;
        assert_eq!(created.status, StatusCode::CREATED);
        let torrent = created.json();
        let path = torrent["links"]["self"].as_str().unwrap();
        let configuration = format!("{path}/configuration");
        let poster = format!("{path}/poster");
        let conditional_upload = |media_type: &str, bytes: &[u8], condition: &str| {
            let mut upload = put_poster(&poster, media_type, bytes);
            upload
                .headers_mut()
                .insert(header::IF_NONE_MATCH, condition.parse().unwrap());
            upload
        };
        let initial = server.get(&configuration).await;
        let edited = server
            .send(merge_patch(
                &configuration,
                initial.header(header::ETAG).unwrap(),
                &json!({"description": "An overnight ferry."}),
            ))
            .await;
        assert_eq!(edited.status, StatusCode::OK);
        let tag = edited.header(header::ETAG).unwrap();

        assert_problem(
            &server
                .send_unchecked(conditional_upload("image/jpeg", JPEG, "bad-tag"))
                .await,
            StatusCode::BAD_REQUEST,
            "malformed-request",
        );
        let first = server
            .send(conditional_upload("image/jpeg", JPEG, "*"))
            .await;
        assert_eq!(first.status, StatusCode::CREATED);
        assert_eq!(
            server.send(empty(Method::DELETE, &poster)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(server.get(&poster).await.status, StatusCode::NOT_FOUND);
        let uploaded = server.send(put_poster(&poster, "image/png", PNG)).await;
        assert_eq!(uploaded.status, StatusCode::CREATED);
        let image_tag = uploaded.header(header::ETAG).unwrap();
        assert_problem(
            &server
                .send(conditional_upload(
                    "image/jpeg",
                    JPEG,
                    &format!("W/{image_tag}"),
                ))
                .await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        let listed = server
            .get("/api/v1/torrents?retention=temporary")
            .await
            .json();
        assert_eq!(listed["items"][0]["title"], "Harbor Lights");
        assert_eq!(listed["items"][0]["poster"]["media_type"], "image/png");
        assert_eq!(server.get(&poster).await.body, PNG);
        assert_eq!(listed_len(&server).await, 0);

        server.app.store().fail_writes(true);
        let keep = json!({ "retention": "persisted" });
        assert_eq!(
            server
                .send(merge_patch(&configuration, tag, &keep))
                .await
                .status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            server.get(&configuration).await.json()["retention"],
            "temporary"
        );
        assert_eq!(server.get(&poster).await.body, PNG);
        server.app.store().fail_writes(false);
        assert_eq!(
            server
                .send(merge_patch(&configuration, tag, &keep))
                .await
                .status,
            StatusCode::OK
        );

        assert_problem(
            &server
                .send(conditional_upload("image/jpeg", JPEG, "*"))
                .await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );

        let server = server.restart().await;
        let restored = server.get(path).await.json();
        assert_eq!(restored["id"], torrent["id"]);
        assert_eq!(restored["retention"], "persisted");
        assert_eq!(restored["title"], "Harbor Lights");
        assert_eq!(restored["year"], 2024);
        assert_eq!(restored["genres"], json!(["Drama"]));
        assert_eq!(restored["description"], "An overnight ferry.");
        let served = server.get(&poster).await;
        assert_eq!(served.body, PNG);
        assert_eq!(served.header(header::ETAG), Some(image_tag));
        server.stop().await;
    }

    pub async fn disconnected_settings_write_finishes_engine_updates() {
        use tower::ServiceExt;

        let server = TestServer::start().await;
        let path = "/api/v1/settings";
        let current = server.get(path).await;
        let tracker = "https://tracker.example/announce";
        let patch = json!({"dht_enabled": false, "cache_capacity_bytes": 536870912,
            "additional_trackers": [tracker]});
        let request = merge_patch(path, current.header(header::ETAG).unwrap(), &patch)
            .map(axum::body::Body::from);
        let (entered, resume) = server.engine.hold_next_dht_change();
        {
            let router = torrplay_server::router(server.app.clone());
            let mut handler = Box::pin(router.oneshot(local_api_request(request)));
            tokio::select! {
                _ = &mut handler => panic!("settings finished before DHT shutdown"),
                result = tokio::time::timeout(Duration::from_secs(5), entered) => result.unwrap().unwrap(),
            }
        }
        resume
            .send(())
            .expect("the service still owns DHT shutdown");
        // A no-op write waits behind the accepted change without reapplying it.
        let saved = server.send(merge_patch(path, "*", &patch)).await;
        assert_eq!(saved.status, StatusCode::OK);
        assert_eq!(saved.json()["cache_capacity_bytes"], 536870912);
        assert!(!server.engine.dht_enabled());
        assert_eq!(server.engine.settings().cache_capacity_bytes, 536870912);
        assert_eq!(server.engine.additional_trackers(), [tracker]);
        server.stop().await;
    }

    pub async fn cache_shrink_stages_only_capacity_until_the_write_succeeds() {
        use torrplay_core::engine::{DhtState, Engine};
        let server = TestServer::start_mobile(Duration::from_secs(30)).await;
        let path = "/api/v1/settings";
        let first = server.get(path).await;
        let tag = first.header(header::ETAG).unwrap();
        let previous = server.engine.settings();
        let capacity = previous.cache_capacity_bytes / 2;
        let change = json!({"cache_capacity_bytes": capacity, "dht_enabled": true,
            "idle_reader_timeout_seconds": 0, "background_downloads_enabled": false});
        server.engine.replace_dht(DhtState::Deferred).await.unwrap();
        for failure in ["bind", "store", "none"] {
            if failure == "bind" {
                server.engine.fail_next_dht_bind();
            }
            server.app.store().fail_writes(failure == "store");
            let (entered, resume) = server.engine.hold_next_dht_change();
            let write = server.send(merge_patch(path, tag, &change));
            tokio::pin!(write);
            tokio::select! {
                _ = &mut write => panic!("settings returned before DHT binding"),
                result = tokio::time::timeout(Duration::from_secs(5), entered) => result.unwrap().unwrap(),
            }
            let staged = server.engine.settings();
            resume.send(()).unwrap();
            let response = write.await;
            assert_eq!(
                staged,
                torrplay_core::settings::Settings {
                    cache_capacity_bytes: capacity,
                    ..previous
                }
            );
            if failure == "none" {
                assert_eq!(response.status, StatusCode::OK);
                let current = server.engine.settings();
                assert_eq!(current.cache_capacity_bytes, capacity);
                assert!(current.idle_reader_timeout.is_zero());
                assert!(!current.background_downloads_enabled);
                assert!(server.engine.dht_enabled());
            } else {
                assert_problem(
                    &response,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal-error",
                );
                assert_eq!(server.get(path).await.header(header::ETAG), Some(tag));
                assert_eq!(server.engine.settings(), previous);
                assert!(!server.engine.dht_enabled());
            }
        }
        server.stop().await;
    }

    pub async fn android_retries_requested_dht_after_a_bind_failure() {
        use torrplay_core::engine::Engine;
        let server = TestServer::start_mobile(Duration::from_secs(30)).await;
        let path = "/api/v1/settings";
        let tag = |response: &Exchange| response.header(header::ETAG).unwrap().to_owned();
        let first = tag(&server.get(path).await);
        let enable = json!({"dht_enabled": true});
        use torrplay_core::engine::DhtState;
        server.engine.replace_dht(DhtState::Deferred).await.unwrap();
        server.engine.set_longest_piece(16 << 20);
        let small = json!({"dht_enabled": true, "cache_capacity_bytes": 8 << 20});
        let refused = server.send(merge_patch(path, &first, &small)).await;
        assert_problem(
            &refused,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert!(!server.engine.dht_enabled());
        server.app.store().fail_writes(true);
        for requested in [true, false] {
            let mixed = json!({"dht_enabled": requested, "log_level": "warn"});
            let failed = server.send(merge_patch(path, &first, &mixed)).await;
            assert_problem(&failed, StatusCode::INTERNAL_SERVER_ERROR, "internal-error");
            assert!(!server.engine.dht_enabled());
            assert_eq!(
                server.engine.replace_dht(DhtState::Deferred).await.unwrap(),
                DhtState::Deferred
            );
        }
        server.app.store().fail_writes(false);
        server.engine.fail_next_dht_bind();
        let failed = server.send(merge_patch(path, &first, &enable)).await;
        assert_problem(&failed, StatusCode::INTERNAL_SERVER_ERROR, "internal-error");
        assert_eq!(tag(&server.get(path).await), first);
        assert!(!server.engine.dht_enabled());
        let stored = server.send(merge_patch(path, &first, &enable)).await;
        assert_eq!(stored.status, StatusCode::OK);
        assert!(server.engine.dht_enabled());
        server.engine.set_dht(false).await.unwrap();
        let repeated = server.send(merge_patch(path, &tag(&stored), &enable)).await;
        assert_eq!(repeated.status, StatusCode::OK);
        assert_eq!(tag(&repeated), tag(&stored));
        assert!(server.engine.dht_enabled());
        server.engine.fail_next_dht_bind();
        server.app.store().fail_writes(true);
        let disable = json!({"dht_enabled": false});
        let failed = server
            .send(merge_patch(path, &tag(&stored), &disable))
            .await;
        assert_problem(&failed, StatusCode::INTERNAL_SERVER_ERROR, "internal-error");
        server.app.store().fail_writes(false);
        assert!(server.engine.dht_enabled());
        assert_eq!(tag(&server.get(path).await), tag(&stored));
        server.stop().await;
    }

    /// SET-10, SET-11, and SET-12: the DLNA name, DHT, and log level
    /// settings validate, reach the engine and the application's tasks, and
    /// yield to command-line overrides for one run.
    pub async fn named_dht_and_log_settings() {
        let server = TestServer::start().await;
        let path = "/api/v1/settings";
        let tag = |exchange: &Exchange| exchange.header(header::ETAG).unwrap().to_owned();
        let first = tag(&server.get(path).await);
        assert!(server.engine.dht_enabled());

        let invalid = server
            .send_unchecked(merge_patch(
                path,
                &first,
                &json!({ "dlna_name": 7, "dht_enabled": "no", "log_level": "verbose" }),
            ))
            .await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        let mut pointers = errors(&invalid, "pointer");
        pointers.sort();
        assert_eq!(pointers, ["/dht_enabled", "/dlna_name", "/log_level"]);
        for name in ["", "Living\nroom", &"x".repeat(65)] {
            let invalid = server
                .send_unchecked(merge_patch(path, &first, &json!({ "dlna_name": name })))
                .await;
            assert_problem(
                &invalid,
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation-failed",
            );
            assert_eq!(errors(&invalid, "pointer"), ["/dlna_name"], "{name:?}");
        }

        let mut levels = server.app.log_level();
        let mut media_server = server.app.media_server_setting();
        let changed = server
            .send(merge_patch(
                path,
                &first,
                &json!({
                    "dlna_name": "Кино: living room",
                    "dht_enabled": false,
                    "log_level": "debug",
                }),
            ))
            .await;
        assert_eq!(changed.status, StatusCode::OK);
        let body = changed.json();
        assert_eq!(body["dlna_name"], "Кино: living room");
        assert_eq!(body["dht_enabled"], false);
        assert_eq!(body["log_level"], "debug");
        assert_eq!(body["overrides"], json!({}));
        assert!(
            !server.engine.dht_enabled(),
            "turning the DHT off applies at once"
        );
        assert!(levels.has_changed().unwrap());
        assert_eq!(*levels.borrow_and_update(), LogLevel::Debug);
        assert!(media_server.has_changed().unwrap());
        assert_eq!(media_server.borrow_and_update().name, "Кино: living room");

        let reset = server
            .send(merge_patch(
                path,
                &tag(&changed),
                &json!({ "dht_enabled": null }),
            ))
            .await;
        assert_eq!(reset.json()["dht_enabled"], true);
        assert!(server.engine.dht_enabled(), "the default turns it on again");
        let stored = tag(&reset);

        // SET-12: a run with overrides reports them and keeps them in
        // effect while PATCH changes the stored values.
        let server = server
            .restart_overriding(Overrides {
                dht_enabled: Some(false),
                log_level: Some(LogOverride::Level(LogLevel::Trace)),
                additional_trackers: true,
            })
            .await;
        let read = server.get(path).await;
        assert_eq!(
            read.json()["overrides"],
            json!({ "dht_enabled": false, "log_level": "trace", "additional_trackers": true })
        );
        assert_eq!(read.json()["dht_enabled"], true, "the stored value");
        assert_eq!(read.json()["dlna_name"], "Кино: living room");
        assert_ne!(tag(&read), stored, "the overrides are part of the ETag");
        assert!(!server.engine.dht_enabled(), "--no-dht keeps the DHT off");
        let patched = server
            .send(merge_patch(
                path,
                &tag(&read),
                &json!({ "dht_enabled": true, "log_level": "warn" }),
            ))
            .await;
        assert_eq!(patched.status, StatusCode::OK);
        assert_eq!(patched.json()["log_level"], "warn");
        assert_eq!(
            patched.json()["overrides"],
            json!({ "dht_enabled": false, "log_level": "trace", "additional_trackers": true })
        );
        assert!(!server.engine.dht_enabled());

        let server = server.restart().await;
        let read = server.get(path).await;
        assert_eq!(read.json()["overrides"], json!({}));
        assert_eq!(read.json()["log_level"], "warn");
        assert!(
            server.engine.dht_enabled(),
            "the stored value applies again"
        );
        assert_eq!(*server.app.log_level().borrow(), LogLevel::Warn);
        server.stop().await;
    }

    /// SET-01, SET-02, SET-04, and SET-05: settings start at their
    /// defaults, change with validated merge patches, reach the engine, and
    /// survive a restart; a failed write changes nothing.
    pub async fn settings() {
        let server = TestServer::start().await;
        let path = "/api/v1/settings";
        let read = server.get(path).await;
        assert_eq!(read.status, StatusCode::OK);
        assert_eq!(
            read.json(),
            json!({
                "piece_wait_timeout_seconds": 60,
                "idle_reader_timeout_seconds": 30,
                "torrent_idle_reader_limit": 4,
                "idle_reader_limit": 16,
                "shutdown_drain_seconds": 10,
                "torrent_peer_limit": 50,
                "cache_capacity_bytes": 268_435_456,
                "memory_torrent_idle_timeout_seconds": 1800,
                "temporary_torrent_idle_timeout_seconds": 600,
                "temporary_torrent_grace_seconds": 1800,
                "temporary_torrent_limit": 16,
                "temporary_torrent_progress_retention_seconds": 2592000,
                "background_downloads_enabled": true,
                "dlna_enabled": false,
                "dlna_name": "TorrPlay",
                "dht_enabled": true,
                "additional_trackers": [],
                "log_level": "info",
                "overrides": {},
                "links": { "self": path },
            })
        );
        assert_eq!(
            server.get("/api/v1").await.json()["links"]["settings"],
            path
        );
        let tag = read.header(header::ETAG).unwrap().to_owned();
        assert_eq!(
            server
                .send(with_header(Method::GET, path, header::IF_NONE_MATCH, &tag))
                .await
                .status,
            StatusCode::NOT_MODIFIED
        );

        // Refused patches change nothing.
        assert_problem(
            &server
                .send_unchecked(patch(
                    path,
                    None,
                    br#"{"torrent_peer_limit":60}"#,
                    "application/merge-patch+json",
                ))
                .await,
            StatusCode::PRECONDITION_REQUIRED,
            "precondition-required",
        );
        assert_problem(
            &server
                .send_unchecked(patch(
                    path,
                    Some(&tag),
                    br#"{"torrent_peer_limit":60}"#,
                    "application/json",
                ))
                .await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        assert_problem(
            &server
                .send_unchecked(patch(
                    path,
                    Some(&tag),
                    b"{",
                    "application/merge-patch+json",
                ))
                .await,
            StatusCode::BAD_REQUEST,
            "malformed-request",
        );
        assert_problem(
            &server
                .send_unchecked(patch(
                    path,
                    Some(&tag),
                    &vec![b' '; 128 * 1024 + 1],
                    "application/merge-patch+json",
                ))
                .await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );
        let invalid = server
            .send_unchecked(merge_patch(
                path,
                &tag,
                &json!({
                    "piece_wait_timeout_seconds": 0,
                    "torrent_peer_limit": "many",
                    "readahead_bytes": 1,
                    "idle_reader_limit": 2,
                    "background_downloads_enabled": 1,
                }),
            ))
            .await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        let mut pointers = errors(&invalid, "pointer");
        pointers.sort();
        assert_eq!(
            pointers,
            [
                "/background_downloads_enabled",
                "/readahead_bytes",
                "/torrent_peer_limit"
            ],
            "member types are checked before bounds"
        );
        let invalid = server
            .send_unchecked(merge_patch(
                path,
                &tag,
                &json!({ "piece_wait_timeout_seconds": 0, "idle_reader_limit": 2 }),
            ))
            .await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&invalid, "pointer"), ["/piece_wait_timeout_seconds"]);
        let related = server
            .send(merge_patch(path, &tag, &json!({ "idle_reader_limit": 2 })))
            .await;
        assert_eq!(
            errors(&related, "pointer"),
            ["/torrent_idle_reader_limit"],
            "the default per-torrent limit, 4, exceeds the new total"
        );
        assert_problem(
            &server
                .send(merge_patch(
                    path,
                    "\"set-9\"",
                    &json!({ "torrent_peer_limit": 60 }),
                ))
                .await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        assert_eq!(
            server.get(path).await.header(header::ETAG),
            Some(tag.as_str())
        );
        assert_eq!(server.engine.settings(), Settings::DEFAULT);

        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        assert_problem(
            &server
                .send(merge_patch(
                    path,
                    &tag,
                    &json!({ "torrent_peer_limit": 60 }),
                ))
                .await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        assert_eq!(
            server.get(path).await.status,
            StatusCode::OK,
            "reads are served"
        );
        server.engine.set_readiness(Readiness::Ready);

        server.app.store().fail_writes(true);
        assert_problem(
            &server
                .send(merge_patch(
                    path,
                    &tag,
                    &json!({ "torrent_peer_limit": 60 }),
                ))
                .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        server.app.store().fail_writes(false);
        assert_eq!(server.get(path).await.json()["torrent_peer_limit"], 50);
        assert_eq!(
            server.engine.settings(),
            Settings::DEFAULT,
            "nothing applied"
        );

        // Explicit zero and false, and a value set again keeps the tag.
        let changed = server
            .send(merge_patch(
                path,
                &tag,
                &json!({
                    "idle_reader_timeout_seconds": 0,
                    "torrent_peer_limit": 60,
                    "background_downloads_enabled": false,
                }),
            ))
            .await;
        assert_eq!(changed.status, StatusCode::OK);
        assert_eq!(changed.json()["idle_reader_timeout_seconds"], 0);
        assert_eq!(changed.json()["background_downloads_enabled"], false);
        assert!(!server.engine.settings().background_downloads_enabled);
        let changed_tag = changed.header(header::ETAG).unwrap().to_owned();
        assert_ne!(changed_tag, tag);
        assert_eq!(server.engine.settings().idle_reader_timeout, Duration::ZERO);
        assert_eq!(server.engine.settings().torrent_peer_limit, 60);
        let again = server
            .send(merge_patch(
                path,
                &changed_tag,
                &json!({ "torrent_peer_limit": 60 }),
            ))
            .await;
        assert_eq!(again.header(header::ETAG), Some(changed_tag.as_str()));

        let server = server.restart().await;
        let restored = server.get(path).await;
        assert_eq!(restored.header(header::ETAG), Some(changed_tag.as_str()));
        assert_eq!(
            restored.json()["idle_reader_timeout_seconds"],
            0,
            "zero survives"
        );
        assert_eq!(restored.json()["torrent_peer_limit"], 60);
        assert_eq!(
            restored.json()["background_downloads_enabled"],
            false,
            "false survives"
        );
        assert_eq!(
            server.engine.settings().torrent_peer_limit,
            60,
            "applied at startup"
        );
        assert!(!server.engine.settings().background_downloads_enabled);
        let reset = server
            .send(merge_patch(
                path,
                &changed_tag,
                &json!({ "torrent_peer_limit": null, "background_downloads_enabled": null }),
            ))
            .await;
        assert_eq!(
            reset.json()["torrent_peer_limit"],
            50,
            "null returns to the default"
        );
        assert_eq!(reset.json()["background_downloads_enabled"], true);
        assert!(server.engine.settings().background_downloads_enabled);
        assert_eq!(reset.json()["idle_reader_timeout_seconds"], 0);
        server.stop().await;
    }

    pub async fn settings_responses_are_not_cacheable() {
        let server = TestServer::start().await;
        let path = "/api/v1/settings";
        let tag = |exchange: &Exchange| exchange.header(header::ETAG).unwrap().to_owned();
        let initial = server.get(path).await;
        assert_eq!(initial.header(header::CACHE_CONTROL), Some("no-store"));

        let trackers = json!(["https://tracker.example/announce?passkey=fixture-token"]);
        let updated = server
            .send(merge_patch(
                path,
                &tag(&initial),
                &json!({ "additional_trackers": trackers }),
            ))
            .await;
        assert_eq!(updated.status, StatusCode::OK);
        assert_eq!(updated.json()["additional_trackers"], trackers);
        assert_eq!(updated.header(header::CACHE_CONTROL), Some("no-store"));
        let saved_tag = tag(&updated);

        let saved = server.get(path).await;
        assert_eq!(saved.json()["additional_trackers"], trackers);
        assert_eq!(saved.header(header::CACHE_CONTROL), Some("no-store"));
        assert_eq!(tag(&saved), saved_tag);

        // Settings HEAD is implicit and has no separate OpenAPI operation.
        let head = server.send_raw(empty(Method::HEAD, path)).await;
        assert_eq!(head.status, StatusCode::OK);
        assert_eq!(head.header(header::CACHE_CONTROL), Some("no-store"));
        assert_eq!(tag(&head), saved_tag);

        let conditional_get = server
            .send(with_header(
                Method::GET,
                path,
                header::IF_NONE_MATCH,
                &saved_tag,
            ))
            .await;
        let conditional_head = server
            .send_raw(with_header(
                Method::HEAD,
                path,
                header::IF_NONE_MATCH,
                &saved_tag,
            ))
            .await;
        for response in [conditional_get, conditional_head] {
            assert_eq!(response.status, StatusCode::NOT_MODIFIED);
            assert!(response.body.is_empty());
            assert_eq!(response.header(header::CACHE_CONTROL), Some("no-store"));
            assert_eq!(tag(&response), saved_tag);
        }
        server.stop().await;
    }

    pub async fn settings_accept_eight_long_unicode_tracker_urls() {
        let server = TestServer::start().await;
        let path = "/api/v1/settings";
        let mut tag = server
            .get(path)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let trackers: Vec<_> = (0..8)
            .map(|index| {
                let prefix = format!("https://tracker.example/{index}/");
                format!("{prefix}{}", "😀".repeat(1024 - prefix.len()))
            })
            .collect();
        let patch = json!({ "additional_trackers": trackers });
        let utf8 = patch.to_string();
        let escaped = utf8.replace('😀', r"\ud83d\ude00");
        let request = |body, tag: &str| {
            http::Request::builder()
                .method(Method::PATCH)
                .uri(path)
                .header(header::IF_MATCH, tag)
                .header(header::CONTENT_TYPE, "application/merge-patch+json")
                .body(body)
                .unwrap()
        };
        for body in [utf8, escaped] {
            assert!(body.len() > 16 * 1024);
            let updated = server.send(request(body.into_bytes(), &tag)).await;
            assert_eq!(updated.status, StatusCode::OK);
            assert_eq!(
                updated.json()["additional_trackers"],
                patch["additional_trackers"]
            );
            tag = updated.header(header::ETAG).unwrap().to_owned();
        }
        assert_eq!(
            server.get(path).await.json()["additional_trackers"],
            patch["additional_trackers"]
        );
        server.stop().await;
    }

    pub async fn settings_reject_duplicate_udp_tracker_endpoints() {
        let server = TestServer::start().await;
        let path = "/api/v1/settings";
        let initial = server.get(path).await;
        let tag = initial.header(header::ETAG).unwrap();
        let trackers = json!([
            "udp://tracker.example:6969/announce",
            "udp://TRACKER.example:6969/other?x=1"
        ]);
        let refused = server
            .send(merge_patch(
                path,
                tag,
                &json!({ "additional_trackers": trackers }),
            ))
            .await;
        assert_problem(
            &refused,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&refused, "pointer"), ["/additional_trackers"]);
        assert_eq!(server.get(path).await.header(header::ETAG), Some(tag));
        server.stop().await;
    }

    /// SET-05 and SET-09 for the cache capacity: one below a torrent's
    /// piece length is refused, and a failed write leaves the engine's
    /// capacity as it was, whether the change grows or shrinks it.
    pub async fn cache_capacity_settings() {
        const MIB: u64 = 1 << 20;
        let server = TestServer::start().await;
        server.engine.set_longest_piece(16 * MIB);
        let path = "/api/v1/settings";
        let tag = server
            .get(path)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let capacity = |bytes: u64| json!({ "cache_capacity_bytes": bytes });

        let refused = server
            .send(merge_patch(path, &tag, &capacity(8 * MIB)))
            .await;
        assert_problem(
            &refused,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&refused, "pointer"), ["/cache_capacity_bytes"]);
        let out_of_bounds = server
            .send_unchecked(merge_patch(path, &tag, &capacity((64 << 30) + 1)))
            .await;
        assert_eq!(errors(&out_of_bounds, "pointer"), ["/cache_capacity_bytes"]);
        assert_eq!(server.engine.settings(), Settings::DEFAULT);

        server.app.store().fail_writes(true);
        for bytes in [512 * MIB, 32 * MIB] {
            assert_problem(
                &server.send(merge_patch(path, &tag, &capacity(bytes))).await,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal-error",
            );
            assert_eq!(
                server.engine.settings(),
                Settings::DEFAULT,
                "the engine keeps the capacity a write of {bytes} bytes failed to change"
            );
        }
        server.app.store().fail_writes(false);
        assert_eq!(
            server.get(path).await.header(header::ETAG),
            Some(tag.as_str())
        );

        let shrunk = server
            .send(merge_patch(path, &tag, &capacity(16 * MIB)))
            .await;
        assert_eq!(shrunk.status, StatusCode::OK);
        assert_eq!(shrunk.json()["cache_capacity_bytes"], 16 * MIB);
        assert_eq!(server.engine.settings().cache_capacity_bytes, 16 * MIB);
        let tag = shrunk.header(header::ETAG).unwrap().to_owned();
        let grown = server
            .send(merge_patch(path, &tag, &capacity(64 << 30)))
            .await;
        assert_eq!(grown.json()["cache_capacity_bytes"], 64_u64 << 30);
        assert_eq!(server.engine.settings().cache_capacity_bytes, 64 << 30);
        server.stop().await;
    }

    /// SET-03: stored settings that leave a setting unset, or hold a value
    /// the current bounds refuse, run with the defaults for it.
    pub async fn stored_settings() {
        let server = TestServer::start().await;
        let mut explicit = Explicit {
            piece_wait_timeout_seconds: Some(5),
            ..Explicit::default()
        };
        // An earlier release's value beyond the current maximum.
        explicit.torrent_peer_limit = Some(9_000);
        server
            .app
            .store()
            .set_settings(StoredSettings {
                explicit,
                version: 3,
            })
            .await
            .unwrap();
        let server = server.restart().await;
        let settings = server.get("/api/v1/settings").await.json();
        assert_eq!(settings["piece_wait_timeout_seconds"], 5);
        assert_eq!(
            settings["torrent_peer_limit"], 50,
            "out of bounds takes the default"
        );
        assert_eq!(settings["idle_reader_limit"], 16, "unset takes the default");
        assert_eq!(
            server.engine.settings().piece_wait_timeout,
            Duration::from_secs(5)
        );
        let path = "/api/v1/settings";
        let current = server.get(path).await;
        assert_eq!(current.json()["memory_torrent_idle_timeout_seconds"], 1800);
        let tag = current.header(header::ETAG).unwrap();
        let bad = server
            .send_unchecked(merge_patch(
                path,
                tag,
                &json!({"memory_torrent_idle_timeout_seconds":86401}),
            ))
            .await;
        assert_problem(&bad, StatusCode::UNPROCESSABLE_ENTITY, "validation-failed");
        assert_eq!(
            errors(&bad, "pointer"),
            ["/memory_torrent_idle_timeout_seconds"]
        );
        let disabled = server
            .send(merge_patch(
                path,
                tag,
                &json!({"memory_torrent_idle_timeout_seconds":0}),
            ))
            .await;
        assert_eq!(disabled.json()["memory_torrent_idle_timeout_seconds"], 0);
        let server = server.restart().await;
        let current = server.get(path).await;
        assert_eq!(current.json()["memory_torrent_idle_timeout_seconds"], 0);
        let reset = server
            .send(merge_patch(
                path,
                current.header(header::ETAG).unwrap(),
                &json!({"memory_torrent_idle_timeout_seconds":null}),
            ))
            .await;
        assert_eq!(reset.json()["memory_torrent_idle_timeout_seconds"], 1800);
        server.stop().await;
    }

    /// PRL-03, PRL-07, PRL-08, and the preload operations' responses:
    /// creating, listing, reading, and canceling preloads, their limits,
    /// how ended ones stay listed, and the conflicts of a torrent that is
    /// paused or lacks metadata.
    pub async fn preloads() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let created = server.upload(&small.metainfo().bytes, None).await;
        let torrent = server.id_of(&created);
        let file = &files_of(&server, created.json()["links"]["self"].as_str().unwrap()).await[0];
        let preloads = file["links"]["preloads"].as_str().unwrap().to_owned();
        assert_eq!(
            preloads,
            format!("{}/preloads", file["links"]["self"].as_str().unwrap())
        );

        let listed = server.get(&preloads).await;
        assert_eq!(listed.status, StatusCode::OK);
        assert_eq!(listed.header(header::CACHE_CONTROL), Some("no-cache"));
        assert_eq!(listed.json()["items"], json!([]));

        server
            .engine
            .set_torrent_statistics(
                &torrent,
                TorrentStatistics {
                    peer_count: 3,
                    download_rate_bytes_per_second: 1024,
                    ..TorrentStatistics::default()
                },
            )
            .unwrap();
        let preload = server
            .send(json_request(Method::POST, &preloads, &json!({})))
            .await;
        assert_eq!(preload.status, StatusCode::CREATED);
        let body = preload.json();
        let location = body["links"]["self"].as_str().unwrap().to_owned();
        assert_eq!(preload.header(header::LOCATION), Some(location.as_str()));
        assert!(body["id"].as_str().unwrap().starts_with("prl_"));
        assert_eq!(body["state"], "downloading");
        assert_eq!(body["offset_bytes"], Value::Null);
        assert_eq!(
            body["ranges"],
            json!([{ "start_bytes": 0, "length_bytes": small.files()[0].size_bytes }]),
            "a file that fits is covered whole"
        );
        assert_eq!(body["links"]["file"], file["links"]["self"]);
        assert_eq!(body["links"]["torrent"], file["links"]["torrent"]);
        assert_eq!(body["torrent_statistics"]["peer_count"], 3);
        assert_eq!(
            body["torrent_statistics"]["download_rate_bytes_per_second"],
            1024
        );

        server
            .engine
            .set_torrent_statistics(
                &torrent,
                TorrentStatistics {
                    peer_count: 5,
                    download_rate_bytes_per_second: 2048,
                    ..TorrentStatistics::default()
                },
            )
            .unwrap();
        let read = server.get(&location).await;
        assert_eq!(read.status, StatusCode::OK);
        assert_eq!(read.header(header::CACHE_CONTROL), Some("no-cache"));
        assert_eq!(read.json()["id"], body["id"]);
        let listed = server.get(&preloads).await.json();
        for current in [&read.json(), &listed["items"][0]] {
            assert_eq!(current["torrent_statistics"]["peer_count"], 5);
            assert_eq!(
                current["torrent_statistics"]["download_rate_bytes_per_second"],
                2048
            );
        }
        let expires = |body: &Value| {
            let at = |member: &str| {
                chrono::DateTime::parse_from_rfc3339(body[member].as_str().unwrap()).unwrap()
            };
            (at("expires_at") - at("created_at")).num_seconds()
        };
        assert_eq!(expires(&body), 120, "the default expiry");

        // Refused requests.
        let invalid = server
            .send_unchecked(json_request(
                Method::POST,
                &preloads,
                &json!({ "offset_bytes": -1, "expires_in_seconds": 5, "extra": true }),
            ))
            .await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        let mut pointers = errors(&invalid, "pointer");
        pointers.sort();
        assert_eq!(pointers, ["/expires_in_seconds", "/extra", "/offset_bytes"]);
        let past_end = server
            .send(json_request(
                Method::POST,
                &preloads,
                &json!({ "offset_bytes": small.files()[0].size_bytes }),
            ))
            .await;
        assert_eq!(errors(&past_end, "pointer"), ["/offset_bytes"]);
        assert_problem(
            &server
                .send_unchecked(
                    request(Method::POST, &preloads)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(b"{".to_vec())
                        .unwrap(),
                )
                .await,
            StatusCode::BAD_REQUEST,
            "malformed-request",
        );
        let plain = server
            .send_unchecked(
                request(Method::POST, &preloads)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(b"{}".to_vec())
                    .unwrap(),
            )
            .await;
        assert_problem(
            &plain,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        assert_eq!(plain.header(header::ACCEPT), Some("application/json"));
        assert_problem(
            &server
                .send_unchecked(
                    request(Method::POST, &preloads)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(vec![b' '; 20_000])
                        .unwrap(),
                )
                .await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );

        // At most 4 active preloads of a file; an ended one frees a place
        // and stays listed.
        let mut ids = vec![body["id"].as_str().unwrap().to_owned()];
        for expires_in in [10, 600, 3600] {
            let created = server
                .send(json_request(
                    Method::POST,
                    &preloads,
                    &json!({ "expires_in_seconds": expires_in, "offset_bytes": 0 }),
                ))
                .await;
            assert_eq!(created.status, StatusCode::CREATED);
            assert_eq!(expires(&created.json()), expires_in);
            ids.push(created.json()["id"].as_str().unwrap().to_owned());
        }
        let fifth = server
            .send(json_request(Method::POST, &preloads, &json!({})))
            .await;
        assert_problem(&fifth, StatusCode::CONFLICT, "too-many-preloads");
        server
            .engine
            .set_preload_state(&torrent, &ids[1], PreloadState::Expired, None);
        server
            .engine
            .set_torrent_statistics(
                &torrent,
                TorrentStatistics {
                    peer_count: 7,
                    download_rate_bytes_per_second: 4096,
                    ..TorrentStatistics::default()
                },
            )
            .unwrap();
        let expired = server.get(&format!("{preloads}/{}", ids[1])).await.json();
        assert_eq!(expired["state"], "expired");
        assert!(expired["ended_at"].is_string());
        let statistics = json!({ "peer_count": 7, "download_rate_bytes_per_second": 4096 });
        assert_eq!(expired["torrent_statistics"], statistics);
        assert_eq!(
            server
                .send(json_request(Method::POST, &preloads, &json!({})))
                .await
                .status,
            StatusCode::CREATED,
            "the expired preload no longer counts"
        );
        let listed = server.get(&preloads).await.json();
        assert_eq!(listed["items"].as_array().unwrap().len(), 5);
        assert_eq!(listed["items"][1]["id"], ids[1].as_str(), "creation order");
        assert_eq!(listed["items"][1]["torrent_statistics"], statistics);

        // Canceling removes a preload at once.
        let canceled = format!("{preloads}/{}", ids[0]);
        assert_eq!(
            server.send(empty(Method::DELETE, &canceled)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_problem(
            &server.get(&canceled).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_problem(
            &server.send(empty(Method::DELETE, &canceled)).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let unknown_file = preloads.replace(
            file["id"].as_str().unwrap(),
            "fil_aaaaaaaaaaaaaaaaaaaaaaaaaa",
        );
        assert_problem(
            &server.get(&unknown_file).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_problem(
            &server
                .send(json_request(Method::POST, &unknown_file, &json!({})))
                .await,
            StatusCode::NOT_FOUND,
            "not-found",
        );

        // Pausing fails the torrent's preloads; a paused torrent takes no
        // new one.
        let configuration = format!(
            "{}/configuration",
            created.json()["links"]["self"].as_str().unwrap()
        );
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        server
            .send(merge_patch(
                &configuration,
                &tag,
                &json!({ "desired_state": "paused" }),
            ))
            .await;
        let failed = server.get(&format!("{preloads}/{}", ids[2])).await.json();
        assert_eq!(failed["torrent_statistics"]["peer_count"], 0);
        assert_eq!(
            failed["torrent_statistics"]["download_rate_bytes_per_second"],
            0
        );
        let statistics = server
            .get(created.json()["links"]["statistics"].as_str().unwrap())
            .await
            .json();
        assert_eq!(
            failed["torrent_statistics"],
            json!({
                "peer_count": statistics["peer_count"],
                "download_rate_bytes_per_second": statistics["download_rate_bytes_per_second"],
            }),
        );
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["failure"]["detail"], "The torrent was paused.");
        assert_problem(
            &server
                .send(json_request(Method::POST, &preloads, &json!({})))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );

        // Without metadata, a file's preloads are a lifecycle conflict.
        let magnet = server.create_magnet(&unknown_magnet(7)).await;
        let unlisted = format!(
            "{}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa/preloads",
            magnet.json()["links"]["self"].as_str().unwrap()
        );
        for exchange in [
            server.get(&unlisted).await,
            server
                .send(json_request(Method::POST, &unlisted, &json!({})))
                .await,
            server
                .get(&format!("{unlisted}/prl_aaaaaaaaaaaaaaaaaaaaaaaaaa"))
                .await,
            server
                .send(empty(
                    Method::DELETE,
                    &format!("{unlisted}/prl_aaaaaaaaaaaaaaaaaaaaaaaaaa"),
                ))
                .await,
        ] {
            assert_problem(&exchange, StatusCode::CONFLICT, "lifecycle-conflict");
        }

        // Engine faults and unavailability.
        let one = format!("{preloads}/{}", ids[2]);
        server.engine.inject_fault(Some("the engine failed"));
        for exchange in [
            server.get(&preloads).await,
            server
                .send(json_request(Method::POST, &preloads, &json!({})))
                .await,
            server.get(&one).await,
            server.send(empty(Method::DELETE, &one)).await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal-error",
            );
        }
        server.engine.inject_fault(None);
        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        for exchange in [
            server.get(&preloads).await,
            server
                .send(json_request(Method::POST, &preloads, &json!({})))
                .await,
            server.get(&one).await,
            server.send(empty(Method::DELETE, &one)).await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
        }
        server.engine.set_readiness(Readiness::Ready);
        server.stop().await;
    }

    /// The device profile's progress of a file, or None.
    async fn device_progress(server: &TestServer, torrent: &str, file: &str) -> Option<Value> {
        let profiles = server.get("/api/v1/profiles").await.json();
        let device = profiles["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == "device")
            .unwrap()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        let torrent = torrent.rsplit('/').next().unwrap();
        let read = server
            .get(&format!("{device}/torrents/{torrent}/progress/{file}"))
            .await;
        (read.status == StatusCode::OK).then(|| read.json())
    }

    /// Waits until the viewing at `path` reports no open stream, as the
    /// server notices a closed connection, and returns it.
    async fn ended_viewing(server: &TestServer, path: &str) -> Value {
        for _ in 0..200 {
            let viewing = server.get(path).await.json();
            if viewing["streaming"] == false {
                return viewing;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the viewing's stream did not end");
    }

    /// The film's files: the film and its notes.
    async fn film_files(server: &TestServer, path: &str) -> (Value, Value) {
        let files = files_of(server, path).await;
        let named = |name: &str| {
            files
                .iter()
                .find(|file| file["path"].as_array().unwrap().last().unwrap() == name)
                .unwrap()
                .clone()
        };
        (named("Film.mkv"), named("notes.txt"))
    }

    /// VWG-01 to VWG-08 and the viewing operations' responses: creating
    /// viewings, the estimate their content links' streams feed, reading,
    /// expiry, deletion, and estimate recovery after torrent removal.
    pub async fn viewings() {
        let server = TestServer::start_with_seek_indexes_at(
            film_indexes(),
            Some(std::time::SystemTime::now()),
        )
        .await;
        let spec = film();
        server.engine.add_fixture(&spec);
        let created = server.upload(&spec.metainfo().bytes, None).await;
        let torrent = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let (film, notes) = film_files(&server, &torrent).await;
        let film_path = film["links"]["self"].as_str().unwrap().to_owned();
        let viewings = film["links"]["viewings"].as_str().unwrap().to_owned();
        assert_eq!(viewings, format!("{film_path}/viewings"));

        // VWG-01: a new viewing has no estimate yet.
        let made = server.send(empty(Method::POST, &viewings)).await;
        assert_eq!(made.status, StatusCode::CREATED);
        let viewing = made.json();
        let path = viewing["links"]["self"].as_str().unwrap().to_owned();
        assert_eq!(made.header(header::LOCATION), Some(path.as_str()));
        let id = viewing["id"].as_str().unwrap();
        assert!(id.starts_with("vwg_"), "{id}");
        assert_eq!(viewing["position_seconds"], Value::Null);
        assert_eq!(viewing["last_active_at"], Value::Null);
        assert_eq!(viewing["streaming"], false);
        let content = viewing["links"]["content"].as_str().unwrap().to_owned();
        assert_eq!(content, format!("{film_path}/content?viewing_id={id}"));
        assert_problem(
            &server
                .send(empty(
                    Method::POST,
                    &format!("{torrent}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa/viewings"),
                ))
                .await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let retrieving = server.create_magnet(&unknown_magnet(9)).await.json()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        let without_metadata =
            format!("{retrieving}/files/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa/viewings");
        assert_problem(
            &server.send(empty(Method::POST, &without_metadata)).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        for exchange in [
            server.get(&format!("{without_metadata}/{id}")).await,
            server
                .send(empty(Method::DELETE, &format!("{without_metadata}/{id}")))
                .await,
        ] {
            assert_problem(&exchange, StatusCode::NOT_FOUND, "not-found");
        }

        // The seek index maps 8 MiB to 20 seconds. Read enough bytes for
        // the estimates even if the OS buffers nothing beyond the read.
        let playback_bytes = 8 << 20;
        // VWG-02: the stream's estimate, which saves nothing.
        let stream = server.open_range(&content, 0, playback_bytes).await;
        server.advance_clock(Duration::from_secs(10));
        server.app.infer_progress().await;
        let playing = server.get(&path).await;
        assert_eq!(playing.status, StatusCode::OK);
        let playing = playing.json();
        assert_eq!(playing["streaming"], true);
        let seconds = |viewing: &Value| viewing["position_seconds"].as_f64().unwrap();
        assert_eq!(seconds(&playing), 10.0, "{playing}");
        assert_eq!(playing["duration_seconds"], 100.0);
        assert!(playing["last_active_at"].is_string());
        drop(stream);
        let ended = ended_viewing(&server, &path).await;
        assert_eq!(seconds(&ended), 10.0, "{ended}");
        let film_id = film["id"].as_str().unwrap();
        assert_eq!(device_progress(&server, &torrent, film_id).await, None);

        // VWG-03: a file that does not play has no estimate.
        let notes_viewings = notes["links"]["viewings"].as_str().unwrap();
        let notes_viewing = server
            .send(empty(Method::POST, notes_viewings))
            .await
            .json();
        let notes_path = notes_viewing["links"]["self"].as_str().unwrap().to_owned();
        let notes_content = notes_viewing["links"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(server.get(&notes_content).await.status, StatusCode::OK);
        server.app.infer_progress().await;
        let read = server.get(&notes_path).await.json();
        assert_eq!(read["position_seconds"], Value::Null);
        assert_eq!(read["duration_seconds"], Value::Null);
        assert_eq!(
            read["last_active_at"],
            Value::Null,
            "nothing streamed into it"
        );

        // VWG-04: a viewing_id must name a viewing of the file; HEAD ignores
        // it.
        let notes_id = notes_viewing["id"].as_str().unwrap();
        for unknown in [
            format!("{film_path}/content?viewing_id=vwg_aaaaaaaaaaaaaaaaaaaaaaaaaa"),
            format!("{film_path}/content?viewing_id={notes_id}"),
        ] {
            assert_problem(
                &server.get(&unknown).await,
                StatusCode::NOT_FOUND,
                "not-found",
            );
        }
        let head = server
            .send(empty(
                Method::HEAD,
                &format!("{film_path}/content?viewing_id=vwg_aaaaaaaaaaaaaaaaaaaaaaaaaa"),
            ))
            .await;
        assert_eq!(head.status, StatusCode::OK);
        assert_problem(
            &server.get(&format!("{viewings}/{notes_id}")).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_eq!(
            server.send_raw(empty(Method::GET, &viewings)).await.status,
            StatusCode::METHOD_NOT_ALLOWED,
            "viewings are not listed"
        );

        // VWG-06: deletion.
        let deleted = server.send(empty(Method::DELETE, &notes_path)).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        for exchange in [
            server.get(&notes_path).await,
            server.get(&notes_content).await,
            server.send(empty(Method::DELETE, &notes_path)).await,
        ] {
            assert_problem(&exchange, StatusCode::NOT_FOUND, "not-found");
        }

        // Creating a viewing still requires engine metadata.
        server.engine.inject_fault(Some("the engine failed"));
        assert_problem(
            &server.send(empty(Method::POST, &viewings)).await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        assert_eq!(server.get(&path).await.status, StatusCode::OK);
        server.engine.inject_fault(None);
        // VWG-09: viewings are the application's own records, so without
        // the engine only creating one, to stream, is refused.
        let removed = server.send(empty(Method::POST, &viewings)).await.json();
        let removed = removed["links"]["self"].as_str().unwrap().to_owned();
        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        assert_problem(
            &server.send(empty(Method::POST, &viewings)).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        assert_eq!(server.get(&path).await.status, StatusCode::OK);
        assert_eq!(
            server.send(empty(Method::DELETE, &removed)).await.status,
            StatusCode::NO_CONTENT
        );
        server.engine.set_readiness(Readiness::Ready);

        // VWG-05: a day without activity expires a viewing.
        server.advance_clock(Duration::from_secs(24 * 3600));
        for exchange in [server.get(&path).await, server.get(&content).await] {
            assert_problem(&exchange, StatusCode::NOT_FOUND, "not-found");
        }

        // VWG-08: deleting a torrent retains its streamed viewing's estimate.
        let kept = server.send(empty(Method::POST, &viewings)).await.json();
        let kept_path = kept["links"]["self"].as_str().unwrap();
        let kept_content = kept["links"]["content"].as_str().unwrap();
        let stream = server.open_range(kept_content, 0, playback_bytes).await;
        server.advance_clock(Duration::from_secs(12));
        server.app.infer_progress().await;
        drop(stream);
        let final_position = ended_viewing(&server, kept_path).await;
        assert_eq!(seconds(&final_position), 12.0, "{final_position}");
        assert_eq!(
            server.send(empty(Method::DELETE, &torrent)).await.status,
            StatusCode::NO_CONTENT
        );
        let retained = server.get(kept_path).await;
        assert_eq!(retained.status, StatusCode::OK);
        assert_eq!(retained.json(), final_position);
        assert_problem(
            &server.get(kept_content).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_eq!(
            server.send(empty(Method::DELETE, kept_path)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_problem(
            &server.get(kept_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );

        // VWG-07: an unread viewing does not delay grace or expiry.
        let temporary = create_temporary(&server, &spec).await;
        assert_eq!(temporary.status, StatusCode::CREATED);
        let temporary = temporary.json()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
            true,
        );
        let (temporary_film, _) = film_files(&server, &temporary).await;
        let held = server
            .send(empty(
                Method::POST,
                temporary_film["links"]["viewings"].as_str().unwrap(),
            ))
            .await
            .json();
        let held_path = held["links"]["self"].as_str().unwrap().to_owned();
        let held_content = held["links"]["content"].as_str().unwrap();
        let initial_bytes = 4 << 20;
        let mut stream = server.open_range(held_content, 0, initial_bytes).await;
        server.advance_clock(Duration::from_secs(12));
        server.app.infer_progress().await;
        // Wait for the closing response before moving the clock or reading the viewing.
        let remaining = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::io::copy(&mut stream, &mut tokio::io::sink()),
        )
        .await
        .expect("the stream completed in time")
        .expect("the stream ended cleanly");
        assert_eq!(
            remaining + initial_bytes as u64,
            temporary_film["size_bytes"].as_u64().unwrap()
        );
        server.advance_clock(Duration::from_secs(601));
        server.app.expire_temporaries().await;
        assert_eq!(
            server.get(&temporary).await.json()["observed_state"],
            "in_grace"
        );
        server.advance_clock(Duration::from_secs(1800));
        server.app.expire_temporaries().await;
        assert_problem(
            &server.get(&temporary).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let retained = server.get(&held_path).await;
        assert_eq!(retained.status, StatusCode::OK);
        let retained = retained.json();
        assert_eq!(seconds(&retained), 12.0, "{retained}");
        assert_eq!(retained["streaming"], false);
        assert_eq!(retained["duration_seconds"], 100.0);
        assert_problem(
            &server.get(held_content).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        server.advance_clock(Duration::from_secs(24 * 3600));
        assert_problem(
            &server.get(&held_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );

        // Shutdown keeps the usual viewing endpoint behavior.
        let readded = server.upload(&spec.metainfo().bytes, None).await.json();
        let (readded_film, _) =
            film_files(&server, readded["links"]["self"].as_str().unwrap()).await;
        let last = server
            .send(empty(
                Method::POST,
                readded_film["links"]["viewings"].as_str().unwrap(),
            ))
            .await
            .json();
        let last = last["links"]["self"].as_str().unwrap().to_owned();
        server.app.begin_shutdown();
        for exchange in [
            server.get(&last).await,
            server.send(empty(Method::DELETE, &last)).await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
        }
        server.stop().await;
    }

    /// LIB-01 to LIB-05: library members are set at creation and by merge
    /// patches, normalized, validated, cleared with null, and the kind is
    /// inferred from file names unless configured.
    pub async fn library() {
        let server = TestServer::start().await;
        let created = server
            .send(json_request(
                Method::POST,
                "/api/v1/torrents",
                &json!({
                    "magnet_uri": unknown_magnet(30),
                    "title": " Example   Film ",
                    "kind": "movie",
                    "year": 2026,
                    "description": "One\r\nTwo",
                    "categories": ["Movies", "Kids"],
                    "genres": ["Comedy"],
                }),
            ))
            .await;
        assert_eq!(created.status, StatusCode::CREATED);
        let torrent = created.json();
        let path = torrent["links"]["self"].as_str().unwrap().to_owned();
        assert_eq!(torrent["title"], "Example Film");
        assert_eq!(torrent["kind"], "movie", "configured before metadata");
        assert_eq!(torrent["year"], 2026);
        assert_eq!(torrent["description"], "One\nTwo");
        assert_eq!(torrent["categories"], json!(["Movies", "Kids"]));
        assert_eq!(torrent["genres"], json!(["Comedy"]));
        assert_eq!(torrent["poster"], Value::Null);
        assert_eq!(torrent["links"]["poster"], format!("{path}/poster"));
        let configuration = format!("{path}/configuration");
        let read = server.get(&configuration).await;
        assert_eq!(read.json()["title"], "Example Film");
        assert_eq!(read.json()["categories"], json!(["Movies", "Kids"]));
        let mut etag = read.header(header::ETAG).unwrap().to_owned();

        // A form takes one part per category and genre.
        let small = catalog::single_small();
        let file = |name, value: &str| (name, None, value.as_bytes().to_vec());
        let metainfo = (
            "metainfo",
            Some("application/x-bittorrent"),
            small.metainfo().bytes,
        );
        let uploaded = server
            .send(form(&[
                metainfo.clone(),
                file("title", "Small"),
                file("kind", "other"),
                file("year", "1999"),
                file("description", "Tiny."),
                file("categories", "Docs"),
                file("categories", "Kids"),
                file("genres", "Drama"),
            ]))
            .await;
        assert_eq!(uploaded.status, StatusCode::CREATED);
        let small_torrent = uploaded.json();
        assert_eq!(small_torrent["categories"], json!(["Docs", "Kids"]));
        assert_eq!(small_torrent["genres"], json!(["Drama"]));
        assert_eq!(small_torrent["year"], 1999);
        let refused = server
            .send_unchecked(form(&[
                metainfo,
                file("year", "19x9"),
                file("title", "a"),
                file("title", "b"),
            ]))
            .await;
        assert_problem(
            &refused,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&refused, "pointer"), ["/title", "/year"]);
        let refused = server
            .send_unchecked(json_request(
                Method::POST,
                "/api/v1/torrents",
                &json!({ "magnet_uri": unknown_magnet(31), "kind": "film" }),
            ))
            .await;
        assert_eq!(errors(&refused, "pointer"), ["/kind"]);

        // LIB-02: text is normalized, and the same values keep the ETag.
        let normalized = json!({
            "title": "Cafe\u{301}  Noir",
            "categories": [" TV/Anime ", "Kids"],
            "genres": ["Drama"],
            "description": "Line\r\nTwo  ",
        });
        let changed = server
            .send(merge_patch(&configuration, &etag, &normalized))
            .await;
        assert_eq!(changed.status, StatusCode::OK);
        let body = changed.json();
        assert_eq!(body["title"], "Café Noir");
        assert_eq!(body["categories"], json!(["TV/Anime", "Kids"]));
        assert_eq!(body["description"], "Line\nTwo");
        let new_etag = changed.header(header::ETAG).unwrap().to_owned();
        assert_ne!(new_etag, etag);
        etag = new_etag;
        let again = server
            .send(merge_patch(
                &configuration,
                &etag,
                &json!({ "title": "Café Noir", "categories": ["TV/Anime", "Kids"] }),
            ))
            .await;
        assert_eq!(again.header(header::ETAG), Some(etag.as_str()));
        assert_eq!(server.get(&path).await.json()["title"], "Café Noir");

        // LIB-03: every invalid member is named and nothing changes.
        let many: Vec<String> = (0..17).map(|n| format!("Genre {n}")).collect();
        let invalid = server
            .send_unchecked(merge_patch(
                &configuration,
                &etag,
                &json!({
                    "title": "   ",
                    "categories": ["A", "A "],
                    "genres": many,
                    "year": 1799,
                    "description": "a\u{0}b",
                    "desired_state": "paused",
                }),
            ))
            .await;
        assert_problem(
            &invalid,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(
            errors(&invalid, "pointer"),
            [
                "/categories/1",
                "/description",
                "/genres",
                "/title",
                "/year"
            ]
        );
        let long = server
            .send_unchecked(merge_patch(
                &configuration,
                &etag,
                &json!({ "categories": ["x".repeat(129)], "title": "t".repeat(1025) }),
            ))
            .await;
        assert_eq!(errors(&long, "pointer"), ["/categories/0", "/title"]);
        let unchanged = server.get(&configuration).await;
        assert_eq!(unchanged.header(header::ETAG), Some(etag.as_str()));
        assert_eq!(unchanged.json()["desired_state"], "started");

        // LIB-04: null returns each member to its default.
        let cleared = server
            .send(merge_patch(
                &configuration,
                &etag,
                &json!({
                    "title": null,
                    "kind": null,
                    "year": null,
                    "description": null,
                    "categories": null,
                    "genres": null,
                }),
            ))
            .await;
        assert_eq!(cleared.status, StatusCode::OK);
        let body = cleared.json();
        for member in ["title", "kind", "year", "description"] {
            assert_eq!(body[member], Value::Null, "{member}");
        }
        assert_eq!(body["categories"], json!([]));
        assert_eq!(body["genres"], json!([]));
        assert_ne!(cleared.header(header::ETAG), Some(etag.as_str()));
        assert_eq!(
            server.get(&path).await.json()["kind"],
            Value::Null,
            "no kind is known before metadata"
        );

        // LIB-05: a kind follows the video files' names unless configured.
        let media = catalog::media_names();
        let movie = server.upload(&media.metainfo().bytes, None).await.json();
        assert_eq!(movie["kind"], "movie");
        let many_files = catalog::many_files();
        let other = server
            .upload(&many_files.metainfo().bytes, None)
            .await
            .json();
        assert_eq!(other["kind"], "other");
        let show = episodes();
        server.engine.add_fixture(&show);
        let series = server.upload(&show.metainfo().bytes, None).await.json();
        assert_eq!(series["kind"], "series");
        let dvd = disc(
            "dvd",
            44,
            "VIDEO_TS",
            &["VIDEO_TS.IFO", "VTS_01_1.VOB", "VTS_01_2.VOB"],
        );
        server.engine.add_fixture(&dvd);
        let dvd = server.upload(&dvd.metainfo().bytes, None).await.json();
        assert_eq!(dvd["kind"], "movie", "VOB files are video");
        // Files, and the files a preview lists, report their episodes.
        let episodes = |files: &Value| -> Vec<(Value, Value)> {
            files
                .as_array()
                .unwrap()
                .iter()
                .map(|file| {
                    let path = file["path"].as_array().unwrap();
                    (path[path.len() - 1].clone(), file["episode"].clone())
                })
                .collect()
        };
        let expected = vec![
            (
                json!("Show.S01E01.mkv"),
                json!({ "season": 1, "number": 1 }),
            ),
            (
                json!("Show.S01E02.mkv"),
                json!({ "season": 1, "number": 2 }),
            ),
            (json!("notes.txt"), Value::Null),
        ];
        let files = server
            .get(series["links"]["files"].as_str().unwrap())
            .await
            .json();
        assert_eq!(episodes(&files["items"]), expected);
        let previewed = server.send(preview_of(&show.metainfo().bytes)).await.json();
        assert_eq!(episodes(&previewed["files"]), expected);
        let series_path = series["links"]["self"].as_str().unwrap().to_owned();
        let series_configuration = format!("{series_path}/configuration");
        let tag = server
            .get(&series_configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let configured = server
            .send(merge_patch(
                &series_configuration,
                &tag,
                &json!({ "kind": "movie" }),
            ))
            .await;
        assert_eq!(configured.json()["kind"], "movie");
        assert_eq!(server.get(&series_path).await.json()["kind"], "movie");
        let tag = configured.header(header::ETAG).unwrap().to_owned();
        server
            .send(merge_patch(
                &series_configuration,
                &tag,
                &json!({ "kind": null }),
            ))
            .await;
        assert_eq!(server.get(&series_path).await.json()["kind"], "series");

        // Library members and posters need no engine.
        server
            .engine
            .set_readiness(Readiness::Unavailable { retry_after: None });
        let tag = server
            .get(&series_configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let retitled = server
            .send(merge_patch(
                &series_configuration,
                &tag,
                &json!({ "title": "Show" }),
            ))
            .await;
        assert_eq!(retitled.status, StatusCode::OK);
        let poster = format!("{series_path}/poster");
        assert_eq!(
            server
                .send(put_poster(&poster, "image/png", PNG))
                .await
                .status,
            StatusCode::CREATED
        );
        let tag = retitled.header(header::ETAG).unwrap().to_owned();
        assert_problem(
            &server
                .send(merge_patch(
                    &series_configuration,
                    &tag,
                    &json!({ "title": "Show", "desired_state": "paused" }),
                ))
                .await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        server.engine.set_readiness(Readiness::Ready);
        server.stop().await;
    }

    /// LIB-06: the torrents collection filters by categories, genres, kind,
    /// and info hash.
    pub async fn library_filters() {
        let server = TestServer::start().await;
        let create = |body: Value| {
            let server = &server;
            async move {
                let created = server
                    .send(json_request(Method::POST, "/api/v1/torrents", &body))
                    .await;
                assert_eq!(created.status, StatusCode::CREATED);
                created.json()["id"].as_str().unwrap().to_owned()
            }
        };
        let plain = create(json!({ "magnet_uri": unknown_magnet(32) })).await;
        let small = catalog::single_small();
        let docs = server
            .send(form(&[
                (
                    "metainfo",
                    Some("application/x-bittorrent"),
                    small.metainfo().bytes,
                ),
                ("categories", None, b"Docs".to_vec()),
                ("categories", None, b"Kids".to_vec()),
                ("genres", None, b"Drama".to_vec()),
            ]))
            .await
            .json()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let media = catalog::media_names();
        let show = episodes();
        server.engine.add_fixture(&show);
        for spec in [&media, &show] {
            server.engine.set_metadata_retrievable(
                torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
                true,
            );
        }
        let movie = create(json!({
            "magnet_uri": magnet(&media),
            "categories": ["Movies"],
            "genres": ["Comedy", "Drama"],
        }))
        .await;
        let series = create(json!({
            "magnet_uri": magnet(&show),
            "categories": ["Kids"],
        }))
        .await;
        let movie_path = format!("/api/v1/torrents/{movie}");
        torrent_until(&server, &movie_path, "its kind", |torrent| {
            torrent["kind"] == "movie"
        })
        .await;
        let series_path = format!("/api/v1/torrents/{series}");
        torrent_until(&server, &series_path, "its kind", |torrent| {
            torrent["kind"] == "series"
        })
        .await;

        let movie_hash = hex(&media.metainfo().info_hash).to_uppercase();
        let cases: [(String, Vec<&String>); 13] = [
            ("category=Kids".into(), vec![&series, &docs]),
            ("category=%20Kids%20".into(), vec![&series, &docs]),
            (
                "category=Kids&category=Movies".into(),
                vec![&series, &movie, &docs],
            ),
            ("category=kids".into(), vec![]),
            ("uncategorized=true".into(), vec![&plain]),
            (
                "uncategorized=true&category=Movies".into(),
                vec![&movie, &plain],
            ),
            ("genre=Drama".into(), vec![&movie, &docs]),
            ("genre=Drama&category=Kids".into(), vec![&docs]),
            ("kind=series".into(), vec![&series]),
            ("kind=movie&kind=series".into(), vec![&series, &movie]),
            ("kind=other".into(), vec![&docs]),
            (format!("info_hash={movie_hash}"), vec![&movie]),
            ("category=Kids&page_size=1".into(), vec![&series, &docs]),
        ];
        for (query, expected) in cases {
            assert_eq!(
                listed_ids(&server, &format!("/api/v1/torrents?{query}")).await,
                expected.into_iter().cloned().collect::<Vec<_>>(),
                "{query}"
            );
        }
        let first = server
            .get("/api/v1/torrents?category=Kids&page_size=1")
            .await
            .json();
        let next = first["links"]["next"].as_str().unwrap();
        assert!(next.contains("category=Kids"), "{next}");
        let cursor = next.split("cursor=").nth(1).unwrap();
        let mismatched = server
            .get(&format!(
                "/api/v1/torrents?genre=Drama&page_size=1&cursor={cursor}"
            ))
            .await;
        assert_problem(&mismatched, StatusCode::BAD_REQUEST, "malformed-request");
        assert_eq!(errors(&mismatched, "parameter"), ["cursor"]);
        for (query, parameter) in [
            ("category=%20", "category"),
            ("genre=", "genre"),
            ("uncategorized=false", "uncategorized"),
            ("uncategorized=true&uncategorized=true", "uncategorized"),
            ("kind=film", "kind"),
            ("info_hash=xyz", "info_hash"),
        ] {
            let refused = server
                .send_unchecked(empty(Method::GET, &format!("/api/v1/torrents?{query}")))
                .await;
            assert_problem(&refused, StatusCode::BAD_REQUEST, "malformed-request");
            assert_eq!(errors(&refused, "parameter"), [parameter], "{query}");
        }
        let long = "x".repeat(129);
        let refused = server
            .send_unchecked(empty(
                Method::GET,
                &format!("/api/v1/torrents?category={long}"),
            ))
            .await;
        assert_eq!(errors(&refused, "parameter"), ["category"]);
        server.stop().await;
    }

    /// LIB-07 and LIB-08: a poster is uploaded, served with validators,
    /// replaced, and deleted, and invalid uploads are refused.
    pub async fn posters() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let torrent = server.upload(&small.metainfo().bytes, None).await.json();
        let path = torrent["links"]["self"].as_str().unwrap().to_owned();
        let poster = torrent["links"]["poster"].as_str().unwrap().to_owned();
        let configuration_tag = server
            .get(&format!("{path}/configuration"))
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let state_tag = || async {
            server
                .get(&path)
                .await
                .header(header::ETAG)
                .unwrap()
                .to_owned()
        };
        let before = state_tag().await;
        for method in [Method::GET, Method::HEAD, Method::DELETE] {
            let missing = server.send(empty(method.clone(), &poster)).await;
            assert_eq!(missing.status, StatusCode::NOT_FOUND, "{method}");
        }

        let created = server.send(put_poster(&poster, "image/png", PNG)).await;
        assert_eq!(created.status, StatusCode::CREATED);
        assert_eq!(created.header(header::LOCATION), Some(poster.as_str()));
        let png_tag = created.header(header::ETAG).unwrap().to_owned();
        let torrent = server.get(&path).await.json();
        assert_eq!(torrent["poster"]["media_type"], "image/png");
        assert_eq!(torrent["poster"]["size_bytes"], PNG.len());
        assert_ne!(
            state_tag().await,
            before,
            "the torrent's state ETag follows"
        );
        assert_eq!(
            server
                .get(&format!("{path}/configuration"))
                .await
                .header(header::ETAG),
            Some(configuration_tag.as_str()),
            "the configuration's does not"
        );

        let served = server.get(&poster).await;
        assert_eq!(served.status, StatusCode::OK);
        assert_eq!(served.body, PNG);
        assert_eq!(served.header(header::CONTENT_TYPE), Some("image/png"));
        assert_eq!(served.header(header::ETAG), Some(png_tag.as_str()));
        assert_eq!(served.header(header::CACHE_CONTROL), Some("no-cache"));
        assert_eq!(
            served.header(header::X_CONTENT_TYPE_OPTIONS),
            Some("nosniff")
        );
        assert_eq!(
            served.header(header::CONTENT_SECURITY_POLICY),
            Some("sandbox")
        );
        let ranged = server
            .send(with_header(
                Method::GET,
                &poster,
                header::RANGE,
                "bytes=0-3",
            ))
            .await;
        assert_eq!(ranged.status, StatusCode::OK, "a range is ignored");
        assert_eq!(ranged.body, PNG);
        for method in [Method::GET, Method::HEAD] {
            let cached = server
                .send(with_header(
                    method.clone(),
                    &poster,
                    header::IF_NONE_MATCH,
                    &png_tag,
                ))
                .await;
            assert_eq!(cached.status, StatusCode::NOT_MODIFIED, "{method}");
        }
        let head = server.send(empty(Method::HEAD, &poster)).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header(header::CONTENT_LENGTH),
            Some(PNG.len().to_string().as_str())
        );

        let replaced = server.send(put_poster(&poster, "image/jpeg", JPEG)).await;
        assert_eq!(replaced.status, StatusCode::NO_CONTENT);
        let jpeg_tag = replaced.header(header::ETAG).unwrap().to_owned();
        assert_ne!(jpeg_tag, png_tag);
        let served = server.get(&poster).await;
        assert_eq!(served.body, JPEG);
        assert_eq!(served.header(header::CONTENT_TYPE), Some("image/jpeg"));
        assert_eq!(served.header(header::ETAG), Some(jpeg_tag.as_str()));

        // LIB-08.
        let unsupported = server
            .send_unchecked(put_poster(&poster, "text/plain", PNG))
            .await;
        assert_problem(
            &unsupported,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        assert!(
            unsupported
                .header(header::ACCEPT)
                .unwrap()
                .contains("image/png")
        );
        let mismatched = server.send(put_poster(&poster, "image/png", JPEG)).await;
        assert_problem(
            &mismatched,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&mismatched, "pointer"), [""]);
        // Refused from its declared length, before any of the body.
        let declared = ((1 << 20) + 1).to_string();
        let large = server
            .send_before_body_ends(
                Method::PUT,
                &poster,
                &[
                    ("Content-Type", "image/png"),
                    ("Content-Length", declared.as_str()),
                ],
                Vec::new(),
            )
            .await;
        assert_problem(&large, StatusCode::PAYLOAD_TOO_LARGE, "content-too-large");
        assert_problem(
            &server
                .send(put_poster(
                    "/api/v1/torrents/trr_aaaaaaaaaaaaaaaaaaaaaaaaaa/poster",
                    "image/png",
                    PNG,
                ))
                .await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_eq!(
            server.get(&poster).await.body,
            JPEG,
            "refused uploads change nothing"
        );

        let deleted = server.send(empty(Method::DELETE, &poster)).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        assert_problem(
            &server.get(&poster).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_eq!(server.get(&path).await.json()["poster"], Value::Null);
        server.stop().await;
    }

    /// LIB-09: library members and posters survive a restart, and a poster
    /// goes with its torrent.
    pub async fn library_restart() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let torrent = server.upload(&small.metainfo().bytes, None).await.json();
        let path = torrent["links"]["self"].as_str().unwrap().to_owned();
        let configuration = format!("{path}/configuration");
        let poster = format!("{path}/poster");
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let library = json!({
            "title": "Small",
            "kind": "other",
            "year": 2000,
            "description": "Tiny.",
            "categories": ["Z", "A"],
            "genres": ["Drama"],
        });
        let changed = server
            .send(merge_patch(&configuration, &tag, &library))
            .await;
        let tag = changed.header(header::ETAG).unwrap().to_owned();
        let uploaded = server.send(put_poster(&poster, "image/png", PNG)).await;
        let poster_tag = uploaded.header(header::ETAG).unwrap().to_owned();
        let before = server.get(&path).await;

        let server = server.restart().await;
        let after = server.get(&path).await;
        let mut expected = before.json();
        expected["observed_state"] = json!("idle");
        assert_eq!(after.json(), expected);
        assert_ne!(after.header(header::ETAG), before.header(header::ETAG));
        assert_eq!(
            server.get(&configuration).await.header(header::ETAG),
            Some(tag.as_str())
        );
        let served = server.get(&poster).await;
        assert_eq!(served.body, PNG);
        assert_eq!(served.header(header::ETAG), Some(poster_tag.as_str()));

        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        let again = server.upload(&small.metainfo().bytes, None).await.json();
        assert_eq!(again["poster"], Value::Null);
        assert_eq!(again["categories"], json!([]));
        let again_poster = again["links"]["poster"].as_str().unwrap();
        assert_problem(
            &server.get(again_poster).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        server.stop().await;
    }

    /// LIB-10: failed writes change neither library members nor posters.
    pub async fn library_store_failures() {
        let server = TestServer::start().await;
        let small = catalog::single_small();
        let torrent = server.upload(&small.metainfo().bytes, None).await.json();
        let path = torrent["links"]["self"].as_str().unwrap().to_owned();
        let configuration = format!("{path}/configuration");
        let poster = format!("{path}/poster");
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        server.send(put_poster(&poster, "image/png", PNG)).await;
        let before = server.get(&path).await.json();

        server.app.store().fail_writes(true);
        for exchange in [
            server
                .send(merge_patch(
                    &configuration,
                    &tag,
                    &json!({ "title": "New" }),
                ))
                .await,
            server.send(put_poster(&poster, "image/jpeg", JPEG)).await,
            server.send(empty(Method::DELETE, &poster)).await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal-error",
            );
        }
        server.app.store().fail_writes(false);
        assert_eq!(server.get(&path).await.json(), before);
        assert_eq!(
            server.get(&configuration).await.header(header::ETAG),
            Some(tag.as_str())
        );
        assert_eq!(server.get(&poster).await.body, PNG);
        server.stop().await;
    }

    /// SRC-02 to SRC-04 and SRC-08: searches match titles and names, rank
    /// their matches, tolerate typos on request, and page with cursors.
    pub async fn search() {
        let server = TestServer::start().await;
        let title = |title: &str| json!({ "title": title });
        let spring = create_with(&server, 50, title("Spring.2019")).await;
        let springtime = create_with(&server, 51, title("Springtime Walk")).await;
        let dotted = create_with(&server, 52, title("Sintel.2010.1080p")).await;
        let inside = create_with(&server, 53, title("Xsintel Trailer")).await;
        let spaced = create_with(&server, 54, title("Sintel 2010")).await;
        let accented = create_with(&server, 55, title("Élan Vital")).await;
        let media = catalog::media_names();
        let named = server.upload(&media.metainfo().bytes, None).await.json()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let searched = |query: &str| {
            let server = &server;
            let path = format!("/api/v1/torrents?{query}");
            async move { listed_ids(server, &path).await }
        };
        let cases: [(&str, Vec<&String>); 10] = [
            ("search=spring", vec![&spring, &springtime]),
            ("search=sintel", vec![&spaced, &dotted, &inside]),
            ("search=SINTEL%202010", vec![&spaced, &dotted]),
            ("search=sintel.2010", vec![&spaced, &dotted]),
            ("search=sintel%202014", vec![]),
            ("search=elan", vec![&accented]),
            ("search=media", vec![&named]),
            ("search=sintl", vec![]),
            ("search=sintl&fuzzy=true", vec![&spaced, &dotted]),
            ("search=2011&fuzzy=true", vec![]),
        ];
        for (query, expected) in cases {
            assert_eq!(
                searched(query).await,
                expected.into_iter().cloned().collect::<Vec<_>>(),
                "{query}"
            );
        }
        let typo = create_with(&server, 56, title("Sintle Demo")).await;
        assert_eq!(
            searched("search=sintel&fuzzy=true").await,
            [&spaced, &dotted, &inside, &typo].map(Clone::clone),
            "typo matches rank below exact ones"
        );
        assert_eq!(
            searched("search=%20%20").await.len(),
            8,
            "whitespace alone is no search"
        );

        // SRC-04: pages of a search, and its cursor elsewhere.
        assert_eq!(
            searched("search=sintel&page_size=1").await,
            [&spaced, &dotted, &inside].map(Clone::clone)
        );
        let first = server
            .get("/api/v1/torrents?search=sintel&page_size=1")
            .await
            .json();
        assert_eq!(first["total_count"], 3);
        let next = first["links"]["next"].as_str().unwrap();
        assert!(next.contains("search=sintel"), "{next}");
        let cursor = next.split("cursor=").nth(1).unwrap();
        for query in [
            format!("search=spring&page_size=1&cursor={cursor}"),
            format!("search=sintel&fuzzy=true&page_size=1&cursor={cursor}"),
            format!("page_size=1&cursor={cursor}"),
        ] {
            let reused = server.get(&format!("/api/v1/torrents?{query}")).await;
            assert_problem(&reused, StatusCode::BAD_REQUEST, "malformed-request");
            assert_eq!(errors(&reused, "parameter"), ["cursor"], "{query}");
        }

        // SRC-08.
        let long = "a".repeat(1025);
        for (query, parameter) in [
            (format!("search={long}"), "search"),
            ("search=a&search=b".to_owned(), "search"),
            ("search=a&fuzzy=maybe".to_owned(), "fuzzy"),
        ] {
            let refused = server
                .send_unchecked(empty(Method::GET, &format!("/api/v1/torrents?{query}")))
                .await;
            assert_problem(&refused, StatusCode::BAD_REQUEST, "malformed-request");
            assert_eq!(errors(&refused, "parameter"), [parameter]);
        }
        server.stop().await;
    }

    /// SRC-05 to SRC-07: facets ignore the menu filters and the search, the
    /// listing version follows every change, and pages answer conditional
    /// requests.
    pub async fn facets() {
        let server = TestServer::start().await;
        let movie = create_with(
            &server,
            60,
            json!({ "kind": "movie", "categories": ["Movies", "Kids"], "genres": ["Comedy"] }),
        )
        .await;
        let series = create_with(
            &server,
            61,
            json!({ "kind": "series", "categories": ["Kids"], "genres": ["Drama"] }),
        )
        .await;
        let other = create_with(&server, 62, json!({ "kind": "other" })).await;
        create_with(
            &server,
            63,
            json!({ "kind": "other", "categories": ["Äpfel", "apple", "Zebra"] }),
        )
        .await;
        let page = |query: &str| {
            let server = &server;
            let path = format!("/api/v1/torrents?{query}");
            async move { server.get(&path).await.json() }
        };
        let all = page("").await;
        assert_eq!(all["total_count"], 4);
        assert_eq!(
            all["facets"],
            json!({
                "total_count": 4,
                "uncategorized_count": 1,
                "categories": [
                    { "name": "Kids", "torrent_count": 2 },
                    { "name": "Movies", "torrent_count": 1 },
                    { "name": "Zebra", "torrent_count": 1 },
                    { "name": "apple", "torrent_count": 1 },
                    { "name": "Äpfel", "torrent_count": 1 },
                ],
                "genres": [
                    { "name": "Comedy", "torrent_count": 1 },
                    { "name": "Drama", "torrent_count": 1 },
                ],
                "listing_version": all["facets"]["listing_version"],
            })
        );
        let version = all["facets"]["listing_version"]
            .as_str()
            .unwrap()
            .to_owned();
        let narrowed = page("category=Movies&genre=Drama&uncategorized=true&search=zzz").await;
        assert_eq!(narrowed["total_count"], 0);
        assert_eq!(
            narrowed["facets"], all["facets"],
            "menu filters and search leave facets"
        );
        let movies = page("kind=movie").await;
        assert_eq!(movies["facets"]["total_count"], 1);
        assert_eq!(
            movies["facets"]["categories"],
            json!([{ "name": "Kids", "torrent_count": 1 }, { "name": "Movies", "torrent_count": 1 }])
        );
        assert_ne!(movies["facets"]["listing_version"], version.as_str());

        // SRC-07: conditional requests.
        let read = server.get("/api/v1/torrents").await;
        let etag = read.header(header::ETAG).unwrap().to_owned();
        let cached = server
            .send(with_header(
                Method::GET,
                "/api/v1/torrents",
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(cached.status, StatusCode::NOT_MODIFIED);
        assert_eq!(cached.header(header::ETAG), Some(etag.as_str()));
        let other_query = server
            .send(with_header(
                Method::GET,
                "/api/v1/torrents?page_size=1",
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(
            other_query.status,
            StatusCode::OK,
            "another query, another ETag"
        );

        // SRC-06: every change moves the version.
        let current = || async {
            server.get("/api/v1/torrents").await.json()["facets"]["listing_version"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let mut seen = vec![version];
        let configuration = format!("/api/v1/torrents/{other}/configuration");
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let retitled = server
            .send(merge_patch(
                &configuration,
                &tag,
                &json!({ "title": "New" }),
            ))
            .await;
        let tag = retitled.header(header::ETAG).unwrap().to_owned();
        seen.push(current().await);
        server
            .send(put_poster(
                &format!("/api/v1/torrents/{movie}/poster"),
                "image/png",
                PNG,
            ))
            .await;
        seen.push(current().await);
        server
            .send(merge_patch(
                &configuration,
                &tag,
                &json!({ "desired_state": "paused" }),
            ))
            .await;
        seen.push(current().await);
        server
            .send(empty(Method::DELETE, &format!("/api/v1/torrents/{series}")))
            .await;
        seen.push(current().await);
        create_with(&server, 64, json!({})).await;
        seen.push(current().await);
        let distinct: HashSet<&String> = seen.iter().collect();
        assert_eq!(distinct.len(), seen.len(), "{seen:?}");
        assert_eq!(current().await, *seen.last().unwrap(), "and only then");
        let changed = server
            .send(with_header(
                Method::GET,
                "/api/v1/torrents",
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(changed.status, StatusCode::OK);
        assert_ne!(changed.header(header::ETAG), Some(etag.as_str()));
        server.stop().await;
    }

    /// PRF-01 to PRF-04: profiles are created, renamed under preconditions,
    /// limited, unique by name, and carry avatars, and the device profile
    /// keeps its name and stays.
    pub async fn profiles() {
        let server = TestServer::start().await;
        let listed = server.get("/api/v1/profiles").await;
        assert_eq!(listed.status, StatusCode::OK);
        let names: Vec<(String, String)> = listed.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["name"].as_str().unwrap().to_owned(),
                    item["kind"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("Default".to_owned(), "person".to_owned()),
                ("Devices".to_owned(), "device".to_owned())
            ],
            "the default and device profiles are created at startup"
        );

        // The device profile keeps its name and stays.
        let device = device_profile(&server).await;
        let device_etag = server
            .get(&device)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let renamed_device = server
            .send(merge_patch(&device, &device_etag, &json!({ "name": "TV" })))
            .await;
        assert_problem(&renamed_device, StatusCode::CONFLICT, "lifecycle-conflict");
        let unchanged = server
            .send(merge_patch(
                &device,
                &device_etag,
                &json!({ "name": "Devices" }),
            ))
            .await;
        assert_eq!(
            unchanged.status,
            StatusCode::OK,
            "its own name is no change"
        );
        assert_problem(
            &server.send(empty(Method::DELETE, &device)).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        assert_eq!(
            server.get("/api/v1").await.json()["links"]["profiles"],
            "/api/v1/profiles"
        );
        let created = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "  Alex  " }),
            ))
            .await;
        assert_eq!(created.status, StatusCode::CREATED);
        let path = created.header(header::LOCATION).unwrap().to_owned();
        assert_eq!(created.json()["name"], "Alex");
        let etag = created.header(header::ETAG).unwrap().to_owned();
        let read = server.get(&path).await;
        assert_eq!(read.header(header::ETAG), Some(etag.as_str()));
        let cached = server
            .send(with_header(
                Method::GET,
                &path,
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(cached.status, StatusCode::NOT_MODIFIED);

        // Renaming needs the current ETag.
        let rename = json!({ "name": "Sam" });
        let body = serde_json::to_vec(&rename).unwrap();
        let missing = server
            .send_unchecked(patch(&path, None, &body, "application/merge-patch+json"))
            .await;
        assert_problem(
            &missing,
            StatusCode::PRECONDITION_REQUIRED,
            "precondition-required",
        );
        let stale = server
            .send(merge_patch(&path, "\"prf-stale\"", &rename))
            .await;
        assert_problem(
            &stale,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        let renamed = server.send(merge_patch(&path, &etag, &rename)).await;
        assert_eq!(renamed.status, StatusCode::OK);
        assert_eq!(renamed.json()["name"], "Sam");
        let etag = renamed.header(header::ETAG).unwrap().to_owned();
        let wrong_type = server
            .send_unchecked(patch(&path, Some(&etag), &body, "application/json"))
            .await;
        assert_problem(
            &wrong_type,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        for (body, pointer) in [
            (json!({ "name": null }), "/name"),
            (json!({}), ""),
            (json!({ "id": "x" }), "/id"),
        ] {
            let refused = server
                .send_unchecked(merge_patch(&path, &etag, &body))
                .await;
            assert_problem(
                &refused,
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation-failed",
            );
            assert_eq!(errors(&refused, "pointer"), [pointer]);
        }
        let not_json = server
            .send_unchecked(patch(
                &path,
                Some(&etag),
                b"{",
                "application/merge-patch+json",
            ))
            .await;
        assert_problem(&not_json, StatusCode::BAD_REQUEST, "malformed-request");

        // PRF-02.
        let duplicate = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "Default " }),
            ))
            .await;
        assert_problem(&duplicate, StatusCode::CONFLICT, "duplicate-profile");
        assert_eq!(
            duplicate.json()["profile"],
            server.get("/api/v1/profiles").await.json()["items"][0]["links"]["self"]
        );
        let taken = server
            .send(merge_patch(&path, &etag, &json!({ "name": "Default" })))
            .await;
        assert_problem(&taken, StatusCode::CONFLICT, "duplicate-profile");
        for body in [
            json!({ "name": "" }),
            json!({ "name": "x".repeat(65) }),
            json!({ "name": 3 }),
            json!({}),
        ] {
            let refused = server
                .send_unchecked(json_request(Method::POST, "/api/v1/profiles", &body))
                .await;
            assert_problem(
                &refused,
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation-failed",
            );
        }
        let not_json = server
            .send_unchecked(
                request(Method::POST, "/api/v1/profiles")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(b"{".to_vec())
                    .unwrap(),
            )
            .await;
        assert_problem(&not_json, StatusCode::BAD_REQUEST, "malformed-request");
        let form = server
            .send_unchecked(
                request(Method::POST, "/api/v1/profiles")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(b"Alex".to_vec())
                    .unwrap(),
            )
            .await;
        assert_problem(
            &form,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        let large = json!({ "name": "x".repeat(20_000) });
        for exchange in [
            server
                .send_unchecked(json_request(Method::POST, "/api/v1/profiles", &large))
                .await,
            server
                .send_unchecked(merge_patch(&path, &etag, &large))
                .await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::PAYLOAD_TOO_LARGE,
                "content-too-large",
            );
        }
        for n in 3..=32 {
            let created = server
                .send(json_request(
                    Method::POST,
                    "/api/v1/profiles",
                    &json!({ "name": format!("P{n}") }),
                ))
                .await;
            assert_eq!(created.status, StatusCode::CREATED, "profile {n}");
        }
        let too_many = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "P33" }),
            ))
            .await;
        assert_problem(&too_many, StatusCode::CONFLICT, "too-many-profiles");
        let first = server.get("/api/v1/profiles?page_size=1").await.json();
        assert!(first["links"]["next"].is_string());
        let bad_page = server
            .send_unchecked(empty(Method::GET, "/api/v1/profiles?page_size=0"))
            .await;
        assert_problem(&bad_page, StatusCode::BAD_REQUEST, "malformed-request");

        // PRF-03: an avatar under a poster's rules.
        let avatar = format!("{path}/avatar");
        for method in [Method::GET, Method::HEAD, Method::DELETE] {
            assert_eq!(
                server.send(empty(method.clone(), &avatar)).await.status,
                StatusCode::NOT_FOUND,
                "{method}"
            );
        }
        let uploaded = server.send(put_poster(&avatar, "image/png", PNG)).await;
        assert_eq!(uploaded.status, StatusCode::CREATED);
        assert_eq!(uploaded.header(header::LOCATION), Some(avatar.as_str()));
        let tag = uploaded.header(header::ETAG).unwrap().to_owned();
        let profile = server.get(&path).await;
        assert_eq!(profile.json()["avatar"]["media_type"], "image/png");
        assert_ne!(
            profile.header(header::ETAG),
            Some(etag.as_str()),
            "the avatar is part of the profile"
        );
        let served = server.get(&avatar).await;
        assert_eq!(served.body, PNG);
        assert_eq!(
            served.header(header::X_CONTENT_TYPE_OPTIONS),
            Some("nosniff")
        );
        assert_eq!(
            served.header(header::CONTENT_SECURITY_POLICY),
            Some("sandbox")
        );
        for method in [Method::GET, Method::HEAD] {
            let cached = server
                .send(with_header(
                    method.clone(),
                    &avatar,
                    header::IF_NONE_MATCH,
                    &tag,
                ))
                .await;
            assert_eq!(cached.status, StatusCode::NOT_MODIFIED, "{method}");
        }
        assert_eq!(
            server.send(empty(Method::HEAD, &avatar)).await.status,
            StatusCode::OK
        );
        assert_eq!(
            server
                .send(put_poster(&avatar, "image/jpeg", JPEG))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_problem(
            &server
                .send_unchecked(put_poster(&avatar, "text/plain", PNG))
                .await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        assert_problem(
            &server.send(put_poster(&avatar, "image/png", JPEG)).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        let declared = ((1 << 20) + 1).to_string();
        let large = server
            .send_before_body_ends(
                Method::PUT,
                &avatar,
                &[
                    ("Content-Type", "image/png"),
                    ("Content-Length", declared.as_str()),
                ],
                Vec::new(),
            )
            .await;
        assert_problem(&large, StatusCode::PAYLOAD_TOO_LARGE, "content-too-large");
        assert_eq!(
            server.send(empty(Method::DELETE, &avatar)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(server.get(&path).await.json()["avatar"], Value::Null);

        // Deleting, down to the last profile.
        let unknown = "/api/v1/profiles/prf_aaaaaaaaaaaaaaaaaaaaaaaaaa";
        for exchange in [
            server.get(unknown).await,
            server.send(empty(Method::DELETE, unknown)).await,
            server.send(merge_patch(unknown, &etag, &rename)).await,
            server
                .send(put_poster(&format!("{unknown}/avatar"), "image/png", PNG))
                .await,
        ] {
            assert_problem(&exchange, StatusCode::NOT_FOUND, "not-found");
        }
        let everyone: Vec<String> = listed_ids_of(&server, "/api/v1/profiles").await;
        let people: Vec<&String> = everyone
            .iter()
            .filter(|id| !device.ends_with(id.as_str()))
            .collect();
        assert_eq!(
            people.len(),
            32,
            "the device profile does not count toward the limit"
        );
        for (index, id) in people.iter().enumerate() {
            let deleted = server
                .send(empty(Method::DELETE, &format!("/api/v1/profiles/{id}")))
                .await;
            if index + 1 == people.len() {
                assert_problem(&deleted, StatusCode::CONFLICT, "lifecycle-conflict");
            } else {
                assert_eq!(deleted.status, StatusCode::NO_CONTENT);
            }
        }
        assert_problem(&server.get(&path).await, StatusCode::NOT_FOUND, "not-found");
        server.stop().await;
    }

    /// PRG-01 to PRG-04: progress is saved per profile and file, marks files
    /// viewed, is validated, and goes with its torrent and profile.
    pub async fn progress() {
        let server = TestServer::start().await;
        let default = default_profile(&server).await;
        let other = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "Sam" }),
            ))
            .await
            .header(header::LOCATION)
            .unwrap()
            .to_owned();
        let media = catalog::media_names();
        let torrent = server.upload(&media.metainfo().bytes, None).await.json();
        let torrent_path = torrent["links"]["self"].as_str().unwrap().to_owned();
        let torrent_id = torrent["id"].as_str().unwrap().to_owned();
        let files = file_ids(&server, &torrent_path).await;
        let mkv = &files["video.mkv"];
        let mp4 = &files["video.mp4"];
        let collection = format!("{default}/torrents/{torrent_id}/progress");
        let item = format!("{collection}/{mkv}");

        // PRG-01.
        assert_problem(&server.get(&item).await, StatusCode::NOT_FOUND, "not-found");
        let device = device_profile(&server).await;
        let device_item = format!("{device}/torrents/{torrent_id}/progress/{mkv}");
        assert_problem(
            &server
                .send(put_progress(&device_item, 600.5, 5400.0, false))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        assert_problem(
            &server.send(empty(Method::DELETE, &device_item)).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let mut create = put_progress(&item, 600.5, 5400.0, false);
        create
            .headers_mut()
            .insert(header::IF_MATCH, "*".parse().unwrap());
        assert_problem(
            &server.send(create.clone()).await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        create.headers_mut().remove(header::IF_MATCH);
        create
            .headers_mut()
            .insert(header::IF_NONE_MATCH, "*".parse().unwrap());
        let created = server.send(create.clone()).await;
        assert_eq!(created.status, StatusCode::CREATED);
        assert_eq!(created.header(header::LOCATION), Some(item.as_str()));
        assert_eq!(created.json()["position_seconds"], 600.5);
        assert_eq!(
            created.json()["links"]["content"],
            format!("{torrent_path}/files/{mkv}/content")
        );
        assert_problem(
            &server.send(create).await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        let before = server.get(&item).await;
        let etag: http::HeaderValue = before.header(header::ETAG).unwrap().parse().unwrap();
        let mut cached = empty(Method::GET, &item);
        cached
            .headers_mut()
            .insert(header::IF_NONE_MATCH, etag.clone());
        let not_modified = server.send(cached).await;
        assert_eq!(not_modified.status, StatusCode::NOT_MODIFIED);
        assert_eq!(
            not_modified.header(header::ETAG),
            before.header(header::ETAG)
        );
        let mut replace = put_progress(&item, 900.0, 5400.0, false);
        replace.headers_mut().insert(header::IF_MATCH, etag.clone());
        let mut stale = put_progress(&item, 300.0, 5400.0, false);
        stale.headers_mut().insert(header::IF_MATCH, etag);
        let replaced = server.send(replace).await;
        assert_eq!(replaced.status, StatusCode::OK);
        assert_problem(
            &server.send(stale).await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        assert_eq!(server.get(&item).await.json()["position_seconds"], 900.0);
        let magnet = server.create_magnet(&unknown_magnet(70)).await.json()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let early = format!("{default}/torrents/{magnet}/progress");
        for exchange in [
            server.get(&early).await,
            server.get(&format!("{early}/{mkv}")).await,
            server
                .send(put_progress(&format!("{early}/{mkv}"), 1.0, 10.0, false))
                .await,
            server
                .send(empty(Method::DELETE, &format!("{early}/{mkv}")))
                .await,
        ] {
            assert_problem(&exchange, StatusCode::CONFLICT, "lifecycle-conflict");
        }
        let unknown_file = format!("{collection}/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa");
        for exchange in [
            server.get(&unknown_file).await,
            server
                .send(put_progress(&unknown_file, 1.0, 10.0, false))
                .await,
            server.send(empty(Method::DELETE, &unknown_file)).await,
            server
                .get(&format!(
                    "{default}/torrents/trr_aaaaaaaaaaaaaaaaaaaaaaaaaa/progress"
                ))
                .await,
            server
                .get("/api/v1/profiles/prf_aaaaaaaaaaaaaaaaaaaaaaaaaa/torrents/x/progress")
                .await,
        ] {
            assert_problem(&exchange, StatusCode::NOT_FOUND, "not-found");
        }

        // PRG-02.
        let viewed = server
            .send(put_progress(&item, 4860.0, 5400.0, false))
            .await
            .json();
        assert_eq!(viewed["viewed"], true, "90% marks it viewed");
        assert_eq!(viewed["position_seconds"], 0.0);
        assert!(viewed["viewed_at"].is_string());
        let rewatching = server
            .send(put_progress(&item, 300.0, 5400.0, true))
            .await
            .json();
        assert_eq!(
            rewatching["position_seconds"], 300.0,
            "a viewed file keeps its position"
        );
        assert_eq!(rewatching["viewed_at"], viewed["viewed_at"]);
        let unmarked = server
            .send(put_progress(&item, 300.0, 5400.0, false))
            .await
            .json();
        assert_eq!(
            (unmarked["viewed"].clone(), unmarked["viewed_at"].clone()),
            (json!(false), Value::Null)
        );
        let marked = server
            .send(put_progress(
                &format!("{collection}/{mp4}"),
                50.0,
                100.0,
                true,
            ))
            .await
            .json();
        assert_eq!(
            (marked["viewed"].clone(), marked["position_seconds"].clone()),
            (json!(true), json!(0.0))
        );

        // PRG-03.
        for (body, pointers) in [
            (
                json!({ "position_seconds": 11, "duration_seconds": 10, "viewed": false }),
                vec!["/position_seconds"],
            ),
            (
                json!({ "position_seconds": 0, "duration_seconds": 0, "viewed": false }),
                vec!["/duration_seconds"],
            ),
            (
                json!({ "position_seconds": 1, "duration_seconds": 10, "viewed": false, "x": 1 }),
                vec!["/x"],
            ),
        ] {
            let refused = server
                .send_unchecked(json_request(Method::PUT, &item, &body))
                .await;
            assert_problem(
                &refused,
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation-failed",
            );
            assert_eq!(errors(&refused, "pointer"), pointers);
        }
        let not_json = server
            .send_unchecked(
                request(Method::PUT, &item)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(b"{".to_vec())
                    .unwrap(),
            )
            .await;
        assert_problem(&not_json, StatusCode::BAD_REQUEST, "malformed-request");
        let text = server
            .send_unchecked(
                request(Method::PUT, &item)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(b"1".to_vec())
                    .unwrap(),
            )
            .await;
        assert_problem(
            &text,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        let large = json!({ "position_seconds": 1, "duration_seconds": 2, "viewed": false, "pad": "x".repeat(20_000) });
        assert_problem(
            &server
                .send_unchecked(json_request(Method::PUT, &item, &large))
                .await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );

        // PRG-04: per profile, listed in metadata order, deleted with owners.
        let sams = format!("{other}/torrents/{torrent_id}/progress/{mkv}");
        server.send(put_progress(&sams, 42.0, 5400.0, false)).await;
        assert_eq!(server.get(&item).await.json()["position_seconds"], 300.0);
        assert_eq!(server.get(&sams).await.json()["position_seconds"], 42.0);
        let page = server.get(&collection).await.json();
        let listed: Vec<&str> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["file_id"].as_str().unwrap())
            .collect();
        assert_eq!(listed, [mkv.as_str(), mp4.as_str()], "metadata order");
        let paged = server
            .get(&format!("{collection}?page_size=1"))
            .await
            .json();
        assert!(paged["links"]["next"].is_string());
        let bad_page = server
            .send_unchecked(empty(Method::GET, &format!("{collection}?page_size=0")))
            .await;
        assert_problem(&bad_page, StatusCode::BAD_REQUEST, "malformed-request");
        assert_eq!(
            server.send(empty(Method::DELETE, &item)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_problem(&server.get(&item).await, StatusCode::NOT_FOUND, "not-found");
        assert_eq!(
            server.send(empty(Method::DELETE, &other)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            server
                .send(empty(Method::DELETE, &torrent_path))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        let again = server.upload(&media.metainfo().bytes, None).await.json();
        let again_id = again["id"].as_str().unwrap();
        let page = server
            .get(&format!("{default}/torrents/{again_id}/progress"))
            .await
            .json();
        assert_eq!(
            page["items"],
            json!([]),
            "a new torrent starts without progress"
        );
        server.stop().await;
    }

    /// UPN-01 to UPN-05: up next resumes files, moves a series to its next
    /// episode, honors dismissals, and answers conditional requests.
    pub async fn up_next() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let up_next = format!("{profile}/up-next");
        let media = catalog::media_names();
        let movies = server.upload(&media.metainfo().bytes, None).await.json();
        let movies_id = movies["id"].as_str().unwrap().to_owned();
        let movie_files = file_ids(&server, movies["links"]["self"].as_str().unwrap()).await;
        let show = series();
        server.engine.add_fixture(&show);
        let shows = server.upload(&show.metainfo().bytes, None).await.json();
        assert_eq!(shows["kind"], "series");
        let shows_id = shows["id"].as_str().unwrap().to_owned();
        let episodes = file_ids(&server, shows["links"]["self"].as_str().unwrap()).await;
        let progress =
            |torrent: &str, file: &str| format!("{profile}/torrents/{torrent}/progress/{file}");
        let entries = || async {
            server.get(&up_next).await.json()["items"]
                .as_array()
                .unwrap()
                .clone()
        };
        assert_eq!(entries().await, Vec::<Value>::new());

        // UPN-01: video files, above 1% only, including MPEG-2 transport
        // streams with the `.m2ts` extension.
        server
            .send(put_progress(
                &progress(&movies_id, &movie_files["video.mkv"]),
                0.5,
                100.0,
                false,
            ))
            .await;
        server
            .send(put_progress(
                &progress(&movies_id, &movie_files["video.mp4"]),
                30.0,
                100.0,
                false,
            ))
            .await;
        let listed = entries().await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["reason"], "resume");
        assert_eq!(listed[0]["file"]["id"], movie_files["video.mp4"].as_str());
        assert_eq!(listed[0]["progress"]["position_seconds"], 30.0);
        assert_eq!(listed[0]["torrent"]["id"], movies_id.as_str());
        let blu_ray = disc("blu-ray", 45, "STREAM", &["00000.m2ts", "00001.clpi"]);
        server.engine.add_fixture(&blu_ray);
        let blu_ray = server.upload(&blu_ray.metainfo().bytes, None).await.json();
        let blu_ray_id = blu_ray["id"].as_str().unwrap().to_owned();
        let blu_ray_files = file_ids(&server, blu_ray["links"]["self"].as_str().unwrap()).await;
        server
            .send(put_progress(
                &progress(&blu_ray_id, &blu_ray_files["00000.m2ts"]),
                30.0,
                100.0,
                false,
            ))
            .await;
        let listed = entries().await;
        assert_eq!(listed.len(), 2, "M2TS files are video");
        assert_eq!(
            listed[0]["file"]["id"],
            blu_ray_files["00000.m2ts"].as_str()
        );
        let removed = server
            .send(empty(
                Method::DELETE,
                blu_ray["links"]["self"].as_str().unwrap(),
            ))
            .await;
        assert_eq!(removed.status, StatusCode::NO_CONTENT);
        assert_eq!(entries().await.len(), 1, "removal leaves the movie");

        // UPN-02: viewing an episode moves its series to the next one.
        server
            .send(put_progress(
                &progress(&shows_id, &episodes["Series.S01E01.mkv"]),
                95.0,
                100.0,
                false,
            ))
            .await;
        let listed = entries().await;
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["reason"], "next_episode", "most recent first");
        assert_eq!(
            listed[0]["file"]["id"],
            episodes["Series.S01E02.mkv"].as_str()
        );
        assert_eq!(listed[0]["progress"], Value::Null);
        let series_entry = listed[0]["id"].as_str().unwrap().to_owned();
        let entry = server.get(&format!("{up_next}/{series_entry}")).await;
        assert_eq!(entry.status, StatusCode::OK);
        assert_eq!(entry.json(), listed[0]);

        // UPN-03: one entry per series, for its latest episode.
        server
            .send(put_progress(
                &progress(&shows_id, &episodes["Series.S01E02.mkv"]),
                10.0,
                100.0,
                false,
            ))
            .await;
        server
            .send(put_progress(
                &progress(&shows_id, &episodes["Series.S01E03.mkv"]),
                20.0,
                100.0,
                false,
            ))
            .await;
        let listed = entries().await;
        assert_eq!(listed.len(), 2);
        assert_eq!(
            (listed[0]["reason"].clone(), listed[0]["id"].clone()),
            (json!("resume"), json!(series_entry))
        );
        assert_eq!(
            listed[0]["file"]["id"],
            episodes["Series.S01E03.mkv"].as_str()
        );
        server
            .send(put_progress(
                &progress(&shows_id, &episodes["Series.S01E03.mkv"]),
                99.0,
                100.0,
                false,
            ))
            .await;
        let listed = entries().await;
        assert_eq!(listed.len(), 1, "the last episode viewed leaves no entry");

        // UPN-05: conditional requests.
        let read = server.get(&up_next).await;
        let etag = read.header(header::ETAG).unwrap().to_owned();
        let cached = server
            .send(with_header(
                Method::GET,
                &up_next,
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(cached.status, StatusCode::NOT_MODIFIED);

        // UPN-04: dismissal, until progress returns.
        let movie_entry = listed[0]["id"].as_str().unwrap().to_owned();
        let entry_path = format!("{up_next}/{movie_entry}");
        assert_eq!(
            server.send(empty(Method::DELETE, &entry_path)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(entries().await, Vec::<Value>::new());
        assert_problem(
            &server.send(empty(Method::DELETE, &entry_path)).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_problem(
            &server.get(&entry_path).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let changed = server
            .send(with_header(
                Method::GET,
                &up_next,
                header::IF_NONE_MATCH,
                &etag,
            ))
            .await;
        assert_eq!(
            changed.status,
            StatusCode::OK,
            "a dismissal changes the page"
        );
        server
            .send(put_progress(
                &progress(&movies_id, &movie_files["video.mp4"]),
                40.0,
                100.0,
                false,
            ))
            .await;
        let listed = entries().await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], movie_entry.as_str(), "the same ID");

        assert_problem(
            &server
                .get("/api/v1/profiles/prf_aaaaaaaaaaaaaaaaaaaaaaaaaa/up-next")
                .await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let bad_page = server
            .send_unchecked(empty(Method::GET, &format!("{up_next}?page_size=0")))
            .await;
        assert_problem(&bad_page, StatusCode::BAD_REQUEST, "malformed-request");
        server.stop().await;
    }

    /// PRF-04: a person profile that has the device profile's name keeps
    /// it, and no default profile is added beside it.
    pub async fn device_profile_name_taken() {
        let data = tempfile::TempDir::new().unwrap();
        {
            let (store, _) = torrplay_store::Store::open(data.path()).unwrap();
            store
                .insert_profile(&torrplay_core::profiles::Profile {
                    id: torrplay_core::id::ProfileId::from_random_bytes(
                        [7; torrplay_core::id::TORRENT_ID_RANDOM_BYTES],
                    ),
                    name: "Devices".into(),
                    kind: torrplay_core::profiles::ProfileKind::Person,
                    created_at: std::time::SystemTime::UNIX_EPOCH,
                    avatar: None,
                })
                .await
                .unwrap();
        }
        let server = TestServer::start_in(data).await;
        let listed = server.get("/api/v1/profiles").await.json();
        let names: Vec<(&str, &str)> = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["name"].as_str().unwrap(),
                    item["kind"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(names, [("Devices", "person"), ("Devices 2", "device")]);
        server.stop().await;
    }

    /// PRG-05 and PRF-04: profiles, avatars, progress, and dismissals
    /// survive a restart, and the device profile keeps its ID.
    pub async fn profiles_restart() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        server
            .send(put_poster(&format!("{profile}/avatar"), "image/png", PNG))
            .await;
        let media = catalog::media_names();
        let torrent = server.upload(&media.metainfo().bytes, None).await.json();
        let torrent_id = torrent["id"].as_str().unwrap().to_owned();
        let files = file_ids(&server, torrent["links"]["self"].as_str().unwrap()).await;
        let item = format!(
            "{profile}/torrents/{torrent_id}/progress/{}",
            files["video.mkv"]
        );
        server.send(put_progress(&item, 30.0, 100.0, false)).await;
        let other = format!(
            "{profile}/torrents/{torrent_id}/progress/{}",
            files["video.mp4"]
        );
        server.send(put_progress(&other, 30.0, 100.0, false)).await;
        let up_next = format!("{profile}/up-next");
        let dismissed = server.get(&up_next).await.json()["items"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        server
            .send(empty(Method::DELETE, &format!("{up_next}/{dismissed}")))
            .await;
        let profile_before = server.get(&profile).await;
        let progress_before = server.get(&item).await.json();
        let mut up_next_before = server.get(&up_next).await.json();
        up_next_before["items"][0]["torrent"]["observed_state"] = json!("idle");
        let avatar_before = server.get(&format!("{profile}/avatar")).await;

        let device = device_profile(&server).await;

        let server = server.restart().await;
        assert_eq!(
            device_profile(&server).await,
            device,
            "the device profile keeps its ID"
        );
        let profile_after = server.get(&profile).await;
        assert_eq!(profile_after.json(), profile_before.json());
        assert_eq!(
            profile_after.header(header::ETAG),
            profile_before.header(header::ETAG)
        );
        assert_eq!(server.get(&item).await.json(), progress_before);
        assert_eq!(
            server.get(&up_next).await.json(),
            up_next_before,
            "the dismissal holds"
        );
        let avatar_after = server.get(&format!("{profile}/avatar")).await;
        assert_eq!(avatar_after.body, avatar_before.body);
        assert_eq!(
            avatar_after.header(header::ETAG),
            avatar_before.header(header::ETAG)
        );
        assert_eq!(
            listed_ids_of(&server, "/api/v1/profiles").await.len(),
            2,
            "no second default or device profile"
        );
        server.stop().await;
    }

    fn estimate_request(path: &str, etag: &str, progress: &Value) -> http::Request<Vec<u8>> {
        let mut request = json_request(Method::POST, path, progress);
        request
            .headers_mut()
            .insert(header::IF_MATCH, etag.parse().unwrap());
        request
    }

    /// A single tag observes both records without relying on their timestamps.
    pub async fn title_estimate_preconditions() {
        let server = TestServer::start_with_fixed_clock().await;
        let profile = default_profile(&server).await;
        let title = format!("{profile}/title-progress/tmdb-movie-603");
        let media = catalog::media_names().metainfo();
        let torrent = server.upload(&media.bytes, None).await.json();
        let torrent_id = torrent["id"].as_str().unwrap();
        let torrent_path = torrent["links"]["self"].as_str().unwrap();
        let video = &file_ids(&server, torrent_path).await["video.mkv"];
        let file = format!("{profile}/torrents/{torrent_id}/progress/{video}");
        let path = format!("{title}/estimates/{}/{video}", hex(&media.info_hash));
        let estimate =
            json!({ "position_seconds": 140.0, "duration_seconds": 400.0, "viewed": false });

        let unseen = server.get(&path).await;
        assert_eq!(unseen.json()["progress"], Value::Null);
        let unseen_etag = unseen.header(header::ETAG).unwrap();
        let first_file = server
            .send(put_progress(&file, 100.0, 400.0, false))
            .await
            .json();
        let first_title = server
            .send(put_progress(&title, 110.0, 400.0, false))
            .await
            .json();
        let baseline = server.get(&path).await;
        let before_file = baseline.header(header::ETAG).unwrap();
        assert_ne!(unseen_etag, before_file);

        assert_eq!(
            server.send(empty(Method::DELETE, &file)).await.status,
            StatusCode::NO_CONTENT
        );
        // Restore the exact same representation, including its timestamp.
        let exact_file = server
            .send(put_progress(&file, 100.0, 400.0, false))
            .await
            .json();
        assert_eq!(first_file, exact_file);
        let rejected = server
            .send(estimate_request(&path, before_file, &estimate))
            .await;
        assert_problem(
            &rejected,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        assert_eq!(server.get(&title).await.json(), first_title);

        let baseline = server.get(&path).await;
        let before_title = baseline.header(header::ETAG).unwrap();
        assert_ne!(before_file, before_title);
        let other_title = format!("{profile}/title-progress/tmdb-movie-604");
        server
            .send(put_progress(&other_title, 180.0, 400.0, false))
            .await;
        assert_eq!(
            server.get(&path).await.header(header::ETAG),
            Some(before_title)
        );
        assert_eq!(
            server.send(empty(Method::DELETE, &title)).await.status,
            StatusCode::NO_CONTENT
        );
        let exact_title = server
            .send(put_progress(&title, 260.0, 400.0, false))
            .await
            .json();
        let rejected = server
            .send(estimate_request(&path, before_title, &estimate))
            .await;
        assert_problem(
            &rejected,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        assert_eq!(server.get(&title).await.json(), exact_title);

        let latest = server.get(&path).await;
        let etag = latest.header(header::ETAG).unwrap();
        let written = server.send(estimate_request(&path, etag, &estimate)).await;
        assert_eq!(written.status, StatusCode::OK);
        assert_eq!(written.json()["progress"]["position_seconds"], 140.0);
        assert_ne!(written.header(header::ETAG), Some(etag));

        let saved_title = server.get(&title).await.json();
        let file_path = format!("{torrent_path}/files/{video}");
        assert_eq!(saved_title["torrent_id"], torrent_id);
        assert_eq!(saved_title["file_id"], video.as_str());
        assert_eq!(saved_title["links"]["file"], file_path.as_str());
        assert_eq!(
            saved_title["links"]["content"],
            format!("{file_path}/content")
        );

        let next = server
            .send(estimate_request(
                &path,
                written.header(header::ETAG).unwrap(),
                &estimate,
            ))
            .await;
        assert_eq!(next.status, StatusCode::OK);
        assert_eq!(server.get(&file).await.json(), exact_file);
        server.stop().await;
    }

    /// A same-hash persisted re-add does not hide a retained exact position.
    pub async fn title_estimate_checks_retained_file_progress() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let title = format!("{profile}/title-progress/tmdb-movie-603");
        let media = catalog::media_names();
        let (torrent, _, file) = add_temporary(&server, &media, &profile).await;
        let video = file.rsplit('/').next().unwrap();
        let metainfo = media.metainfo();
        let path = format!("{title}/estimates/{}/{video}", hex(&metainfo.info_hash));
        let estimate =
            json!({ "position_seconds": 140.0, "duration_seconds": 400.0, "viewed": false });
        let baseline = server.get(&path).await;
        let etag = baseline.header(header::ETAG).unwrap();

        let saved = server.send(put_progress(&file, 250.0, 400.0, false)).await;
        assert_eq!(saved.status, StatusCode::CREATED);
        assert_eq!(saved.json()["position_seconds"], 250.0);
        assert_eq!(
            server.send(empty(Method::DELETE, &torrent)).await.status,
            StatusCode::NO_CONTENT
        );
        let persisted = server.upload(&metainfo.bytes, None).await;
        assert_eq!(persisted.status, StatusCode::CREATED);
        let rejected = server.send(estimate_request(&path, etag, &estimate)).await;
        assert_eq!(rejected.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(server.get(&title).await.status, StatusCode::NOT_FOUND);

        let persisted_path = persisted.header(header::LOCATION).unwrap();
        let persisted_id = persisted_path.rsplit('/').next().unwrap();
        let persisted_file = format!("{profile}/torrents/{persisted_id}/progress/{video}");
        let saved = server
            .send(put_progress(&persisted_file, 300.0, 400.0, false))
            .await;
        assert_eq!(saved.status, StatusCode::CREATED);
        assert_eq!(
            server.get(&persisted_file).await.json()["position_seconds"],
            300.0
        );

        let current = server.get(&path).await;
        let etag = current.header(header::ETAG).unwrap();
        assert_eq!(
            server
                .send(empty(Method::DELETE, persisted_path))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        let accepted = server.send(estimate_request(&path, etag, &estimate)).await;
        assert_eq!(accepted.status, StatusCode::CREATED);
        assert_eq!(server.get(&title).await.json()["torrent_id"], Value::Null);
        server.stop().await;
    }

    pub async fn title_estimate_expires_with_temporary_progress() {
        let server = TestServer::start_with_fixed_clock().await;
        let profile = default_profile(&server).await;
        let title = format!("{profile}/title-progress/tmdb-movie-603");
        let media = catalog::media_names();
        let (torrent, _, file) = add_temporary(&server, &media, &profile).await;
        let file_id = file.rsplit('/').next().unwrap();
        let path = format!(
            "{title}/estimates/{}/{file_id}",
            hex(&media.metainfo().info_hash)
        );
        let saved = server.send(put_progress(&file, 250.0, 400.0, false)).await;
        assert_eq!(saved.status, StatusCode::CREATED);
        let observed = server.get(&path).await;
        let tag = observed.header(header::ETAG).unwrap();
        assert_eq!(observed.json()["progress"], Value::Null);

        assert_eq!(
            server.send(empty(Method::DELETE, &torrent)).await.status,
            StatusCode::NO_CONTENT
        );
        server.advance_clock(Duration::from_secs(
            torrplay_core::settings::TEMPORARY_TORRENT_PROGRESS_RETENTION_SECONDS.default,
        ));
        server.app.expire_temporaries().await;
        assert_eq!(
            server.get(&path).await.header(header::ETAG),
            Some(tag),
            "the tag survives torrent removal and the exact retention boundary"
        );

        server.advance_clock(Duration::from_secs(1));
        server.app.expire_temporaries().await;
        let estimate =
            json!({ "position_seconds": 140.0, "duration_seconds": 400.0, "viewed": false });
        assert_problem(
            &server.send(estimate_request(&path, tag, &estimate)).await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        assert_eq!(server.get(&title).await.status, StatusCode::NOT_FOUND);
        let (_, _, file) = add_temporary(&server, &media, &profile).await;
        assert_eq!(server.get(&file).await.status, StatusCode::NOT_FOUND);
        server.stop().await;
    }

    pub async fn title_estimate_rejects_evicted_title() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let profile_id = profile.rsplit('/').next().unwrap();
        let limit = torrplay_core::profiles::TITLE_PROGRESS_LIMIT;
        let titles: Vec<_> = (1..=limit)
            .map(|number| torrplay_api::BackupTitleProgress {
                duration_seconds: 400.0,
                file_id: None,
                position_seconds: 250.0,
                title_key: format!("tmdb-movie-{number}"),
                torrent_id: None,
                updated_at: if number == 1 {
                    "2026-10-19T21:04:00Z"
                } else {
                    "2026-10-19T21:05:00Z"
                }
                .parse()
                .unwrap(),
                viewed_at: None,
            })
            .collect();
        super::backup::restore_title_progress(&server, profile_id, &titles).await;

        let title = format!("{profile}/title-progress/tmdb-movie-1");
        let path = format!(
            "{title}/estimates/{}/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            "a".repeat(40)
        );
        let observed = server.get(&path).await;
        let tag = observed.header(header::ETAG).unwrap();
        assert_eq!(observed.json()["progress"]["position_seconds"], 250.0);

        let replacement = format!("{profile}/title-progress/tmdb-movie-{}", limit + 1);
        let saved = server
            .send(put_progress(&replacement, 100.0, 400.0, false))
            .await;
        assert_eq!(saved.status, StatusCode::CREATED);
        assert_eq!(server.get(&title).await.status, StatusCode::NOT_FOUND);

        let estimate =
            json!({ "position_seconds": 140.0, "duration_seconds": 400.0, "viewed": false });
        assert_problem(
            &server.send(estimate_request(&path, tag, &estimate)).await,
            StatusCode::PRECONDITION_FAILED,
            "precondition-failed",
        );
        assert_eq!(server.get(&title).await.status, StatusCode::NOT_FOUND);
        server.stop().await;
    }

    pub async fn title_estimate_validation() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let device = device_profile(&server).await;
        let progress =
            json!({ "position_seconds": 140.0, "duration_seconds": 400.0, "viewed": false });
        let suffix = "/title-progress/tmdb-movie-603/estimates/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa";
        let path = format!("{profile}{suffix}");
        let known = server.get(&path).await;
        let tag = known.header(header::ETAG).unwrap();
        server.app.store().fail_writes(true);
        let failed = server.send(estimate_request(&path, tag, &progress)).await;
        assert_problem(&failed, StatusCode::INTERNAL_SERVER_ERROR, "internal-error");
        server.app.store().fail_writes(false);
        assert_eq!(server.get(&path).await.header(header::ETAG), Some(tag));
        for (profile, status) in [
            (
                "/api/v1/profiles/prf_aaaaaaaaaaaaaaaaaaaaaaaaaa",
                StatusCode::NOT_FOUND,
            ),
            (device.as_str(), StatusCode::CONFLICT),
        ] {
            let path = format!("{profile}{suffix}");
            for response in [
                server.get(&path).await,
                server.send(estimate_request(&path, tag, &progress)).await,
            ] {
                assert_eq!(response.status, status);
                if status == StatusCode::CONFLICT {
                    assert_problem(&response, status, "lifecycle-conflict");
                    assert_eq!(
                        response.json()["detail"],
                        "Title estimates are available only for person profiles."
                    );
                }
            }
        }
        let malformed_path = path.replace("/tmdb-movie-603/", "/invalid/");
        assert_eq!(
            server
                .send_unchecked(empty(Method::GET, &malformed_path))
                .await
                .status,
            StatusCode::BAD_REQUEST
        );
        for invalid in ["*", "invalid"] {
            let request = estimate_request(&path, invalid, &progress);
            assert_eq!(
                server.send_unchecked(request).await.status,
                StatusCode::BAD_REQUEST
            );
        }
        let missing = json_request(Method::POST, &path, &progress);
        assert_eq!(
            server.send_unchecked(missing).await.status,
            StatusCode::BAD_REQUEST
        );
        for empty_list in ["", ","] {
            let request = estimate_request(&path, empty_list, &progress);
            assert_problem(
                &server.send(request).await,
                StatusCode::PRECONDITION_FAILED,
                "precondition-failed",
            );
        }
        let unchanged = server.get(&path).await;
        assert_eq!(unchanged.header(header::ETAG), Some(tag));
        assert_eq!(unchanged.json()["progress"], Value::Null);

        let mut invalid_media = estimate_request(&path, tag, &progress);
        invalid_media
            .headers_mut()
            .insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        assert_eq!(
            server.send_unchecked(invalid_media).await.status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        let mut large = estimate_request(&path, tag, &progress);
        large.body_mut().resize(16_385, b' ');
        assert_eq!(
            server.send_unchecked(large).await.status,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let invalid = estimate_request(&path, tag, &json!({}));
        assert_eq!(
            server.send_unchecked(invalid).await.status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        server.stop().await;
    }

    pub async fn title_estimate_http_conditions() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let path = format!(
            "{profile}/title-progress/tmdb-movie-603/estimates/{}/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            "a".repeat(40)
        );
        let initial = server.get(&path).await;
        assert_eq!(initial.json()["progress"], Value::Null);
        let tag = initial.header(header::ETAG).unwrap();
        let weak_tag = format!("W/{tag}");
        for matched in [
            server
                .send(with_header(
                    Method::GET,
                    &path,
                    header::IF_NONE_MATCH,
                    &weak_tag,
                ))
                .await,
            server
                .send_raw(with_header(
                    Method::HEAD,
                    &path,
                    header::IF_NONE_MATCH,
                    &weak_tag,
                ))
                .await,
        ] {
            assert_eq!(matched.status, StatusCode::NOT_MODIFIED);
            assert_eq!(matched.header(header::ETAG), Some(tag));
            assert_eq!(matched.header(header::CACHE_CONTROL), Some("no-store"));
            assert_eq!(
                matched.header(header::CONTENT_LOCATION),
                Some(path.as_str())
            );
            assert!(matched.body.is_empty());
        }

        let mut rejected = with_header(Method::GET, &path, header::IF_MATCH, &weak_tag);
        rejected
            .headers_mut()
            .insert(header::IF_NONE_MATCH, header::HeaderValue::from_static("*"));
        // If-Match fails first, despite If-None-Match also matching.
        assert_eq!(
            server.send(rejected).await.status,
            StatusCode::PRECONDITION_FAILED
        );

        let progress =
            json!({ "position_seconds": 140.0, "duration_seconds": 400.0, "viewed": false });
        for excluded in ["*", weak_tag.as_str()] {
            let mut rejected = estimate_request(&path, tag, &progress);
            rejected
                .headers_mut()
                .insert(header::IF_NONE_MATCH, excluded.parse().unwrap());
            assert_problem(
                &server.send(rejected).await,
                StatusCode::PRECONDITION_FAILED,
                "precondition-failed",
            );
        }
        let still_empty = server.get(&path).await;
        assert_eq!(still_empty.header(header::ETAG), Some(tag));
        assert_eq!(still_empty.json()["progress"], Value::Null);
        let mut accepted = estimate_request(&path, tag, &progress);
        accepted.headers_mut().insert(
            header::IF_NONE_MATCH,
            header::HeaderValue::from_static(r#""other""#),
        );
        assert_eq!(server.send(accepted).await.status, StatusCode::CREATED);
        server.stop().await;
    }

    pub async fn title_estimate_creates_title_progress() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let title = format!("{profile}/title-progress/tmdb-movie-603");
        let path = format!(
            "{title}/estimates/{}/fil_aaaaaaaaaaaaaaaaaaaaaaaaaa",
            "a".repeat(40)
        );
        assert_eq!(server.get(&title).await.status, StatusCode::NOT_FOUND);
        let observed = server.get(&path).await;
        assert_eq!(observed.json()["progress"], Value::Null);
        let first = json!({ "position_seconds": 20, "duration_seconds": 100, "viewed": false });
        let created = server
            .send(estimate_request(
                &path,
                observed.header(header::ETAG).unwrap(),
                &first,
            ))
            .await;
        assert_eq!(created.status, StatusCode::CREATED);
        let location = created.header(header::LOCATION).unwrap();
        assert_eq!(location, title);
        assert_eq!(
            created.header(header::CONTENT_LOCATION),
            Some(path.as_str())
        );
        assert_eq!(created.json()["progress"]["position_seconds"], 20.0);
        assert_eq!(server.get(location).await.json()["position_seconds"], 20.0);

        let tag = created.header(header::ETAG).unwrap();
        assert_ne!(Some(tag), observed.header(header::ETAG));
        assert_eq!(Some(tag), server.get(&path).await.header(header::ETAG));
        let next = json!({ "position_seconds": 30, "duration_seconds": 100, "viewed": false });
        let updated = server.send(estimate_request(&path, tag, &next)).await;
        assert_eq!(updated.status, StatusCode::OK);
        assert!(updated.header(header::LOCATION).is_none());
        assert_ne!(updated.header(header::ETAG), Some(tag));
        assert_eq!(updated.json()["progress"]["position_seconds"], 30.0);
        assert_eq!(server.get(location).await.json()["position_seconds"], 30.0);
        server.stop().await;
    }

    pub async fn canceled_progress_deletes_invalidate_title_estimates() {
        use axum::body::Body;
        use axum::extract::ConnectInfo;
        use tower::ServiceExt;

        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let title = format!("{profile}/title-progress/tmdb-movie-603");
        let media = catalog::media_names();
        let (_, _, file) = add_temporary(&server, &media, &profile).await;
        let file_id = file.rsplit('/').next().unwrap();
        let path = format!(
            "{title}/estimates/{}/{file_id}",
            hex(&media.metainfo().info_hash)
        );
        let stored_media = catalog::single_small().metainfo();
        let torrent = server.upload(&stored_media.bytes, None).await.json();
        let torrent_path = torrent["links"]["self"].as_str().unwrap();
        let stored_file_id = &file_ids(&server, torrent_path).await["single-small.bin"];
        let torrent_id = torrent["id"].as_str().unwrap();
        let stored_file = format!("{profile}/torrents/{torrent_id}/progress/{stored_file_id}");
        let stored_path = format!(
            "{title}/estimates/{}/{stored_file_id}",
            hex(&stored_media.info_hash)
        );
        let progress =
            json!({ "position_seconds": 140.0, "duration_seconds": 400.0, "viewed": false });
        let router = torrplay_server::router(server.app.clone());

        for (deleted, estimate) in [
            (&file, &path),
            (&stored_file, &stored_path),
            (&title, &path),
        ] {
            let saved = server
                .send(put_progress(deleted, 250.0, 400.0, false))
                .await;
            assert_eq!(saved.status, StatusCode::CREATED);
            let baseline = server.get(estimate).await;
            let tag = baseline.header(header::ETAG).unwrap();
            let request = request(Method::DELETE, deleted)
                .header(header::HOST, "localhost")
                .extension(ConnectInfo(
                    "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::empty())
                .unwrap();
            let paused = server.app.store().pause_next_write();
            let handler = tokio::spawn(router.clone().oneshot(request));
            let resume = tokio::time::timeout(Duration::from_secs(5), paused)
                .await
                .expect("the deletion reaches the store")
                .expect("the worker pauses the write");
            handler.abort();
            assert!(handler.await.unwrap_err().is_cancelled());
            drop(resume);

            // The estimate shares the write lane and waits for the detached delete.
            assert_problem(
                &server
                    .send(estimate_request(estimate, tag, &progress))
                    .await,
                StatusCode::PRECONDITION_FAILED,
                "precondition-failed",
            );
            assert_eq!(server.get(deleted).await.status, StatusCode::NOT_FOUND);
        }
        let server = server.restart().await;
        assert_eq!(server.get(&title).await.status, StatusCode::NOT_FOUND);
        assert_eq!(server.get(&stored_file).await.status, StatusCode::NOT_FOUND);
        let (_, _, file) = add_temporary(&server, &media, &profile).await;
        assert_eq!(server.get(&file).await.status, StatusCode::NOT_FOUND);
        server.stop().await;
    }

    /// PRG-08 to PRG-11 and the title progress operations' responses:
    /// saving, reading, listing with a prefix across pages, key validation,
    /// the device refusal, failures, and the file last played outliving
    /// its torrent across a restart.
    pub async fn title_progress() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let titles = format!("{profile}/title-progress");
        assert_eq!(
            server.get(&profile).await.json()["links"]["title_progress"],
            titles.as_str(),
            "a profile links its title progress"
        );
        let at = |key: &str| format!("{titles}/{key}");
        let media = catalog::media_names();
        let torrent = server.upload(&media.metainfo().bytes, None).await.json();
        let torrent_id = torrent["id"].as_str().unwrap().to_owned();
        let torrent_path = torrent["links"]["self"].as_str().unwrap().to_owned();
        let video = file_ids(&server, &torrent_path).await["video.mkv"].clone();

        // PRG-08: saving, reading, and listing.
        let first = server
            .send(put_progress(&at("tmdb-tv-1399-s1e1"), 100.0, 2760.0, false))
            .await;
        assert_eq!(first.status, StatusCode::CREATED);
        assert_eq!(
            first.header(header::LOCATION),
            Some(at("tmdb-tv-1399-s1e1").as_str())
        );
        let episode = server
            .send(json_request(
                Method::PUT,
                &at("tmdb-tv-1399-s1e2"),
                &json!({
                    "position_seconds": 812.0,
                    "duration_seconds": 2760.0,
                    "viewed": false,
                    "torrent_id": torrent_id,
                    "file_id": video,
                }),
            ))
            .await;
        assert_eq!(episode.status, StatusCode::CREATED);
        let episode = episode.json();
        assert_eq!(episode["torrent_id"], torrent_id.as_str());
        assert_eq!(
            episode["links"]["file"],
            format!("{torrent_path}/files/{video}").as_str()
        );
        server
            .send(put_progress(&at("tmdb-movie-603"), 10.0, 100.0, false))
            .await;
        let viewed = server
            .send(put_progress(
                &at("tmdb-tv-1399-s1e1"),
                2700.0,
                2760.0,
                false,
            ))
            .await;
        assert_eq!(viewed.status, StatusCode::OK);
        assert_eq!(viewed.json()["viewed"], true, "90% marks it viewed");
        let read = server.get(&at("tmdb-tv-1399-s1e2")).await;
        assert_eq!(read.status, StatusCode::OK);
        assert_eq!(read.json()["position_seconds"], 812.0);

        let mut keys = Vec::new();
        let mut page = format!("{titles}?title_key_prefix=tmdb-tv-1399-&page_size=1");
        loop {
            let listed = server.get(&page).await;
            assert_eq!(listed.status, StatusCode::OK);
            let listed = listed.json();
            for item in listed["items"].as_array().unwrap() {
                keys.push(item["title_key"].as_str().unwrap().to_owned());
            }
            match listed["links"]["next"].as_str() {
                Some(next) => page = next.to_owned(),
                None => break,
            }
        }
        assert_eq!(
            keys,
            ["tmdb-tv-1399-s1e1", "tmdb-tv-1399-s1e2"],
            "the episodes, most recently saved first"
        );
        let all = server.get(&titles).await.json();
        assert_eq!(all["items"].as_array().unwrap().len(), 3);

        // PRG-09: keys, parameters, and bodies the operations refuse.
        for key in ["tmdb-tv-1399", "tmdb-movie-0603", "imdb-603"] {
            for exchange in [
                server.send_unchecked(empty(Method::GET, &at(key))).await,
                server
                    .send_unchecked(put_progress(&at(key), 1.0, 10.0, false))
                    .await,
                server.send_unchecked(empty(Method::DELETE, &at(key))).await,
            ] {
                assert_problem(&exchange, StatusCode::BAD_REQUEST, "malformed-request");
            }
        }
        for query in ["title_key_prefix=", "color=red", "cursor=x"] {
            assert_problem(
                &server
                    .send_unchecked(empty(Method::GET, &format!("{titles}?{query}")))
                    .await,
                StatusCode::BAD_REQUEST,
                "malformed-request",
            );
        }
        for body in [
            json!({ "position_seconds": 1, "duration_seconds": 10, "viewed": false, "torrent_id": torrent_id }),
            json!({ "position_seconds": 1, "duration_seconds": 10, "viewed": false, "torrent_id": torrent_id, "file_id": "fil_aaaaaaaaaaaaaaaaaaaaaaaaaa" }),
            json!({ "position_seconds": 11, "duration_seconds": 10, "viewed": false }),
        ] {
            assert_problem(
                &server
                    .send_unchecked(json_request(Method::PUT, &at("tmdb-movie-603"), &body))
                    .await,
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation-failed",
            );
        }
        assert_problem(
            &server
                .send_unchecked(
                    request(Method::PUT, &at("tmdb-movie-603"))
                        .header(header::CONTENT_TYPE, "text/plain")
                        .body(b"{}".to_vec())
                        .unwrap(),
                )
                .await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported-media-type",
        );
        assert_problem(
            &server
                .send_unchecked(
                    request(Method::PUT, &at("tmdb-movie-603"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(vec![b' '; 16385])
                        .unwrap(),
                )
                .await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "content-too-large",
        );
        let unknown = "/api/v1/profiles/prf_aaaaaaaaaaaaaaaaaaaaaaaaaa/title-progress";
        for exchange in [
            server.get(unknown).await,
            server.get(&format!("{unknown}/tmdb-movie-603")).await,
            server
                .send(put_progress(
                    &format!("{unknown}/tmdb-movie-603"),
                    1.0,
                    10.0,
                    false,
                ))
                .await,
            server
                .send(empty(Method::DELETE, &format!("{unknown}/tmdb-movie-603")))
                .await,
            server.get(&at("tmdb-movie-604")).await,
            server
                .send(empty(Method::DELETE, &at("tmdb-movie-604")))
                .await,
        ] {
            assert_problem(&exchange, StatusCode::NOT_FOUND, "not-found");
        }

        // PRG-10: the device profile's title progress is never saved.
        let device = device_profile(&server).await;
        let device_title = format!("{device}/title-progress/tmdb-movie-603");
        assert_problem(
            &server
                .send(put_progress(&device_title, 1.0, 10.0, false))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        assert_problem(
            &server.get(&device_title).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );

        // Failed writes change nothing.
        server.app.store().fail_writes(true);
        for exchange in [
            server
                .send(put_progress(&at("tmdb-movie-603"), 50.0, 100.0, false))
                .await,
            server
                .send(empty(Method::DELETE, &at("tmdb-movie-603")))
                .await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal-error",
            );
        }
        server.app.store().fail_writes(false);
        assert_eq!(
            server.get(&at("tmdb-movie-603")).await.json()["position_seconds"],
            10.0
        );

        // Deleting clears it.
        assert_eq!(
            server
                .send(empty(Method::DELETE, &at("tmdb-movie-603")))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_problem(
            &server.get(&at("tmdb-movie-603")).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );

        // PRG-11: the file last played outlives its torrent and a restart.
        assert_eq!(
            server
                .send(empty(Method::DELETE, &torrent_path))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        let server = server.restart().await;
        let kept = server.get(&at("tmdb-tv-1399-s1e2")).await;
        assert_eq!(kept.status, StatusCode::OK);
        let kept = kept.json();
        assert_eq!(kept["torrent_id"], torrent_id.as_str());
        assert_eq!(kept["file_id"], video.as_str());
        assert_eq!(kept["position_seconds"], 812.0);
        assert!(
            kept["links"].get("file").is_none() && kept["links"].get("content").is_none(),
            "{kept}"
        );

        server.app.begin_shutdown();
        for exchange in [
            server
                .send(put_progress(&at("tmdb-movie-605"), 1.0, 10.0, false))
                .await,
            server
                .send(empty(Method::DELETE, &at("tmdb-tv-1399-s1e2")))
                .await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
        }
        server.stop().await;
    }

    /// Adds `spec` as a temporary torrent, its metadata retrievable, and
    /// returns its path, its ID, and the path of the profile's progress of
    /// its video.
    async fn add_temporary(
        server: &TestServer,
        spec: &FixtureSpec,
        profile: &str,
    ) -> (String, String, String) {
        server.engine.set_metadata_retrievable(
            torrplay_core::id::InfoHashV1::from_bytes(spec.metainfo().info_hash),
            true,
        );
        let created = create_temporary(server, spec).await;
        assert_eq!(created.status, StatusCode::CREATED);
        let created = created.json();
        let path = created["links"]["self"].as_str().unwrap().to_owned();
        let id = created["id"].as_str().unwrap().to_owned();
        let video = file_ids(server, &path).await["video.mkv"].clone();
        let item = format!("{profile}/torrents/{id}/progress/{video}");
        (path, id, item)
    }

    /// TMP-09 to TMP-12: a temporary torrent's progress is kept by its info
    /// hash, so it outlives the torrent until `temporary_torrent_progress_retention_seconds`
    /// pass, and promotion makes it ordinary progress.
    pub async fn temporary_progress() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let spec = catalog::media_names();

        // TMP-09: saving, reading, listing, and clearing.
        let (path, id, item) = add_temporary(&server, &spec, &profile).await;
        let saved = server.send(put_progress(&item, 30.0, 100.0, false)).await;
        assert_eq!(saved.status, StatusCode::CREATED);
        assert_eq!(server.get(&item).await.json()["position_seconds"], 30.0);
        let listed = server
            .get(&format!("{profile}/torrents/{id}/progress"))
            .await
            .json();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            server.send(empty(Method::DELETE, &item)).await.status,
            StatusCode::NO_CONTENT
        );
        assert_problem(&server.get(&item).await, StatusCode::NOT_FOUND, "not-found");
        let device = device_profile(&server).await;
        let video = item.rsplit('/').next().unwrap();
        assert_problem(
            &server
                .send(put_progress(
                    &format!("{device}/torrents/{id}/progress/{video}"),
                    30.0,
                    100.0,
                    false,
                ))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let up_next = format!("{profile}/up-next");
        server.send(put_progress(&item, 40.0, 100.0, false)).await;
        assert!(
            server.get(&up_next).await.json()["items"]
                .as_array()
                .unwrap()
                .is_empty(),
            "up next leaves temporary torrents out"
        );

        // TMP-10: the progress outlives the torrent.
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        let (path, id, item) = add_temporary(&server, &spec, &profile).await;
        assert_eq!(
            server.get(&item).await.json()["position_seconds"],
            40.0,
            "found again by info hash"
        );

        // TMP-11: promotion makes it ordinary progress, which a restart keeps.
        let configuration = format!("{path}/configuration");
        let tag = server
            .get(&configuration)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let promoted = server
            .send(merge_patch(
                &configuration,
                &tag,
                &json!({ "retention": "persisted" }),
            ))
            .await;
        assert_eq!(promoted.status, StatusCode::OK);
        assert_eq!(server.get(&item).await.json()["position_seconds"], 40.0);
        let server = server.restart().await;
        assert_eq!(server.get(&item).await.json()["position_seconds"], 40.0);
        let entries = server.get(&up_next).await.json();
        assert_eq!(
            entries["items"][0]["torrent"]["id"],
            id.as_str(),
            "{entries}"
        );

        // TMP-12: after the retention, the progress is gone.
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        let (path, _, item) = add_temporary(&server, &spec, &profile).await;
        server.send(put_progress(&item, 50.0, 100.0, false)).await;
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        server.advance_clock(Duration::from_secs(2_592_000 - 60));
        server.app.expire_temporaries().await;
        let (path, _, item) = add_temporary(&server, &spec, &profile).await;
        assert_eq!(
            server.get(&item).await.json()["position_seconds"],
            50.0,
            "kept until the retention passes"
        );
        let before_expiry = server.get(&format!("{item}/snapshot")).await.json();
        assert_eq!(before_expiry["progress"]["position_seconds"], 50.0);
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        server.advance_clock(Duration::from_secs(61));
        server.app.expire_temporaries().await;
        let (path, _, item) = add_temporary(&server, &spec, &profile).await;
        assert_problem(&server.get(&item).await, StatusCode::NOT_FOUND, "not-found");
        assert_problem(
            &server
                .send(checkpoint_save(&item, &before_expiry, 1, 90.0))
                .await,
            StatusCode::CONFLICT,
            "stale-progress-save",
        );
        let recovered = server.get(&format!("{item}/snapshot")).await.json();
        assert_ne!(recovered["revision"], before_expiry["revision"]);
        assert!(recovered["progress"].is_null());
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        let server = server.restart().await;
        let (_, _, item) = add_temporary(&server, &spec, &profile).await;
        assert_problem(&server.get(&item).await, StatusCode::NOT_FOUND, "not-found");
        server.stop().await;
    }

    fn checkpoint_save(
        item: &str,
        snapshot: &Value,
        id: u8,
        position: f64,
    ) -> http::Request<Vec<u8>> {
        json_request(
            Method::PUT,
            item,
            &json!({
                "expected_revision": snapshot["revision"],
                "checkpoint_id": format!("{id:032x}"),
                "progress": {"position_seconds": position, "duration_seconds": 100.0, "viewed": false},
            }),
        )
    }

    pub async fn a_revoked_token_cannot_confirm_a_checkpoint() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let (_, _, item) = add_temporary(&server, &catalog::media_names(), &profile).await;
        let initial = server.get(&format!("{item}/snapshot")).await.json();
        set_first_password(&server).await;
        let (id, secret) = sign_in(&server, "Player", "api").await;
        let (_, admin) = sign_in(&server, "Owner", "api").await;
        let save = |token: &str| {
            let mut request = checkpoint_save(&item, &initial, 1, 40.0);
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            request
        };
        let created = server.send(save(&secret)).await;
        assert_eq!(created.status, StatusCode::CREATED);
        assert_eq!(
            server
                .send(bearer_empty(
                    Method::DELETE,
                    &format!("/api/v1/access-tokens/{id}"),
                    &admin
                ))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_unauthenticated(&server.send(save(&secret)).await, Some("invalid_token"));
        let confirmed = server.send(save(&admin)).await;
        assert_eq!(confirmed.status, StatusCode::OK);
        assert_eq!(confirmed.json(), created.json());
        server.stop().await;
    }

    pub async fn a_refused_registration_keeps_temporary_checkpoint_receipts() {
        refused_registration(false).await;
    }

    pub async fn failed_registration_rollback_blocks_conflicting_temporary_progress() {
        refused_registration(true).await;
    }

    async fn refused_registration(fail_rollback: bool) {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let spec = catalog::media_names();
        let (path, _, item) = add_temporary(&server, &spec, &profile).await;
        let initial = server.get(&format!("{item}/snapshot")).await.json();
        let saved = server.send(checkpoint_save(&item, &initial, 1, 40.0)).await;
        assert_eq!(saved.status, StatusCode::CREATED);
        assert_eq!(
            server.send(empty(Method::DELETE, &path)).await.status,
            StatusCode::NO_CONTENT
        );
        server.engine.set_disk_free_bytes(0);
        let (entered, release) = server.engine.hold_next_add();
        let add = server.send(form(&[
            (
                "metainfo",
                Some("application/x-bittorrent"),
                spec.metainfo().bytes,
            ),
            ("storage_mode", None, b"disk".to_vec()),
        ]));
        let while_pending = async {
            tokio::time::timeout(Duration::from_secs(5), entered)
                .await
                .unwrap()
                .unwrap();
            let listing = server.get("/api/v1/torrents").await.json();
            let id = listing["items"][0]["id"].as_str().unwrap();
            let target = format!(
                "{profile}/torrents/{id}/progress/{}",
                item.rsplit('/').next().unwrap()
            );
            for response in [
                server.get(&format!("{target}/snapshot")).await,
                server
                    .send(checkpoint_save(&target, &initial, 1, 40.0))
                    .await,
                server
                    .send(json_request(
                        Method::PUT,
                        &target,
                        &json!({
                            "position_seconds":25.0, "duration_seconds":100.0, "viewed":false
                        }),
                    ))
                    .await,
            ] {
                assert_problem(&response, StatusCode::CONFLICT, "lifecycle-conflict");
            }
            server.app.store().fail_writes(fail_rollback);
            release.send(()).unwrap();
        };
        let (refused, ()) = tokio::join!(add, while_pending);
        assert_problem(
            &refused,
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient-storage",
        );
        server.app.store().fail_writes(false);
        if fail_rollback {
            let retry = create_temporary(&server, &spec).await;
            assert_eq!(retry.status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                server.get("/api/v1/torrents?retention=any").await.json()["items"],
                json!([])
            );
            server.stop().await;
            return;
        }
        let (_, _, item) = add_temporary(&server, &spec, &profile).await;
        let retried = server.send(checkpoint_save(&item, &initial, 1, 40.0)).await;
        assert_eq!(retried.status, StatusCode::OK);
        assert_eq!(retried.json()["revision"], saved.json()["revision"]);
        server.stop().await;
    }

    pub async fn retained_temporary_progress_cannot_write_to_a_fresh_persisted_registration() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let spec = catalog::media_names();
        let (temporary, _, progress) = add_temporary(&server, &spec, &profile).await;
        let old = server.get(&format!("{progress}/snapshot")).await.json();
        assert_eq!(
            server
                .send(checkpoint_save(&progress, &old, 1, 40.0))
                .await
                .status,
            StatusCode::CREATED
        );
        assert_eq!(
            server.send(empty(Method::DELETE, &temporary)).await.status,
            StatusCode::NO_CONTENT
        );

        let created = server.create_magnet(&magnet(&spec)).await;
        let persisted = created.header(header::LOCATION).unwrap();
        let torrent = server.id_of(&created);
        let video = file_ids(&server, persisted).await["video.mkv"].clone();
        let item = format!("{profile}/torrents/{torrent}/progress/{video}");
        let snapshot = format!("{item}/snapshot");
        let baseline = server.get(&snapshot).await.json();
        assert!(baseline["progress"].is_null());
        assert_problem(
            &server.send(checkpoint_save(&item, &old, 1, 40.0)).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        assert_problem(
            &server.send(checkpoint_save(&item, &old, 2, 41.0)).await,
            StatusCode::CONFLICT,
            "stale-progress-save",
        );
        server.advance_clock(Duration::from_secs(2_592_001));
        server.app.expire_temporaries().await;
        assert_problem(
            &server.send(checkpoint_save(&item, &old, 1, 40.0)).await,
            StatusCode::CONFLICT,
            "stale-progress-save",
        );
        assert_eq!(server.get(&snapshot).await.json(), baseline);
        assert_eq!(
            server
                .send(checkpoint_save(&item, &baseline, 2, 60.0))
                .await
                .status,
            StatusCode::CREATED
        );
        server.stop().await;
    }

    pub async fn temporary_receipts_survive_an_independent_persisted_registration() {
        for write_persisted in [false, true] {
            let server = TestServer::start().await;
            let profile = default_profile(&server).await;
            let spec = catalog::media_names();
            let (path, _, item) = add_temporary(&server, &spec, &profile).await;
            let initial = server.get(&format!("{item}/snapshot")).await.json();
            let saved = server.send(checkpoint_save(&item, &initial, 1, 40.0)).await;
            assert_eq!(saved.status, StatusCode::CREATED);
            assert_eq!(
                server.send(empty(Method::DELETE, &path)).await.status,
                StatusCode::NO_CONTENT
            );
            let created = server.create_magnet(&magnet(&spec)).await;
            let persisted = created.header(header::LOCATION).unwrap();
            if write_persisted {
                let id = server.id_of(&created);
                let file = item.rsplit('/').next().unwrap();
                let other = format!("{profile}/torrents/{id}/progress/{file}");
                let baseline = server.get(&format!("{other}/snapshot")).await.json();
                assert_eq!(
                    server
                        .send(checkpoint_save(&other, &baseline, 2, 70.0))
                        .await
                        .status,
                    StatusCode::CREATED
                );
            }
            assert_eq!(
                server.send(empty(Method::DELETE, persisted)).await.status,
                StatusCode::NO_CONTENT
            );
            let (_, _, readded) = add_temporary(&server, &spec, &profile).await;
            let replay = server
                .send(checkpoint_save(&readded, &initial, 1, 40.0))
                .await;
            assert_eq!(replay.status, StatusCode::OK);
            assert_eq!(replay.json()["revision"], saved.json()["revision"]);
            assert_eq!(replay.json()["position_seconds"], 40.0);
            server.stop().await;
        }
    }

    pub async fn the_first_completion_can_be_recovered_after_temporary_readdition() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let spec = catalog::media_names();
        let (torrent, id, item) = add_temporary(&server, &spec, &profile).await;
        let initial = server.get(&format!("{item}/snapshot")).await.json();
        assert!(initial["progress"].is_null());

        // The first completion's save never reaches the service.
        // Only the read-only snapshot exists before removal and restart.
        assert_eq!(
            server.send(empty(Method::DELETE, &torrent)).await.status,
            StatusCode::NO_CONTENT
        );
        let fresh = server.create_magnet(&magnet(&spec)).await;
        let persisted = fresh.header(header::LOCATION).unwrap();
        let other = item.replace(&id, server.id_of(&fresh).as_str());
        assert_problem(
            &server
                .send(checkpoint_save(&other, &initial, 1, 100.0))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        assert_eq!(
            server.send(empty(Method::DELETE, persisted)).await.status,
            StatusCode::NO_CONTENT
        );
        let server = server.restart().await;
        // The test registry restarts its deterministic ID generator.
        let unrelated = server.create_magnet(&unknown_magnet(0xff)).await;
        assert_eq!(unrelated.status, StatusCode::CREATED);
        let (registration, readded, item) = add_temporary(&server, &spec, &profile).await;
        assert_ne!(id, readded, "this must be a new public torrent ID");
        let readded_snapshot = server.get(&format!("{item}/snapshot")).await.json();
        assert_eq!(readded_snapshot["revision"], initial["revision"]);
        assert!(readded_snapshot["progress"].is_null());
        assert_eq!(
            server
                .send(checkpoint_save(&item, &initial, 1, 100.0))
                .await
                .status,
            StatusCode::CREATED
        );
        let completed = server.get(&format!("{item}/snapshot")).await.json();
        assert_eq!(completed["progress"]["viewed"], true);
        assert_eq!(completed["progress"]["position_seconds"], 0.0);
        assert_eq!(
            server
                .send(empty(Method::DELETE, &registration))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        let (_, latest, item) = add_temporary(&server, &spec, &profile).await;
        assert_ne!(latest, readded);
        let snapshot = server.get(&format!("{item}/snapshot")).await.json();
        assert_eq!(snapshot["revision"], completed["revision"]);
        assert_eq!(snapshot["progress"]["links"]["self"], item);
        assert_eq!(snapshot["progress"]["viewed"], true);
        server.stop().await;
    }

    pub async fn an_untracked_temporary_revision_survives_promotion_and_expires_after_absence() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let spec = catalog::media_names();
        let (temporary, _, item) = add_temporary(&server, &spec, &profile).await;
        let initial = server.get(&format!("{item}/snapshot")).await.json();
        assert_eq!(
            server
                .send(put_progress(&item, 40.0, 100.0, false))
                .await
                .status,
            StatusCode::CREATED
        );
        assert_eq!(
            server.send(empty(Method::DELETE, &item)).await.status,
            StatusCode::NO_CONTENT
        );
        let cleared = server.get(&format!("{item}/snapshot")).await.json();
        assert_ne!(cleared["revision"], initial["revision"]);
        assert_eq!(
            server.send(empty(Method::DELETE, &temporary)).await.status,
            StatusCode::NO_CONTENT
        );
        server.app.expire_temporaries().await;
        server.advance_clock(Duration::from_secs(2_592_001));
        server.app.expire_temporaries().await;

        let (temporary, _, item) = add_temporary(&server, &spec, &profile).await;
        let snapshot = format!("{item}/snapshot");
        let after_expiry = server.get(&snapshot).await.json();
        assert_ne!(after_expiry["revision"], initial["revision"]);
        assert_ne!(after_expiry["revision"], cleared["revision"]);
        let configuration = format!("{temporary}/configuration");
        let current = server.get(&configuration).await;
        assert_eq!(
            server
                .send(merge_patch(
                    &configuration,
                    current.header(header::ETAG).unwrap(),
                    &json!({ "retention": "persisted" }),
                ))
                .await
                .status,
            StatusCode::OK
        );
        assert_eq!(after_expiry["temporary"], true);
        let promoted = server.get(&snapshot).await.json();
        assert_eq!(promoted["temporary"], false);
        assert_eq!(promoted["revision"], after_expiry["revision"]);
        server.stop().await;
    }

    async fn persisted_progress_path(server: &TestServer) -> String {
        let profile = default_profile(server).await;
        let spec = catalog::media_names();
        let uploaded = server.upload(&spec.metainfo().bytes, None).await;
        let torrent = server.id_of(&uploaded);
        let file =
            file_ids(server, uploaded.header(header::LOCATION).unwrap()).await["video.mkv"].clone();
        format!("{profile}/torrents/{torrent}/progress/{file}")
    }

    fn local_api_request(
        mut request: http::Request<axum::body::Body>,
    ) -> http::Request<axum::body::Body> {
        request
            .headers_mut()
            .insert(header::HOST, "localhost".parse().unwrap());
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
        ));
        request
    }

    async fn race_progress_writes(
        server: &TestServer,
        first: http::Request<Vec<u8>>,
        second: http::Request<Vec<u8>>,
    ) -> (Exchange, Exchange) {
        use axum::body::{Body, to_bytes};
        use tower::ServiceExt;

        let paused = server.app.store().pause_next_write();
        let competing = async {
            let resume = tokio::time::timeout(Duration::from_secs(5), paused)
                .await
                .expect("the first write reaches the store")
                .unwrap();
            // A duplicate applied twice would now have a different updated_at.
            server.advance_clock(Duration::from_secs(1));
            // Hold the first write until the second PUT handler consumes its
            // body. Starting two HTTP requests alone permits serial execution.
            let (read, consumed) = tokio::sync::oneshot::channel();
            let request = second.clone().map(|bytes| {
                Body::from_stream(futures_util::stream::once(async move {
                    read.send(()).unwrap();
                    Ok::<_, std::convert::Infallible>(bytes)
                }))
            });
            let router = torrplay_server::router(server.app.clone());
            let response = router.oneshot(local_api_request(request));
            tokio::pin!(response);
            tokio::select! {
                _ = &mut response => panic!("second PUT finished while the first was paused"),
                result = tokio::time::timeout(Duration::from_secs(5), consumed) => {
                    result.expect("second PUT reaches the handler").unwrap();
                }
            }
            resume.send(()).unwrap();
            let (parts, body) = response.await.unwrap().into_parts();
            let body = to_bytes(body, 16_384).await.unwrap().to_vec();
            let response = http::Response::from_parts(parts, body);
            torrplay_contract::contract()
                .unwrap()
                .check(&second, &response)
                .unwrap();
            let (parts, body) = response.into_parts();
            Exchange {
                status: parts.status,
                headers: parts.headers,
                body,
            }
        };
        tokio::join!(server.send(first), competing)
    }

    pub async fn concurrent_progress_checkpoints_accept_only_one_distinct_sample() {
        let server = TestServer::start_with_fixed_clock().await;
        let item = persisted_progress_path(&server).await;
        let snapshot = format!("{item}/snapshot");
        let initial = server.get(&snapshot).await.json();
        let (a, b) = race_progress_writes(
            &server,
            checkpoint_save(&item, &initial, 1, 20.0),
            checkpoint_save(&item, &initial, 2, 60.0),
        )
        .await;
        assert_eq!(a.status, StatusCode::CREATED);
        assert_problem(&b, StatusCode::CONFLICT, "stale-progress-save");
        let current = server.get(&snapshot).await.json();
        assert_eq!(current["revision"], a.json()["revision"]);
        assert_eq!(current["progress"]["position_seconds"], 20.0);
        server.stop().await;
    }

    pub async fn concurrent_identical_checkpoints_commit_once() {
        let server = TestServer::start_with_fixed_clock().await;
        let item = persisted_progress_path(&server).await;
        let snapshot = format!("{item}/snapshot");
        let initial = server.get(&snapshot).await.json();
        let save = checkpoint_save(&item, &initial, 1, 20.0);
        let (a, b) = race_progress_writes(&server, save.clone(), save).await;
        assert_eq!(a.status, StatusCode::CREATED);
        assert_eq!(b.status, StatusCode::OK);
        assert_eq!(a.json(), b.json());
        let current = server.get(&snapshot).await.json();
        assert_eq!(current["revision"], a.json()["revision"]);
        assert_eq!(current["progress"]["updated_at"], a.json()["updated_at"]);
        server.stop().await;
    }

    pub async fn an_ordinary_progress_write_invalidates_a_concurrent_checkpoint() {
        let server = TestServer::start_with_fixed_clock().await;
        let item = persisted_progress_path(&server).await;
        let snapshot = format!("{item}/snapshot");
        let initial = server.get(&snapshot).await.json();
        let save = checkpoint_save(&item, &initial, 1, 20.0);
        let (ordinary, guarded) = race_progress_writes(
            &server,
            put_progress(&item, 60.0, 100.0, false),
            save.clone(),
        )
        .await;
        assert_eq!(ordinary.status, StatusCode::CREATED);
        assert_problem(&guarded, StatusCode::CONFLICT, "stale-progress-save");
        assert_problem(
            &server.send(save).await,
            StatusCode::CONFLICT,
            "stale-progress-save",
        );
        let current = server.get(&snapshot).await.json();
        assert_eq!(current["progress"]["position_seconds"], 60.0);
        assert_ne!(current["revision"], initial["revision"]);
        server.stop().await;
    }

    pub async fn restoring_saved_progress_invalidates_the_checkpoint_and_its_revision() {
        for temporary in [false, true] {
            let server = TestServer::start().await;
            let profile = default_profile(&server).await;
            let spec = catalog::media_names();
            let item = if temporary {
                add_temporary(&server, &spec, &profile).await.2
            } else {
                persisted_progress_path(&server).await
            };
            let initial = server.get(&format!("{item}/snapshot")).await.json();
            let save = server.send(checkpoint_save(&item, &initial, 1, 35.)).await;
            assert_eq!(save.status, StatusCode::CREATED);
            let committed = save.json();
            let archive = server.get("/api/v1/backup").await;
            assert_eq!(archive.status, StatusCode::OK);
            let restore = server.send(super::backup::put_backup(archive.body)).await;
            assert_eq!(restore.status, StatusCode::NO_CONTENT, "{restore:?}");
            super::backup::restored(&server).await;
            let server = server.restart().await;
            let item = if temporary {
                add_temporary(&server, &spec, &profile).await.2
            } else {
                item
            };
            let snapshot = format!("{item}/snapshot");
            let restored = server.get(&snapshot).await.json();
            assert_eq!(restored["progress"]["position_seconds"], 35.);
            assert_ne!(restored["revision"], committed["revision"]);
            for request in [
                checkpoint_save(&item, &initial, 1, 35.),
                checkpoint_save(&item, &committed, 2, 61.),
            ] {
                assert_problem(
                    &server.send(request).await,
                    StatusCode::CONFLICT,
                    "stale-progress-save",
                );
            }
            assert_eq!(server.get(&snapshot).await.json(), restored);
            server.stop().await;
        }
    }

    pub async fn an_unanswered_checkpoint_is_recognized_after_restart() {
        use tower::ServiceExt;

        let server = TestServer::start().await;
        let item = persisted_progress_path(&server).await;
        let snapshot = format!("{item}/snapshot");
        let initial = server.get(&snapshot).await.json();
        let save = checkpoint_save(&item, &initial, 1, 20.0);
        let request = local_api_request(save.clone().map(axum::body::Body::from));
        let paused = server.app.store().pause_next_write();
        let handler = tokio::spawn(torrplay_server::router(server.app.clone()).oneshot(request));
        let resume = tokio::time::timeout(Duration::from_secs(5), paused)
            .await
            .expect("the checkpoint reaches the store")
            .unwrap();
        handler.abort();
        assert!(handler.await.unwrap_err().is_cancelled());
        // Poll the request while the admitted write is still blocked.
        let read = local_api_request(empty(Method::GET, &snapshot).map(axum::body::Body::from));
        let mut pending = std::pin::pin!(torrplay_server::router(server.app.clone()).oneshot(read));
        std::future::poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        resume.send(()).unwrap();
        let response = pending.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let committed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(committed["progress"]["position_seconds"], 20.0);
        let server = server.restart().await;
        server.advance_clock(Duration::from_secs(60));
        let retry = server.send(save).await;
        assert_eq!(retry.status, StatusCode::OK);
        assert_eq!(retry.json()["revision"], committed["revision"]);
        assert_eq!(
            retry.json()["updated_at"],
            committed["progress"]["updated_at"]
        );
        assert_eq!(server.get(&snapshot).await.json(), committed);
        server.stop().await;
    }

    pub async fn progress_checkpoints_use_the_confirmed_revision_and_reject_stale_writes() {
        let server = TestServer::start_with_fixed_clock().await;
        let item = persisted_progress_path(&server).await;
        let snapshot = format!("{item}/snapshot");
        let initial = server.get(&snapshot).await.json();
        assert!(initial["progress"].is_null());
        assert_eq!(initial["temporary"], false);
        let save = || checkpoint_save(&item, &initial, 1, 93.0);
        for header in [header::IF_MATCH, header::IF_NONE_MATCH] {
            let mut request = save();
            request.headers_mut().insert(header, "*".parse().unwrap());
            assert_problem(
                &server.send(request).await,
                StatusCode::BAD_REQUEST,
                "malformed-request",
            );
            assert_eq!(server.get(&snapshot).await.json(), initial);
        }
        for (body, pointer) in [
            (json!({"checkpoint_id":"bad"}), "/checkpoint_id"),
            (
                json!({"checkpoint_id":"00000000000000000000000000000001","progress":0}),
                "/progress",
            ),
            (
                json!({"checkpoint_id":"00000000000000000000000000000001","progress":{"viewed":"false","duration_seconds":100,"position_seconds":1}}),
                "/progress/viewed",
            ),
            (
                json!({"checkpoint_id":"00000000000000000000000000000001","progress":{"viewed":false,"duration_seconds":1000000.0004,"position_seconds":1}}),
                "/progress/duration_seconds",
            ),
            (
                json!({"checkpoint_id":"00000000000000000000000000000001","progress":{"viewed":false,"duration_seconds":1000000,"position_seconds":1000000.0004}}),
                "/progress/position_seconds",
            ),
        ] {
            let mut invalid = body;
            invalid["expected_revision"] = initial["revision"].clone();
            let result = server
                .send_unchecked(json_request(Method::PUT, &item, &invalid))
                .await;
            assert_eq!(result.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(result.json()["errors"][0]["pointer"], pointer);
        }
        let first = server.send(save()).await;
        assert_eq!(first.status, StatusCode::CREATED);
        assert_eq!(first.header(header::LOCATION), Some(item.as_str()));
        let first = first.json();
        assert_eq!(first["position_seconds"], 0.0);
        assert_eq!(first["viewed"], true);
        assert_ne!(first["revision"], initial["revision"]);
        server.advance_clock(Duration::from_secs(60));
        assert_eq!(server.send(save()).await.json(), first);
        let changed = server.send(checkpoint_save(&item, &initial, 1, 94.0)).await;
        assert_problem(&changed, StatusCode::CONFLICT, "stale-progress-save");
        assert_eq!(
            changed.json()["detail"],
            "The expected playback progress revision is no longer current."
        );
        let second = server.send(checkpoint_save(&item, &first, 2, 15.0)).await;
        assert_eq!(second.status, StatusCode::OK);
        assert_ne!(second.json()["revision"], first["revision"]);
        assert_eq!(
            server.send(empty(Method::DELETE, &item)).await.status,
            StatusCode::NO_CONTENT
        );
        let cleared = server.get(&snapshot).await.json();
        assert!(cleared["progress"].is_null());
        assert_ne!(cleared["revision"], initial["revision"]);
        assert_problem(
            &server.send(save()).await,
            StatusCode::CONFLICT,
            "stale-progress-save",
        );
        server.stop().await;
    }

    pub async fn checkpoint_times_are_bounded_before_rounding_and_compared_afterwards() {
        let server = TestServer::start().await;
        let item = persisted_progress_path(&server).await;
        let snapshot = format!("{item}/snapshot");
        let mut revision = server.get(&snapshot).await.json()["revision"].clone();
        for (id, (position, duration, expected)) in [
            (0., 0.0004, Err("/progress/duration_seconds")),
            (0., 0.0005, Ok(0.001)),
            (100.0005, 100., Err("/progress/position_seconds")),
            (100.0004, 100., Ok(100.)),
        ]
        .into_iter()
        .enumerate()
        {
            let body = json!({
                "expected_revision": revision,
                "checkpoint_id": format!("{id:032x}"),
                "progress": {"viewed":false, "duration_seconds":duration, "position_seconds":position}
            });
            let request = json_request(Method::PUT, &item, &body);
            match expected {
                Err(pointer) => {
                    let result = server.send_unchecked(request).await;
                    assert_eq!(result.status, StatusCode::UNPROCESSABLE_ENTITY);
                    assert_eq!(result.json()["errors"][0]["pointer"], pointer);
                }
                Ok(rounded) => {
                    let result = server.send(request).await;
                    assert!(result.status.is_success());
                    let saved = result.json();
                    assert_eq!(saved["duration_seconds"], rounded);
                    assert_eq!(saved["viewed"], position > 0.);
                    revision = saved["revision"].clone();
                }
            }
        }
        server.stop().await;
    }

    pub async fn progress_snapshot_is_discoverable_before_the_first_save() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let spec = catalog::media_names();
        let uploaded = server.upload(&spec.metainfo().bytes, None).await;
        let torrent = server.id_of(&uploaded);
        let path = uploaded.header(header::LOCATION).unwrap();
        let file = file_ids(&server, path).await["video.mkv"].clone();
        let item = format!("{profile}/torrents/{torrent}/progress/{file}");
        let absent = server.get(&item).await;
        assert_eq!(absent.status, StatusCode::NOT_FOUND);
        let (target, relation) = absent
            .header(header::LINK)
            .unwrap()
            .split_once(">; ")
            .unwrap();
        assert_eq!(
            relation,
            "rel=\"tag:skunkie.github.io,2026:torrplay/relations/progress-snapshot\""
        );
        let snapshot_uri = target.strip_prefix('<').unwrap();
        let before = server.get(snapshot_uri).await.json();
        assert!(before["progress"].is_null());
        assert_eq!(before["links"]["self"], snapshot_uri);
        assert_eq!(before["links"]["progress"], item);
        let device = device_profile(&server).await;
        let device_snapshot = snapshot_uri.replacen(&profile, &device, 1);
        assert_problem(
            &server.get(&device_snapshot).await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let missing = torrplay_core::id::FileId::derive(&["absent-video.mkv"]);
        let missing_snapshot = snapshot_uri.replace(&file, &missing.to_string());
        assert_problem(
            &server.get(&missing_snapshot).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        server.app.store().fail_reads(true);
        assert_eq!(
            server.get(snapshot_uri).await.status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        server.app.store().fail_reads(false);
        server.app.store().fail_writes(true);
        assert_eq!(
            server
                .send(checkpoint_save(&item, &before, 1, 20.0))
                .await
                .status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        server.app.store().fail_writes(false);
        assert_eq!(server.get(snapshot_uri).await.json(), before);
        let saved = server.send(checkpoint_save(&item, &before, 1, 20.0)).await;
        assert_eq!(saved.status, StatusCode::CREATED);
        let current = server.get(snapshot_uri).await.json();
        assert_eq!(current["revision"], saved.json()["revision"]);
        assert_eq!(current["progress"]["position_seconds"], 20.0);
        server.stop().await;
    }

    pub async fn progress_snapshot_waiting_on_a_profile_deletion_returns_not_found() {
        use axum::{body::Body, extract::ConnectInfo};
        use std::future::{Future, poll_fn};
        use std::net::SocketAddr;
        use std::pin::pin;
        use std::task::Poll;
        use tower::ServiceExt;

        let server = TestServer::start().await;
        let profile = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({"name": "Sam"}),
            ))
            .await;
        let profile_path = profile.header(header::LOCATION).unwrap();
        let (_, _, item) = add_temporary(&server, &catalog::media_names(), profile_path).await;
        let paused = server.app.store().pause_next_write();
        let deletion = server.send(empty(Method::DELETE, profile_path));
        let queued = async {
            let resume = tokio::time::timeout(Duration::from_secs(5), paused)
                .await
                .unwrap()
                .unwrap();
            let router = torrplay_server::router(server.app.clone());
            let local = |method, path: &str| {
                request(method, path)
                    .header(header::HOST, "localhost")
                    .extension(ConnectInfo(
                        "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
                    ))
            };
            let mut snapshot = pin!(
                router.oneshot(
                    local(Method::GET, &format!("{item}/snapshot"))
                        .body(Body::empty())
                        .unwrap()
                )
            );
            poll_fn(|context| {
                assert!(snapshot.as_mut().poll(context).is_pending());
                Poll::Ready(())
            })
            .await;
            resume.send(()).unwrap();
            assert_eq!(snapshot.await.unwrap().status(), StatusCode::NOT_FOUND);
        };
        let (deleted, ()) = tokio::join!(deletion, queued);
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        server.stop().await;
    }

    /// PRG-06: failed writes change no profile, progress, or dismissal.
    pub async fn profiles_store_failures() {
        let server = TestServer::start().await;
        let profile = default_profile(&server).await;
        let media = catalog::media_names();
        let torrent = server.upload(&media.metainfo().bytes, None).await.json();
        let torrent_id = torrent["id"].as_str().unwrap().to_owned();
        let files = file_ids(&server, torrent["links"]["self"].as_str().unwrap()).await;
        let item = format!(
            "{profile}/torrents/{torrent_id}/progress/{}",
            files["video.mkv"]
        );
        server.send(put_progress(&item, 30.0, 100.0, false)).await;
        let avatar = format!("{profile}/avatar");
        server.send(put_poster(&avatar, "image/png", PNG)).await;
        let extra = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "Sam" }),
            ))
            .await
            .header(header::LOCATION)
            .unwrap()
            .to_owned();
        let up_next = format!("{profile}/up-next");
        let entry = server.get(&up_next).await.json()["items"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let etag = server
            .get(&profile)
            .await
            .header(header::ETAG)
            .unwrap()
            .to_owned();
        let before = (
            server.get(&profile).await.json(),
            server.get(&item).await.json(),
            server.get(&up_next).await.json(),
            listed_ids_of(&server, "/api/v1/profiles").await,
        );

        server.app.store().fail_writes(true);
        for exchange in [
            server
                .send(json_request(
                    Method::POST,
                    "/api/v1/profiles",
                    &json!({ "name": "Kim" }),
                ))
                .await,
            server
                .send(merge_patch(&profile, &etag, &json!({ "name": "Alex" })))
                .await,
            server.send(empty(Method::DELETE, &extra)).await,
            server.send(put_poster(&avatar, "image/jpeg", JPEG)).await,
            server.send(empty(Method::DELETE, &avatar)).await,
            server.send(put_progress(&item, 60.0, 100.0, false)).await,
            server.send(empty(Method::DELETE, &item)).await,
            server
                .send(empty(Method::DELETE, &format!("{up_next}/{entry}")))
                .await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal-error",
            );
        }
        server.app.store().fail_writes(false);
        let after = (
            server.get(&profile).await.json(),
            server.get(&item).await.json(),
            server.get(&up_next).await.json(),
            listed_ids_of(&server, "/api/v1/profiles").await,
        );
        assert_eq!(after, before);
        server.stop().await;
    }

    /// AUT-01: without a password requests need no token, and nothing
    /// issues one; invalid bodies are refused first.
    pub async fn authentication_off() {
        let server = TestServer::start().await;
        assert_problem(
            &server.get("/api/v1/password").await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        let listed = server
            .send(bearer_empty(Method::GET, "/api/v1/torrents", "tpa_unknown"))
            .await;
        assert_eq!(listed.status, StatusCode::OK, "credentials are ignored");
        let sign_in = json!({ "password": PASSWORD, "name": "Laptop" });
        assert_problem(
            &server
                .send(json_request(
                    Method::POST,
                    "/api/v1/access-tokens",
                    &sign_in,
                ))
                .await,
            StatusCode::CONFLICT,
            "lifecycle-conflict",
        );
        let issued = server
            .send(json_request(
                Method::POST,
                "/api/v1/playback-tokens",
                &json!({}),
            ))
            .await;
        assert_eq!(issued.status, StatusCode::NO_CONTENT, "no token is needed");
        assert!(issued.body.is_empty());
        let tokens = server.get("/api/v1/access-tokens").await;
        assert_eq!(tokens.json()["items"], json!([]));
        assert_problem(
            &server
                .send_unchecked(empty(Method::GET, "/api/v1/access-tokens?page_size=0"))
                .await,
            StatusCode::BAD_REQUEST,
            "malformed-request",
        );
        let unknown = "/api/v1/access-tokens/atk_aaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_problem(
            &server.get(unknown).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_problem(
            &server.send(empty(Method::DELETE, unknown)).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_problem(
            &server.send(empty(Method::DELETE, "/api/v1/password")).await,
            StatusCode::NOT_FOUND,
            "not-found",
        );

        for path in [
            "/api/v1/password",
            "/api/v1/access-tokens",
            "/api/v1/playback-tokens",
        ] {
            let method = if path == "/api/v1/password" {
                Method::PUT
            } else {
                Method::POST
            };
            let malformed = request(method.clone(), path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(b"{".to_vec())
                .unwrap();
            assert_problem(
                &server.send_unchecked(malformed).await,
                StatusCode::BAD_REQUEST,
                "malformed-request",
            );
            let text = request(method.clone(), path)
                .header(header::CONTENT_TYPE, "text/plain")
                .body(b"{}".to_vec())
                .unwrap();
            let refused = server.send_unchecked(text).await;
            assert_problem(
                &refused,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported-media-type",
            );
            assert_eq!(refused.header(header::ACCEPT), Some("application/json"));
        }
        let invalid = [
            (
                Method::PUT,
                "/api/v1/password",
                json!({ "password": "short" }),
                "/password",
            ),
            (
                Method::PUT,
                "/api/v1/password",
                json!({ "password": PASSWORD, "current_password": PASSWORD }),
                "/current_password",
            ),
            (
                Method::PUT,
                "/api/v1/password",
                json!({ "password": PASSWORD, "revoke_access_tokens": "yes" }),
                "/revoke_access_tokens",
            ),
            (Method::PUT, "/api/v1/password", json!({}), "/password"),
            (
                Method::POST,
                "/api/v1/access-tokens",
                json!({ "password": PASSWORD, "name": " " }),
                "/name",
            ),
            (
                Method::POST,
                "/api/v1/access-tokens",
                json!({ "password": PASSWORD, "name": "TV", "scope": "admin" }),
                "/scope",
            ),
            (
                Method::POST,
                "/api/v1/access-tokens",
                json!({ "password": PASSWORD, "name": "TV", "expires_in_seconds": 60 }),
                "/expires_in_seconds",
            ),
            (
                Method::POST,
                "/api/v1/access-tokens",
                json!({ "name": "TV" }),
                "/password",
            ),
            (
                Method::POST,
                "/api/v1/playback-tokens",
                json!({ "expires_in_seconds": 59 }),
                "/expires_in_seconds",
            ),
            (
                Method::POST,
                "/api/v1/playback-tokens",
                json!({ "issuer": "me" }),
                "/issuer",
            ),
        ];
        for (method, path, body, member) in invalid {
            let refused = server
                .send_unchecked(json_request(method, path, &body))
                .await;
            assert_problem(
                &refused,
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation-failed",
            );
            assert_eq!(errors(&refused, "pointer"), [member], "{body}");
        }
        server.stop().await;
    }

    /// AUT-02 and AUT-04 to AUT-07: a password turns authentication on;
    /// tokens grant by scope and torrent, and revoking them takes effect at
    /// once.
    pub async fn authentication_on() {
        let logs = LogCapture::start();
        let server = TestServer::start().await;
        let (torrent, content) = uploaded_content(&server, &catalog::single_small()).await;
        let (other_torrent, other_content) =
            uploaded_content(&server, &catalog::multi_boundary()).await;
        let poster = format!("/api/v1/torrents/{torrent}/poster");
        server.send(put_poster(&poster, "image/png", PNG)).await;
        let profile = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "Alex" }),
            ))
            .await
            .json();
        let avatar = format!("{}/avatar", profile["links"]["self"].as_str().unwrap());
        server.send(put_poster(&avatar, "image/png", PNG)).await;
        set_first_password(&server).await;

        // AUT-02: every operation but the public ones needs a token.
        assert_unauthenticated(&server.get("/api/v1/torrents").await, None);
        assert_unauthenticated(&server.get("/api/v1/password").await, None);
        assert_unauthenticated(
            &server
                .send(bearer_empty(Method::GET, "/api/v1/torrents", "tpa_unknown"))
                .await,
            Some("invalid_token"),
        );
        assert_unauthenticated(
            &server
                .send(with_header(
                    Method::GET,
                    "/api/v1/torrents",
                    header::AUTHORIZATION,
                    "Basic dXNlcjpwYXNz",
                ))
                .await,
            Some("invalid_request"),
        );
        for public in [
            "/api/v1",
            "/api/v1/openapi.yaml",
            "/api/v1/reference",
            "/api/v1/reference/scalar.js",
            "/livez",
            "/readyz",
        ] {
            let accept = if public.ends_with(".yaml") {
                "application/yaml"
            } else if public.ends_with(".js") {
                "*/*"
            } else if public.ends_with("reference") {
                "text/html"
            } else {
                "application/json"
            };
            let answered = server
                .send(with_header(Method::GET, public, header::ACCEPT, accept))
                .await;
            assert_eq!(answered.status, StatusCode::OK, "{public}");
        }
        let wrong = server
            .send(json_request(
                Method::POST,
                "/api/v1/access-tokens",
                &json!({ "password": "not the password", "name": "Laptop" }),
            ))
            .await;
        assert_problem(&wrong, StatusCode::FORBIDDEN, "invalid-credentials");
        let (laptop, api) = sign_in(&server, "  Laptop  ", "api").await;
        assert_eq!(
            server
                .send(bearer_empty(Method::GET, "/api/v1/torrents", &api))
                .await
                .status,
            StatusCode::OK
        );
        let password = server
            .send(bearer_empty(Method::GET, "/api/v1/password", &api))
            .await;
        assert_eq!(password.status, StatusCode::OK);
        assert_eq!(password.header(header::CACHE_CONTROL), Some("no-cache"));
        let token_path = format!("/api/v1/access-tokens/{laptop}");
        let token = server
            .send(bearer_empty(Method::GET, &token_path, &api))
            .await;
        assert_eq!(token.json()["name"], "Laptop", "the name is normalized");
        assert_eq!(token.json()["scope"], "api");
        assert!(
            token.json().get("secret").is_none(),
            "only creation shows it"
        );
        let listed = server
            .send(bearer_empty(Method::GET, "/api/v1/access-tokens", &api))
            .await;
        assert_eq!(listed.json()["items"][0]["id"], laptop.as_str());

        // AUT-04: a change needs the current password.
        let change = |body: Value| bearer_json(Method::PUT, "/api/v1/password", &api, &body);
        let missing = server
            .send_unchecked(change(json!({ "password": "a new passphrase" })))
            .await;
        assert_problem(
            &missing,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&missing, "pointer"), ["/current_password"]);
        assert_problem(
            &server
                .send(change(json!({
                    "password": "a new passphrase",
                    "current_password": "a wrong one",
                })))
                .await,
            StatusCode::FORBIDDEN,
            "invalid-credentials",
        );
        let changed = server
            .send(change(json!({
                "password": PASSWORD,
                "current_password": PASSWORD,
            })))
            .await;
        assert_eq!(changed.status, StatusCode::OK);
        assert_eq!(
            server
                .send(bearer_empty(Method::GET, "/api/v1/torrents", &api))
                .await
                .status,
            StatusCode::OK,
            "a change keeps tokens unless it revokes them"
        );

        // AUT-05: a playback access token reads content, posters, and avatars
        // only.
        let (_, television) = sign_in(&server, "Living room TV", "playback").await;
        for path in [content.clone(), format!("{content}?token={television}")] {
            let mut streamed = request(Method::GET, &path);
            if !path.contains("token=") {
                streamed = streamed.header(header::AUTHORIZATION, format!("Bearer {television}"));
            }
            let streamed = server.send(streamed.body(Vec::new()).unwrap()).await;
            assert_eq!(streamed.status, StatusCode::OK, "{path}");
        }
        assert_eq!(
            server
                .send(empty(Method::HEAD, &format!("{poster}?token={television}")))
                .await
                .status,
            StatusCode::OK
        );
        assert_unauthenticated(&server.get(&avatar).await, None);
        for read in [Method::GET, Method::HEAD] {
            assert_eq!(
                server
                    .send(empty(read, &format!("{avatar}?token={television}")))
                    .await
                    .status,
                StatusCode::OK
            );
        }
        for changed in [
            bearer_empty(Method::DELETE, &avatar, &television),
            request(Method::PUT, &avatar)
                .header(header::AUTHORIZATION, format!("Bearer {television}"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(PNG.to_vec())
                .unwrap(),
        ] {
            assert_problem(
                &server.send(changed).await,
                StatusCode::FORBIDDEN,
                "insufficient-scope",
            );
        }
        let scoped = server
            .send(bearer_empty(Method::GET, "/api/v1/torrents", &television))
            .await;
        assert_problem(&scoped, StatusCode::FORBIDDEN, "insufficient-scope");
        assert!(
            scoped
                .header(header::WWW_AUTHENTICATE)
                .unwrap()
                .contains(r#"error="insufficient_scope""#)
        );
        assert_problem(
            &server
                .send(bearer_json(
                    Method::POST,
                    "/api/v1/playback-tokens",
                    &television,
                    &json!({}),
                ))
                .await,
            StatusCode::FORBIDDEN,
            "insufficient-scope",
        );

        // AUT-12: a metrics access token reads the metrics, the system
        // resource, and statistics, as a bearer token only.
        let (_, scraper) = sign_in(&server, "Prometheus", "metrics").await;
        for path in [
            "/metrics",
            "/api/v1/system",
            "/api/v1/statistics",
            "/api/v1/cache/statistics",
        ] {
            let read = server.send(bearer_empty(Method::GET, path, &scraper)).await;
            assert_eq!(read.status, StatusCode::OK, "{path}");
        }
        for path in [
            "/api/v1/torrents".to_owned(),
            format!("/api/v1/torrents/{torrent}/statistics"),
            content.clone(),
        ] {
            assert_problem(
                &server
                    .send(bearer_empty(Method::GET, &path, &scraper))
                    .await,
                StatusCode::FORBIDDEN,
                "insufficient-scope",
            );
        }
        assert_unauthenticated(
            &server.get(&format!("{content}?token={scraper}")).await,
            Some("invalid_token"),
        );
        assert_unauthenticated(&server.get("/metrics").await, None);
        assert_problem(
            &server
                .send(bearer_empty(Method::GET, "/metrics", &television))
                .await,
            StatusCode::FORBIDDEN,
            "insufficient-scope",
        );

        // AUT-06: a playback token of one torrent.
        let one = playback_token(&server, &api, Some(&torrent)).await;
        assert_eq!(
            server
                .send(empty(Method::GET, &format!("{content}?token={one}")))
                .await
                .status,
            StatusCode::OK
        );
        assert_problem(
            &server
                .send(empty(Method::GET, &format!("{other_content}?token={one}")))
                .await,
            StatusCode::FORBIDDEN,
            "insufficient-scope",
        );
        // An avatar belongs to no torrent, so only a token of all of them reads it.
        assert_problem(
            &server
                .send(empty(Method::GET, &format!("{avatar}?token={one}")))
                .await,
            StatusCode::FORBIDDEN,
            "insufficient-scope",
        );
        let every = playback_token(&server, &api, None).await;
        assert_eq!(
            server
                .send(empty(Method::GET, &format!("{avatar}?token={every}")))
                .await
                .status,
            StatusCode::OK
        );
        assert_eq!(
            server
                .send(empty(
                    Method::GET,
                    &format!("{other_content}?token={every}")
                ))
                .await
                .status,
            StatusCode::OK
        );
        let unknown_torrent = server
            .send_unchecked(bearer_json(
                Method::POST,
                "/api/v1/playback-tokens",
                &api,
                &json!({ "torrent_id": "trr_aaaaaaaaaaaaaaaaaaaaaaaaaa" }),
            ))
            .await;
        assert_problem(
            &unknown_torrent,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation-failed",
        );
        assert_eq!(errors(&unknown_torrent, "pointer"), ["/torrent_id"]);
        assert_eq!(other_torrent.len(), torrent.len());

        // AUT-07: an api token never travels in a URL, and a playback token
        // must be intact and current.
        assert_unauthenticated(
            &server
                .send(empty(Method::GET, &format!("{content}?token={api}")))
                .await,
            Some("invalid_token"),
        );
        let mut tampered = one.clone().into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'a' { b'b' } else { b'a' };
        let tampered = String::from_utf8(tampered).unwrap();
        assert_unauthenticated(
            &server
                .send(empty(Method::GET, &format!("{content}?token={tampered}")))
                .await,
            Some("invalid_token"),
        );
        server.advance_clock(Duration::from_secs(86_400));
        assert_unauthenticated(
            &server
                .send(empty(Method::GET, &format!("{content}?token={one}")))
                .await,
            Some("invalid_token"),
        );

        // Revoking the issuer revokes its playback tokens.
        let fresh = playback_token(&server, &api, None).await;
        let (spare, spare_secret) = sign_in(&server, "Phone", "api").await;
        let revoked = server
            .send(bearer_empty(Method::DELETE, &token_path, &spare_secret))
            .await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT);
        assert_unauthenticated(
            &server
                .send(empty(Method::GET, &format!("{content}?token={fresh}")))
                .await,
            Some("invalid_token"),
        );
        assert_unauthenticated(
            &server
                .send(bearer_empty(Method::GET, "/api/v1/torrents", &api))
                .await,
            Some("invalid_token"),
        );
        assert_problem(
            &server
                .send(bearer_empty(Method::GET, &token_path, &spare_secret))
                .await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        assert_problem(
            &server
                .send(bearer_empty(Method::DELETE, &token_path, &spare_secret))
                .await,
            StatusCode::NOT_FOUND,
            "not-found",
        );

        // A change that revokes every token signs every client out.
        let revoking = server
            .send(bearer_json(
                Method::PUT,
                "/api/v1/password",
                &spare_secret,
                &json!({
                    "password": PASSWORD,
                    "current_password": PASSWORD,
                    "revoke_access_tokens": true,
                }),
            ))
            .await;
        assert_eq!(revoking.status, StatusCode::OK);
        for secret in [&spare_secret, &television] {
            assert_unauthenticated(
                &server
                    .send(bearer_empty(Method::GET, &content, secret))
                    .await,
                Some("invalid_token"),
            );
        }
        let _ = spare;

        // Removing the password turns authentication off.
        let (_, last) = sign_in(&server, "Laptop", "api").await;
        let removed = server
            .send(bearer_empty(Method::DELETE, "/api/v1/password", &last))
            .await;
        assert_eq!(removed.status, StatusCode::NO_CONTENT);
        assert_eq!(server.get("/api/v1/torrents").await.status, StatusCode::OK);
        assert_problem(
            &server.get("/api/v1/password").await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        set_first_password(&server).await;
        assert_unauthenticated(
            &server
                .send(bearer_empty(Method::GET, "/api/v1/torrents", &last))
                .await,
            Some("invalid_token"),
        );

        let text = logs.text();
        for secret in [&api, &television, &one, &last] {
            assert!(!text.contains(secret.as_str()), "a credential was logged");
        }
        assert!(!text.contains(PASSWORD), "the password was logged");
        server.stop().await;
    }

    /// AUT-03: wrong passwords make every password check wait.
    pub async fn sign_in_limits() {
        let server = TestServer::start().await;
        set_first_password(&server).await;
        let (_, secret) = sign_in(&server, "Laptop", "api").await;
        let wrong = json!({ "password": "not the password", "name": "Laptop" });
        for _ in 0..5 {
            assert_problem(
                &server
                    .send(json_request(Method::POST, "/api/v1/access-tokens", &wrong))
                    .await,
                StatusCode::FORBIDDEN,
                "invalid-credentials",
            );
        }
        let waiting = server
            .send(json_request(
                Method::POST,
                "/api/v1/access-tokens",
                &json!({ "password": PASSWORD, "name": "Laptop" }),
            ))
            .await;
        assert_problem(&waiting, StatusCode::TOO_MANY_REQUESTS, "too-many-attempts");
        assert_eq!(waiting.header(header::RETRY_AFTER), Some("1"));
        let change = server
            .send(bearer_json(
                Method::PUT,
                "/api/v1/password",
                &secret,
                &json!({ "password": PASSWORD, "current_password": PASSWORD }),
            ))
            .await;
        assert_problem(&change, StatusCode::TOO_MANY_REQUESTS, "too-many-attempts");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        sign_in(&server, "Laptop", "api").await;
        server.stop().await;
    }

    /// The application keeps at most 64 access tokens, and drops expired
    /// ones when it creates another.
    pub async fn access_token_limits() {
        let server = TestServer::start().await;
        set_first_password(&server).await;
        let now = std::time::SystemTime::now();
        for n in 0..64_u8 {
            let token = torrplay_core::credentials::AccessToken {
                id: torrplay_core::id::AccessTokenId::from_random_bytes([n; 16]),
                name: format!("Device {n}"),
                scope: torrplay_core::credentials::Scope::Api,
                created_at: now,
                // One expires within the day.
                expires_at: (n == 0).then(|| now + Duration::from_secs(3600)),
                last_used_at: None,
                digest: torrplay_core::credentials::new_secret().unwrap().1,
            };
            server
                .app
                .store()
                .insert_access_token(&token, &[])
                .await
                .unwrap();
        }
        let server = server.restart().await;
        let sign_in_body = json!({ "password": PASSWORD, "name": "One too many" });
        assert_problem(
            &server
                .send(json_request(
                    Method::POST,
                    "/api/v1/access-tokens",
                    &sign_in_body,
                ))
                .await,
            StatusCode::CONFLICT,
            "too-many-access-tokens",
        );
        server.advance_clock(Duration::from_secs(7200));
        let (_, secret) = sign_in(&server, "Replacing an expired one", "api").await;
        let listed = server
            .send(bearer_empty(
                Method::GET,
                "/api/v1/access-tokens?page_size=200",
                &secret,
            ))
            .await;
        assert_eq!(listed.json()["items"].as_array().unwrap().len(), 64);
        let first = server
            .send(bearer_empty(
                Method::GET,
                "/api/v1/access-tokens?page_size=1",
                &secret,
            ))
            .await;
        let next = first.json()["links"]["next"].as_str().unwrap().to_owned();
        assert_eq!(
            server
                .send(bearer_empty(Method::GET, &next, &secret))
                .await
                .json()["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        server.stop().await;
    }

    /// AUT-09: the password and tokens survive a restart.
    pub async fn authentication_restart() {
        let server = TestServer::start().await;
        set_first_password(&server).await;
        let (_, secret) = sign_in(&server, "Laptop", "api").await;
        let token = playback_token(&server, &secret, None).await;
        let server = server.restart().await;
        assert_unauthenticated(&server.get("/api/v1/torrents").await, None);
        assert_eq!(
            server
                .send(bearer_empty(Method::GET, "/api/v1/torrents", &secret))
                .await
                .status,
            StatusCode::OK
        );
        let (_, content) = {
            let removed = server
                .send(bearer_empty(Method::DELETE, "/api/v1/password", &secret))
                .await;
            assert_eq!(removed.status, StatusCode::NO_CONTENT);
            uploaded_content(&server, &catalog::single_small()).await
        };
        let server = server.restart().await;
        set_first_password(&server).await;
        assert_unauthenticated(
            &server
                .send(empty(Method::GET, &format!("{content}?token={token}")))
                .await,
            Some("invalid_token"),
        );
        server.stop().await;
    }

    /// AUT-13: failed writes change no credential.
    pub async fn authentication_store_failures() {
        let server = TestServer::start().await;
        server.app.store().fail_writes(true);
        assert_problem(
            &server
                .send(json_request(
                    Method::PUT,
                    "/api/v1/password",
                    &json!({ "password": PASSWORD }),
                ))
                .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal-error",
        );
        server.app.store().fail_writes(false);
        assert_problem(
            &server.get("/api/v1/password").await,
            StatusCode::NOT_FOUND,
            "not-found",
        );
        set_first_password(&server).await;
        let (laptop, secret) = sign_in(&server, "Laptop", "api").await;
        server.app.store().fail_writes(true);
        for exchange in [
            server
                .send(json_request(
                    Method::POST,
                    "/api/v1/access-tokens",
                    &json!({ "password": PASSWORD, "name": "Phone" }),
                ))
                .await,
            server
                .send(bearer_empty(
                    Method::DELETE,
                    &format!("/api/v1/access-tokens/{laptop}"),
                    &secret,
                ))
                .await,
            server
                .send(bearer_empty(Method::DELETE, "/api/v1/password", &secret))
                .await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal-error",
            );
        }
        server.app.store().fail_writes(false);
        let listed = server
            .send(bearer_empty(Method::GET, "/api/v1/access-tokens", &secret))
            .await;
        assert_eq!(listed.json()["items"].as_array().unwrap().len(), 1);
        assert_eq!(listed.json()["items"][0]["id"], laptop.as_str());
        server.stop().await;
    }

    /// Credential changes are refused once shutdown begins, and playback
    /// tokens for a torrent wait for the stored torrents.
    pub async fn authentication_unavailable() {
        let server = TestServer::start().await;
        let (torrent, _) = uploaded_content(&server, &catalog::single_small()).await;
        set_first_password(&server).await;
        let (laptop, secret) = sign_in(&server, "Laptop", "api").await;
        let server = server
            .restart_with(torrplay_core::fake::FakeEngine::with_catalog(), false)
            .await;
        assert_problem(
            &server
                .send(bearer_json(
                    Method::POST,
                    "/api/v1/playback-tokens",
                    &secret,
                    &json!({ "torrent_id": torrent }),
                ))
                .await,
            StatusCode::SERVICE_UNAVAILABLE,
            "engine-unavailable",
        );
        server.finish_restore().await;
        server.app.begin_shutdown();
        for exchange in [
            server
                .send(json_request(
                    Method::POST,
                    "/api/v1/access-tokens",
                    &json!({ "password": PASSWORD, "name": "Phone" }),
                ))
                .await,
            server
                .send(bearer_json(
                    Method::PUT,
                    "/api/v1/password",
                    &secret,
                    &json!({ "password": PASSWORD, "current_password": PASSWORD }),
                ))
                .await,
            server
                .send(bearer_empty(
                    Method::DELETE,
                    &format!("/api/v1/access-tokens/{laptop}"),
                    &secret,
                ))
                .await,
            server
                .send(bearer_empty(Method::DELETE, "/api/v1/password", &secret))
                .await,
        ] {
            assert_problem(
                &exchange,
                StatusCode::SERVICE_UNAVAILABLE,
                "engine-unavailable",
            );
        }
        server.stop().await;
    }

    /// Bodies of credential operations are bounded in size and time.
    pub async fn authentication_bodies() {
        let server = TestServer::start_with_body_timeout(Duration::from_millis(200)).await;
        set_first_password(&server).await;
        let (_, secret) = sign_in(&server, "Laptop", "api").await;
        let authorization = format!("Bearer {secret}");
        let partial = br#"{"password":"#.to_vec();
        let length = (partial.len() + 10).to_string();
        for (method, path) in [
            (Method::PUT, "/api/v1/password"),
            (Method::POST, "/api/v1/access-tokens"),
            (Method::POST, "/api/v1/playback-tokens"),
        ] {
            let headers = [
                ("Content-Type", "application/json"),
                ("Authorization", authorization.as_str()),
            ];
            let mut slow = headers.to_vec();
            slow.push(("Content-Length", length.as_str()));
            let timed_out = server
                .send_before_body_ends(method.clone(), path, &slow, partial.clone())
                .await;
            assert_problem(&timed_out, StatusCode::REQUEST_TIMEOUT, "request-timeout");
            let mut large = headers.to_vec();
            large.push(("Content-Length", "20000"));
            let refused = server
                .send_before_body_ends(method, path, &large, Vec::new())
                .await;
            assert_problem(&refused, StatusCode::PAYLOAD_TOO_LARGE, "content-too-large");
        }
        server.stop().await;
    }

    /// AUT-08: requests name an allowed host, except for the health checks.
    pub async fn allowed_hosts() {
        let server = TestServer::start_allowing(&["torrplay.home.arpa", "torrplay", "*.lan"]).await;
        let status = server.get("/api/v1").await.status;
        assert_eq!(status, StatusCode::OK);
        for host in [
            "192.168.1.10:8642",
            "localhost:8642",
            "mypc.local",
            "TorrPlay.home.arpa.",
            "torrplay:8642",
            "NAS.LAN.:8642",
            "media.nas.lan",
        ] {
            let answered = server
                .send(with_header(Method::GET, "/api/v1", header::HOST, host))
                .await;
            assert_eq!(answered.status, StatusCode::OK, "{host}");
        }
        for host in ["evil.example:8642", "lan", "notlan", "nas.lan.example"] {
            let refused = server
                .send(with_header(
                    Method::GET,
                    "/api/v1/torrents",
                    header::HOST,
                    host,
                ))
                .await;
            assert_problem(
                &refused,
                StatusCode::MISDIRECTED_REQUEST,
                "misdirected-request",
            );
            let problem = refused.json();
            let detail = problem["detail"].as_str().unwrap();
            assert!(detail.contains("--allowed-host"));
            assert!(detail.contains("TORRPLAY_ALLOWED_HOSTS"));
        }
        let live = server
            .send(with_header(
                Method::GET,
                "/livez",
                header::HOST,
                "evil.example",
            ))
            .await;
        assert_eq!(live.status, StatusCode::OK, "health checks name no host");
        server.stop().await;
    }

    /// API-25: every operation answers each server state, alone and with
    /// each request fault, with a response the contract documents for it;
    /// the contract's example bodies are accepted, and credentials, media
    /// types, and bodies are refused where they must be.
    pub async fn fault_matrix() {
        let contract = torrplay_contract::contract().unwrap();
        let mut findings = Vec::new();
        for state in ServerState::ALL {
            for fault in RequestFault::ALL {
                let condition = format!("{state:?}, {fault:?}");
                let mut server = TestServer::start().await;
                let mut values = matrix_values(&server).await;
                let mut secret = None;
                if matches!(fault, RequestFault::NoCredential | RequestFault::WrongScope) {
                    set_first_password(&server).await;
                    let (id, token) = sign_in(&server, "Prometheus", "metrics").await;
                    values.insert("access_token_id", id);
                    secret = (fault == RequestFault::WrongScope).then_some(token);
                }
                match state {
                    ServerState::Running => {}
                    ServerState::Restoring => {
                        server = server
                            .restart_with(torrplay_core::fake::FakeEngine::with_catalog(), false)
                            .await;
                    }
                    ServerState::EngineUnavailable => server
                        .engine
                        .set_readiness(Readiness::Unavailable { retry_after: None }),
                    ServerState::ShuttingDown => server.app.begin_shutdown(),
                }
                let mut requests = contract
                    .example_requests(|name| values.get(name).cloned())
                    .unwrap();
                requests.sort_by_key(|torrplay_contract::ExampleRequest { request, .. }| {
                    matrix_order(request)
                });
                for example in requests {
                    findings.extend(
                        send_in_matrix(&server, example, fault, secret.as_deref())
                            .await
                            .into_iter()
                            .map(|finding| format!("{condition}: {finding}")),
                    );
                }
                server.stop().await;
            }
        }
        assert!(findings.is_empty(), "{}", findings.join("\n\n"));
    }

    /// The order the matrix sends requests in: the password and access
    /// tokens last, so a password set by an example leaves the others
    /// unchanged, and deletions before them, so the other operations find
    /// what they address. Up next entries, which follow from progress, go
    /// first among deletions, then nested resources before their parents.
    fn matrix_order(
        request: &http::Request<Vec<u8>>,
    ) -> (bool, bool, bool, std::cmp::Reverse<usize>) {
        let path = request.uri().path();
        let credentials =
            path.starts_with("/api/v1/password") || path.starts_with("/api/v1/access-tokens");
        let delete = request.method() == Method::DELETE;
        let derived = delete && path.contains("/up-next/");
        let depth = if delete { path.matches('/').count() } else { 0 };
        (credentials, delete, !derived, std::cmp::Reverse(depth))
    }

    /// Sends one example request with `fault` applied, and returns how its
    /// response falls short.
    async fn send_in_matrix(
        server: &TestServer,
        example: torrplay_contract::ExampleRequest,
        fault: RequestFault,
        secret: Option<&str>,
    ) -> Vec<String> {
        let torrplay_contract::ExampleRequest {
            operation_id: id,
            example: name,
            secured,
            mut request,
        } = example;
        let media_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_owned());
        // The server reads an image's type from its bytes, which the PNG
        // fixture gives for one type only.
        if media_type
            .as_deref()
            .is_some_and(|media_type| media_type.starts_with("image/") && media_type != "image/png")
        {
            return Vec::new();
        }
        complete_example(server, &mut request).await;
        let has_body = media_type.is_some();
        let headers = request.headers_mut();
        if let Some(secret) = secret {
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {secret}").parse().unwrap(),
            );
        }
        match fault {
            RequestFault::UnacceptableMediaType => {
                headers.insert(header::ACCEPT, "application/x-unknown".parse().unwrap());
            }
            RequestFault::MalformedBody if has_body => *request.body_mut() = b"{".to_vec(),
            _ => {}
        }
        let head = request.method() == Method::HEAD;
        let label = match &name {
            Some(name) => format!("{id} ({name})"),
            None => id.clone(),
        };
        let (exchange, violation) = server.send_reporting(request).await;
        let mut findings: Vec<String> = violation
            .into_iter()
            .map(|violation| format!("{label}: {violation}"))
            .collect();
        let status = exchange.status;
        let expected = match fault {
            // Changing a password needs one set, which this run has not.
            RequestFault::None if id == "setPassword" && name.as_deref() == Some("change") => {
                !status.is_success()
            }
            RequestFault::None => {
                !(name.is_some()
                    && [
                        StatusCode::BAD_REQUEST,
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        StatusCode::UNPROCESSABLE_ENTITY,
                    ]
                    .contains(&status))
            }
            RequestFault::NoCredential => !secured || status == StatusCode::UNAUTHORIZED,
            RequestFault::WrongScope => {
                !secured || METRICS_SCOPE.contains(&id.as_str()) || status == StatusCode::FORBIDDEN
            }
            // Only a response without a representation may ignore Accept.
            RequestFault::UnacceptableMediaType => {
                !status.is_success() || (!head && exchange.body.is_empty())
            }
            RequestFault::MalformedBody => !has_body || !status.is_success(),
        };
        if !expected {
            findings.push(format!("{label}: answered {status}"));
        }
        findings
    }

    /// The operations a metrics access token may use.
    const METRICS_SCOPE: &[&str] = &[
        "getMetrics",
        "getSystem",
        "getStatistics",
        "getCacheStatistics",
    ];

    /// The state of the server a request meets.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ServerState {
        Running,
        Restoring,
        EngineUnavailable,
        ShuttingDown,
    }

    impl ServerState {
        const ALL: [Self; 4] = [
            Self::Running,
            Self::Restoring,
            Self::EngineUnavailable,
            Self::ShuttingDown,
        ];
    }

    /// What is wrong with a request, if anything.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum RequestFault {
        None,
        NoCredential,
        WrongScope,
        UnacceptableMediaType,
        MalformedBody,
    }

    impl RequestFault {
        const ALL: [Self; 5] = [
            Self::None,
            Self::NoCredential,
            Self::WrongScope,
            Self::UnacceptableMediaType,
            Self::MalformedBody,
        ];
    }

    /// Resources for the matrix's requests to address, by path parameter;
    /// the others take the contract's examples.
    async fn matrix_values(server: &TestServer) -> std::collections::HashMap<&'static str, String> {
        let created = server
            .upload(&catalog::media_names().metainfo().bytes, None)
            .await;
        let torrent = created.json()["links"]["self"].as_str().unwrap().to_owned();
        let file = files_of(server, &torrent)
            .await
            .into_iter()
            .find(|file| file["path"].as_array().unwrap().last().unwrap() == "video.mp4")
            .unwrap()["links"]["self"]
            .as_str()
            .unwrap()
            .to_owned();
        let preload = server
            .send(json_request(
                Method::POST,
                &format!("{file}/preloads"),
                &json!({}),
            ))
            .await;
        let viewing = server
            .send(empty(Method::POST, &format!("{file}/viewings")))
            .await;
        let profile = server
            .send(json_request(
                Method::POST,
                "/api/v1/profiles",
                &json!({ "name": "Alex" }),
            ))
            .await;
        let last = |path: &str| path.rsplit('/').next().unwrap().to_owned();
        let (torrent_id, file_id) = (last(&torrent), last(&file));
        let profile_id = profile.json()["id"].as_str().unwrap().to_owned();
        let profile = format!("/api/v1/profiles/{profile_id}");
        let position =
            json!({ "position_seconds": 60.0, "duration_seconds": 600.0, "viewed": false });
        for (put, status) in [
            (
                put_poster(&format!("{torrent}/poster"), "image/png", PNG),
                StatusCode::CREATED,
            ),
            (
                put_poster(&format!("{profile}/avatar"), "image/png", PNG),
                StatusCode::CREATED,
            ),
            (
                json_request(
                    Method::PUT,
                    &format!("{profile}/torrents/{torrent_id}/progress/{file_id}"),
                    &position,
                ),
                StatusCode::CREATED,
            ),
            (
                json_request(
                    Method::PUT,
                    &format!("{profile}/title-progress/tmdb-movie-603"),
                    &position,
                ),
                StatusCode::CREATED,
            ),
        ] {
            let path = put.uri().to_string();
            assert_eq!(server.send(put).await.status, status, "{path}");
        }
        // The file's progress makes it an up next entry.
        let up_next = server.get(&format!("{profile}/up-next")).await.json();
        let up_next_entry_id = up_next["items"][0]["id"].as_str().unwrap().to_owned();
        [
            ("up_next_entry_id", up_next_entry_id),
            ("torrent_id", torrent_id),
            ("file_id", file_id),
            (
                "preload_id",
                preload.json()["id"].as_str().unwrap().to_owned(),
            ),
            (
                "viewing_id",
                viewing.json()["id"].as_str().unwrap().to_owned(),
            ),
            ("profile_id", profile_id),
            ("title_key", "tmdb-movie-603".to_owned()),
        ]
        .into_iter()
        .collect()
    }

    /// Fills in what an example request cannot carry: the current ETag for
    /// `If-Match`, and real bodies for PNG images and forms.
    async fn complete_example(server: &TestServer, request: &mut http::Request<Vec<u8>>) {
        if request.headers().contains_key(header::IF_MATCH) {
            let path = request.uri().path().to_owned();
            let (current, _) = server.send_reporting(empty(Method::GET, &path)).await;
            if let Some(tag) = current.headers.get(header::ETAG) {
                request.headers_mut().insert(header::IF_MATCH, tag.clone());
            }
        }
        let media_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_owned());
        match media_type.as_deref() {
            Some("image/png") => *request.body_mut() = PNG.to_vec(),
            Some("multipart/form-data") => {
                let form = form_request(&catalog::single_small().metainfo().bytes, None);
                let (parts, body) = form.into_parts();
                request.headers_mut().insert(
                    header::CONTENT_TYPE,
                    parts.headers[header::CONTENT_TYPE].clone(),
                );
                *request.body_mut() = body;
            }
            _ => {}
        }
    }

    async fn listed_len(server: &TestServer) -> usize {
        server.get("/api/v1/torrents").await.json()["items"]
            .as_array()
            .unwrap()
            .len()
    }
}

/// Responses no test can produce with the fake engine, with reasons.
const EXEMPT: &[(&str, u16)] = &[
    // These answer from constants and the registry without the engine;
    // only a failure to serialize their bodies could make them 500.
    ("getEntryPoint", 500),
    ("getApiCatalog", 500),
    ("headApiCatalog", 500),
    ("getOpenApiDocument", 500),
    // The page is a constant, and the script a bundle a unit test
    // decompresses, so only a failed worker could make them 500.
    ("getApiReference", 500),
    ("getApiReferenceScript", 500),
    ("getTorrentConfiguration", 500),
    ("getSettings", 500),
    // The run and the process's resources need no engine or store.
    ("getSystem", 500),
    // A process that answers is live.
    ("getLiveness", 503),
    // A HEAD of an image answers from the records without the store.
    ("headTorrentPoster", 500),
    // These answer from the application's own records, as the entry point
    // and a HEAD of an image do.
    ("listProfiles", 500),
    ("getProfile", 500),
    ("headProfileAvatar", 500),
    ("listTorrentProgress", 500),
    ("getFileProgress", 500),
    ("listTitleProgress", 500),
    ("getTitleProgress", 500),
    ("getTitleEstimateState", 500),
    ("listUpNext", 500),
    ("getUpNextEntry", 500),
    // These answer from the credentials in memory, and issuing a playback
    // token stores nothing, so only a failed serialization or signature,
    // which a key the store gave cannot cause, could make them 500.
    ("getPassword", 500),
    ("listAccessTokens", 500),
    ("getAccessToken", 500),
    ("createPlaybackToken", 500),
];

macro_rules! scenarios {
    ($($name:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                scenario::$name().await;
            }
        )*

        /// API-03: every documented response is produced and checked.
        #[tokio::test]
        async fn every_documented_response_is_exercised() {
            $( scenario::$name().await; )*
            let contract = torrplay_contract::contract().unwrap();
            let unexercised = contract.unexercised(EXEMPT);
            assert!(unexercised.is_empty(), "no scenario produces {unexercised:?}");
        }
    };
}

scenarios!(
    service_endpoints,
    backups_hold_the_records,
    backups_restore_elsewhere,
    restore_preparation_gates_writes,
    mobile_archive_contention_and_discovery_conflict,
    restores_replace_what_the_backup_lacks,
    restores_keep_credentials_and_change_etags,
    invalid_backups_change_nothing,
    restore_bounds,
    restores_need_the_engine_and_a_write,
    restored_settings_apply_at_once,
    temporary_torrents,
    temporary_torrent_grace,
    capacity_prefers_grace_over_an_idle_torrent,
    rejected_temporary_upload_keeps_the_grace_torrent,
    failed_grace_promotion_blocks_disk_until_restart,
    temporary_artwork,
    disconnected_settings_write_finishes_engine_updates,
    cache_shrink_stages_only_capacity_until_the_write_succeeds,
    android_retries_requested_dht_after_a_bind_failure,
    named_dht_and_log_settings,
    api_reference,
    api_catalog,
    magnet_creation,
    upload_creation,
    duplicates,
    metainfo,
    torrent_previews,
    concurrent_mobile_uploads_receive_a_retryable_response,
    rejected_sources,
    invalid_creation_bodies,
    torrent_pages,
    configuration_changes,
    methods_and_media_types,
    file_pages,
    content_ranges,
    content_types,
    engine_unavailable,
    deletion,
    statistics,
    observability,
    log_records,
    failures,
    passkey_redaction,
    bodies_refused_while_streaming,
    slow_bodies_time_out,
    engine_faults,
    restart,
    idle_configuration,
    failed_stage_cleanup_preserves_torrent_and_listing_validators,
    store_failures,
    restoring,
    switch_disk_to_memory_without_free_space,
    disk_to_memory_requires_a_space_refusal,
    disk_to_memory_retries_after_growing_the_cache,
    disk_to_memory_cleanup_without_another_patch,
    retry_disk_to_memory_after_failed_cleanup,
    retry_disk_to_memory_after_failed_read,
    retry_disk_to_memory_after_failed_write,
    refused_on_restore,
    settings,
    settings_responses_are_not_cacheable,
    settings_accept_eight_long_unicode_tracker_urls,
    settings_reject_duplicate_udp_tracker_endpoints,
    stored_settings,
    disk_creation,
    storage_transitions,
    cache_capacity_settings,
    preloads,
    viewings,
    title_progress,
    title_estimate_preconditions,
    title_estimate_checks_retained_file_progress,
    title_estimate_expires_with_temporary_progress,
    title_estimate_rejects_evicted_title,
    title_estimate_validation,
    title_estimate_http_conditions,
    title_estimate_creates_title_progress,
    canceled_progress_deletes_invalidate_title_estimates,
    temporary_progress,
    library,
    library_filters,
    posters,
    library_restart,
    library_store_failures,
    search,
    facets,
    profiles,
    progress,
    a_revoked_token_cannot_confirm_a_checkpoint,
    a_refused_registration_keeps_temporary_checkpoint_receipts,
    failed_registration_rollback_blocks_conflicting_temporary_progress,
    retained_temporary_progress_cannot_write_to_a_fresh_persisted_registration,
    temporary_receipts_survive_an_independent_persisted_registration,
    the_first_completion_can_be_recovered_after_temporary_readdition,
    an_untracked_temporary_revision_survives_promotion_and_expires_after_absence,
    concurrent_progress_checkpoints_accept_only_one_distinct_sample,
    concurrent_identical_checkpoints_commit_once,
    an_ordinary_progress_write_invalidates_a_concurrent_checkpoint,
    restoring_saved_progress_invalidates_the_checkpoint_and_its_revision,
    an_unanswered_checkpoint_is_recognized_after_restart,
    progress_checkpoints_use_the_confirmed_revision_and_reject_stale_writes,
    checkpoint_times_are_bounded_before_rounding_and_compared_afterwards,
    progress_snapshot_is_discoverable_before_the_first_save,
    progress_snapshot_waiting_on_a_profile_deletion_returns_not_found,
    up_next,
    device_profile_name_taken,
    profiles_restart,
    profiles_store_failures,
    authentication_off,
    authentication_on,
    sign_in_limits,
    access_token_limits,
    authentication_restart,
    authentication_store_failures,
    authentication_unavailable,
    authentication_bodies,
    allowed_hosts,
    fault_matrix,
);

/// Serves the application's router as if every client had `address`, and
/// returns the base URL and the serving task.
async fn serve_as(
    server: &TestServer,
    address: &str,
) -> (String, tokio::task::JoinHandle<std::io::Result<()>>) {
    use axum::extract::connect_info::MockConnectInfo;
    let client: std::net::SocketAddr = address.parse().unwrap();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = torrplay_server::router(std::sync::Arc::clone(&server.app))
        .layer(MockConnectInfo(client))
        .into_make_service();
    (
        base,
        tokio::spawn(std::future::IntoFuture::into_future(axum::serve(
            listener, app,
        ))),
    )
}

/// AUT-10: without a password, only local networks may use the operations
/// that need a credential once one is set; the entry point and health
/// checks answer everyone, and a password lets any client sign in.
#[tokio::test]
async fn without_a_password_only_local_networks_use_the_application() {
    let server = TestServer::start().await;
    let client = reqwest::Client::new();
    let status = |base: &str, method: reqwest::Method, path: &str| {
        let request = client.request(method, format!("{base}{path}"));
        async move {
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let bytes = response.bytes().await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, body["type"].as_str().map(str::to_owned))
        }
    };
    let forbidden = Some("tag:skunkie.github.io,2026:torrplay/problems/forbidden".to_owned());

    let (public, public_task) = serve_as(&server, "203.0.113.7:50000").await;
    for (method, path) in [
        (reqwest::Method::GET, "/api/v1/torrents"),
        (reqwest::Method::GET, "/api/v1/password"),
        (reqwest::Method::PUT, "/api/v1/password"),
        (reqwest::Method::GET, "/api/v1/settings"),
    ] {
        assert_eq!(
            status(&public, method.clone(), path).await,
            (403, forbidden.clone()),
            "{method} {path}"
        );
    }
    for path in ["/api/v1", "/api/v1/openapi.yaml", "/livez"] {
        assert_eq!(
            status(&public, reqwest::Method::GET, path).await.0,
            200,
            "{path} answers everyone"
        );
    }

    let (overlay, overlay_task) = serve_as(&server, "[::ffff:100.101.102.103]:50000").await;
    assert_eq!(
        status(&overlay, reqwest::Method::GET, "/api/v1/torrents")
            .await
            .0,
        200,
        "a Tailscale client is local"
    );

    // With a password, any client may sign in and needs its credential.
    set_first_password(&server).await;
    assert_eq!(
        status(&public, reqwest::Method::GET, "/api/v1/torrents")
            .await
            .0,
        401
    );
    let signed_in = client
        .post(format!("{public}/api/v1/access-tokens"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(json!({ "password": PASSWORD, "name": "Phone" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(signed_in.status().as_u16(), 201);

    for task in [public_task, overlay_task] {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
    server.stop().await;
}

/// The cursors the contract's next-link examples carry are ones the server
/// issues: each decodes as its collection's sort key, without filters.
#[test]
fn cursor_examples_are_real_cursors() {
    use torrplay_core::pagination::{
        AccessTokenSortKey, FileSortKey, FilterFingerprint, LogRecordSortKey, PageRequest,
        PageSize, ProfileSortKey, SortKey, TitleProgressSortKey, TorrentSortKey, UpNextSortKey,
    };
    fn decodes<K: SortKey>(cursor: &str) -> bool {
        let size = PageSize::new(50).unwrap();
        PageRequest::<K>::new(size, Some(cursor), FilterFingerprint::none()).is_ok()
    }
    let mut checked = 0;
    for line in torrplay_contract::DOCUMENT.lines() {
        let Some((url, cursor)) = line
            .split("examples: ['")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .and_then(|url| url.split_once("?cursor="))
        else {
            continue;
        };
        let path = url.trim_start_matches("/api/v1");
        let valid = if path == "/torrents" {
            decodes::<TorrentSortKey>(cursor)
        } else if path.ends_with("/files") || path.ends_with("/progress") {
            decodes::<FileSortKey>(cursor)
        } else if path == "/log-records" {
            decodes::<LogRecordSortKey>(cursor)
        } else if path == "/profiles" {
            decodes::<ProfileSortKey>(cursor)
        } else if path.ends_with("/title-progress") {
            decodes::<TitleProgressSortKey>(cursor)
        } else if path.ends_with("/up-next") {
            decodes::<UpNextSortKey>(cursor)
        } else if path == "/access-tokens" {
            decodes::<AccessTokenSortKey>(cursor)
        } else {
            panic!("{url}: add its collection's sort key");
        };
        assert!(
            valid,
            "{url}?cursor={cursor} is not a cursor the server issues"
        );
        checked += 1;
    }
    assert_eq!(checked, 8, "every next-link example is checked");
}
