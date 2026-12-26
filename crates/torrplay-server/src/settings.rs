// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The application's settings: reading them, and changing them with merge
//! patches.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde_json::Value;
use torrplay_api as api;
use torrplay_core::engine::{Engine, EngineError};
use torrplay_core::lifecycle::EntityTag;
use torrplay_core::settings::{self, Explicit, LogLevel, LogOverride, Overrides, Stored};

use crate::app::{App, store_failed};
use crate::body::read_limited;
use crate::headers::{EntityTags, MediaType, negotiate};
use crate::problem::{InvalidValue, Problem, ProblemType};
use crate::representation::{BASE, JSON, NO_STORE, json};
use crate::torrents::{
    MERGE_PATCH, not_modified, object, parse_json, pointer, unknown_member, with_etag,
};

// Eight 1,024-character URLs can take 96 KiB with JSON surrogate escapes.
const SETTINGS_PATCH_MAX_BYTES: usize = 128 * 1024;

pub(crate) fn settings_path() -> String {
    format!("{BASE}/settings")
}

/// The settings' entity tag, which also changes with the overrides, since
/// they are part of the representation.
fn settings_etag(stored: &Stored, overrides: &Overrides) -> EntityTag {
    let mut tag = format!("set-{}", stored.etag().opaque());
    if overrides.dht_enabled == Some(false) {
        tag.push_str("-nodht");
    }
    if overrides.additional_trackers {
        tag.push_str("-tracker-override");
    }
    match overrides.log_level {
        Some(LogOverride::Level(level)) => {
            tag.push_str("-log.");
            tag.push_str(level.as_str());
        }
        Some(LogOverride::Custom) => tag.push_str("-log.custom"),
        None => {}
    }
    EntityTag::new(tag)
}

fn log_level(level: LogLevel) -> api::LogLevel {
    match level {
        LogLevel::Error => api::LogLevel::Error,
        LogLevel::Warn => api::LogLevel::Warn,
        LogLevel::Info => api::LogLevel::Info,
        LogLevel::Debug => api::LogLevel::Debug,
        LogLevel::Trace => api::LogLevel::Trace,
    }
}

fn log_override(level: LogOverride) -> api::SettingsOverridesLogLevel {
    match level {
        LogOverride::Level(LogLevel::Error) => api::SettingsOverridesLogLevel::Error,
        LogOverride::Level(LogLevel::Warn) => api::SettingsOverridesLogLevel::Warn,
        LogOverride::Level(LogLevel::Info) => api::SettingsOverridesLogLevel::Info,
        LogOverride::Level(LogLevel::Debug) => api::SettingsOverridesLogLevel::Debug,
        LogOverride::Level(LogLevel::Trace) => api::SettingsOverridesLogLevel::Trace,
        LogOverride::Custom => api::SettingsOverridesLogLevel::Custom,
    }
}

fn representation(stored: &Stored, overrides: &Overrides) -> api::Settings {
    let [
        piece_wait_timeout,
        idle_reader_timeout,
        torrent_idle_reader_limit,
        idle_reader_limit,
        shutdown_drain,
        torrent_peer_limit,
        cache_capacity_bytes,
        memory_torrent_idle_timeout,
        temporary_torrent_idle_timeout,
        temporary_torrent_grace,
        temporary_torrent_limit,
        temporary_torrent_progress_retention,
    ] = stored.explicit.values();
    // Every value lies within its bounds: the counts and durations far below
    // i32::MAX, the capacity below i64::MAX.
    let int = |value: u64| i32::try_from(value).unwrap_or(i32::MAX);
    api::Settings {
        piece_wait_timeout_seconds: int(piece_wait_timeout),
        idle_reader_timeout_seconds: int(idle_reader_timeout),
        torrent_idle_reader_limit: int(torrent_idle_reader_limit),
        idle_reader_limit: int(idle_reader_limit),
        shutdown_drain_seconds: int(shutdown_drain),
        torrent_peer_limit: int(torrent_peer_limit),
        cache_capacity_bytes: i64::try_from(cache_capacity_bytes).unwrap_or(i64::MAX),
        memory_torrent_idle_timeout_seconds: int(memory_torrent_idle_timeout),
        temporary_torrent_idle_timeout_seconds: int(temporary_torrent_idle_timeout),
        temporary_torrent_grace_seconds: int(temporary_torrent_grace),
        temporary_torrent_limit: int(temporary_torrent_limit),
        temporary_torrent_progress_retention_seconds: int(temporary_torrent_progress_retention),
        background_downloads_enabled: stored.explicit.effective().background_downloads_enabled,
        dlna_enabled: stored.explicit.effective().dlna_enabled,
        dlna_name: stored.explicit.dlna_name().to_owned(),
        dht_enabled: stored.explicit.effective().dht_enabled,
        additional_trackers: stored.explicit.additional_trackers.clone(),
        log_level: log_level(stored.explicit.effective().log_level),
        overrides: api::SettingsOverrides {
            dht_enabled: overrides.dht_enabled,
            additional_trackers: overrides.additional_trackers.then_some(true),
            log_level: overrides.log_level.map(log_override),
        },
        links: api::SettingsLinks {
            self_field: settings_path(),
        },
    }
}

pub(crate) async fn get<E: Engine>(
    State(app): State<Arc<App<E>>>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    negotiate(&headers, JSON)?;
    let stored = app.settings();
    let etag = settings_etag(&stored, app.overrides());
    let response = if let Some(response) = not_modified(&headers, &etag) {
        response
    } else {
        with_etag(
            json(StatusCode::OK, &representation(&stored, app.overrides()))?,
            &etag,
        )?
    };
    Ok(no_store(response))
}

pub(crate) async fn update<E: Engine>(
    State(app): State<Arc<App<E>>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Problem> {
    let generation = app.restore_generation();
    negotiate(&headers, JSON)?;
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
            "Send If-Match with the settings' current ETag.",
        ));
    };
    let bytes = read_limited(
        &headers,
        body,
        SETTINGS_PATCH_MAX_BYTES,
        SETTINGS_PATCH_MAX_BYTES as u64,
        app.body_timeout(),
    )
    .await?;
    let patch = parse_patch(parse_json(&bytes)?)?;
    let gate = app.mutation(generation)?;
    app.require_engine()?;

    // Never queue behind a retiring discovery worker with the library
    // write lane held. Re-read settings and validate If-Match only after
    // both resources are available, since other writes can pass us.
    let touches_discovery = app.platform.is_android()
        && patch.iter().any(|change| {
            matches!(
                change,
                Change::Switch(settings::DLNA_ENABLED, _) | Change::Name(_)
            )
        });
    // The lifecycle read guard excludes restore, which otherwise takes
    // the write lane before closing discovery. Keep our place in the FIFO
    // session queue until the edit has committed or failed validation.
    let enabling = patch
        .iter()
        .any(|change| matches!(change, Change::Switch(settings::DLNA_ENABLED, Some(true))));
    let overlap = (enabling && touches_discovery).then(|| app.discovery.pending());
    // A disable can commit while activation owns the session. The committed
    // preference wakes the announcer. Join teardown after releasing the lane.
    let withdraw = touches_discovery
        && patch.iter().any(|change| {
            matches!(
                change,
                Change::Switch(settings::DLNA_ENABLED, Some(false) | None)
            )
        });
    let retry_dht = app.platform.is_android()
        && patch
            .iter()
            .any(|change| matches!(change, Change::Switch(settings::DHT_ENABLED, Some(true))));
    let proposal = move |app: &App<E>| {
        // Shutdown can begin while waiting for either the lane or multicast.
        app.require_running()?;
        let current = app.settings();
        let overrides = *app.overrides();
        if !if_match
            .as_ref()
            .is_ok_and(|tags| tags.matches_strongly(settings_etag(&current, &overrides).opaque()))
        {
            return Err(Problem::new(
                ProblemType::PreconditionFailed,
                "The settings changed since the ETag was issued.",
            ));
        }
        let mut explicit = current.explicit.clone();
        for change in patch.iter().cloned() {
            match change {
                Change::Number(name, value) => {
                    if let Some(slot) = explicit.slot(name) {
                        *slot = value;
                    }
                }
                Change::Switch(name, value) => match name {
                    settings::DLNA_ENABLED => {
                        explicit.dlna_enabled = value;
                    }
                    settings::DHT_ENABLED => explicit.dht_enabled = value,
                    _ => explicit.background_downloads_enabled = value,
                },
                Change::Name(value) => explicit.dlna_name = value,
                Change::AdditionalTrackers(value) => explicit.additional_trackers = value,
                Change::LogLevel(value) => explicit.log_level = value,
            }
        }
        let effective = explicit.validate().map_err(|invalid| {
            Problem::invalid_body(
                invalid
                    .into_iter()
                    .map(|invalid| InvalidValue::pointer(pointer(invalid.name), invalid.detail))
                    .collect(),
            )
        })?;
        Ok((current, explicit, effective))
    };

    // Android discovery changes already run as service-owned mutations and
    // must queue for their session before acquiring the write lane. Ordinary
    // settings writes need only the lane, including through DHT teardown.
    if !touches_discovery {
        return app
            .complete_write(move |app, lane| async move {
                let _guards = (gate, lane);
                let (current, explicit, effective) = proposal(&app)?;
                let stored = commit(
                    &app, None, current, explicit, &effective, enabling, retry_dht,
                )
                .await?;
                updated(&stored, app.overrides())
            })
            .await;
    }
    let mut discovery = if withdraw {
        let mut status = app.discovery_sender().subscribe();
        tokio::select! {
            biased;
            session = app.discovery.session.lock() => Some(session),
            _ = status.wait_for(|state| *state == crate::Discovery::Starting) => None,
        }
    } else {
        Some(app.discovery.session.lock().await)
    };
    let mut lane = app.write_lane().await;
    // Activation publishes under the write lane. If it won, join the
    // normal queue instead of bypassing a running worker or a later retry.
    if withdraw
        && discovery.is_none()
        && *app.discovery_sender().borrow() != crate::Discovery::Starting
    {
        drop(lane);
        discovery = Some(app.discovery.session.lock().await);
        lane = app.write_lane().await;
    }
    // A worker can exit while this edit queues for the write lane. Reap
    // before reading the ETag. The session lock excludes replacement, so
    // there is at most one worker to drain and one requeue.
    if let Some(session) = discovery.as_mut()
        && session.finished()
    {
        drop(lane);
        session.close(&app, crate::Discovery::Failed).await;
        lane = app.write_lane().await;
    }
    let mut proposed = proposal(&app)?;
    let mut attempt = None;
    if enabling && let Some(session) = &discovery {
        // A platform call can stall. Let unrelated writes pass, then
        // recheck If-Match and rebase wildcard patches on the latest state.
        drop(lane);
        let prepared = session.prepare(&app, overlap).await;
        lane = app.write_lane().await;
        proposed = match proposal(&app).and_then(|proposal| {
            session.verify()?;
            Ok(proposal)
        }) {
            Ok(proposal) => proposal,
            Err(error) => {
                drop(lane);
                if let Ok(Some(attempt)) = prepared {
                    attempt.discard().await;
                }
                return Err(error);
            }
        };
        attempt = prepared?;
    }
    let (current, explicit, effective) = proposed;
    let overrides = *app.overrides();
    let renamed = explicit.dlna_name() != current.explicit.dlna_name();
    if !(enabling || withdraw || (renamed && effective.dlna_enabled)) {
        discovery = None;
    }
    let result = commit(
        &app,
        discovery.as_deref(),
        current,
        explicit,
        &effective,
        enabling,
        retry_dht,
    )
    .await;
    drop(lane);
    let stored = match result {
        Ok(stored) => stored,
        Err(error) => {
            if let Some(attempt) = attempt {
                attempt.discard().await;
            }
            return Err(error);
        }
    };
    // Publication is complete. Keep DLNA transitions ordered without
    // blocking unrelated library writes on network I/O or reader teardown.
    if withdraw && discovery.is_none() {
        discovery = Some(app.discovery.session.lock().await);
    }
    if let Some(mut session) = discovery {
        if let Some(attempt) = attempt {
            session.activate(&app, attempt).await;
        } else if withdraw {
            if !app.settings().explicit.effective().dlna_enabled {
                session.close(&app, crate::Discovery::Disabled).await;
            }
        } else if renamed {
            session.renamed();
        }
    }
    updated(&stored, &overrides)
}

fn updated(stored: &Stored, overrides: &Overrides) -> Result<Response, Problem> {
    with_etag(
        json(StatusCode::OK, &representation(stored, overrides))?,
        &settings_etag(stored, overrides),
    )
    .map(no_store)
}

async fn commit<E: Engine>(
    app: &App<E>,
    discovery: Option<&crate::discovery::Session>,
    current: Stored,
    explicit: Explicit,
    effective: &settings::Settings,
    enabling: bool,
    retry_dht: bool,
) -> Result<Stored, Problem> {
    let overrides = *app.overrides();
    let previous = current.explicit.effective();
    let dht = effective.overridden(&overrides).dht_enabled;
    let dht_before = previous.overridden(&overrides).dht_enabled;
    let retry = retry_dht && dht && dht_before;
    let stored = if explicit == current.explicit {
        // A retry commits on acceptance, without a store write or a new ETag.
        if enabling && let Some(session) = discovery {
            session.verify()?;
        }
        if retry {
            app.apply_dht().await.map_err(|error| {
                tracing::error!(%error, "could not retry the DHT binding");
                Problem::internal()
            })?;
        }
        current
    } else {
        let stored = Stored {
            explicit,
            version: current.version + 1,
        };
        // Only a smaller cache capacity and starting the DHT can fail, so
        // they are applied before the change is stored, and anything else
        // after.
        let shrinks = effective.cache_capacity_bytes < previous.cache_capacity_bytes;
        if shrinks {
            // Tightening idle limits would drop readers that rollback cannot
            // recreate. Only the resize itself needs to precede persistence.
            let staged = settings::Settings {
                cache_capacity_bytes: effective.cache_capacity_bytes,
                ..previous
            };
            apply(app, &staged)?;
        }
        let prior_dht = if retry || (dht && !dht_before) {
            match app.engine().replace_dht(dht.into()).await {
                Ok(prior) => Some(prior),
                Err(error) => {
                    tracing::error!(%error, "the DHT could not be turned on");
                    if shrinks && let Err(error) = app.engine().apply_settings(&previous) {
                        tracing::error!(%error, "the previous settings could not be applied again");
                    }
                    return Err(Problem::internal());
                }
            }
        } else {
            None
        };
        // Serialize a native confirmation with the store and its in-memory
        // publication. The write lane serializes settings writers.
        let preference =
            if app.platform.is_android() && previous.dlna_enabled != effective.dlna_enabled {
                Some(app.discovery.preference_commit.lock().await)
            } else {
                None
            };
        let commit = if enabling && let Some(session) = discovery {
            session.commit_enable(app.store(), stored.clone()).await
        } else {
            app.store()
                .set_settings(stored.clone())
                .await
                .map_err(store_failed)
        };
        if let Err(error) = commit {
            if shrinks && let Err(error) = app.engine().apply_settings(&previous) {
                tracing::error!(%error, "the previous settings could not be applied again");
            }
            if let Some(prior) = prior_dht
                && let Err(error) = app.engine().replace_dht(prior).await
            {
                tracing::error!(%error, "could not restore the previous DHT state");
            }
            return Err(error);
        }
        app.set_settings(stored.clone());
        drop(preference);
        // Keep the working socket through persistence. Rebinding it on a
        // failed write could itself fail. Closing needs no new resources.
        if dht_before
            && !dht
            && let Err(error) = app.engine().set_dht(false).await
        {
            tracing::error!(%error, "could not stop DHT during engine shutdown");
        }
        app.apply_additional_trackers();
        apply(app, effective)?;
        stored
    };
    Ok(stored)
}

// Saved tracker URLs can contain credentials in their paths or queries.
fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, NO_STORE);
    response
}

/// Gives the engine `settings`, which it refuses only for a cache capacity
/// below a torrent's piece length.
fn apply<E: Engine>(app: &App<E>, settings: &settings::Settings) -> Result<(), Problem> {
    app.engine()
        .apply_settings(settings)
        .map_err(|error| match error {
            EngineError::CapacityBelowPieceLength { piece_length_bytes } => {
                Problem::invalid_body(vec![InvalidValue::pointer(
                    pointer(settings::CACHE_CAPACITY_BYTES.name),
                    format!(
                        "Must be at least {piece_length_bytes}, the piece length of a torrent \
                         the engine holds."
                    ),
                )])
            }
            error => {
                tracing::error!(%error, "the engine did not apply the settings");
                Problem::internal()
            }
        })
}

/// One member of a settings patch: its new value, or `None` to return it to
/// its default.
#[derive(Clone)]
enum Change {
    /// A numeric setting, by name.
    Number(&'static str, Option<u64>),
    /// A switch, by name: background downloads, the DLNA media server, or
    /// the DHT.
    Switch(&'static str, Option<bool>),
    /// The DLNA media server's friendly name, validated with the others.
    Name(Option<String>),
    /// The log level.
    LogLevel(Option<LogLevel>),
    /// A replacement extra tracker list.
    AdditionalTrackers(Vec<String>),
}

/// Reads a merge patch of the settings. The patch must set at least one
/// member.
fn parse_patch(value: Value) -> Result<Vec<Change>, Problem> {
    let members = object(value)?;
    let mut errors = Vec::new();
    let mut patch = Vec::new();
    for (member, value) in &members {
        let switch = [
            (
                settings::BACKGROUND_DOWNLOADS_ENABLED,
                settings::BACKGROUND_DOWNLOADS_ENABLED_DEFAULT,
            ),
            (settings::DLNA_ENABLED, settings::DLNA_ENABLED_DEFAULT),
            (settings::DHT_ENABLED, settings::DHT_ENABLED_DEFAULT),
        ]
        .into_iter()
        .find(|(name, _)| name == member);
        if let Some((name, default)) = switch {
            match value {
                Value::Null => patch.push(Change::Switch(name, None)),
                Value::Bool(on) => patch.push(Change::Switch(name, Some(*on))),
                _ => errors.push(InvalidValue::pointer(
                    pointer(member),
                    format!("Must be true, false, or null for the default, {default}."),
                )),
            }
            continue;
        }
        if member == settings::DLNA_NAME {
            match value {
                Value::Null => patch.push(Change::Name(None)),
                Value::String(name) => patch.push(Change::Name(Some(name.clone()))),
                _ => errors.push(InvalidValue::pointer(
                    pointer(member),
                    format!(
                        "Must be a string, or null for the default, {}.",
                        settings::DLNA_NAME_DEFAULT
                    ),
                )),
            }
            continue;
        }
        if member == settings::ADDITIONAL_TRACKERS {
            if value.is_null() {
                patch.push(Change::AdditionalTrackers(Vec::new()));
            } else if let Ok(urls) = serde_json::from_value(value.clone()) {
                patch.push(Change::AdditionalTrackers(urls));
            } else {
                errors.push(InvalidValue::pointer(
                    pointer(member),
                    "Must be a list of tracker URLs or null.",
                ));
            }
            continue;
        }
        if member == settings::LOG_LEVEL {
            match value {
                Value::Null => patch.push(Change::LogLevel(None)),
                Value::String(name) if LogLevel::parse(name).is_some() => {
                    patch.push(Change::LogLevel(LogLevel::parse(name)));
                }
                _ => errors.push(InvalidValue::pointer(
                    pointer(member),
                    "Must be error, warn, info, debug, trace, or null for the default, info.",
                )),
            }
            continue;
        }
        let Some(bounds) = settings::ALL.iter().find(|bounds| bounds.name == member) else {
            errors.push(unknown_member(member));
            continue;
        };
        match value {
            Value::Null => patch.push(Change::Number(bounds.name, None)),
            value => match value.as_u64() {
                Some(value) => patch.push(Change::Number(bounds.name, Some(value))),
                None => errors.push(InvalidValue::pointer(
                    pointer(member),
                    format!(
                        "Must be an integer from {} to {}, or null for the default, {}.",
                        bounds.minimum, bounds.maximum, bounds.default
                    ),
                )),
            },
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

/// The explicit values to run with: stored values outside the current
/// bounds, which an earlier release may have allowed, count as unset.
pub(crate) fn usable(explicit: Explicit) -> Explicit {
    let Err(invalid) = explicit.validate() else {
        return explicit;
    };
    let mut usable = explicit;
    for invalid in invalid {
        if invalid.name == settings::DLNA_NAME {
            usable.dlna_name = None;
        } else if invalid.name == settings::ADDITIONAL_TRACKERS {
            usable.additional_trackers.clear();
        } else if let Some(slot) = usable.slot(invalid.name) {
            *slot = None;
        }
    }
    if usable.validate().is_err() {
        // Only the limits' relation can still fail: both now at the defaults
        // or one of them set, so the per-torrent limit yields.
        usable.torrent_idle_reader_limit = None;
    }
    if usable.validate().is_err() {
        usable.idle_reader_limit = None;
    }
    usable
}
