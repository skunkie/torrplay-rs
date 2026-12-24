// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Milestone 4's scenarios end to end: the application over HTTP/1.1 and
//! HTTP/2, the librqbit engine in memory storage, and local seeders on
//! loopback sessions that reach no public swarm. The last test checks the
//! milestone's exit criterion.

// Helpers assert as tests do; clippy's test exemption covers only test
// functions.
#![allow(clippy::expect_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::{
    KIB, MIB, Running, STEP_MAX, alive_tasks, bounded, eventually, expected, json, magnet,
    read_body, reset_reason, set_desired_state, upload,
};
use reqwest::header::{CONTENT_LENGTH, DATE, HeaderMap, RANGE};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use torrplay::ShutdownTimings;
use torrplay_engine::EngineConfig;
use torrplay_engine::test_support::Seeder;
use torrplay_fixtures::{FixtureSpec, catalog};

/// The cache capacity the acceptance scenarios use.
const CAPACITY: u64 = 8 * MIB;

fn eight_mib(config: &mut EngineConfig) {
    *config = config.clone().with_cache_capacity(CAPACITY);
}

async fn seeded(spec: &FixtureSpec) -> anyhow::Result<Seeder> {
    Seeder::start(spec, &spec.metainfo().bytes).await
}

async fn statistics(running: &Running, client: &Client, path: &str) -> anyhow::Result<Value> {
    json(client.get(running.url(path)).send().await?).await
}

fn without_date(headers: &HeaderMap) -> HeaderMap {
    let mut headers = headers.clone();
    headers.remove(DATE);
    // Every response has an ID of its own.
    headers.remove("x-request-id");
    headers
}

/// LIF-11 end to end: after a restart, an uploaded torrent and a magnet
/// torrent whose metadata was retrieved stream again under their IDs, the
/// engine adding them from the torrent files the store kept. The API
/// scenarios check, with an engine that cannot retrieve it, that the
/// metadata comes from the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrents_stream_again_after_a_restart() -> anyhow::Result<()> {
    let small = catalog::single_small();
    let multi = catalog::multi_boundary();
    let (small_seeder, multi_seeder) = (seeded(&small).await?, seeded(&multi).await?);
    let peers = vec![small_seeder.addr, multi_seeder.addr];
    let running = Running::start(peers, ShutdownTimings::default(), eight_mib).await?;
    let client = Client::new();
    let uploaded = upload(&running, &client, &small).await?;
    let retrieved = magnet(&running, &client, &multi).await?;
    let name = eventually("the magnet torrent's metadata", async || {
        let torrent = json(client.get(running.url(&retrieved)).send().await?).await?;
        Ok(torrent["name"].as_str().map(str::to_owned))
    })
    .await?;
    let listed = json(client.get(running.url("/api/v1/torrents")).send().await?).await?;

    let running = running.restart(eight_mib).await?;
    let after = json(client.get(running.url("/api/v1/torrents")).send().await?).await?;
    let ids = |listing: &Value| -> Vec<Value> {
        listing["items"]
            .as_array()
            .map(|items| items.iter().map(|item| item["id"].clone()).collect())
            .unwrap_or_default()
    };
    assert_eq!(ids(&after), ids(&listed), "the same torrents, in order");
    let torrent = json(client.get(running.url(&retrieved)).send().await?).await?;
    assert_eq!(
        torrent["name"].as_str(),
        Some(name.as_str()),
        "the same metadata"
    );
    for (path, spec) in [(&uploaded.path, &small), (&retrieved, &multi)] {
        let files = json(
            client
                .get(running.url(&format!("{path}/files")))
                .send()
                .await?,
        )
        .await?;
        let content = format!(
            "{}/content",
            files["items"][0]["links"]["self"]
                .as_str()
                .expect("a file link")
        );
        let response = client.get(running.url(&content)).send().await?;
        assert_eq!(response.status(), StatusCode::OK);
        let size = spec.files()[0].size_bytes;
        let (bytes, error) = read_body(response).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(bytes, expected(spec, 0, 0, size), "{path}");
    }

    running.stop().await?;
    small_seeder.stop().await;
    multi_seeder.stop().await;
    Ok(())
}

/// STR-05: HEAD answers as GET would, without a body, a reader, or a piece.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn head_answers_like_get_without_reading() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), |_| {}).await?;
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    let content = running.url(&created.content[0]);

    let mut heads = Vec::new();
    for range in [None, Some("bytes=100-199")] {
        let mut head = client.head(&content);
        if let Some(range) = range {
            head = head.header(RANGE, range);
        }
        let head = head.send().await?;
        heads.push((head.status(), without_date(head.headers())));
        assert!(head.bytes().await?.is_empty(), "HEAD has no body");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(running.playback().opened_readers, 0, "HEAD opens no reader");
    let cache = statistics(&running, &client, "/api/v1/cache/statistics").await?;
    assert_eq!(cache["usage_bytes"], 0, "HEAD requests no piece");
    let torrent = statistics(&running, &client, &format!("{}/statistics", created.path)).await?;
    assert_eq!(torrent["downloaded_bytes"], 0);

    for ((status, headers), range) in heads.into_iter().zip([None, Some("bytes=100-199")]) {
        let mut get = client.get(&content);
        if let Some(range) = range {
            get = get.header(RANGE, range);
        }
        let get = get.send().await?;
        assert_eq!(get.status(), status, "{range:?}");
        assert_eq!(without_date(get.headers()), headers, "{range:?}");
        let length = headers[CONTENT_LENGTH].to_str()?.parse::<usize>()?;
        assert_eq!(get.bytes().await?.len(), length);
    }

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// STR-07: a client that disconnects mid-stream leaves an idle reader, and
/// over HTTP/2 the other stream on the connection completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnected_streams_leave_idle_readers() -> anyhow::Result<()> {
    let spec = catalog::large(CAPACITY);
    let seeder = seeded(&spec).await?;
    for http2 in [false, true] {
        let running =
            Running::start(vec![seeder.addr], ShutdownTimings::default(), eight_mib).await?;
        let client = if http2 {
            Client::builder().http2_prior_knowledge().build()?
        } else {
            Client::new()
        };
        let created = upload(&running, &client, &spec).await?;
        let content = running.url(&created.content[0]);
        let mut left = client.get(&content).send().await?;
        let other = client
            .get(&content)
            .header(RANGE, format!("bytes={}-{}", 20 * MIB, 21 * MIB - 1))
            .send()
            .await?;
        assert!(left.chunk().await?.is_some_and(|chunk| !chunk.is_empty()));
        drop(left);

        let (bytes, error) = read_body(other).await;
        assert!(error.is_none(), "http2 {http2}: {error:?}");
        assert_eq!(
            bytes,
            expected(&spec, 0, 20 * MIB, 21 * MIB),
            "http2 {http2}"
        );
        eventually("the readers turning idle", async || {
            let playback = running.playback();
            Ok((playback.readers == 2 && playback.idle_readers == 2).then_some(()))
        })
        .await?;
        running.stop().await?;
    }
    seeder.stop().await;
    Ok(())
}

/// STR-08: deleting a torrent resets its HTTP/2 streams with `CANCEL` and
/// leaves another torrent's stream on the same connection alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_resets_only_that_torrents_http2_streams() -> anyhow::Result<()> {
    let kept = catalog::single_small();
    let seeder = seeded(&kept).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), |config| {
        config.piece_wait_timeout = Duration::from_secs(600)
    })
    .await?;
    let client = Client::builder().http2_prior_knowledge().build()?;
    // No peer has the deleted torrent, so its streams wait.
    let deleted = upload(&running, &client, &catalog::multi_boundary()).await?;
    let other = upload(&running, &client, &kept).await?;
    let first = client.get(running.url(&deleted.content[0])).send().await?;
    let second = client.get(running.url(&deleted.content[2])).send().await?;
    let continuing = client.get(running.url(&other.content[0])).send().await?;

    let removed = client.delete(running.url(&deleted.path)).send().await?;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    for stream in [first, second] {
        let (_, error) = bounded("the reset stream", read_body(stream)).await?;
        let error = error.expect("deleting resets the stream");
        assert_eq!(reset_reason(&error), Some(h2::Reason::CANCEL), "{error:?}");
    }
    let (bytes, error) = read_body(continuing).await;
    assert!(error.is_none(), "{error:?}");
    let size = kept.total_size_bytes();
    assert_eq!(bytes, expected(&kept, 0, 0, size));

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// STR-09: when the only seeder stops, the stream ends once the piece wait
/// bound expires, and every byte sent before is correct.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_seeder_ends_the_stream_after_the_piece_wait() -> anyhow::Result<()> {
    let spec = catalog::large(CAPACITY);
    let seeder = seeded(&spec).await?;
    let piece_wait_timeout = Duration::from_secs(2);
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), |config| {
        eight_mib(config);
        config.piece_wait_timeout = piece_wait_timeout;
    })
    .await?;
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    let mut stream = client.get(running.url(&created.content[0])).send().await?;
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < 2 * MIB {
        bytes.extend_from_slice(&stream.chunk().await?.expect("more content"));
    }
    let stopped = Instant::now();
    seeder.stop().await;
    let (rest, error) = bounded("the stalled stream", read_body(stream)).await?;
    assert!(error.is_some(), "the stream ends with an error");
    // The bound counts from when the read began waiting, which may be
    // before the seeder stopped.
    assert!(
        stopped.elapsed() <= piece_wait_timeout + Duration::from_secs(5),
        "the stream ended within the piece wait bound: {:?}",
        stopped.elapsed()
    );
    bytes.extend_from_slice(&rest);
    let received = bytes.len() as u64;
    assert!(received < spec.total_size_bytes());
    assert_eq!(
        bytes,
        expected(&spec, 0, 0, received),
        "no corrupt byte was sent"
    );

    running.stop().await
}

/// STR-10: a client reading at 64 KiB/s keeps streaming with backpressure:
/// the engine downloads only its readahead ahead of what the client read,
/// and no deadline ends the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_client_streams_with_backpressure() -> anyhow::Result<()> {
    let spec = catalog::large(CAPACITY);
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), eight_mib).await?;
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    let mut stream = client.get(running.url(&created.content[0])).send().await?;

    let rate = 64 * KIB;
    let downloaded = async || -> anyhow::Result<u64> {
        let torrent =
            statistics(&running, &client, &format!("{}/statistics", created.path)).await?;
        Ok(torrent["downloaded_bytes"].as_u64().expect("a count"))
    };
    let started = Instant::now();
    let mut bytes = Vec::new();
    let mut early = None;
    while (bytes.len() as u64) < 384 * KIB {
        bytes.extend_from_slice(&stream.chunk().await?.expect("more content"));
        let due = Duration::from_secs_f64(bytes.len() as f64 / rate as f64);
        tokio::time::sleep(due.saturating_sub(started.elapsed())).await;
        // Once socket buffers and the first window have filled, downloads
        // follow the client.
        if early.is_none() && bytes.len() as u64 >= 128 * KIB {
            early = Some((bytes.len() as u64, downloaded().await?));
        }
    }
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "no deadline ended it"
    );
    let received = bytes.len() as u64;
    assert_eq!(bytes, expected(&spec, 0, 0, received));
    let (early_received, early_downloaded) = early.expect("an early sample");
    let late_downloaded = downloaded().await?;
    let piece = u64::from(spec.piece_length);
    // The first readahead window may still be filling at the early sample;
    // without backpressure the whole rest of the file would follow.
    assert!(
        late_downloaded - early_downloaded <= received - early_received + CAPACITY / 2 + 2 * piece,
        "downloads grew by {} bytes while the client read {}",
        late_downloaded - early_downloaded,
        received - early_received
    );
    assert!(late_downloaded < spec.total_size_bytes() / 2);
    assert!(stream.chunk().await?.is_some(), "the stream is still going");
    drop(stream);

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// CAC-01 with API-18: `large` streams byte for byte through an 8 MiB
/// cache; statistics sampled meanwhile only grow, stay within range, never
/// count an upload, and never show usage above capacity; evicted pieces
/// are downloaded again when read again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_streams_through_a_small_cache_with_sound_statistics() -> anyhow::Result<()> {
    let spec = catalog::large(CAPACITY);
    let size = spec.total_size_bytes();
    let seeder = seeded(&spec).await?;
    let running =
        Arc::new(Running::start(vec![seeder.addr], ShutdownTimings::default(), eight_mib).await?);
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;

    let done = Arc::new(AtomicBool::new(false));
    let sampler = tokio::spawn({
        let (running, client, done) = (running.clone(), client.clone(), done.clone());
        let path = format!("{}/statistics", created.path);
        async move {
            let mut samples = 0;
            let mut downloaded = 0;
            while !done.load(Ordering::Acquire) {
                let torrent = statistics(&running, &client, &path).await?;
                let cache = statistics(&running, &client, "/api/v1/cache/statistics").await?;
                let now = torrent["downloaded_bytes"].as_u64().expect("a count");
                assert!(now >= downloaded, "downloaded bytes only grow");
                downloaded = now;
                assert_eq!(torrent["uploaded_bytes"], 0);
                assert_eq!(torrent["upload_rate_bytes_per_second"], 0);
                if let Some(ratio) = torrent["completion_ratio"].as_f64() {
                    assert!((0.0..=1.0).contains(&ratio), "{ratio}");
                }
                let usage = cache["usage_bytes"].as_u64().expect("a count");
                assert!(usage <= CAPACITY, "usage {usage} above capacity");
                samples += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            anyhow::Ok(samples)
        }
    });

    let whole = client.get(running.url(&created.content[0])).send().await?;
    let (bytes, error) = bounded("streaming large", read_body(whole)).await?;
    assert!(error.is_none(), "{error:?}");
    assert!(bytes == expected(&spec, 0, 0, size), "byte for byte");
    let again = client
        .get(running.url(&created.content[0]))
        .header(RANGE, format!("bytes=0-{}", MIB - 1))
        .send()
        .await?;
    assert_eq!(again.bytes().await?, expected(&spec, 0, 0, MIB));
    done.store(true, Ordering::Release);
    assert!(
        sampler.await?? > 0,
        "statistics were sampled while streaming"
    );

    let cache = statistics(&running, &client, "/api/v1/cache/statistics").await?;
    assert!(cache["eviction_count"].as_u64() > Some(0));
    let torrent = statistics(&running, &client, &format!("{}/statistics", created.path)).await?;
    assert!(
        torrent["downloaded_bytes"].as_u64() > Some(size),
        "the first piece was downloaded again after its eviction"
    );
    running.engine.cache().expect("a started cache").audit()?;

    Arc::into_inner(running)
        .expect("the sampler ended")
        .stop()
        .await?;
    seeder.stop().await;
    Ok(())
}

/// LIF-04: pausing cancels a stream in progress and releases the idle
/// reader; content answers `409` while metadata, files, and statistics stay
/// readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pausing_cancels_streams_and_keeps_reads() -> anyhow::Result<()> {
    let spec = catalog::large(CAPACITY);
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), eight_mib).await?;
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    let content = running.url(&created.content[0]);
    // The stream opens first, so the short range cannot continue its
    // reader and becomes idle beside it.
    let mut stream = client
        .get(&content)
        .header(RANGE, format!("bytes={}-", 16 * MIB))
        .send()
        .await?;
    assert!(stream.chunk().await?.is_some());
    let first = client
        .get(&content)
        .header(RANGE, "bytes=0-1023")
        .send()
        .await?;
    assert_eq!(first.bytes().await?, expected(&spec, 0, 0, 1024));
    let playback = running.playback();
    assert_eq!((playback.readers, playback.idle_readers), (2, 1));

    set_desired_state(&running, &client, &created.path, "paused").await?;
    assert_eq!(running.playback().readers, 0, "every reader is released");
    let (rest, _) = bounded("the canceled stream", read_body(stream)).await?;
    assert!(
        (rest.len() as u64) < 16 * MIB,
        "the stream did not complete"
    );
    let refused = client.get(&content).send().await?;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    for path in [
        created.path.clone(),
        format!("{}/files", created.path),
        format!("{}/statistics", created.path),
    ] {
        let read = client.get(running.url(&path)).send().await?;
        assert_eq!(read.status(), StatusCode::OK, "{path}");
    }

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// LIF-06: a storage write failure fails the torrent and its stream;
/// content answers `409` until pausing and starting clear the failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storage_failure_fails_the_torrent_until_restarted() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let size = spec.total_size_bytes();
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), |config| {
        config.piece_wait_timeout = Duration::from_secs(600);
    })
    .await?;
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    running.engine.fail_storage_writes(&created.id)?;
    let content = running.url(&created.content[0]);

    // The failure may end the stream before its headers are flushed, which
    // closes the connection without a response.
    match bounded("the failed stream", client.get(&content).send()).await? {
        Ok(stream) => {
            let (bytes, error) = bounded("the failed stream", read_body(stream)).await?;
            assert!(error.is_some() && bytes.is_empty(), "{error:?}");
        }
        Err(error) => assert!(!error.is_timeout(), "{error:?}"),
    }
    let torrent = statistics(&running, &client, &created.path).await?;
    assert_eq!(torrent["observed_state"], "failed");
    assert!(torrent["failure"]["detail"].is_string(), "{torrent}");
    assert_eq!(
        client.get(&content).send().await?.status(),
        StatusCode::CONFLICT
    );

    set_desired_state(&running, &client, &created.path, "paused").await?;
    set_desired_state(&running, &client, &created.path, "started").await?;
    let torrent = statistics(&running, &client, &created.path).await?;
    assert_eq!(torrent["failure"], Value::Null, "{torrent}");
    let (bytes, error) = read_body(client.get(&content).send().await?).await;
    assert!(error.is_none(), "{error:?}");
    assert_eq!(bytes, expected(&spec, 0, 0, size));

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// LIF-07: deleting during metadata retrieval and during a stream answers
/// `204`, cancels the stream, frees cache usage, and leaves `404` for the
/// torrent, every subresource, and a second delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_cancels_and_leaves_nothing_addressable() -> anyhow::Result<()> {
    let spec = catalog::large(CAPACITY);
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), eight_mib).await?;
    let client = Client::new();

    // No peer has `multi-boundary`, so its metadata never arrives.
    let retrieving = magnet(&running, &client, &catalog::multi_boundary()).await?;
    let torrent = statistics(&running, &client, &retrieving).await?;
    assert_eq!(torrent["observed_state"], "retrieving_metadata");
    let streaming = upload(&running, &client, &spec).await?;
    let mut stream = client
        .get(running.url(&streaming.content[0]))
        .send()
        .await?;
    let mut read = 0;
    while read < 4 * MIB {
        read += stream.chunk().await?.expect("more content").len() as u64;
    }
    let cache = statistics(&running, &client, "/api/v1/cache/statistics").await?;
    let usage = cache["usage_bytes"].as_u64().expect("a count");

    for path in [&retrieving, &streaming.path] {
        let deleted = client.delete(running.url(path)).send().await?;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT, "{path}");
    }
    let (rest, error) = bounded("the canceled stream", read_body(stream)).await?;
    assert!(error.is_some() || read + (rest.len() as u64) < spec.total_size_bytes());
    for path in [&retrieving, &streaming.path] {
        assert_eq!(
            client.delete(running.url(path)).send().await?.status(),
            StatusCode::NOT_FOUND
        );
        for resource in ["", "/configuration", "/files", "/statistics"] {
            let gone = client
                .get(running.url(&format!("{path}{resource}")))
                .send()
                .await?;
            assert_eq!(gone.status(), StatusCode::NOT_FOUND, "{path}{resource}");
        }
    }
    eventually("cache usage falling", async || {
        let cache = statistics(&running, &client, "/api/v1/cache/statistics").await?;
        Ok((cache["usage_bytes"].as_u64() < Some(usage)).then_some(()))
    })
    .await?;

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// RDR-01 and RDR-02 over HTTP: sequential range requests continue one
/// reader, which is released with its pins after the idle timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn range_requests_continue_one_reader_until_it_expires() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), |config| {
        config.idle_reader_timeout = Duration::from_millis(500);
    })
    .await?;
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    let content = running.url(&created.content[0]);
    for (start, end) in [(0, 99_999), (100_000, 199_999), (200_000, 299_999)] {
        let range = client
            .get(&content)
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await?;
        assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(range.bytes().await?, expected(&spec, 0, start, end + 1));
    }
    assert_eq!(
        running.playback().opened_readers,
        1,
        "one reader served all"
    );
    eventually("the idle reader expiring", async || {
        let cache = statistics(&running, &client, "/api/v1/cache/statistics").await?;
        Ok((running.playback().readers == 0 && cache["pinned_bytes"] == 0).then_some(()))
    })
    .await?;

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// CAC-09: after 100 stream and removal cycles, only reusable buffers
/// remain charged, readers and peers are gone, and tasks settle to the
/// warmed baseline or below.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hundred_torrents_opened_and_removed_leave_nothing_behind() -> anyhow::Result<()> {
    let spec = catalog::single_small();
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), |_| {}).await?;

    let cycle = async |client: &Client| -> anyhow::Result<()> {
        let created = upload(&running, client, &spec).await?;
        let range = client
            .get(running.url(&created.content[0]))
            .header(RANGE, "bytes=0-65535")
            .send()
            .await?;
        assert_eq!(range.bytes().await?, expected(&spec, 0, 0, 65_536));
        let deleted = client.delete(running.url(&created.path)).send().await?;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        Ok(())
    };
    let settled = async || -> anyhow::Result<usize> {
        let cache = running.engine.cache().expect("a started cache");
        eventually(
            "peers, readers, and discarded cache buffers being released",
            async || {
                let peers = seeder
                    .handle
                    .stats()
                    .live
                    .map_or(0, |live| live.snapshot.peer_stats.live);
                let stats = cache.audit()?;
                Ok((peers == 0
                    && running.playback().readers == 0
                    && stats.usage_bytes == stats.retained_bytes)
                    .then_some(alive_tasks()))
            },
        )
        .await
    };
    // A first cycle starts what lives as long as the application. Each
    // phase drops its client, whose pooled connections hold tasks on both
    // ends.
    cycle(&Client::new()).await?;
    let tasks = settled().await?;
    let started = Instant::now();
    let client = Client::new();
    for _ in 0..100 {
        cycle(&client).await?;
    }
    drop(client);
    settled().await?;
    eventually("the tasks ending", async || {
        Ok((alive_tasks() <= tasks).then_some(()))
    })
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "{error}: {} tasks alive, {tasks} at the start",
            alive_tasks()
        )
    })?;
    assert!(started.elapsed() < 10 * STEP_MAX);

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// Milestone 4's exit criterion: concurrent streams that seek stay byte
/// for byte correct under sustained eviction, cache usage never exceeds
/// capacity, and deleting the torrent releases its readers, cache usage,
/// and tasks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exit_criterion_streams_stay_correct_and_release_everything() -> anyhow::Result<()> {
    let spec = Arc::new(catalog::large(CAPACITY));
    let seeder = seeded(&spec).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), eight_mib).await?;
    let tasks = alive_tasks();
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    let content = running.url(&created.content[0]);

    // Three players, each seeking through the file in its own order, read
    // together 3 MiB more than four times the capacity.
    let mut players = Vec::new();
    for player in 0..3u64 {
        let (client, content, spec) = (client.clone(), content.clone(), spec.clone());
        players.push(tokio::spawn(async move {
            for step in 0..5u64 {
                let start = ((player * 11 + step * 7) % 28) * MIB + player * 1000;
                let end = start + 2 * MIB + 12_345;
                let range = client
                    .get(&content)
                    .header(RANGE, format!("bytes={start}-{}", end - 1))
                    .send()
                    .await?;
                let (bytes, error) = read_body(range).await;
                assert!(error.is_none(), "player {player}, step {step}: {error:?}");
                assert!(
                    bytes == expected(&spec, 0, start, end),
                    "player {player}, step {step}"
                );
            }
            anyhow::Ok(())
        }));
    }
    for player in players {
        bounded("a player", player).await???;
    }
    let cache = running.engine.cache().expect("a started cache");
    // The audit fails if usage ever exceeded capacity.
    let stats = cache.audit()?;
    assert!(stats.eviction_count > 0, "the streams evicted pieces");

    let deleted = client.delete(running.url(&created.path)).send().await?;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    // Closing the client's pooled connections ends their tasks, which the
    // count before the torrent did not include.
    drop(client);
    eventually("everything released", async || {
        let stats = cache.audit()?;
        let playback = running.playback();
        Ok((stats.usage_bytes == stats.retained_bytes && playback.readers == 0).then_some(()))
    })
    .await?;
    eventually("the torrent's tasks ending", async || {
        Ok((alive_tasks() <= tasks).then_some(()))
    })
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "{error}: {} tasks alive, {tasks} before the torrent",
            alive_tasks()
        )
    })?;

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}

/// API-28: a torrent's statistics map its pieces and name its readers, active
/// during a stream and idle once the stream ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn statistics_map_pieces_and_readers() -> anyhow::Result<()> {
    let spec = catalog::large(16 << 20);
    let seeder = Seeder::start(&spec, &spec.metainfo().bytes).await?;
    let running = Running::start(vec![seeder.addr], ShutdownTimings::default(), |_| {}).await?;
    let client = Client::new();
    let created = upload(&running, &client, &spec).await?;
    let path = format!("{}/statistics", created.path);
    let content = &created.content[0];
    let file_id = content
        .split('/')
        .rev()
        .nth(1)
        .expect("a file in the content path");

    let mut response = client
        .get(running.url(content))
        .header(RANGE, "bytes=3145728-")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    response.chunk().await?.expect("the first bytes");

    let reading = eventually("a reader in the statistics", async || {
        let torrent = statistics(&running, &client, &path).await?;
        let found = torrent["readers"]
            .as_array()
            .is_some_and(|all| all.len() == 1)
            && torrent["pieces"].is_object();
        Ok(found.then_some(torrent))
    })
    .await?;
    let reader = &reading["readers"][0];
    assert_eq!(reader["file_id"], file_id);
    assert_eq!(reader["state"], "active");
    let offset = reader["offset_bytes"].as_u64().expect("an offset");
    assert!(offset >= 3 << 20, "{reader}");
    assert_eq!(
        reader["piece_index"].as_u64(),
        Some(offset >> 20),
        "{reader}"
    );

    let pieces = &reading["pieces"];
    let piece_count = spec.total_size_bytes().div_ceil(1 << 20);
    assert_eq!(pieces["piece_count"].as_u64(), Some(piece_count));
    let bits = |name: &str| -> Vec<u8> {
        let text = pieces[name].as_str().expect("a bitfield");
        assert_eq!(text.len() as u64, piece_count.div_ceil(8) * 2, "{name}");
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hexadecimal"))
            .collect()
    };
    let (verified, partial) = (bits("verified"), bits("partial"));
    assert!(
        verified.iter().zip(&partial).all(|(a, b)| a & b == 0),
        "a piece is never in both: {pieces}"
    );

    drop(response);
    // A range ending inside a piece leaves its reader at an exact position, not
    // the offset recorded when it reached that piece; it still counts as idle.
    let inside_a_piece = client
        .get(running.url(content))
        .header(RANGE, "bytes=5242888-5242987")
        .send()
        .await?;
    assert_eq!(inside_a_piece.bytes().await?.len(), 100);
    eventually("the readers going idle", async || {
        let torrent = statistics(&running, &client, &path).await?;
        let idle = torrent["readers"].as_array().is_some_and(|readers| {
            !readers.is_empty() && readers.iter().all(|reader| reader["state"] == "idle")
        });
        Ok(idle.then_some(()))
    })
    .await?;
    eventually("a verified piece", async || {
        let torrent = statistics(&running, &client, &path).await?;
        let held = torrent["pieces"]["verified"]
            .as_str()
            .is_some_and(|text| text.bytes().any(|digit| digit != b'0'));
        Ok(held.then_some(()))
    })
    .await?;

    running.stop().await?;
    seeder.stop().await;
    Ok(())
}
