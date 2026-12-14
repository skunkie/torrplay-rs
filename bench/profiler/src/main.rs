// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::error::Error;
use std::hint::black_box;
use std::path::Path;
use std::time::Instant;

#[cfg(any(
    all(feature = "heapscope", feature = "pprof"),
    all(feature = "bounded", any(feature = "heapscope", feature = "pprof"))
))]
compile_error!("enable one profiler feature per build");

#[cfg(feature = "bounded")]
use torrplay_profiler as bounded;

#[cfg(feature = "bounded")]
#[global_allocator]
static ALLOCATOR: bounded::Allocator = bounded::Allocator;

#[cfg(feature = "heapscope")]
#[global_allocator]
static ALLOCATOR: heapscope::Alloc = heapscope::Alloc::system();

#[cfg(feature = "pprof")]
#[global_allocator]
static ALLOCATOR: pprof_alloc::PprofAlloc = pprof_alloc::PprofAlloc::new()
    .with_default(pprof_alloc::Allocator::System)
    .with_pprof_sample_rate_from_env(SAMPLE_BYTES);

const ALLOCATION_BYTES: usize = 64 * 1024 * 1024;
#[cfg(any(feature = "bounded", feature = "heapscope", feature = "pprof"))]
const SAMPLE_BYTES: usize = 64 * 1024;

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(feature = "bounded")]
    if std::env::var_os("TORRPLAY_SPIKE_BOUNDED_DISABLED").is_none() {
        bounded::enable();
    }

    let mut args = std::env::args_os().skip(1);
    let output = args
        .next()
        .ok_or("usage: torrplay-profiler-spike OUTPUT_DIRECTORY")?;
    if args.next().is_some() {
        return Err("expected one output directory".into());
    }
    let output = Path::new(&output);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(output)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir(output)?;
    #[cfg(all(feature = "bounded", any(target_os = "linux", target_os = "android")))]
    if bounded::enabled() {
        bounded::save_modules(&output.join("modules.maps"))?;
    }
    #[cfg(feature = "heapscope")]
    let profiler = if std::env::var_os("TORRPLAY_SPIKE_HEAPSCOPE_DISABLED").is_some() {
        None
    } else {
        Some(
            heapscope::Profiler::builder()
                .sampling(SAMPLE_BYTES as u64)
                .no_output()
                .build()?,
        )
    };
    #[cfg(feature = "pprof")]
    let pprof_disabled = std::env::var(pprof_alloc::PPROF_SAMPLE_RATE_ENV)
        .is_ok_and(|value| !value.is_empty() && value.bytes().all(|byte| byte == b'0'));

    let capture_heap = |_path: &Path| -> Result<(), Box<dyn Error>> {
        #[cfg(feature = "bounded")]
        if bounded::enabled() {
            bounded::save_text(&_path.with_extension("heap.txt"))?;
            #[cfg(feature = "bounded-pprof")]
            std::fs::write(
                _path.with_extension("pb.gz"),
                bounded::capture_pprof(
                    &std::sync::atomic::AtomicBool::new(false),
                    Instant::now() + std::time::Duration::from_secs(1),
                )?,
            )?;
        }
        #[cfg(feature = "heapscope")]
        if let Some(profiler) = &profiler {
            profiler.save_dhat_v2(_path.with_extension("json"))?;
        }
        #[cfg(feature = "pprof")]
        if !pprof_disabled {
            std::fs::write(
                _path.with_extension("pb.gz"),
                pprof_alloc::generate_pprof()?,
            )?;
        }
        Ok(())
    };
    let snapshot = |phase: &str| -> Result<(), Box<dyn Error>> {
        #[cfg(target_os = "linux")]
        std::fs::write(
            output.join(format!("{phase}.smaps-rollup")),
            std::fs::read("/proc/self/smaps_rollup")?,
        )?;
        let start = Instant::now();
        capture_heap(&output.join(phase))?;
        println!("{phase}: capture {:.2?}", start.elapsed());
        Ok(())
    };

    snapshot("baseline")?;
    // Touch the whole mapping so the kernel accounts for resident pages.
    let mut mapped = memmap2::MmapMut::map_anon(ALLOCATION_BYTES)?;
    mapped.fill(1);
    black_box(&mapped);
    snapshot("mapped")?;

    let heap = known_allocation();
    snapshot("live")?;
    black_box(&heap);
    drop(heap);
    snapshot("freed")?;
    drop(mapped);
    snapshot("unmapped")?;

    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..50_000 {
                    black_box(vec![2_u8; black_box(1024)]);
                }
            });
        }
    });
    println!(
        "200,000 allocations across four threads: {:.2?}",
        start.elapsed()
    );

    #[cfg(feature = "bounded")]
    if bounded::enabled() && std::env::var_os("TORRPLAY_SPIKE_BOUNDED_STRESS").is_some() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let deep = deep_allocation(0, 24);
        snapshot("deep")?;
        black_box(deep);
        let barrier = std::sync::Barrier::new(5);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let blocks: Vec<_> = (0..2048).map(|path| deep_allocation(path, 24)).collect();
                    barrier.wait();
                    let mut path = 0;
                    while !stop.load(Ordering::Acquire) {
                        black_box(deep_allocation(path, 24));
                        path = (path + 1) % 512;
                    }
                    black_box(&blocks);
                });
            }
            barrier.wait();
            let report = retry_busy_snapshot(|| snapshot("over-limit"));
            stop.store(true, Ordering::Release);
            report
        })?;
        snapshot("after-stress")?;
    }
    Ok(())
}

#[inline(never)]
fn known_allocation() -> Vec<u8> {
    let bytes = vec![3_u8; ALLOCATION_BYTES];
    black_box(&bytes);
    bytes
}

/// Distinct return addresses encode the allocation path. Work after each
/// call prevents tail recursion from collapsing the stack in release builds.
#[cfg(feature = "bounded")]
#[inline(never)]
fn deep_allocation(path: usize, depth: usize) -> Vec<u8> {
    if depth == 0 {
        return vec![5_u8; SAMPLE_BYTES];
    }
    if (path >> ((depth - 1) % 9)) & 1 == 0 {
        let bytes = deep_allocation(path, depth - 1);
        black_box(bytes[0]);
        bytes
    } else {
        let bytes = deep_allocation(path, depth - 1);
        black_box(bytes[1]);
        bytes
    }
}

#[cfg(feature = "bounded")]
fn retry_busy_snapshot(
    mut snapshot: impl FnMut() -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    use std::io::{Error as IoError, ErrorKind};
    use std::time::Duration;

    let deadline = Instant::now() + Duration::from_millis(250);
    for _ in 0..20 {
        match snapshot() {
            Err(error)
                if error
                    .downcast_ref::<IoError>()
                    .is_some_and(|error| error.kind() == ErrorKind::WouldBlock) =>
            {
                std::thread::sleep(Duration::from_millis(5));
                if Instant::now() >= deadline {
                    return Err(error);
                }
            }
            result => return result,
        }
    }
    snapshot()
}

#[cfg(all(test, feature = "bounded"))]
mod tests {
    use super::*;
    use std::io::{Error as IoError, ErrorKind};

    #[test]
    fn churn_retries_only_contention_and_stops_when_exhausted() {
        let mut attempts = 0;
        let busy = || Err(IoError::from(ErrorKind::WouldBlock).into());
        retry_busy_snapshot(|| {
            attempts += 1;
            if attempts == 1 { busy() } else { Ok(()) }
        })
        .unwrap();
        assert_eq!(attempts, 2);
        attempts = 0;
        let error = retry_busy_snapshot(|| {
            attempts += 1;
            Err(IoError::from(ErrorKind::WriteZero).into())
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(
            error.downcast_ref::<IoError>().unwrap().kind(),
            ErrorKind::WriteZero
        );
        attempts = 0;
        let error = retry_busy_snapshot(|| {
            attempts += 1;
            busy()
        })
        .unwrap_err();
        assert!((1..=21).contains(&attempts));
        assert_eq!(
            error.downcast_ref::<IoError>().unwrap().kind(),
            ErrorKind::WouldBlock
        );
    }
}
