// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::io::{self, Cursor, Write};
use std::sync::atomic::AtomicBool;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::collector::check_capture;
use crate::listener::SnapshotProvider;

const METADATA_MAX_BYTES: usize = 8 * 1024;
const REPORT_MAX_BYTES: usize = crate::profile::GZIP_MAX_BYTES + METADATA_MAX_BYTES + 1024;

pub(crate) struct Context {
    pub run_id: String,
    pub version: &'static str,
    pub target: &'static str,
    pub application: SnapshotProvider,
}

pub(crate) fn bundle(
    heap: crate::profile::HeapCapture,
    context: &Context,
    application: crate::listener::ApplicationSnapshot,
    memory: crate::platform::Memory,
    captured: SystemTime,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    check_capture(cancelled, deadline)?;
    let metadata = json!({
        "schema_version": 1,
        "process_id": std::process::id(),
        "run_id": context.run_id,
        "version": context.version,
        "build_id": heap.build_id,
        "target": context.target,
        "captured_unix_ms": captured.duration_since(UNIX_EPOCH).ok().map(|time| time.as_millis() as u64),
        "sampling": {
            "period_bytes": crate::SAMPLE_BYTES,
            "values": "observed_live_samples",
            "max_frames": crate::collector::STACK_FRAME_LIMIT,
            "live_samples": heap.live,
            "capacity": crate::collector::LIVE_SAMPLE_LIMIT,
            "dropped_since_startup": heap.dropped,
            "possibly_truncated_live_stacks": heap.possibly_truncated,
        },
        "cache": application.cache,
        "peer_tables": application.peer_tables,
        "os_memory": memory.os,
        "allocator": memory.allocator,
    });
    check_capture(cancelled, deadline)?;
    let mut encoded = [0; METADATA_MAX_BYTES];
    let mut json = Cursor::new(encoded.as_mut_slice());
    serde_json::to_writer(&mut json, &metadata).map_err(|error| {
        error
            .io_error_kind()
            .map_or_else(|| io::Error::other(error), io::Error::from)
    })?;
    let metadata_length = json.position() as usize;
    let mut output = vec![0; (heap.bytes.len() + metadata_length + 1024).min(REPORT_MAX_BYTES)];
    let mut report = zip::ZipWriter::new(Cursor::new(output.as_mut_slice()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    write_entry(
        &mut report,
        "heap.pb.gz",
        &heap.bytes,
        stored,
        cancelled,
        deadline,
    )?;
    write_entry(
        &mut report,
        "metadata.json",
        &encoded[..metadata_length],
        stored,
        cancelled,
        deadline,
    )?;
    let length = report.finish().map_err(zip_error)?.position() as usize;
    check_capture(cancelled, deadline)?;
    output.truncate(length);
    Ok(output)
}

fn write_entry(
    report: &mut zip::ZipWriter<Cursor<&mut [u8]>>,
    name: &str,
    data: &[u8],
    options: zip::write::SimpleFileOptions,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<()> {
    report.start_file(name, options).map_err(zip_error)?;
    for chunk in data.chunks(8 * 1024) {
        check_capture(cancelled, deadline)?;
        report.write_all(chunk)?;
    }
    Ok(())
}

fn zip_error(error: zip::result::ZipError) -> io::Error {
    match error {
        zip::result::ZipError::Io(error) => error,
        error => io::Error::other(error),
    }
}
