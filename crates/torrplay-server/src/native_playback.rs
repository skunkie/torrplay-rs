// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Bounded, process-local credentials for delegated desktop playback.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use torrplay_api::{NativePlaybackGrant, NativePlaybackSession, NativePlaybackTarget};
use torrplay_core::credentials::{Grant, Scope, SecretDigest, new_secret};
use torrplay_core::engine::Engine;
use torrplay_core::id::AccessTokenId;
use torrplay_core::profiles::ProfileKind;

use crate::app::App;
use crate::authentication::Caller;
use crate::problem::{InvalidValue, Problem, ProblemType};
use crate::representation::{NO_STORE, file_name, json};

pub(crate) const SESSION_PATH: &str = "/api/v1/native-playback-sessions/current";
pub(crate) const SESSION_PREFIX: &str = "tpn_";
const GRANT_PREFIX: &str = "tpg_";
const GRANT_LIFETIME: Duration = Duration::from_secs(30);
const SESSION_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
const ENTRY_LIMIT: usize = 512;

#[derive(Default)]
pub(crate) struct Sessions {
    grants: HashMap<SecretDigest, Entry>,
    sessions: HashMap<SecretDigest, Entry>,
}

impl Sessions {
    pub(crate) fn clear(&mut self) {
        self.grants.clear();
        self.sessions.clear();
    }

    pub(crate) fn revoke_issuer(&mut self, issuer: &AccessTokenId) {
        self.grants
            .retain(|_, entry| entry.issuer.as_ref() != Some(issuer));
        self.sessions
            .retain(|_, entry| entry.issuer.as_ref() != Some(issuer));
    }
}

struct Entry {
    target: NativePlaybackTarget,
    issuer: Option<AccessTokenId>,
    password: Option<SecretDigest>,
    database_generation: u64,
    expires: SystemTime,
}

#[derive(Clone, Copy)]
pub(crate) struct Session(SecretDigest);

fn unauthorized() -> Problem {
    crate::authentication::unauthenticated(
        Some("invalid_token"),
        "The playback credential is invalid, expired, or revoked.",
    )
}

fn strings<const N: usize>(
    mut members: serde_json::Map<String, serde_json::Value>,
    names: [&str; N],
) -> Result<[String; N], Problem> {
    let mut errors = Vec::new();
    let fields = names.map(|name| match members.remove(name) {
        Some(serde_json::Value::String(value)) => value,
        other => {
            errors.push(InvalidValue::pointer(
                crate::torrents::pointer(name),
                if other.is_some() {
                    "Must be a string."
                } else {
                    "Is required."
                },
            ));
            String::new()
        }
    });
    errors.extend(
        members
            .keys()
            .map(|name| crate::torrents::unknown_member(name)),
    );
    if errors.is_empty() {
        Ok(fields)
    } else {
        Err(Problem::invalid_body(errors))
    }
}

fn scoped_secret(prefix: &str) -> Result<(String, SecretDigest), Problem> {
    let (secret, _) = new_secret().map_err(|_| Problem::internal())?;
    let secret = format!(
        "{prefix}{}",
        secret.strip_prefix("tpa_").ok_or_else(Problem::internal)?
    );
    let digest = SecretDigest::of(&secret);
    Ok((secret, digest))
}

fn password_identity<E: Engine>(app: &App<E>) -> Option<SecretDigest> {
    app.credentials()
        .password()
        .map(|(hash, _)| SecretDigest::of(hash.as_str()))
}

fn issuer_expiry<E: Engine>(
    app: &App<E>,
    entry: &Entry,
    now: SystemTime,
) -> Result<Option<SystemTime>, Problem> {
    if entry.expires <= now
        || entry.database_generation != app.restore_generation()
        || entry.password != password_identity(app)
    {
        return Err(unauthorized());
    }
    match &entry.issuer {
        Some(id) => app
            .credentials()
            .token(id.as_str(), now)
            .filter(|token| token.scope == Scope::Api)
            .map(|token| token.expires_at)
            .ok_or_else(unauthorized),
        None if entry.password.is_none() => Ok(None),
        None => Err(unauthorized()),
    }
}

async fn validate_target<E: Engine>(
    app: &App<E>,
    target: &NativePlaybackTarget,
) -> Result<(), Problem> {
    let profile = crate::profiles::find(app, &target.profile_id)?;
    if profile.kind != ProfileKind::Person {
        return Err(Problem::new(
            ProblemType::LifecycleConflict,
            "Native playback needs a person profile.",
        ));
    }
    let (_, metadata) = crate::files::with_metadata(app, &target.torrent_id).await?;
    let (_, file) = metadata
        .file(&target.file_id)
        .ok_or_else(|| Problem::not_found("The torrent has no file with this ID."))?;
    if !crate::content::media_type(&file_name(file))
        .0
        .starts_with("video/")
    {
        return Err(Problem::new(
            ProblemType::LifecycleConflict,
            "Native playback needs a video file.",
        ));
    }
    Ok(())
}

pub(crate) async fn issue<E: Engine>(
    State(app): State<Arc<App<E>>>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    crate::headers::negotiate(&headers, crate::representation::JSON)?;
    let members = crate::credentials::json_body(&app, &headers, body).await?;
    let [torrent_id, file_id, profile_id] =
        strings(members, ["torrent_id", "file_id", "profile_id"])?;
    let target = NativePlaybackTarget {
        torrent_id,
        file_id,
        profile_id,
    };
    let issuer = match caller.map(|Extension(Caller(grant))| grant) {
        Some(Grant::Token {
            id,
            scope: Scope::Api,
        }) => Some(id),
        None => None,
        _ => return Err(unauthorized()),
    };
    let password = password_identity(&app);
    if issuer.is_some() != password.is_some() {
        return Err(unauthorized());
    }
    app.require_running()?;
    let database_generation = app.restore_generation();
    validate_target(&app, &target).await?;
    let now = app.now();
    let mut entry = Entry {
        target,
        issuer,
        password,
        database_generation,
        expires: now + GRANT_LIFETIME,
    };
    let (grant, digest) = scoped_secret(GRANT_PREFIX)?;
    let mut state = app
        .native_playback
        .lock()
        .map_err(|_| Problem::internal())?;
    if let Some(expiry) = issuer_expiry(&app, &entry, now)? {
        entry.expires = entry.expires.min(expiry);
    }
    state.grants.retain(|_, active| active.expires > now);
    if state.grants.len() >= ENTRY_LIMIT {
        return Err(Problem::new(
            ProblemType::EngineUnavailable,
            "Too many pending playback grants.",
        ));
    }
    state.grants.insert(digest, entry);
    drop(state);
    let mut response = json(StatusCode::OK, &NativePlaybackGrant { grant })?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_STORE);
    Ok(response)
}

pub(crate) async fn exchange<E: Engine>(
    State(app): State<Arc<App<E>>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    crate::headers::negotiate(&headers, crate::representation::JSON)?;
    let members = crate::credentials::json_body(&app, &headers, body).await?;
    let [grant] = strings(members, ["grant"])?;
    // Grant issuance already resolved immutable metadata. Serialize the
    // final lookup with deletion without calling the engine under the lane.
    let key = SecretDigest::of(&grant);
    let lane = app.write_lane().await;
    app.require_running()?;
    let (token, digest) = scoped_secret(SESSION_PREFIX)?;
    let now = app.now();
    let mut state = app
        .native_playback
        .lock()
        .map_err(|_| Problem::internal())?;
    state.sessions.retain(|_, active| active.expires > now);
    if state.sessions.len() >= ENTRY_LIMIT {
        return Err(Problem::new(
            ProblemType::EngineUnavailable,
            "Too many native playback sessions.",
        ));
    }
    let mut session = state.grants.remove(&key).ok_or_else(unauthorized)?;
    let expiry = issuer_expiry(&app, &session, now)?;
    let target = &session.target;
    if !app
        .viewing()?
        .profile(&target.profile_id)
        .is_some_and(|profile| profile.kind == ProfileKind::Person)
        || !app
            .registry()?
            .get(&target.torrent_id)
            .and_then(|record| record.metadata)
            .is_some_and(|metadata| metadata.file(&target.file_id).is_some())
    {
        return Err(unauthorized());
    }
    session.expires = expiry.map_or(now + SESSION_LIFETIME, |expiry| {
        expiry.min(now + SESSION_LIFETIME)
    });
    let body = NativePlaybackSession {
        token,
        target: session.target.clone(),
        issuer_access_token_id: session.issuer.as_ref().map(ToString::to_string),
        expires_at: session.expires.into(),
    };
    state.sessions.insert(digest, session);
    drop(state);
    drop(lane);
    let mut response = json(StatusCode::CREATED, &body)?;
    response
        .headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(SESSION_PATH));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_STORE);
    Ok(response)
}

pub(crate) fn authorize<E: Engine>(
    app: &App<E>,
    token: &str,
    route: &str,
    path: &str,
    method: &Method,
) -> Result<Session, Problem> {
    let digest = SecretDigest::of(token);
    let mut state = app
        .native_playback
        .lock()
        .map_err(|_| Problem::internal())?;
    let entry = state.sessions.get(&digest).ok_or_else(unauthorized)?;
    // A clock correction must never revive a session already rejected as expired.
    if let Err(error) = issuer_expiry(app, entry, app.now()) {
        state.sessions.remove(&digest);
        return Err(error);
    }
    let read = method == Method::GET || method == Method::HEAD;
    let torrent = &entry.target.torrent_id;
    let profile = &entry.target.profile_id;
    let segments: Vec<_> = path.split('/').collect();
    let allowed = match route {
        SESSION_PATH => read || method == Method::DELETE,
        "/api/v1/torrents/{torrent_id}"
        | "/api/v1/torrents/{torrent_id}/configuration"
        | "/api/v1/torrents/{torrent_id}/files"
        | "/api/v1/torrents/{torrent_id}/files/{file_id}"
        | "/api/v1/torrents/{torrent_id}/files/{file_id}/content" => {
            read && segments.get(4) == Some(&torrent.as_str())
        }
        "/api/v1/torrents/{torrent_id}/files/{file_id}/preloads" => {
            (read || method == Method::POST) && segments.get(4) == Some(&torrent.as_str())
        }
        "/api/v1/torrents/{torrent_id}/files/{file_id}/preloads/{preload_id}" => {
            (read || method == Method::DELETE) && segments.get(4) == Some(&torrent.as_str())
        }
        "/api/v1/profiles/{profile_id}/torrents/{torrent_id}/progress/{file_id}/snapshot" => {
            read && segments.get(4) == Some(&profile.as_str())
                && segments.get(6) == Some(&torrent.as_str())
        }
        "/api/v1/profiles/{profile_id}/torrents/{torrent_id}/progress/{file_id}" => {
            method == Method::PUT
                && segments.get(4) == Some(&profile.as_str())
                && segments.get(6) == Some(&torrent.as_str())
        }
        _ => false,
    };
    if !allowed {
        return Err(crate::authentication::insufficient_scope(
            "The native playback credential does not allow this operation.",
        ));
    }
    Ok(Session(digest))
}

pub(crate) async fn check(session: Option<Extension<Session>>) -> Result<Response, Problem> {
    let Extension(_session) = session.ok_or_else(unauthorized)?;
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::CACHE_CONTROL, NO_STORE)
        .body(Body::empty())
        .map_err(|_| Problem::internal())
}

pub(crate) async fn end<E: Engine>(
    State(app): State<Arc<App<E>>>,
    session: Option<Extension<Session>>,
) -> Result<StatusCode, Problem> {
    let Extension(Session(digest)) = session.ok_or_else(unauthorized)?;
    app.native_playback
        .lock()
        .map_err(|_| Problem::internal())?
        .sessions
        .remove(&digest);
    Ok(StatusCode::NO_CONTENT)
}
