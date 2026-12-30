// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Exercise the server's idle sweep against the engine's real preload scheduler.

use super::tests::patch_configuration;
use super::*;
use std::cell::Cell;
use tokio::time::Instant;
use torrplay_core::id::PreloadId;
use torrplay_core::lifecycle::Configuration;
use torrplay_core::metadata::FileIndex;
use torrplay_core::preload::{ENDED_LIFETIME, PreloadRequest, PreloadState, PreloadStatus};
use torrplay_engine::{EngineConfig, LibrqbitEngine, NetworkConfig, test_support::Seeder};
use torrplay_fixtures::{FixtureSpec, catalog};

const MIB: u64 = 1024 * 1024;
const FILE: FileIndex = FileIndex(0);
const IDLE: Duration = Duration::from_secs(60);

async fn library(
    directory: &std::path::Path,
    fixtures: &[(&TorrentId, &FixtureSpec)],
    peers: Vec<std::net::SocketAddr>,
    piece_wait_timeout: Duration,
) -> Arc<App<LibrqbitEngine>> {
    let mut config = EngineConfig::new(directory.join("engine"), NetworkConfig::isolated(peers))
        .with_cache_capacity(8 * MIB);
    config.piece_wait_timeout = piece_wait_timeout;
    let engine = LibrqbitEngine::new(config);
    engine.start().await.unwrap();
    let (store, _) = Store::open(directory).unwrap();
    let mut records = Vec::new();
    for &(id, spec) in fixtures {
        let metainfo = spec.metainfo();
        let record = StoredTorrent {
            id: id.clone(),
            info_hash: InfoHashV1::from_bytes(metainfo.info_hash),
            created_at: SystemTime::now(),
            configuration: Configuration::new(DesiredState::Started),
            storage_mode: StorageMode::Memory,
            metainfo: Some(metainfo.bytes),
            magnet_uri: None,
            poster: None,
        };
        store.insert(record.clone()).await.unwrap();
        records.push(record);
    }
    let app = Arc::new(App::new(engine, store));
    let mut settings = app.settings();
    settings.explicit.memory_torrent_idle_timeout_seconds = Some(IDLE.as_secs());
    app.set_settings(settings);
    app.restore(records).await.unwrap();
    app
}

async fn create(
    app: &Arc<App<LibrqbitEngine>>,
    id: &TorrentId,
    preload: &PreloadId,
) -> PreloadStatus {
    let _slot = app.engine().reserve_preload(id, FILE, preload).unwrap();
    let playback = app
        .begin_playback(id, app.lifecycle().unwrap(), || Ok(()))
        .await
        .unwrap();
    let status = app
        .engine()
        .create_preload(
            id,
            FILE,
            preload.clone(),
            PreloadRequest {
                offset_bytes: None,
                expires_in: IDLE * 2,
            },
        )
        .await
        .unwrap();
    playback.admit_preload();
    status
}

async fn wait_for(
    app: &App<LibrqbitEngine>,
    id: &TorrentId,
    preload: &PreloadId,
    state: PreloadState,
) -> PreloadStatus {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = app.engine().preload(id, FILE, preload).await.unwrap();
            if status.state == state {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

async fn shutdown(app: &App<LibrqbitEngine>) {
    app.begin_shutdown();
    app.settle_lifecycle().await;
    app.engine().shutdown().await.unwrap();
    app.close_store().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sweep_preserves_a_protected_ready_preload_and_the_queue_behind_it() {
    let dir = tempfile::tempdir().unwrap();
    let first = catalog::large(8 * MIB);
    let second = catalog::large(9 * MIB);
    let seed_a = Seeder::start(&first, &first.metainfo().bytes)
        .await
        .unwrap();
    let seed_b = Seeder::start(&second, &second.metainfo().bytes)
        .await
        .unwrap();
    let a = TorrentId::from_random_bytes([1; 16]);
    let b = TorrentId::from_random_bytes([2; 16]);
    let ready = PreloadId::from_random_bytes([1; 16]);
    let queued = PreloadId::from_random_bytes([2; 16]);
    let app = library(
        dir.path(),
        &[(&a, &first), (&b, &second)],
        vec![seed_a.addr, seed_b.addr],
        Duration::from_secs(30),
    )
    .await;

    // The first preload fills the entire 2 MiB preload budget without a reader.
    assert_eq!(create(&app, &a, &ready).await.target_bytes, 2 * MIB);
    wait_for(&app, &a, &ready, PreloadState::Ready).await;
    let original = create(&app, &b, &queued).await;
    assert_eq!(original.state, PreloadState::Queued);
    // Advance only sweep eligibility. The ready preload is still protected.
    app.release_idle(Instant::now() + IDLE).await;
    let engine = app.engine();
    assert!(!engine.is_deferred(&a) && !engine.is_deferred(&b));
    assert_eq!(
        engine.preload(&a, FILE, &ready).await.unwrap().state,
        PreloadState::Ready
    );
    assert_eq!(
        engine.preload(&b, FILE, &queued).await.unwrap().state,
        PreloadState::Queued
    );
    engine.cancel_preload(&a, FILE, &ready).await.unwrap();
    let completed = wait_for(&app, &b, &queued, PreloadState::Ready).await;
    assert_eq!(completed.id, original.id);
    assert_eq!(completed.expires_at, original.expires_at);
    shutdown(&app).await;
    seed_a.stop().await;
    seed_b.stop().await;
}

async fn advance(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

#[tokio::test]
async fn failed_preload_keeps_its_original_retention_deadline_through_release_and_wake() {
    let dir = tempfile::tempdir().unwrap();
    let id = TorrentId::from_random_bytes([1; 16]);
    let preload = PreloadId::from_random_bytes([1; 16]);
    let spec = catalog::single_small();
    let seed = Seeder::start(&spec, &spec.metainfo().bytes).await.unwrap();
    let app = library(
        dir.path(),
        &[(&id, &spec)],
        vec![seed.addr],
        Duration::from_secs(30),
    )
    .await;
    create(&app, &id, &preload).await;
    wait_for(&app, &id, &preload, PreloadState::Ready).await;
    // Pause after a real transfer so a reset to zero would be observable.
    patch_configuration(&app, &id, r#"{"desired_state":"paused"}"#)
        .await
        .unwrap();
    let failed = wait_for(&app, &id, &preload, PreloadState::Failed).await;
    assert!(failed.ended_at.is_some());
    let engine = app.engine();
    let ended = engine.last_demand_end(&id).unwrap();
    let totals = engine.torrent_statistics(&id).await.unwrap();
    assert!(totals.downloaded_bytes > 0);
    let downloaded = Cell::new(totals.downloaded_bytes);
    let uploaded = Cell::new(totals.uploaded_bytes);
    patch_configuration(&app, &id, r#"{"desired_state":"started"}"#)
        .await
        .unwrap();
    let check = || async {
        let items = engine.preloads(&id, FILE).await.unwrap();
        assert_eq!(items.len(), 1);
        let item = engine.preload(&id, FILE, &preload).await.unwrap();
        for status in [&items[0], &item] {
            assert_eq!(status.id, failed.id);
            assert_eq!(status.state, PreloadState::Failed);
            assert_eq!(status.ended_at, failed.ended_at);
            assert_eq!(status.failure, failed.failure);
        }
        let sample = engine.torrent_statistics(&id).await.unwrap();
        assert!(sample.downloaded_bytes >= downloaded.replace(sample.downloaded_bytes));
        assert!(sample.uploaded_bytes >= uploaded.replace(sample.uploaded_bytes));
    };
    app.release_idle(ended + IDLE - Duration::from_secs(1))
        .await;
    assert!(!engine.is_deferred(&id));
    advance(IDLE).await;
    let transitions = async {
        app.release_idle(Instant::now()).await;
        assert!(engine.is_deferred(&id));
        check().await;
        assert!(engine.is_deferred(&id));
        // A failed configuration commit discards the staged disk switch.
        app.store().fail_writes(true);
        let error = patch_configuration(&app, &id, r#"{"storage_mode":"disk"}"#)
            .await
            .unwrap_err();
        app.store().fail_writes(false);
        assert_eq!(
            error.problem_type(),
            crate::problem::ProblemType::InternalError
        );
        assert!(engine.is_deferred(&id));
        assert!(app.pending_stage_rollback(&id).is_none());
        check().await;
        app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(()))
            .await
            .unwrap()
            .admit_preload();
        assert!(!engine.is_deferred(&id));
    };
    tokio::select! {
        () = transitions => (),
        () = async { loop { check().await; tokio::task::yield_now().await; } } => unreachable!(),
    }
    advance((ended + ENDED_LIFETIME - Duration::from_secs(2)).duration_since(Instant::now())).await;
    check().await;
    advance(Duration::from_secs(3)).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !engine.preloads(&id, FILE).await.unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        engine.preload(&id, FILE, &preload).await,
        Err(EngineError::UnknownPreload)
    ));
    shutdown(&app).await;
    seed.stop().await;
}

#[tokio::test]
async fn restricted_storage_failure_restores_deferred_owner_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let player = TorrentId::from_random_bytes([1; 16]);
    let staged = TorrentId::from_random_bytes([2; 16]);
    let app = library(
        dir.path(),
        &[
            (&player, &catalog::single_small()),
            (&staged, &catalog::multi_boundary()),
        ],
        vec![],
        Duration::from_secs(30),
    )
    .await;
    let engine = app.engine();
    assert!(engine.is_deferred(&staged));
    engine
        .restrict_transfers(Some(player.as_str()))
        .await
        .unwrap();
    app.store().fail_writes(true);
    let error = patch_configuration(&app, &staged, r#"{"storage_mode":"disk"}"#)
        .await
        .unwrap_err();
    app.store().fail_writes(false);
    assert_eq!(
        error.problem_type(),
        crate::problem::ProblemType::InternalError
    );
    assert!(engine.is_deferred(&staged));
    assert!(app.pending_stage_rollback(&staged).is_none());
    engine.restore_transfers().await.unwrap();
    shutdown(&app).await;
}

#[tokio::test]
async fn promoted_grace_torrent_waits_for_another_external_player() {
    use axum::{
        body::Body,
        extract::State,
        http::{HeaderMap, header},
    };
    use torrplay_core::engine::ByteRange;

    let dir = tempfile::tempdir().unwrap();
    let player = TorrentId::from_random_bytes([1; 16]);
    let app = library(
        dir.path(),
        &[(&player, &catalog::single_small())],
        vec![],
        Duration::from_secs(30),
    )
    .await;
    let engine = app.engine();
    let mut form = b"--part\r\nContent-Disposition: form-data; name=\"retention\"\r\n\r\ntemporary\r\n--part\r\nContent-Disposition: form-data; name=\"metainfo\"; filename=\"test.torrent\"\r\n\r\n".to_vec();
    form.extend(catalog::multi_boundary().metainfo().bytes);
    form.extend_from_slice(b"\r\n--part--\r\n");
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        "multipart/form-data; boundary=part".parse().unwrap(),
    );
    let response = crate::torrents::create(State(app.clone()), headers, Body::from(form))
        .await
        .unwrap();
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let id = TorrentId::from_stored(location.rsplit('/').next().unwrap()).unwrap();
    engine.pause_for_grace(&id).await.unwrap();
    app.temporaries().set_grace(
        &id,
        Some(crate::retention::Grace {
            started: app.now(),
            deadline: app.now() + IDLE,
            statistics: engine.torrent_statistics(&id).await.unwrap(),
        }),
    );
    engine
        .restrict_transfers(Some(player.as_str()))
        .await
        .unwrap();
    patch_configuration(&app, &id, r#"{"retention":"persisted"}"#)
        .await
        .unwrap();
    assert!(!app.desired_state_failed(&id));
    assert!(!app.temporaries().contains(&id));
    let range = ByteRange::new(0, 1).unwrap();
    assert!(matches!(
        engine.open_reader(&id, FILE, range).await,
        Err(EngineError::NotStarted)
    ));
    engine.restore_transfers().await.unwrap();
    drop(engine.open_reader(&id, FILE, range).await.unwrap());
    shutdown(&app).await;
}
