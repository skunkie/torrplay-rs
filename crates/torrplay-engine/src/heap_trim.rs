// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Requests return of unused heap pages after piece cache churn.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use crate::cache::PieceCache;

mod platform;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const SAMPLE_RETRY: Duration = Duration::from_secs(1);
const TRIM_COOLDOWN: Duration = Duration::from_millis(500);
const EXCESS_BYTES_MIN: u64 = 32 * 1024 * 1024;

#[derive(Default)]
struct TrimPolicy {
    baseline_bytes: u64,
    high_samples: u8,
    last_trim: Option<(Instant, u64)>,
}

impl TrimPolicy {
    fn should_trim(
        &mut self,
        now: Instant,
        capacity_bytes: u64,
        excess_bytes: u64,
        release_generation: u64,
    ) -> bool {
        if release_generation == 0 {
            self.baseline_bytes = self.baseline_bytes.max(excess_bytes);
            return false;
        }

        let threshold_bytes = EXCESS_BYTES_MIN.max(capacity_bytes / 8);
        if excess_bytes.saturating_sub(self.baseline_bytes) < threshold_bytes {
            self.high_samples = 0;
            return false;
        }

        self.high_samples = self.high_samples.saturating_add(1);
        self.high_samples >= 2
            && self.last_trim.is_none_or(|(finished, previous_release)| {
                release_generation != previous_release
                    && now.duration_since(finished) >= TRIM_COOLDOWN
            })
    }

    fn trimmed(&mut self, finished: Instant, release_generation: u64) {
        self.last_trim = Some((finished, release_generation));
        self.high_samples = 0;
    }

    fn sample(&mut self, cache: &PieceCache) -> anyhow::Result<()> {
        // Copy the counters out before sampling process memory or calling the allocator.
        let (capacity_bytes, usage_bytes, release_generation) = cache.heap_trim_counters()?;
        let before_bytes = platform::memory_bytes().context("sampling process memory")?;
        let started = Instant::now();
        if self.should_trim(
            started,
            capacity_bytes,
            before_bytes.saturating_sub(usage_bytes),
            release_generation,
        ) {
            let result = platform::trim_heap();
            let finished = Instant::now();
            self.trimmed(finished, release_generation);
            if tracing::enabled!(tracing::Level::DEBUG) {
                let metric = platform::MEMORY_METRIC;
                let duration = finished.duration_since(started);
                match result {
                    Ok(()) => {
                        if let Ok(after_bytes) = platform::memory_bytes()
                            && let Some(drop_bytes) = observed_drop(before_bytes, after_bytes)
                        {
                            tracing::debug!(
                                metric,
                                before_bytes,
                                after_bytes,
                                drop_bytes,
                                cache_usage_bytes = usage_bytes,
                                ?duration,
                                "trimmed the process heap"
                            );
                        }
                    }
                    Err(error) => tracing::debug!(%error, metric, ?duration, "heap trim failed"),
                }
            }
        }
        Ok(())
    }
}

fn observed_drop(before_bytes: u64, after_bytes: u64) -> Option<u64> {
    before_bytes
        .checked_sub(after_bytes)
        .filter(|&drop_bytes| drop_bytes > 0)
}

pub(crate) async fn run(cache: Arc<PieceCache>, stop: CancellationToken) {
    monitor(stop, SAMPLE_RETRY, move |policy| policy.sample(&cache)).await;
}

async fn monitor(
    stop: CancellationToken,
    retry_delay: Duration,
    mut sample: impl FnMut(&mut TrimPolicy) -> anyhow::Result<()> + Send + 'static,
) {
    let mut timer = interval(SAMPLE_INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut policy = TrimPolicy::default();
    let mut retrying = false;
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = timer.tick() => {}
        }
        let result = tokio::task::spawn_blocking(move || {
            let result = sample(&mut policy);
            (sample, policy, result)
        })
        .await;
        let (next_sample, next_policy, sample_result) = match result {
            Ok(sample) => sample,
            Err(error) => {
                tracing::warn!(%error, "the heap trim worker panicked");
                return;
            }
        };
        sample = next_sample;
        policy = next_policy;
        if let Err(error) = sample_result {
            if !retrying {
                tracing::warn!(%error, "heap trim sampling failed, retrying");
            }
            policy.high_samples = 0;
            retrying = true;
            timer.reset_after(retry_delay);
        } else {
            retrying = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn trim_effect_is_reported_only_when_measured_memory_drops() {
        assert_eq!(observed_drop(150, 100), Some(50));
        assert_eq!(observed_drop(100, 100), None);
        assert_eq!(observed_drop(100, 150), None);
    }

    #[test]
    fn native_memory_measurement_is_available() {
        assert!(platform::memory_bytes().unwrap() > 0);
    }

    #[test]
    fn trim_requires_a_buffer_release_and_two_consecutive_samples_above_the_baseline() {
        let mut policy = TrimPolicy::default();
        let now = Instant::now();
        let capacity = 96 * MIB;
        assert!(!policy.should_trim(now, capacity, 20 * MIB, 0));
        assert!(!policy.should_trim(now, capacity, 16 * MIB, 0));

        for (step, excess_mib) in [52, 51, 52].into_iter().enumerate() {
            assert!(!policy.should_trim(
                now + SAMPLE_INTERVAL * (step as u32 + 1),
                capacity,
                excess_mib * MIB,
                1,
            ));
        }
        assert!(policy.should_trim(now + SAMPLE_INTERVAL * 4, capacity, 52 * MIB, 1));
    }

    #[test]
    fn larger_cache_requires_more_excess_and_another_release_after_cooldown() {
        let mut policy = TrimPolicy::default();
        let now = Instant::now();
        let capacity = 1024 * MIB;
        assert!(!policy.should_trim(now, capacity, 20 * MIB, 0));
        assert!(!policy.should_trim(now + SAMPLE_INTERVAL, capacity, 147 * MIB, 1));
        assert!(!policy.should_trim(now + SAMPLE_INTERVAL * 2, capacity, 148 * MIB, 1));
        let trimmed_at = now + SAMPLE_INTERVAL * 3;
        assert!(policy.should_trim(trimmed_at, capacity, 148 * MIB, 1));
        policy.trimmed(trimmed_at, 1);

        assert!(!policy.should_trim(trimmed_at + SAMPLE_INTERVAL, capacity, 148 * MIB, 2));
        assert!(!policy.should_trim(trimmed_at + SAMPLE_INTERVAL * 2, capacity, 148 * MIB, 2));
        let after_cooldown = trimmed_at + TRIM_COOLDOWN;
        assert!(!policy.should_trim(after_cooldown, capacity, 148 * MIB, 1));
        assert!(policy.should_trim(after_cooldown, capacity, 148 * MIB, 2));
    }
    #[test]
    fn removing_torrents_rearms_trimming_without_any_eviction() {
        let capacity = 96 * MIB;
        let cache = PieceCache::new(capacity);
        let first = cache.register_torrent(8).unwrap();
        let second = cache.register_torrent(8).unwrap();
        // Fill the small reusable pool and free other buffers on each removal.
        for torrent in [first, second] {
            for piece in 0..5 {
                cache.seed(torrent, piece, &[1; 8]).unwrap();
            }
        }

        let mut policy = TrimPolicy::default();
        let now = Instant::now();
        let (_, _, initial_release) = cache.heap_trim_counters().unwrap();
        assert!(!policy.should_trim(now, capacity, 20 * MIB, initial_release));
        cache.release_torrent(first).unwrap();
        cache.drain_teardown().unwrap();
        let (_, _, first_release) = cache.heap_trim_counters().unwrap();
        assert_eq!(cache.stats().unwrap().eviction_count, 0);
        assert!(!policy.should_trim(now + SAMPLE_INTERVAL, capacity, 80 * MIB, first_release));
        let first_trim = now + SAMPLE_INTERVAL * 2;
        assert!(policy.should_trim(first_trim, capacity, 80 * MIB, first_release));
        policy.trimmed(first_trim, first_release);

        let later = first_trim + TRIM_COOLDOWN;
        assert!(!policy.should_trim(later, capacity, 80 * MIB, first_release));
        assert!(!policy.should_trim(later + SAMPLE_INTERVAL, capacity, 80 * MIB, first_release));
        cache.release_torrent(second).unwrap();
        cache.drain_teardown().unwrap();
        let (_, _, second_release) = cache.heap_trim_counters().unwrap();
        assert_eq!(cache.stats().unwrap().eviction_count, 0);
        assert!(policy.should_trim(
            later + SAMPLE_INTERVAL * 2,
            capacity,
            80 * MIB,
            second_release
        ));
    }

    #[tokio::test]
    async fn sampling_resumes_after_an_error_with_the_same_baseline() {
        let stop = CancellationToken::new();
        let sample_stop = stop.clone();
        let (trimmed, observed_trim) = tokio::sync::oneshot::channel();
        let mut trimmed = Some(trimmed);
        let mut calls = 0;
        let monitor = monitor(stop, Duration::from_millis(10), move |policy| {
            calls += 1;
            let (excess, release) = match calls {
                1 => (20, 0),
                3 => return Err(std::io::Error::other("temporary sampling error").into()),
                5 => (51, 1),
                _ => (52, 1),
            };
            let should_trim = policy.should_trim(Instant::now(), 96 * MIB, excess * MIB, release);
            assert_eq!(should_trim, calls == 7);
            if should_trim {
                trimmed.take().unwrap().send(calls).unwrap();
                sample_stop.cancel();
            }
            Ok(())
        });

        tokio::time::timeout(Duration::from_secs(5), monitor)
            .await
            .unwrap();
        assert_eq!(observed_trim.await.unwrap(), 7);
    }
}
