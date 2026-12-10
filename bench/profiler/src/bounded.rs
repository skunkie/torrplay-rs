// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{self, Cursor, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) const BUCKETS: usize = 64;
pub(super) const BUCKET_SIZE: usize = 16;
pub(super) const STACK_DEPTH: usize = 16;
const REPORT_BYTES: usize = 384 * 1024;

static ENABLED: AtomicBool = AtomicBool::new(false);
static TRACKED: Mutex<Tracker> = Mutex::new(Tracker::new());

thread_local! {
    static BYTES_UNTIL_SAMPLE: Cell<usize> = const { Cell::new(super::SAMPLE_BYTES) };
    static SUPPRESS_SAMPLES: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
pub(super) struct Sample {
    address: usize,
    pub(super) bytes: usize,
    pub(super) frames: [usize; STACK_DEPTH],
}

impl Sample {
    const EMPTY: Self = Self {
        address: 0,
        bytes: 0,
        frames: [0; STACK_DEPTH],
    };
}

#[derive(Clone, Copy)]
pub(super) struct Tracker {
    samples: [[Sample; BUCKET_SIZE]; BUCKETS],
    dropped: u64,
}

impl Tracker {
    pub(super) const fn new() -> Self {
        Self {
            samples: [[Sample::EMPTY; BUCKET_SIZE]; BUCKETS],
            dropped: 0,
        }
    }

    fn bucket(&mut self, address: usize) -> &mut [Sample; BUCKET_SIZE] {
        let hash = (address as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        &mut self.samples[(hash >> 58) as usize]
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

    pub(super) fn dropped_samples(&self) -> u64 {
        self.dropped
    }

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

pub(super) struct Allocator;

// SAFETY: System owns all memory and receives the original layouts. Sampling
// only observes addresses and sizes and never dereferences them.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller satisfies GlobalAlloc's layout requirements.
        let pointer = unsafe { System.alloc(layout) };
        record(pointer, layout.size());
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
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

pub(super) fn start() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub(super) fn enabled() -> bool {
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
            remaining.set(super::SAMPLE_BYTES);
            true
        });
        if sampled != Ok(true) {
            return;
        }
        suppressed.set(true);
        let mut frames = [0; STACK_DEPTH];
        let mut depth = 0;
        backtrace::trace(|frame| {
            let Some(slot) = frames.get_mut(depth) else {
                return false;
            };
            *slot = frame.ip() as usize;
            depth += 1;
            depth < STACK_DEPTH
        });
        suppressed.set(false);
        tracker().insert(Sample {
            address: pointer as usize,
            bytes,
            frames,
        });
    });
}

pub(super) fn save(path: &Path) -> io::Result<()> {
    without_sampling(|| {
        // File writes are outside the cancellable, memory-only capture step.
        let mut bytes = [0; REPORT_BYTES];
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

fn capture(bytes: &mut [u8], cancelled: &AtomicBool, deadline: Instant) -> io::Result<usize> {
    check_capture(cancelled, deadline)?;
    // A busy allocator must not hold up the capture worker at shutdown.
    let snapshot = snapshot()?;
    let mut output = Cursor::new(bytes);
    snapshot.write(&mut output, cancelled, deadline)?;
    Ok(output.position() as usize)
}

pub(super) fn snapshot() -> io::Result<Tracker> {
    TRACKED
        .try_lock()
        .map(|tracker| *tracker)
        .map_err(|_| io::ErrorKind::WouldBlock.into())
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

#[cfg(windows)]
pub(super) fn save_module_base(path: &Path) -> io::Result<()> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut std::ffi::c_void;
    }

    // SAFETY: a null name asks Windows for the base of this executable.
    let base = unsafe { GetModuleHandleW(std::ptr::null()) };
    if base.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::fs::write(path, format!("{:x}\n", base as usize))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn save_modules(path: &Path) -> io::Result<()> {
    let mut bytes = [0; 128 * 1024 + 1];
    let length = read_modules(&mut bytes)?;
    std::fs::write(path, &bytes[..length])
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn read_modules(bytes: &mut [u8]) -> io::Result<usize> {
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
    Err(io::Error::other("process mappings exceed the spike limit"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_stays_bounded_and_freed_slots_can_be_reused() {
        let mut tracker = Tracker::new();
        for address in 1..=BUCKETS * BUCKET_SIZE * 8 {
            tracker.insert(Sample {
                address,
                bytes: 64,
                frames: [address; STACK_DEPTH],
            });
        }
        assert_eq!(tracker.dropped, (BUCKETS * BUCKET_SIZE * 7) as u64);
        assert!(tracker.remove(1).is_some());
        assert!(tracker.remove(1).is_none());
        tracker.insert(Sample {
            address: 1,
            bytes: 128,
            frames: [1; STACK_DEPTH],
        });
        assert_eq!(tracker.remove(1).map(|sample| sample.bytes), Some(128));
    }

    #[test]
    fn encoding_stays_within_the_fixed_buffer() {
        let mut tracker = Tracker::new();
        tracker.samples.fill(
            [Sample {
                address: 1,
                bytes: usize::MAX,
                frames: [usize::MAX; STACK_DEPTH],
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
        let mut report = [0; REPORT_BYTES];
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
            frames: [1; STACK_DEPTH],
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
