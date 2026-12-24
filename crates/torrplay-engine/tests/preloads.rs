// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Preloads through the engine facade, against local seeders: what they
//! cover, pin, and queue for, and how they end.

mod support;

use std::num::NonZeroU32;
use std::time::Duration;

use support::{
    MIB, Seeder, bounded, eventually, expected, futures_now, id, range, start, start_with, upload,
};
use tokio::io::AsyncReadExt;
use torrplay_core::engine::{Engine, EngineError};
use torrplay_core::id::{PreloadId, TorrentId};
use torrplay_core::lifecycle::{DesiredState, StorageMode};
use torrplay_core::metadata::FileIndex;
use torrplay_core::preload::{PreloadRequest, PreloadState, PreloadStatus};
use torrplay_engine::LibrqbitEngine;
use torrplay_fixtures::{FileSpec, FixtureSpec, Layout, catalog};

fn preload_id(n: u8) -> PreloadId {
    PreloadId::from_random_bytes([n; 16])
}

fn request(offset_bytes: Option<u64>) -> PreloadRequest {
    PreloadRequest {
        offset_bytes,
        expires_in: Duration::from_secs(120),
    }
}

async fn status(
    engine: &LibrqbitEngine,
    torrent: &TorrentId,
    n: u8,
) -> Result<PreloadStatus, EngineError> {
    engine.preload(torrent, FileIndex(0), &preload_id(n)).await
}

/// Waits until preload `n` is in `state`.
async fn reaches(
    engine: &LibrqbitEngine,
    torrent: &TorrentId,
    n: u8,
    state: PreloadState,
) -> anyhow::Result<PreloadStatus> {
    eventually(&format!("preload {n} becoming {}", state.as_str()), || {
        let status = futures_now(status(engine, torrent, n))?;
        Ok((status.state == state).then_some(status))
    })
    .await
}

fn pinned_bytes(engine: &LibrqbitEngine) -> anyhow::Result<u64> {
    Ok(futures_now(engine.cache_statistics())?.pinned_bytes)
}

fn spans(status: &PreloadStatus) -> Vec<(u64, u64)> {
    status
        .ranges
        .iter()
        .map(|range| (range.start(), range.end()))
        .collect()
}

/// PRL-01 and part of PRL-03: a memory torrent's preload without readers
/// fetches its file's head and tail, which stay pinned until it is
/// canceled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preload_pins_its_head_and_tail_until_canceled() -> anyhow::Result<()> {
    let spec = catalog::large(64 * MIB);
    let seeder = Seeder::start(&spec, &spec.metainfo().bytes).await?;
    let started = start(vec![seeder.addr], 64 * MIB, Duration::from_secs(30)).await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&spec), DesiredState::Started)
        .await?;

    let created = engine
        .create_preload(&id(1), FileIndex(0), preload_id(1), request(None))
        .await?;
    // Half of the 32 MiB readahead budget, the last 4 MiB as the tail.
    let size = spec.files()[0].size_bytes;
    assert_eq!(spans(&created), [(0, 12 * MIB), (size - 4 * MIB, size)]);
    assert_eq!(created.target_bytes, 16 * MIB);
    eventually("the preload reporting a connected peer", || {
        let status = futures_now(engine.preload(&id(1), FileIndex(0), &preload_id(1)))?;
        Ok((status.torrent_statistics.peer_count > 0).then_some(()))
    })
    .await?;
    let ready = reaches(engine, &id(1), 1, PreloadState::Ready).await?;
    assert_eq!(ready.completed_bytes, ready.target_bytes);
    assert!(pinned_bytes(engine)? >= 16 * MIB, "its pieces are pinned");
    let statistics = engine.torrent_statistics(&id(1)).await?;
    assert!(
        statistics.downloaded_bytes < 32 * MIB,
        "it fetches its ranges, not the file"
    );

    let cancel = tokio::time::Instant::now();
    engine
        .cancel_preload(&id(1), FileIndex(0), &preload_id(1))
        .await?;
    assert!(
        engine
            .last_demand_end(&id(1))
            .is_some_and(|end| end >= cancel)
    );
    assert!(engine.preloads(&id(1), FileIndex(0)).await?.is_empty());
    assert!(matches!(
        engine.preload(&id(1), FileIndex(0), &preload_id(1)).await,
        Err(EngineError::UnknownPreload)
    ));
    eventually("the pins going", || {
        Ok((pinned_bytes(engine)? == 0).then_some(()))
    })
    .await?;

    engine.shutdown().await?;
    seeder.stop().await;
    Ok(())
}

/// PRL-11: reopening a cached file returns a ready preload immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reopening_a_cached_file_creates_a_ready_preload() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let seeder = Seeder::start(&spec, &spec.metainfo().bytes).await?;
    let started = start(vec![seeder.addr], 16 * MIB, Duration::from_secs(2)).await?;
    let engine = &started.engine;
    let torrent = id(1);
    let file = FileIndex(0);
    engine
        .add(&torrent, &upload(&spec), DesiredState::Started)
        .await?;

    let size = spec.files()[0].size_bytes;
    let mut reader = engine.open_reader(&torrent, file, range(0, size)).await?;
    let mut bytes = Vec::new();
    bounded("reading the file before reopening it", async {
        Ok(reader.read_to_end(&mut bytes).await?)
    })
    .await?;
    drop(reader);
    seeder.stop().await;

    let reopened = engine
        .create_preload(&torrent, file, preload_id(1), request(Some(size / 2)))
        .await?;
    engine.shutdown().await?;
    assert!(bytes == expected(&spec, 0, 0, size));
    assert_eq!(reopened.target_bytes, size);
    assert_eq!(reopened.completed_bytes, size);
    assert_eq!(reopened.state, PreloadState::Ready);
    Ok(())
}

/// PRL-02: a preload at an offset covers the first and last pieces and a
/// window there, which a stream then reads without a peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preload_at_an_offset_serves_a_stream_there() -> anyhow::Result<()> {
    let spec = catalog::large(64 * MIB);
    let seeder = Seeder::start(&spec, &spec.metainfo().bytes).await?;
    let started = start(vec![seeder.addr], 64 * MIB, Duration::from_secs(2)).await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&spec), DesiredState::Started)
        .await?;

    let offset = 100 * MIB;
    let created = engine
        .create_preload(&id(1), FileIndex(0), preload_id(1), request(Some(offset)))
        .await?;
    let size = spec.files()[0].size_bytes;
    assert_eq!(
        spans(&created),
        [(0, MIB), (98 * MIB, 112 * MIB), (size - MIB, size)],
        "a 14-piece window starting an eighth of itself before the offset"
    );
    reaches(engine, &id(1), 1, PreloadState::Ready).await?;

    // Without the seeder, only the preload's pieces can serve the stream.
    seeder.stop().await;
    let mut reader = engine
        .open_reader(&id(1), FileIndex(0), range(offset, offset + MIB))
        .await?;
    let mut bytes = Vec::new();
    bounded("reading the preloaded window", async {
        Ok(reader.read_to_end(&mut bytes).await?)
    })
    .await?;
    assert!(bytes == expected(&spec, 0, offset, offset + MIB));

    drop(reader);
    engine.shutdown().await?;
    Ok(())
}

/// PRL-04: a reader's current piece is requested before a preload's, whose
/// pieces then share the seeder with the rest of its window: through one
/// rate-limited seeder, the reader reads its first bytes while the preload,
/// created earlier, is still downloading, and both then complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_readers_current_piece_comes_before_a_preload() -> anyhow::Result<()> {
    let spec = FixtureSpec {
        id: "reader-and-preload".into(),
        torrent_name: "reader-and-preload".into(),
        seed: 11,
        piece_length: MIB as u32,
        layout: Layout::MultiFile {
            files: ["streamed.bin", "preloaded.bin"]
                .into_iter()
                .map(|name| FileSpec {
                    path: vec![name.into()],
                    size_bytes: 16 * MIB,
                })
                .collect(),
        },
    };
    let upload_limit = NonZeroU32::new(8 * MIB as u32).expect("a limit");
    let seeder =
        Seeder::start_with_upload_limit(&spec, &spec.metainfo().bytes, upload_limit).await?;
    // A 32 MiB readahead budget: the preload pins 16 MiB, and the reader's
    // window takes the other 16 MiB, its whole file, without a ramp.
    let started = start_with(vec![seeder.addr], |config| {
        *config = config.clone().with_cache_capacity(64 * MIB);
        config.readahead_ramp_bytes = 0;
    })
    .await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&spec), DesiredState::Started)
        .await?;

    let created = engine
        .create_preload(&id(1), FileIndex(1), preload_id(1), request(None))
        .await?;
    assert_eq!(created.target_bytes, 16 * MIB, "the whole second file");
    let mut reader = engine
        .open_reader(&id(1), FileIndex(0), range(0, 16 * MIB))
        .await?;
    let mut first = vec![0; 1000];
    bounded("the reader's first bytes", async {
        Ok(reader.read_exact(&mut first).await?)
    })
    .await?;
    assert!(first == expected(&spec, 0, 0, 1000));
    let (torrent, preload) = (id(1), preload_id(1));
    let preload = || engine.preload(&torrent, FileIndex(1), &preload);
    assert_ne!(
        preload().await?.state,
        PreloadState::Ready,
        "the reader did not wait for the preload"
    );

    eventually("the preload becoming ready", || {
        let status = futures_now(preload())?;
        Ok((status.state == PreloadState::Ready).then_some(()))
    })
    .await?;
    let mut rest = Vec::new();
    bounded("the rest of the reader's range", async {
        Ok(reader.read_to_end(&mut rest).await?)
    })
    .await?;
    assert!(rest == expected(&spec, 0, 1000, 16 * MIB), "byte-correct");

    drop(reader);
    engine.shutdown().await?;
    seeder.stop().await;
    Ok(())
}

/// PRL-05: a client switching files without canceling reaches the file it
/// asked for last: a ready preload is safe for its protection, then the
/// newest queued preload reclaims it, and older queued ones wait behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_newest_preload_reclaims_a_ready_one_after_its_protection() -> anyhow::Result<()> {
    let spec = catalog::large(8 * MIB);
    let seeder = Seeder::start(&spec, &spec.metainfo().bytes).await?;
    // A 4 MiB budget leaves preloads 2 MiB: two pieces each, one at a time.
    let started = start(vec![seeder.addr], 8 * MIB, Duration::from_secs(30)).await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&spec), DesiredState::Started)
        .await?;

    let torrent = id(1);
    let create = |n: u8| {
        engine.create_preload(
            &torrent,
            FileIndex(0),
            preload_id(n),
            request(Some(u64::from(n) * 8 * MIB)),
        )
    };
    assert_eq!(create(1).await?.target_bytes, 2 * MIB);
    reaches(engine, &id(1), 1, PreloadState::Ready).await?;
    create(2).await?;
    create(3).await?;
    assert_eq!(status(engine, &id(1), 3).await?.state, PreloadState::Queued);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        status(engine, &id(1), 1).await?.state,
        PreloadState::Ready,
        "polling and waiting within its protection leave it alone"
    );
    assert!(
        pinned_bytes(engine)? <= 2 * MIB,
        "pins stay within the share"
    );

    reaches(engine, &id(1), 3, PreloadState::Ready).await?;
    let reclaimed = status(engine, &id(1), 1).await?;
    assert_eq!(reclaimed.state, PreloadState::Failed);
    assert!(reclaimed.failure.is_some(), "it says why");
    assert_eq!(
        status(engine, &id(1), 2).await?.state,
        PreloadState::Queued,
        "the older one waits behind the newest"
    );
    assert!(pinned_bytes(engine)? <= 2 * MIB);

    engine
        .cancel_preload(&id(1), FileIndex(0), &preload_id(3))
        .await?;
    reaches(engine, &id(1), 2, PreloadState::Ready).await?;

    engine.shutdown().await?;
    seeder.stop().await;
    Ok(())
}

/// PRL-10: a preload still downloading has no protection: a newer one of
/// another torrent takes its room at once, so one with no peers cannot hold
/// up the file a client switched to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_newer_preload_reclaims_one_still_downloading() -> anyhow::Result<()> {
    let abandoned = catalog::large(8 * MIB);
    let wanted = catalog::large(9 * MIB);
    // Only the second torrent has a seeder.
    let seeder = Seeder::start(&wanted, &wanted.metainfo().bytes).await?;
    let started = start(vec![seeder.addr], 8 * MIB, Duration::from_secs(60)).await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&abandoned), DesiredState::Started)
        .await?;
    engine
        .add(&id(2), &upload(&wanted), DesiredState::Started)
        .await?;

    engine
        .create_preload(&id(1), FileIndex(0), preload_id(1), request(None))
        .await?;
    assert_eq!(
        status(engine, &id(1), 1).await?.state,
        PreloadState::Downloading
    );
    let created = engine
        .create_preload(&id(2), FileIndex(0), preload_id(2), request(None))
        .await?;
    assert!(matches!(
        created.state,
        PreloadState::Downloading | PreloadState::Ready
    ));
    assert_eq!(status(engine, &id(1), 1).await?.state, PreloadState::Failed);
    let result = reaches(engine, &id(2), 2, PreloadState::Ready).await;

    engine.shutdown().await?;
    seeder.stop().await;
    result?;
    Ok(())
}

/// PRL-03: a preload expires once its expiry passes, releasing its pins, and
/// stays listed as expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preload_expires_at_its_time_to_live() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let seeder = Seeder::start(&spec, &spec.metainfo().bytes).await?;
    let started = start(vec![seeder.addr], 8 * MIB, Duration::from_secs(30)).await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&spec), DesiredState::Started)
        .await?;
    let created = engine
        .create_preload(
            &id(1),
            FileIndex(0),
            preload_id(1),
            PreloadRequest {
                offset_bytes: None,
                expires_in: Duration::from_secs(10),
            },
        )
        .await?;
    reaches(engine, &id(1), 1, PreloadState::Ready).await?;
    assert!(pinned_bytes(engine)? > 0);

    let expired = reaches(engine, &id(1), 1, PreloadState::Expired).await?;
    let ended = expired.ended_at.expect("an end time");
    assert!(ended >= created.expires_at);
    assert!(expired.failure.is_none());
    let end = engine.last_demand_end(&id(1)).expect("expiry ends demand");
    eventually("the pins going", || {
        Ok((pinned_bytes(engine)? == 0).then_some(()))
    })
    .await?;
    assert_eq!(engine.preloads(&id(1), FileIndex(0)).await?.len(), 1);
    engine
        .cancel_preload(&id(1), FileIndex(0), &preload_id(1))
        .await?;
    assert_eq!(
        engine.last_demand_end(&id(1)),
        Some(end),
        "deleting history is not demand"
    );

    engine.shutdown().await?;
    seeder.stop().await;
    Ok(())
}

/// PRL-07: a paused torrent takes no preload, pausing fails a torrent's
/// preloads, and a preload without peers fails after the piece wait bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preloads_fail_when_paused_or_stalled() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let started = start(Vec::new(), 8 * MIB, Duration::from_secs(1)).await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&spec), DesiredState::Paused)
        .await?;
    assert!(matches!(
        engine
            .create_preload(&id(1), FileIndex(0), preload_id(1), request(None))
            .await,
        Err(EngineError::NotStarted)
    ));

    engine
        .set_desired_state(&id(1), DesiredState::Started)
        .await?;
    engine
        .create_preload(&id(1), FileIndex(0), preload_id(1), request(None))
        .await?;
    let stalled = reaches(engine, &id(1), 1, PreloadState::Failed).await?;
    assert!(engine.last_demand_end(&id(1)).is_some());
    assert_eq!(
        stalled.failure.map(|failure| failure.detail).as_deref(),
        Some("No data of the preload arrived within the piece wait bound.")
    );

    engine
        .create_preload(&id(1), FileIndex(0), preload_id(2), request(None))
        .await?;
    engine
        .set_desired_state(&id(1), DesiredState::Paused)
        .await?;
    let paused = reaches(engine, &id(1), 2, PreloadState::Failed).await?;
    assert_eq!(
        paused.failure.map(|failure| failure.detail).as_deref(),
        Some("The torrent was paused.")
    );

    engine.shutdown().await?;
    Ok(())
}

/// PRL-06: when active readers' current pieces need the cache, its bounded
/// fallback ends the preload that pins pieces, and the readers read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cache_fallback_ends_preloads_for_active_readers() -> anyhow::Result<()> {
    let preloaded = catalog::single_small();
    let streamed = catalog::large(4 * MIB);
    let first = Seeder::start(&preloaded, &preloaded.metainfo().bytes).await?;
    let second = Seeder::start(&streamed, &streamed.metainfo().bytes).await?;
    let started = start(
        vec![first.addr, second.addr],
        4 * MIB,
        Duration::from_secs(30),
    )
    .await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&preloaded), DesiredState::Started)
        .await?;
    engine
        .add(&id(2), &upload(&streamed), DesiredState::Started)
        .await?;
    engine
        .create_preload(&id(1), FileIndex(0), preload_id(1), request(None))
        .await?;
    reaches(engine, &id(1), 1, PreloadState::Ready).await?;

    // Four readers' current pieces fill the 4 MiB cache.
    let mut readers = Vec::new();
    for n in 0..4 {
        let start = n * 4 * MIB;
        let mut reader = engine
            .open_reader(&id(2), FileIndex(0), range(start, start + 4 * MIB))
            .await?;
        let mut first_bytes = vec![0; 1000];
        bounded("a reader's first bytes", async {
            Ok(reader.read_exact(&mut first_bytes).await?)
        })
        .await?;
        assert!(first_bytes == expected(&streamed, 0, start, start + 1000));
        readers.push(reader);
    }
    let ended = status(engine, &id(1), 1).await?;
    assert_eq!(ended.state, PreloadState::Failed);
    assert_eq!(
        ended.failure.map(|failure| failure.detail).as_deref(),
        Some("The piece cache needed the preload's pins for active readers.")
    );

    drop(readers);
    engine.shutdown().await?;
    first.stop().await;
    second.stop().await;
    Ok(())
}

/// PRL-09: a disk torrent's preload never queues and pins nothing; a
/// transition keeps it, and deleting the torrent ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_preload_pins_nothing_and_survives_a_transition() -> anyhow::Result<()> {
    let spec = catalog::large(8 * MIB);
    let seeder = Seeder::start(&spec, &spec.metainfo().bytes).await?;
    let downloads = tempfile::tempdir()?;
    let started = start_with(vec![seeder.addr], |config| {
        config.download_dir = downloads.path().to_path_buf();
    })
    .await?;
    let engine = &started.engine;
    engine
        .add_in(
            &id(1),
            &upload(&spec),
            DesiredState::Started,
            StorageMode::Disk,
        )
        .await?;
    for n in 1..=3 {
        let created = engine
            .create_preload(&id(1), FileIndex(0), preload_id(n), request(None))
            .await?;
        assert!(
            matches!(
                created.state,
                PreloadState::Downloading | PreloadState::Ready
            ),
            "it never queues"
        );
    }
    reaches(engine, &id(1), 3, PreloadState::Ready).await?;
    assert_eq!(pinned_bytes(engine)?, 0, "disk storage pins nothing");

    engine
        .change_storage_mode(&id(1), StorageMode::Memory)
        .await?;
    let kept = engine.preloads(&id(1), FileIndex(0)).await?;
    assert_eq!(kept.len(), 3);
    assert!(kept.iter().all(|preload| !preload.state.is_ended()));

    engine.remove(&id(1)).await?;
    assert!(matches!(
        engine.preloads(&id(1), FileIndex(0)).await,
        Err(EngineError::UnknownTorrent)
    ));

    engine.shutdown().await?;
    seeder.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_torrent_preload_downloads_after_the_previous_one_expires() -> anyhow::Result<()> {
    let first = catalog::large(8 * MIB);
    let second = catalog::large(9 * MIB);
    let first_seeder = Seeder::start(&first, &first.metainfo().bytes).await?;
    let second_seeder = Seeder::start(&second, &second.metainfo().bytes).await?;
    let started = start(
        vec![first_seeder.addr, second_seeder.addr],
        8 * MIB,
        Duration::from_secs(30),
    )
    .await?;
    let engine = &started.engine;
    engine
        .add(&id(1), &upload(&first), DesiredState::Started)
        .await?;
    engine
        .add(&id(2), &upload(&second), DesiredState::Started)
        .await?;
    engine
        .create_preload(
            &id(1),
            FileIndex(0),
            preload_id(1),
            PreloadRequest {
                offset_bytes: None,
                expires_in: Duration::from_secs(10),
            },
        )
        .await?;
    reaches(engine, &id(1), 1, PreloadState::Ready).await?;
    engine
        .create_preload(&id(2), FileIndex(0), preload_id(2), request(None))
        .await?;
    assert_eq!(status(engine, &id(2), 2).await?.state, PreloadState::Queued);
    reaches(engine, &id(1), 1, PreloadState::Expired).await?;
    let result = reaches(engine, &id(2), 2, PreloadState::Ready).await;
    engine.shutdown().await?;
    first_seeder.stop().await;
    second_seeder.stop().await;
    result?;
    Ok(())
}

#[tokio::test]
async fn pending_preloads_limit_admission_before_waking_and_release_on_drop() -> anyhow::Result<()>
{
    let started = start(vec![], 8 * MIB, Duration::from_secs(30)).await?;
    let engine = &started.engine;
    let torrent = id(1);
    let file = FileIndex(0);
    engine
        .defer_memory(&torrent, &upload(&catalog::single_small()))
        .await?;
    let ids = (0..16).map(preload_id).collect::<Vec<_>>();
    let mut slots = Vec::new();
    for (n, pending) in ids.iter().enumerate() {
        slots.push(engine.reserve_preload(&torrent, FileIndex(n / 4), pending)?);
        if n == 3 {
            assert!(matches!(
                engine.reserve_preload(&torrent, file, &preload_id(20)),
                Err(EngineError::TooManyPreloads)
            ));
        }
    }
    assert!(matches!(
        engine.reserve_preload(&id(2), file, &preload_id(21)),
        Err(EngineError::TooManyPreloads)
    ));
    assert!(engine.is_deferred(&torrent));
    drop(slots);
    let next = preload_id(22);
    let _slot = engine.reserve_preload(&torrent, file, &next)?;
    engine
        .activate_memory(
            &torrent,
            catalog::single_small().metainfo().bytes,
            DesiredState::Started,
        )
        .await?;
    engine
        .create_preload(&torrent, file, preload_id(22), request(None))
        .await?;
    assert!(engine.release_memory(&torrent).await.is_err());
    engine
        .cancel_preload(&torrent, file, &preload_id(22))
        .await?;
    engine.release_memory(&torrent).await?;
    engine.shutdown().await?;
    Ok(())
}
