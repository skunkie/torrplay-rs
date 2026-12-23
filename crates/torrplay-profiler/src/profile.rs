// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Encodes sampled live allocations using the pprof `profile.proto` schema.

use std::io::{self, Cursor, Write};
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;

use super::collector::{self, LIVE_SAMPLE_LIMIT, STACK_FRAME_LIMIT, Tracker};
use super::platform::{self, Mapping};

// At most 11 bytes per frame reference, 27 per distinct mapped location,
// 16 more per sample and 128 mapping records with 4096-byte paths and
// 128-byte identifiers. Leave headroom for incompressible DEFLATE blocks.
const PROTO_MAX_BYTES: usize = 3200 * 1024;
pub const GZIP_MAX_BYTES: usize = 3328 * 1024;
const LOCATION_LIMIT: usize = LIVE_SAMPLE_LIMIT * STACK_FRAME_LIMIT;
const COUNT: u64 = 1;
const BYTES: u64 = 2;
const LIVE_OBJECTS: u64 = 3;
const LIVE_SPACE: u64 = 4;
const SPACE: u64 = 5;
const STRINGS: [&str; 6] = [
    "",
    "count",
    "bytes",
    "sampled_live_objects",
    "sampled_live_space",
    "space",
];

pub fn capture_pprof(cancelled: &AtomicBool, deadline: Instant) -> io::Result<Vec<u8>> {
    collector::without_sampling(|| {
        collector::check_capture(cancelled, deadline)?;
        let snapshot = collector::snapshot()?;
        let captured = SystemTime::now();
        let addresses = platform::sampled_addresses(&snapshot);
        let mappings = platform::mappings(&addresses, cancelled, deadline)?;
        capture(&snapshot, &mappings, captured, cancelled, deadline).map(|heap| heap.bytes)
    })
}

pub(crate) struct HeapCapture {
    pub bytes: Vec<u8>,
    #[cfg(feature = "listener")]
    pub build_id: Option<String>,
    #[cfg(feature = "listener")]
    pub live: usize,
    #[cfg(feature = "listener")]
    pub dropped: u64,
    #[cfg(feature = "listener")]
    pub possibly_truncated: usize,
}

pub(crate) fn capture(
    snapshot: &Tracker,
    mappings: &[Mapping],
    captured: SystemTime,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<HeapCapture> {
    collector::without_sampling(|| {
        collector::check_capture(cancelled, deadline)?;
        // Size scratch space for the snapshot, not the maximum, to avoid
        // distorting allocator observations on subsequent requests.
        let live = snapshot.live_samples().count();
        let mapping_bytes: usize = mappings
            .iter()
            .map(|m| m.path.len() + m.build_id.len() + 64)
            .sum();
        let bound = 1024 + live * (38 * STACK_FRAME_LIMIT + 16) + mapping_bytes;
        let mut proto = vec![0; bound.min(PROTO_MAX_BYTES)];
        let mut gzip = vec![0; (bound + bound / 32 + 1024).min(GZIP_MAX_BYTES)];
        let length = encode(
            snapshot, mappings, captured, &mut proto, &mut gzip, cancelled, deadline,
        )?;
        gzip.truncate(length);
        Ok(HeapCapture {
            bytes: gzip,
            #[cfg(feature = "listener")]
            live,
            #[cfg(feature = "listener")]
            dropped: snapshot.dropped_samples(),
            #[cfg(feature = "listener")]
            possibly_truncated: snapshot.possibly_truncated(),
            #[cfg(feature = "listener")]
            build_id: mappings
                .iter()
                .find(|mapping| mapping.contains_profiler())
                .map(|mapping| mapping.build_id.clone())
                .filter(|id| !id.is_empty()),
        })
    })
}

fn encode(
    snapshot: &Tracker,
    mappings: &[Mapping],
    captured: SystemTime,
    proto: &mut [u8],
    gzip: &mut [u8],
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<usize> {
    collector::check_capture(cancelled, deadline)?;
    let mut output = Cursor::new(&mut *proto);
    let mut locations = Vec::with_capacity(LOCATION_LIMIT);
    let mut message = [0; 256];

    for (kind, unit) in [(LIVE_OBJECTS, COUNT), (LIVE_SPACE, BYTES)] {
        field_message(&mut output, 1, &mut message, |nested| {
            field_num(nested, 1, kind)?;
            field_num(nested, 2, unit)
        })?;
    }
    for sample in snapshot.live_samples() {
        collector::check_capture(cancelled, deadline)?;
        field_message(&mut output, 2, &mut message, |nested| {
            for frame in sample.frames.into_iter().take_while(|frame| *frame != 0) {
                // The instruction pointer is a return address on non-leaf frames.
                // Preserve a nonzero location ID even for a synthetic address of 1.
                let address = (frame as u64).saturating_sub(1).max(1);
                locations.push(address);
                field_num(nested, 1, address)?;
            }
            field_num(nested, 2, 1)?;
            let bytes = i64::try_from(sample.bytes).map_err(io::Error::other)?;
            field_num(nested, 2, bytes as u64)
        })?;
    }

    let comment_id = STRINGS.len() as u64;
    for (index, mapping) in mappings.iter().enumerate() {
        collector::check_capture(cancelled, deadline)?;
        let id = index as u64 + 1;
        field_message(&mut output, 3, &mut message, |nested| {
            field_num(nested, 1, id)?;
            field_num(nested, 2, mapping.start)?;
            field_num(nested, 3, mapping.end)?;
            field_num(nested, 4, mapping.offset)?;
            field_num(nested, 5, comment_id + id * 2 - 1)?;
            if !mapping.build_id.is_empty() {
                field_num(nested, 6, comment_id + id * 2)?;
            }
            Ok(())
        })?;
    }

    // pprof requires exactly one Location per referenced location ID.
    locations.sort_unstable();
    locations.dedup();
    for address in locations {
        collector::check_capture(cancelled, deadline)?;
        field_message(&mut output, 4, &mut message, |nested| {
            field_num(nested, 1, address)?;
            if let Some(index) = mappings
                .iter()
                .position(|mapping| (mapping.start..mapping.end).contains(&address))
            {
                field_num(nested, 2, index as u64 + 1)?;
            }
            field_num(nested, 3, address)
        })?;
    }

    for string in STRINGS {
        field_bytes(&mut output, 6, string.as_bytes())?;
    }
    let comment = format!(
        "Observed live sample bytes without scaling. Dropped samples since startup: {}. Possibly truncated live stacks at {STACK_FRAME_LIMIT} frames: {}",
        snapshot.dropped_samples(),
        snapshot.possibly_truncated()
    );
    field_bytes(&mut output, 6, comment.as_bytes())?;
    for mapping in mappings {
        field_bytes(&mut output, 6, mapping.path.as_bytes())?;
        field_bytes(&mut output, 6, mapping.build_id.as_bytes())?;
    }
    let timestamp = captured
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| i64::try_from(time.as_nanos()).ok())
        .unwrap_or_default();
    field_num(&mut output, 9, timestamp as u64)?;
    field_message(&mut output, 11, &mut message, |nested| {
        field_num(nested, 1, SPACE)?;
        field_num(nested, 2, BYTES)
    })?;
    field_num(&mut output, 12, crate::SAMPLE_BYTES as u64)?;
    field_num(&mut output, 13, comment_id)?;
    field_num(&mut output, 14, LIVE_SPACE)?;

    let length = output.position() as usize;
    let mut encoder = GzEncoder::new(Cursor::new(gzip), Compression::fast());
    for chunk in proto[..length].chunks(8 * 1024) {
        collector::check_capture(cancelled, deadline)?;
        encoder.write_all(chunk)?;
    }
    let output = encoder.finish()?;
    collector::check_capture(cancelled, deadline)?;
    Ok(output.position() as usize)
}

fn field_num(output: &mut impl Write, tag: u8, value: u64) -> io::Result<()> {
    output.write_all(&[tag << 3])?;
    write_varint(output, value)
}

fn field_bytes(output: &mut impl Write, tag: u8, bytes: &[u8]) -> io::Result<()> {
    output.write_all(&[(tag << 3) | 2])?;
    write_varint(output, bytes.len() as u64)?;
    output.write_all(bytes)
}

fn field_message(
    output: &mut impl Write,
    tag: u8,
    buffer: &mut [u8],
    encode: impl FnOnce(&mut Cursor<&mut [u8]>) -> io::Result<()>,
) -> io::Result<()> {
    let mut message = Cursor::new(&mut *buffer);
    encode(&mut message)?;
    let length = message.position() as usize;
    field_bytes(output, tag, &buffer[..length])
}

fn write_varint(output: &mut impl Write, mut value: u64) -> io::Result<()> {
    let mut bytes = [0; 10];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = value as u8 & 0x7f;
        value >>= 7;
        if value == 0 {
            return output.write_all(&bytes[..=index]);
        }
        *byte |= 0x80;
    }
    unreachable!("a u64 fits in ten protobuf bytes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_rejects_overflow_in_either_buffer() {
        let snapshot = Tracker::new();
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut proto = [0; 1024];
        let mut gzip = [0; 1024];
        for (proto, gzip) in [
            (&mut proto[..4], &mut gzip[..]),
            (&mut [0; 1024][..], &mut [0; 4][..]),
        ] {
            assert_eq!(
                encode(
                    &snapshot,
                    &[],
                    UNIX_EPOCH,
                    proto,
                    gzip,
                    &cancelled,
                    deadline
                )
                .unwrap_err()
                .kind(),
                io::ErrorKind::WriteZero
            );
        }
    }

    #[test]
    fn cancelled_or_expired_capture_does_not_encode() {
        let snapshot = Tracker::new();
        let future = Instant::now() + Duration::from_secs(1);
        for (cancelled, deadline, expected) in [
            (true, future, io::ErrorKind::Interrupted),
            (false, Instant::now(), io::ErrorKind::TimedOut),
        ] {
            let error = encode(
                &snapshot,
                &[],
                UNIX_EPOCH,
                &mut [],
                &mut [],
                &AtomicBool::new(cancelled),
                deadline,
            )
            .unwrap_err();
            assert_eq!(error.kind(), expected);
        }
    }

    #[test]
    fn profile_records_the_supplied_snapshot_time() -> io::Result<()> {
        use std::io::Read;

        // Windows SystemTime represents whole 100 ns ticks.
        let nanos = 1_695_248_366_123_456_700;
        let captured = UNIX_EPOCH + Duration::from_nanos(nanos);
        let heap = capture(
            &Tracker::new(),
            &[],
            captured,
            &AtomicBool::new(false),
            Instant::now() + Duration::from_secs(1),
        )?;
        let mut profile = Vec::new();
        flate2::read::GzDecoder::new(heap.bytes.as_slice()).read_to_end(&mut profile)?;
        // time_nanos is a top-level protobuf varint in field 9.
        let mut timestamp = Vec::new();
        field_num(&mut timestamp, 9, nanos)?;
        assert!(
            profile
                .windows(timestamp.len())
                .any(|bytes| bytes == timestamp)
        );
        Ok(())
    }
}
