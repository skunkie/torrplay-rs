// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Requests return of unused heap pages after piece cache churn.

use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio_util::sync::CancellationToken;

use crate::cache::PieceCache;

mod platform;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const SAMPLE_RETRY: Duration = Duration::from_secs(1);
const TRIM_COOLDOWN: Duration = Duration::from_millis(500);
const EXCESS_MIN_BYTES: u64 = 32 * 1024 * 1024;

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

        let threshold_bytes = EXCESS_MIN_BYTES.max(capacity_bytes / 8);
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
    sample: impl FnMut(&mut TrimPolicy) -> anyhow::Result<()> + Send + 'static,
) {
    // Periodic spawn_blocking calls can wake a different idle worker each
    // tick and keep an entire pool alive. Use the pool only to join at exit.
    let (wake, shutdown) = mpsc::channel();
    let (finished, exited) = tokio::sync::oneshot::channel();
    let worker = thread::Builder::new()
        .name("torrplay-trim".into())
        .spawn(move || {
            sample_until_stopped(shutdown, retry_delay, sample);
            let _ = finished.send(());
        });
    let worker = match worker {
        Ok(worker) => worker,
        Err(error) => {
            tracing::warn!(%error, "could not start the heap trim worker");
            return;
        }
    };

    tokio::select! {
        () = stop.cancelled() => {}
        _ = exited => {}
    }
    // Disconnecting also wakes the worker if this task is dropped.
    drop(wake);
    match tokio::task::spawn_blocking(move || worker.join()).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => tracing::warn!("the heap trim worker panicked"),
        Err(error) => tracing::warn!(%error, "could not join the heap trim worker"),
    }
}

fn sample_until_stopped(
    shutdown: mpsc::Receiver<()>,
    retry_delay: Duration,
    mut sample: impl FnMut(&mut TrimPolicy) -> anyhow::Result<()>,
) {
    let mut policy = TrimPolicy::default();
    let mut retrying = false;
    let mut delay = Duration::ZERO;
    while let Err(mpsc::RecvTimeoutError::Timeout) = shutdown.recv_timeout(delay) {
        let started = Instant::now();
        if let Err(error) = sample(&mut policy) {
            if !retrying {
                tracing::warn!(%error, "heap trim sampling failed, retrying");
            }
            policy.high_samples = 0;
            retrying = true;
            delay = retry_delay;
        } else {
            retrying = false;
            delay = SAMPLE_INTERVAL.saturating_sub(started.elapsed());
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

    #[test]
    fn periodic_samples_allow_idle_blocking_threads_to_retire() {
        let retired = Arc::new(tokio::sync::Notify::new());
        let notify = retired.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .thread_keep_alive(SAMPLE_INTERVAL * 4)
            .on_thread_stop(move || notify.notify_one())
            .build()
            .unwrap();
        runtime.block_on(async {
            let stop = CancellationToken::new();
            let sampled = Arc::new(tokio::sync::Notify::new());
            let signal = sampled.clone();
            let cache = PieceCache::new(1024);
            let task = tokio::spawn(monitor(stop.clone(), SAMPLE_RETRY, move |policy| {
                policy.sample(&cache)?;
                signal.notify_waiters();
                Ok(())
            }));
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                sampled.notified().await;
                // Only the blocking worker can retire on a current-thread runtime.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                sampled.notified().await;
                retired.notified().await;
                // Require a fresh sample after retirement to rule out early exit.
                sampled.notified().await;
            })
            .await;
            stop.cancel();
            task.await.unwrap();
            result.expect("the blocking worker must retire while sampling continues");
        });
    }

    #[tokio::test]
    async fn shutdown_interrupts_a_long_sample_retry() {
        let stop = CancellationToken::new();
        let sample_stop = stop.clone();
        let monitor = monitor(stop.clone(), Duration::from_secs(60), move |_| {
            sample_stop.cancel();
            Err(std::io::Error::other("temporary sampling error").into())
        });
        tokio::time::timeout(Duration::from_secs(2), monitor)
            .await
            .expect("shutdown waited for the next sample");
        assert!(
            stop.is_cancelled(),
            "the failing sample must request shutdown"
        );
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
