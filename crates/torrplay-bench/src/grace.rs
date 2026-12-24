// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Reopens the original playback URL after a temporary torrent enters grace.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use reqwest::{Client, StatusCode, header};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use torrplay_fixtures::{catalog, generator};

use crate::fixtures::FixtureDir;
use crate::runner::{self, Sample, Summary};
use crate::sampler;
use crate::target::{Target, TorrPlay};

const CACHE_CAPACITY_BYTES: u64 = 16 * 1024 * 1024;
const RANGE_BYTES: usize = 4 * 1024 * 1024;
const IDLE_SECONDS: u64 = 60;
const GRACE_SECONDS: u64 = 1800;
const IDLE_WAIT_MAX: Duration = Duration::from_secs(IDLE_SECONDS + 25);
const CONTROL_WAIT_MAX: Duration = Duration::from_secs(10);
const TRANSFER_WAIT_MAX: Duration = Duration::from_secs(30);

/// The warm-up and same-URL resume of a temporary torrent.
#[derive(Debug, Serialize)]
pub struct GraceRun {
    cache_capacity_bytes: u64,
    idle_wait_ms: f64,
    warmup: Transfer,
    resume: Transfer,
    redownloaded_bytes: u64,
    samples: Vec<Sample>,
    summary: Summary,
}

#[derive(Debug, Serialize)]
struct Transfer {
    time_to_first_byte_ms: f64,
    duration_ms: f64,
    body_bytes: usize,
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Runs the scenario against a fresh native server that supports grace.
pub async fn run(
    base: String,
    client: &Client,
    pid: u32,
    fixtures: &FixtureDir,
) -> anyhow::Result<GraceRun> {
    let control = Client::builder().timeout(CONTROL_WAIT_MAX).build()?;
    let target = Arc::new(TorrPlay::new(control, base));
    target.configure(CACHE_CAPACITY_BYTES).await?;
    target
        .update_settings(json!({
            "temporary_torrent_idle_timeout_seconds": IDLE_SECONDS,
            "temporary_torrent_grace_seconds": GRACE_SECONDS,
            "background_downloads_enabled": false,
        }))
        .await
        .context("configure grace on a server that supports temporary torrent grace")?;

    let ticks = sampler::ticks_per_second()?;
    let (stop, stopping) = oneshot::channel();
    let sampling = tokio::spawn(runner::sample(
        target.clone(),
        pid,
        ticks,
        Instant::now(),
        stopping,
    ));
    let measurement = async {
        let spec = catalog::bench_video();
        let metainfo = fixtures.read_torrent(&spec.id)?;
        let torrent = target.create_temporary(&metainfo).await?;
        let url = target.content_url(&torrent, &spec.torrent_name).await?;
        let mut expected = vec![0; RANGE_BYTES];
        generator::fill(spec.file_seed(0), 0, &mut expected);
        let warmup = read_range(client, &url, &expected)
            .await
            .context("warm up the range")?;
        let idle_started = Instant::now();

        tokio::time::timeout(IDLE_WAIT_MAX, async {
            loop {
                let view = target.json(&torrent).await.context("wait for grace")?;
                match view["observed_state"].as_str() {
                    Some("in_grace") => return Ok(()),
                    Some("failed") => {
                        anyhow::bail!("torrent failed before grace: {}", view["failure"])
                    }
                    _ => tokio::time::sleep(Duration::from_millis(500)).await,
                }
            }
        })
        .await
        .context("the torrent did not enter grace before the deadline")??;
        let idle_wait_ms = millis(idle_started.elapsed());
        let statistics = target.json(&format!("{torrent}/statistics")).await?;
        verify_evicted(&statistics)?;
        let downloaded_before = statistics["downloaded_bytes"]
            .as_u64()
            .context("the grace statistics have no downloaded_bytes")?;

        let resume = read_range(client, &url, &expected)
            .await
            .context("resume the original URL")?;
        let redownloaded_bytes = target
            .downloaded_bytes(&torrent)
            .await?
            .checked_sub(downloaded_before)
            .context("the cumulative download count decreased on resume")?;
        anyhow::ensure!(
            redownloaded_bytes >= RANGE_BYTES as u64,
            "the evicted range was not downloaded again"
        );
        Ok::<_, anyhow::Error>((idle_wait_ms, warmup, resume, redownloaded_bytes))
    }
    .await;
    let _ = stop.send(());
    let samples = sampling.await;
    let (idle_wait_ms, warmup, resume, redownloaded_bytes) = measurement?;
    let samples = samples??;
    Ok(GraceRun {
        cache_capacity_bytes: CACHE_CAPACITY_BYTES,
        idle_wait_ms,
        warmup,
        resume,
        redownloaded_bytes,
        summary: runner::summarize(&samples),
        samples,
    })
}

fn verify_evicted(statistics: &Value) -> anyhow::Result<()> {
    anyhow::ensure!(
        statistics["readers"].as_array().is_some_and(Vec::is_empty),
        "grace still has readers or did not report them"
    );
    for field in ["verified", "partial"] {
        anyhow::ensure!(
            statistics["pieces"][field]
                .as_str()
                .is_some_and(|bits| !bits.is_empty() && bits.bytes().all(|digit| digit == b'0')),
            "grace still has {field} pieces or did not report them"
        );
    }
    Ok(())
}

async fn read_range(client: &Client, url: &str, expected: &[u8]) -> anyhow::Result<Transfer> {
    let mut body = Vec::with_capacity(expected.len());
    let sent = Instant::now();
    let first = tokio::time::timeout(TRANSFER_WAIT_MAX, async {
        let mut response = client
            .get(url)
            .header(header::RANGE, format!("bytes=0-{}", expected.len() - 1))
            .send()
            .await?;
        anyhow::ensure!(
            response.status() == StatusCode::PARTIAL_CONTENT,
            "the range returned {}",
            response.status()
        );
        let first_chunk = response.chunk().await?.context("the range was empty")?;
        let first = sent.elapsed();
        body.extend_from_slice(&first_chunk);
        while let Some(chunk) = response.chunk().await? {
            anyhow::ensure!(
                body.len() + chunk.len() <= expected.len(),
                "the range exceeded its requested length"
            );
            body.extend_from_slice(&chunk);
        }
        Ok::<_, anyhow::Error>(first)
    })
    .await
    .context("the range did not complete before the deadline")??;
    let duration_ms = millis(sent.elapsed());
    anyhow::ensure!(body == expected, "the range did not match the fixture");
    Ok(Transfer {
        time_to_first_byte_ms: millis(first),
        duration_ms,
        body_bytes: body.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grace_must_report_no_verified_or_partial_pieces_and_no_readers() {
        let evicted = json!({"pieces": {"verified": "0000", "partial": "0000"}, "readers": []});
        assert!(verify_evicted(&evicted).is_ok());
        for field in ["verified", "partial"] {
            let mut kept = evicted.clone();
            kept["pieces"][field] = json!("0100");
            assert!(verify_evicted(&kept).is_err(), "{field}");
        }
        let mut reading = evicted;
        reading["readers"] = json!([{"state": "idle"}]);
        assert!(verify_evicted(&reading).is_err());
        assert!(verify_evicted(&json!({"readers": []})).is_err());
    }
}
