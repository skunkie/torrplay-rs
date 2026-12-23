// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io;
#[cfg(any(feature = "probe", test))]
use std::io::{Cursor, Write};
#[cfg(feature = "probe")]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
#[cfg(any(feature = "probe", test))]
use std::time::Duration;
use std::time::Instant;

const BUCKETS: usize = 256;
const BUCKET_SIZE: usize = 16;
pub(super) const LIVE_SAMPLE_LIMIT: usize = BUCKETS * BUCKET_SIZE;
pub(super) const STACK_FRAME_LIMIT: usize = 16;
#[cfg(any(feature = "probe", test))]
const REPORT_MAX_BYTES: usize = 1280 * 1024;

static ENABLED: AtomicBool = AtomicBool::new(false);
static TRACKED: LazyLock<Mutex<Tracker>> = LazyLock::new(|| Mutex::new(Tracker::new()));

// Retain one owner so dropping a snapshot never calls the global allocator
// and takes the tracker lock, even on a failed or canceled capture.
static SNAPSHOT: LazyLock<Mutex<Arc<Tracker>>> =
    LazyLock::new(|| Mutex::new(Arc::new(Tracker::new())));

thread_local! {
    static BYTES_UNTIL_SAMPLE: Cell<usize> = const { Cell::new(crate::SAMPLE_BYTES) };
    static SUPPRESS_SAMPLES: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
pub(super) struct Sample {
    address: usize,
    pub(super) bytes: usize,
    pub(super) frames: [usize; STACK_FRAME_LIMIT],
}

impl Sample {
    const EMPTY: Self = Self {
        address: 0,
        bytes: 0,
        frames: [0; STACK_FRAME_LIMIT],
    };
}

#[derive(Clone)]
pub(super) struct Tracker {
    samples: Box<[[Sample; BUCKET_SIZE]]>,
    dropped: u64,
}

impl Tracker {
    pub(super) fn new() -> Self {
        Self {
            samples: vec![[Sample::EMPTY; BUCKET_SIZE]; BUCKETS].into_boxed_slice(),
            dropped: 0,
        }
    }

    fn bucket_index(address: usize) -> usize {
        let hash = (address as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (hash >> (u64::BITS - BUCKETS.ilog2())) as usize
    }

    fn bucket(&mut self, address: usize) -> &mut [Sample; BUCKET_SIZE] {
        &mut self.samples[Self::bucket_index(address)]
    }

    fn insert(&mut self, sample: Sample) {
        if let Some(slot) = self
            .bucket(sample.address)
            .iter_mut()
            .find(|slot| slot.address == 0)
        {
            *slot = sample;
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    fn remove(&mut self, address: usize) -> Option<Sample> {
        let slot = self
            .bucket(address)
            .iter_mut()
            .find(|slot| slot.address == address)?;
        Some(std::mem::replace(slot, Sample::EMPTY))
    }

    pub(super) fn live_samples(&self) -> impl Iterator<Item = &Sample> {
        self.samples
            .iter()
            .flatten()
            .filter(|sample| sample.address != 0)
    }

    // A full stack might end exactly at the limit. Avoid unwinding an
    // extra frame in the allocator to distinguish that case.
    pub(super) fn possibly_truncated(&self) -> usize {
        self.live_samples()
            .filter(|sample| sample.frames[STACK_FRAME_LIMIT - 1] != 0)
            .count()
    }

    pub(super) fn dropped_samples(&self) -> u64 {
        self.dropped
    }

    #[cfg(any(feature = "probe", test))]
    fn write(
        &self,
        mut output: impl Write,
        cancelled: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<()> {
        check_capture(cancelled, deadline)?;
        writeln!(output, "dropped_samples={}", self.dropped_samples())?;
        for sample in self.live_samples() {
            check_capture(cancelled, deadline)?;
            write!(output, "{}", sample.bytes)?;
            for frame in sample.frames.into_iter().take_while(|frame| *frame != 0) {
                write!(output, " {frame:x}")?;
            }
            writeln!(output)?;
        }
        check_capture(cancelled, deadline)
    }
}

pub struct Allocator;

// SAFETY: System owns all memory and receives the original layouts. Sampling
// only observes addresses and sizes and never dereferences them.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(all(test, feature = "listener"))]
        budget::count(layout.size());
        // SAFETY: the caller satisfies GlobalAlloc's layout requirements.
        let pointer = unsafe { System.alloc(layout) };
        record(pointer, layout.size());
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        #[cfg(all(test, feature = "listener"))]
        budget::count(layout.size());
        // SAFETY: the caller satisfies GlobalAlloc's layout requirements.
        let pointer = unsafe { System.alloc_zeroed(layout) };
        record(pointer, layout.size());
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        forget(pointer);
        // SAFETY: this pointer and layout came from the backing allocator.
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // Remove before System can free and publish this address for reuse.
        let prior = forget(pointer);
        #[cfg(all(test, feature = "listener"))]
        budget::count(size);
        // SAFETY: the caller supplies the live allocation, its layout and the
        // requested size under GlobalAlloc's realloc contract.
        let replacement = unsafe { System.realloc(pointer, layout, size) };
        if replacement.is_null() {
            if let Some(sample) = prior {
                tracker().insert(sample);
            }
        } else {
            record(replacement, size);
        }
        replacement
    }
}

pub fn enable() {
    // Initialize before activating hooks so the table cannot sample itself.
    LazyLock::force(&TRACKED);
    LazyLock::force(&SNAPSHOT);
    ENABLED.store(true, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn tracker() -> std::sync::MutexGuard<'static, Tracker> {
    TRACKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn forget(pointer: *mut u8) -> Option<Sample> {
    if enabled() {
        return tracker().remove(pointer as usize);
    }
    None
}

fn record(pointer: *mut u8, bytes: usize) {
    if !enabled() || pointer.is_null() {
        return;
    }
    let _ = SUPPRESS_SAMPLES.try_with(|suppressed| {
        if suppressed.get() {
            return;
        }
        let sampled = BYTES_UNTIL_SAMPLE.try_with(|remaining| {
            if bytes < remaining.get() {
                remaining.set(remaining.get() - bytes);
                return false;
            }
            remaining.set(crate::SAMPLE_BYTES);
            true
        });
        if sampled != Ok(true) {
            return;
        }
        suppressed.set(true);
        let mut frames = [0; STACK_FRAME_LIMIT];
        let mut depth = 0;
        backtrace::trace(|frame| {
            let Some(slot) = frames.get_mut(depth) else {
                return false;
            };
            *slot = frame.ip() as usize;
            depth += 1;
            depth < STACK_FRAME_LIMIT
        });
        suppressed.set(false);
        tracker().insert(Sample {
            address: pointer as usize,
            bytes,
            frames,
        });
    });
}

#[cfg(feature = "probe")]
pub fn save_text(path: &Path) -> io::Result<()> {
    without_sampling(|| {
        // File writes are outside the cancellable, memory-only capture step.
        let mut bytes = vec![0; REPORT_MAX_BYTES];
        let length = capture(
            &mut bytes,
            &AtomicBool::new(false),
            Instant::now() + Duration::from_secs(1),
        )?;
        std::fs::write(path, &bytes[..length])
    })
}

pub(super) fn without_sampling<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore<'a>(&'a Cell<bool>, bool);

    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }

    SUPPRESS_SAMPLES.with(|suppressed| {
        let _restore = Restore(suppressed, suppressed.replace(true));
        operation()
    })
}

#[cfg(any(feature = "probe", test))]
fn capture(bytes: &mut [u8], cancelled: &AtomicBool, deadline: Instant) -> io::Result<usize> {
    check_capture(cancelled, deadline)?;
    // A busy allocator must not hold up the capture worker at shutdown.
    let snapshot = snapshot()?;
    let mut output = Cursor::new(bytes);
    snapshot.write(&mut output, cancelled, deadline)?;
    Ok(output.position() as usize)
}

pub(super) fn snapshot() -> io::Result<Arc<Tracker>> {
    if !enabled() {
        return Ok(Arc::new(Tracker::new()));
    }
    let mut buffer = SNAPSHOT.try_lock().map_err(|_| io::ErrorKind::WouldBlock)?;
    // A worker can still hold the previous snapshot after cancellation.
    let snapshot = Arc::get_mut(&mut buffer).ok_or(io::ErrorKind::WouldBlock)?;
    {
        let tracker = TRACKED.try_lock().map_err(|_| io::ErrorKind::WouldBlock)?;
        snapshot.samples.copy_from_slice(&tracker.samples);
        snapshot.dropped = tracker.dropped;
    }
    Ok(Arc::clone(&buffer))
}

pub(super) fn check_capture(cancelled: &AtomicBool, deadline: Instant) -> io::Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

#[cfg(all(feature = "probe", any(target_os = "linux", target_os = "android")))]
pub fn save_modules(path: &Path) -> io::Result<()> {
    let mut bytes = [0; 128 * 1024 + 1];
    let length = read_modules(&mut bytes)?;
    std::fs::write(path, &bytes[..length])
}

#[cfg(all(feature = "probe", any(target_os = "linux", target_os = "android")))]
fn read_modules(bytes: &mut [u8]) -> io::Result<usize> {
    use std::io::Read;

    let mut input = std::fs::File::open("/proc/self/maps")?;
    let mut length = 0;
    while length < bytes.len() {
        let read = input.read(&mut bytes[length..])?;
        if read == 0 {
            return Ok(length);
        }
        length += read;
    }
    Err(io::Error::other("process mappings exceed 128 KiB"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;

    #[test]
    fn busy_snapshot_returns_before_the_tracker_is_released() {
        // Sampling is process-wide. Keep it out of parallel listener tests.
        const CHILD: &str = "TORRPLAY_TEST_TRACKER_CONTENTION";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "collector::tests::busy_snapshot_returns_before_the_tracker_is_released",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("contention checked"));
            return;
        }

        enable();
        let held = std::sync::Barrier::new(2);
        let returned = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let holder = scope.spawn(|| {
                let guard = tracker();
                held.wait();
                // Always release on regression so the test can join and fail.
                let deadline = Instant::now() + Duration::from_secs(2);
                while !returned.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                let completed = returned.load(Ordering::Acquire);
                drop(guard);
                completed
            });
            held.wait();
            let result = without_sampling(snapshot);
            returned.store(true, Ordering::Release);
            assert!(
                holder.join().unwrap(),
                "snapshot waited for the tracker lock"
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::WouldBlock);
        });
        let first = without_sampling(snapshot).unwrap();
        let address = Arc::as_ptr(&first);
        assert_eq!(
            without_sampling(snapshot).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(first);
        let next = without_sampling(snapshot).unwrap();
        assert_eq!(Arc::as_ptr(&next), address);
        println!("contention checked");
    }

    #[test]
    fn tracking_stays_bounded_and_freed_slots_can_be_reused() {
        let mut tracker = Tracker::new();
        for address in 1..=LIVE_SAMPLE_LIMIT * 8 {
            tracker.insert(Sample {
                address,
                bytes: 64,
                frames: [address; STACK_FRAME_LIMIT],
            });
        }
        assert_eq!(tracker.live_samples().count(), 4096);
        assert_eq!(tracker.dropped, (LIVE_SAMPLE_LIMIT * 7) as u64);
        assert!(tracker.remove(1).is_some());
        assert!(tracker.remove(1).is_none());
        tracker.insert(Sample {
            address: 1,
            bytes: 128,
            frames: [1; STACK_FRAME_LIMIT],
        });
        assert_eq!(tracker.remove(1).map(|sample| sample.bytes), Some(128));
    }

    #[test]
    fn collisions_count_only_rejections_and_do_not_move_existing_samples() {
        let mut tracker = Tracker::new();
        let mut addresses = (1usize..).filter(|&address| Tracker::bucket_index(address) == 0);
        let first = addresses.next().unwrap();
        let sample = |address| Sample {
            address,
            bytes: 1,
            frames: [1; STACK_FRAME_LIMIT],
        };
        tracker.insert(sample(first));
        for address in addresses.by_ref().take(BUCKET_SIZE - 1) {
            tracker.insert(sample(address));
        }
        let rejected = addresses.next().unwrap();
        tracker.insert(sample(rejected));
        assert_eq!(tracker.dropped_samples(), 1);
        assert_eq!(tracker.live_samples().count(), BUCKET_SIZE);
        assert!(tracker.remove(first).is_some());
        assert!(tracker.remove(rejected).is_none());
        tracker.insert(sample(addresses.next().unwrap()));
        assert_eq!(tracker.live_samples().count(), BUCKET_SIZE);
        assert_eq!(tracker.dropped_samples(), 1);
    }

    #[test]
    fn encoding_stays_within_the_fixed_buffer() {
        let mut tracker = Tracker::new();
        tracker.samples.fill(
            [Sample {
                address: 1,
                bytes: usize::MAX,
                frames: [usize::MAX; STACK_FRAME_LIMIT],
            }; BUCKET_SIZE],
        );
        tracker.dropped = u64::MAX;
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut small = [0; 32];
        assert_eq!(
            tracker
                .write(small.as_mut_slice(), &cancelled, deadline)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WriteZero
        );
        let mut report = vec![0; REPORT_MAX_BYTES];
        tracker
            .write(report.as_mut_slice(), &cancelled, deadline)
            .unwrap();
        assert!(report.ends_with(&[0]));
    }

    #[test]
    fn shutdown_cancels_encoding_in_progress() {
        struct PausingWriter<'a>(&'a std::sync::Barrier);

        impl Write for PausingWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes == b"dropped_samples=" {
                    self.0.wait();
                    self.0.wait();
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let barrier = std::sync::Barrier::new(2);
        let cancelled = AtomicBool::new(false);
        let mut tracker = Tracker::new();
        tracker.insert(Sample {
            address: 1,
            bytes: 64,
            frames: [1; STACK_FRAME_LIMIT],
        });
        let (done, result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                done.send(tracker.write(PausingWriter(&barrier), &cancelled, deadline))
                    .unwrap();
            });
            barrier.wait();
            cancelled.store(true, Ordering::Relaxed);
            barrier.wait();
            assert_eq!(
                result
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap()
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Interrupted
            );
        });
    }

    #[test]
    fn an_expired_deadline_prevents_capture() {
        let err = capture(&mut [], &AtomicBool::new(false), Instant::now()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}

// Count all bytes requested during one synchronous capture on the test
// thread. Ignoring frees gives an upper bound on simultaneous heap use,
// including transient allocations inside compression and ZIP dependencies.
#[cfg(all(test, feature = "listener"))]
mod budget {
    use super::*;
    use crate::{platform, profile, report};
    use std::time::SystemTime;

    thread_local! {
        static REQUESTED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn count(bytes: usize) {
        let _ = REQUESTED.try_with(|total| total.set(total.get().saturating_add(bytes)));
    }

    #[test]
    fn full_tracker_and_bundle_stay_within_capture_heap_budget() -> io::Result<()> {
        // A table-sized stack temporary cannot fit on this worker.
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(measure_capture)?
            .join()
            .unwrap()
    }

    fn measure_capture() -> io::Result<()> {
        let mut tracker = Tracker::new();
        for (i, sample) in tracker.samples.iter_mut().flatten().enumerate() {
            sample.address = i + 1;
            sample.bytes = crate::SAMPLE_BYTES;
            sample.frames = std::array::from_fn(|j| {
                (i * STACK_FRAME_LIMIT + j + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15_u64 as usize)
            });
        }
        let cancelled = AtomicBool::new(false);
        let context = report::Context {
            run_id: "budget".into(),
            version: "test",
            target: "test",
            application: Box::new(|| None),
        };
        for (path_length, shared_stack) in [(1024, false), (4096, false), (4096, true)] {
            if shared_stack {
                for sample in tracker.samples.iter_mut().flatten() {
                    sample.frames = [0x1000; STACK_FRAME_LIMIT];
                }
            }
            let start = Instant::now();
            let deadline = start + Duration::from_secs(if cfg!(debug_assertions) { 10 } else { 1 });
            let captured = SystemTime::now();
            REQUESTED.set(0);
            let snapshot = tracker.clone();
            let addresses = platform::sampled_addresses(&snapshot);
            if !shared_stack {
                assert!(addresses.len() >= LIVE_SAMPLE_LIMIT * STACK_FRAME_LIMIT);
            }
            let observation = platform::mappings(&addresses, &cancelled, deadline)?;
            drop(observation);
            let memory = platform::memory();
            let cache = serde_json::json!({"usage_bytes": 100, "reservation_bytes": 0, "heap_bytes": 100,
                "mapped_bytes": 0, "teardown_bytes": 0, "retained_bytes": 0, "capacity_bytes": 100});
            let mappings: Vec<_> = (0..128)
                .map(|index| platform::Mapping {
                    start: index * (u64::MAX / 128),
                    end: (index + 1) * (u64::MAX / 128),
                    offset: 0,
                    path: "x".repeat(path_length),
                    build_id: "a".repeat(128),
                })
                .collect();
            let heap = profile::capture(&snapshot, &mappings, captured, &cancelled, deadline)?;
            assert_eq!(heap.live, LIVE_SAMPLE_LIMIT);
            assert_eq!(heap.possibly_truncated, LIVE_SAMPLE_LIMIT);
            let bytes = report::bundle(
                heap,
                &context,
                crate::ApplicationSnapshot {
                    cache,
                    peer_tables: Some(serde_json::json!({
                        "columns": vec!["x".repeat(28); 18],
                        "rows": vec![vec![u32::MAX; 18]; 24],
                        "registered": u64::MAX,
                        "truncated": true
                    })),
                },
                memory,
                captured,
                &cancelled,
                deadline,
            )?;
            assert!(bytes.len() <= 3337 * 1024);
            let total = REQUESTED.get();
            eprintln!(
                "capture with {path_length}-byte paths requested {total} bytes, {} bytes zipped in {:?}",
                bytes.len(),
                start.elapsed()
            );
            assert!((1024 * 1024..=16 * 1024 * 1024).contains(&total));
        }
        Ok(())
    }
}
