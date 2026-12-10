// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::collections::BTreeMap;
use std::future::Future;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::Serialize;

const NAME: &str = "torrplay_piece_wait_seconds";
const OUTCOMES: [&str; 3] = ["ready", "timed_out", "canceled"];
const RESIDENT_BYTES: &str = "torrplay_cache_resident_bytes ";

pub(super) type PieceWaits = BTreeMap<String, Histogram>;

#[derive(Debug, Serialize)]
pub(super) struct Histogram {
    count: u64,
    sum_seconds: f64,
    // Bucket counts are cumulative, as in Prometheus.
    buckets: BTreeMap<String, u64>,
}

#[derive(Debug, Serialize)]
pub(super) struct Window {
    elapsed_ns: u64,
    scrape_interval_estimate_ns: u64,
    waits: PieceWaits,
}

pub(super) struct Sample {
    waits: PieceWaits,
    midpoint: Instant,
}

pub(super) async fn measure<T>(
    before: Option<Sample>,
    attempt: impl Future<Output = anyhow::Result<Option<T>>>,
    read_after: impl Future<Output = anyhow::Result<Sample>>,
) -> anyhow::Result<Option<(T, Option<Window>)>> {
    let start = Instant::now();
    let Some(result) = attempt.await? else {
        return Ok(None);
    };
    let elapsed_ns = u64::try_from(start.elapsed().as_nanos())?;
    let window = match before {
        Some(before) => {
            let after = read_after.await?;
            Some(Window {
                elapsed_ns,
                scrape_interval_estimate_ns: u64::try_from(
                    (after.midpoint - before.midpoint).as_nanos(),
                )?,
                waits: delta(&before.waits, after.waits)?,
            })
        }
        None => None,
    };
    Ok(Some((result, window)))
}

pub(super) async fn read(client: &reqwest::Client, url: &str) -> anyhow::Result<PieceWaits> {
    Ok(read_sample(client, url).await?.waits)
}

pub(super) async fn read_sample(client: &reqwest::Client, url: &str) -> anyhow::Result<Sample> {
    let (text, midpoint) = scrape(client, url).await?;
    Ok(Sample {
        waits: parse(&text)?,
        midpoint,
    })
}

pub(super) async fn read_at_capacity(
    client: &reqwest::Client,
    url: &str,
    capacity_bytes: u64,
) -> anyhow::Result<Option<Sample>> {
    let (text, midpoint) = scrape(client, url).await?;
    Ok(at_capacity(&text, capacity_bytes)?.map(|waits| Sample { waits, midpoint }))
}

fn at_capacity(text: &str, capacity_bytes: u64) -> anyhow::Result<Option<PieceWaits>> {
    let resident_bytes = text
        .lines()
        .find_map(|line| line.strip_prefix(RESIDENT_BYTES))
        .context("the resident cache size is missing")?
        .parse::<u64>()?;
    (resident_bytes == capacity_bytes)
        .then(|| parse(text))
        .transpose()
}

async fn scrape(client: &reqwest::Client, url: &str) -> anyhow::Result<(String, Instant)> {
    let start = Instant::now();
    let text = client
        .get(url)
        .timeout(Duration::from_secs(2))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    // The server samples during this request. The midpoint is an estimate.
    Ok((text, start + start.elapsed() / 2))
}

fn parse(text: &str) -> anyhow::Result<PieceWaits> {
    #[derive(Default)]
    struct Series {
        count: Option<u64>,
        sum_seconds: Option<f64>,
        buckets: BTreeMap<String, u64>,
    }

    let mut series = BTreeMap::<_, Series>::new();
    for line in text.lines() {
        let Some((name, sample)) = line.split_once('{') else {
            continue;
        };
        if !matches!(name.strip_prefix(NAME), Some("_bucket" | "_count" | "_sum")) {
            continue;
        }
        let (labels, value) = sample
            .split_once('}')
            .context("invalid piece-wait metric")?;
        let mut outcome = None;
        let mut bound = None;
        for label in labels.split(',') {
            let (key, value) = label.split_once('=').context("invalid piece-wait label")?;
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .context("invalid piece-wait label value")?;
            match key {
                "outcome" => outcome = Some(value),
                "le" => bound = Some(value),
                _ => {}
            }
        }
        let outcome = outcome.context("piece-wait outcome is missing")?;
        anyhow::ensure!(
            OUTCOMES.contains(&outcome),
            "unknown piece-wait outcome {outcome}"
        );
        let histogram = series.entry(outcome).or_default();
        let value = value.trim();
        let duplicate = match name.strip_prefix(NAME) {
            Some("_count") => histogram.count.replace(value.parse()?).is_some(),
            Some("_sum") => histogram.sum_seconds.replace(value.parse()?).is_some(),
            _ => histogram
                .buckets
                .insert(
                    bound
                        .context("piece-wait bucket bound is missing")?
                        .to_owned(),
                    value.parse()?,
                )
                .is_some(),
        };
        anyhow::ensure!(!duplicate, "duplicate {name} sample for {outcome}");
    }

    OUTCOMES
        .into_iter()
        .map(|outcome| {
            let series = series
                .remove(outcome)
                .with_context(|| format!("missing piece-wait histogram for {outcome}"))?;
            let count = series.count.context("piece-wait count is missing")?;
            let sum_seconds = series.sum_seconds.context("piece-wait sum is missing")?;
            anyhow::ensure!(
                sum_seconds.is_finite()
                    && sum_seconds >= 0.0
                    && series.buckets.get("+Inf") == Some(&count)
                    && series.buckets.len() > 1,
                "invalid piece-wait histogram for {outcome}"
            );
            Ok((
                outcome.to_owned(),
                Histogram {
                    count,
                    sum_seconds,
                    buckets: series.buckets,
                },
            ))
        })
        .collect()
}

pub(super) fn delta(before: &PieceWaits, after: PieceWaits) -> anyhow::Result<PieceWaits> {
    after
        .into_iter()
        .map(|(outcome, after)| {
            let before = before
                .get(&outcome)
                .context("missing initial piece-wait series")?;
            let sum_seconds = after.sum_seconds - before.sum_seconds;
            anyhow::ensure!(sum_seconds >= 0.0, "piece-wait sum reset for {outcome}");
            anyhow::ensure!(
                before.buckets.len() == after.buckets.len(),
                "piece-wait bucket bounds changed for {outcome}"
            );
            let count = after
                .count
                .checked_sub(before.count)
                .context("piece-wait count reset")?;
            let buckets = after
                .buckets
                .into_iter()
                .map(|(bound, count)| {
                    let initial = before
                        .buckets
                        .get(&bound)
                        .context("piece-wait bucket bound changed")?;
                    Ok((
                        bound,
                        count
                            .checked_sub(*initial)
                            .context("piece-wait bucket reset")?,
                    ))
                })
                .collect::<anyhow::Result<_>>()?;
            Ok((
                outcome,
                Histogram {
                    count,
                    sum_seconds,
                    buckets,
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exposition(ready: u64, timed_out: u64, canceled: u64) -> String {
        let mut lines =
            String::from("# TYPE torrplay_piece_wait_seconds histogram\nother_total 2\n");
        for (outcome, count, sum) in [
            ("ready", ready, ready as f64 * 0.25),
            ("timed_out", timed_out, timed_out as f64 * 2.0),
            ("canceled", canceled, canceled as f64 * 0.5),
        ] {
            use std::fmt::Write;
            let labels = format!("outcome=\"{outcome}\"");
            writeln!(
                lines,
                "{NAME}_bucket{{le=\"0.5\",{labels}}} {}",
                if outcome == "timed_out" { 0 } else { count }
            )
            .unwrap();
            writeln!(lines, "{NAME}_bucket{{{labels},le=\"+Inf\"}} {count}").unwrap();
            writeln!(lines, "{NAME}_count{{{labels}}} {count}").unwrap();
            writeln!(lines, "{NAME}_sum{{{labels}}} {sum}").unwrap();
        }
        lines
    }

    #[test]
    fn reports_histogram_intervals_per_outcome() -> anyhow::Result<()> {
        let before = parse(&exposition(10, 1, 2))?;
        let during = delta(&before, parse(&exposition(13, 2, 2))?)?;
        assert_eq!(during["ready"].count, 3);
        assert_eq!(during["ready"].sum_seconds, 0.75);
        assert_eq!(during["ready"].buckets["0.5"], 3);
        assert_eq!(during["timed_out"].count, 1);
        assert_eq!(during["timed_out"].sum_seconds, 2.0);
        assert_eq!(during["timed_out"].buckets["0.5"], 0);
        assert_eq!(during["timed_out"].buckets["+Inf"], 1);
        assert_eq!(during["canceled"].count, 0);
        Ok(())
    }

    #[test]
    fn rejects_missing_histograms_and_counter_resets() -> anyhow::Result<()> {
        assert!(parse("other_total 4").is_err());
        let before = parse(&exposition(3, 0, 1))?;
        assert!(delta(&before, parse(&exposition(2, 0, 1))?).is_err());
        Ok(())
    }

    #[test]
    fn a_control_requires_resident_buffers_to_fill_the_cache() -> anyhow::Result<()> {
        let metrics = format!(
            "torrplay_cache_usage_bytes 80\n{RESIDENT_BYTES}40\n{}",
            exposition(1, 0, 0)
        );
        assert!(at_capacity(&metrics, 80)?.is_none());
        let metrics = metrics.replace(
            &format!("{RESIDENT_BYTES}40"),
            &format!("{RESIDENT_BYTES}80"),
        );
        assert_eq!(at_capacity(&metrics, 80)?.unwrap()["ready"].count, 1);
        Ok(())
    }

    #[tokio::test]
    async fn discards_busy_attempts_before_measuring_a_successful_capture() -> anyhow::Result<()> {
        let origin = Instant::now();
        let sample = |count, elapsed| -> anyhow::Result<Sample> {
            Ok(Sample {
                waits: parse(&exposition(count, 0, 0))?,
                midpoint: origin + elapsed,
            })
        };
        let initial = Some(sample(1, Duration::ZERO)?);
        let busy = measure(initial, std::future::ready(Ok(None::<()>)), async {
            panic!("a busy attempt must not scrape an end sample")
        })
        .await?;
        assert!(busy.is_none());

        // Four waits completed while the listener was busy or between attempts.
        let before_retry = Some(sample(5, Duration::from_millis(100))?);
        let (_, window) = measure(before_retry, std::future::ready(Ok(Some(()))), async {
            sample(7, Duration::from_millis(130))
        })
        .await?
        .unwrap();
        let window = window.unwrap();
        assert_eq!(window.waits["ready"].count, 2);
        assert_eq!(window.scrape_interval_estimate_ns, 30_000_000);
        Ok(())
    }
}
