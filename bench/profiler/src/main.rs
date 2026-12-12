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
        let barrier = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let blocks: Vec<_> = (0..512).map(|_| vec![5_u8; SAMPLE_BYTES]).collect();
                    barrier.wait();
                    black_box(&blocks);
                    barrier.wait();
                    drop(blocks);
                });
            }
            barrier.wait();
            let report = snapshot("over-limit");
            barrier.wait();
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
