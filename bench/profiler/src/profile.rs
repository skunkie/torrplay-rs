// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The bounded subset of pprof's profile.proto needed by this spike.

use std::io::{self, Cursor, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;

use super::bounded::{self, BUCKET_SIZE, BUCKETS, STACK_DEPTH, Tracker};

const PROTO_BYTES: usize = 768 * 1024;
const GZIP_BYTES: usize = 384 * 1024;
const MAP_BYTES: usize = 128 * 1024;
const MAX_MAPPINGS: usize = 128;
const MAX_LOCATIONS: usize = BUCKETS * BUCKET_SIZE * STACK_DEPTH;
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

#[derive(Clone, Copy, Default)]
struct Mapping<'a> {
    start: u64,
    end: u64,
    offset: u64,
    path: &'a str,
}

pub(super) fn save(path: &Path) -> io::Result<()> {
    bounded::without_sampling(|| {
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(1);
        let snapshot = bounded::snapshot()?;
        let mut map_bytes = vec![0; MAP_BYTES + 1];
        let maps = read_maps(&mut map_bytes)?;
        let mut entries = [Mapping::default(); MAX_MAPPINGS];
        let entries = parse_mappings(maps, &mut entries)?;
        let executable = std::env::current_exe()?;
        entries.sort_unstable_by_key(|mapping| Path::new(mapping.path) != executable);

        let mut proto = vec![0; PROTO_BYTES];
        let mut gzip = vec![0; GZIP_BYTES];
        let length = encode(
            &snapshot, entries, &mut proto, &mut gzip, &cancelled, deadline,
        )?;
        std::fs::write(path, &gzip[..length])
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_maps(buffer: &mut [u8]) -> io::Result<&str> {
    let length = bounded::read_modules(buffer)?;
    std::str::from_utf8(&buffer[..length]).map_err(io::Error::other)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn read_maps(_buffer: &mut [u8]) -> io::Result<&str> {
    Ok("")
}

fn parse_mappings<'a, 'b>(
    maps: &'a str,
    entries: &'b mut [Mapping<'a>],
) -> io::Result<&'b mut [Mapping<'a>]> {
    let mut count = 0;
    for line in maps.lines() {
        let mut fields = line.splitn(6, ' ');
        let (Some(range), Some(permissions), Some(offset)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(io::Error::other("invalid process mapping"));
        };
        let path = fields.nth(2).unwrap_or_default().trim_start();
        if !permissions.as_bytes().contains(&b'x') || path.is_empty() {
            continue;
        }
        let (start, end) = range
            .split_once('-')
            .ok_or_else(|| io::Error::other("invalid mapping range"))?;
        let parse = |value| u64::from_str_radix(value, 16).map_err(io::Error::other);
        let entry = entries
            .get_mut(count)
            .ok_or_else(|| io::Error::other("executable mappings exceed the spike limit"))?;
        *entry = Mapping {
            start: parse(start)?,
            end: parse(end)?,
            offset: parse(offset)?,
            path,
        };
        count += 1;
    }
    Ok(&mut entries[..count])
}

fn encode(
    snapshot: &Tracker,
    mappings: &[Mapping<'_>],
    proto: &mut [u8],
    gzip: &mut [u8],
    cancelled: &AtomicBool,
    deadline: Instant,
) -> io::Result<usize> {
    bounded::check_capture(cancelled, deadline)?;
    let mut output = Cursor::new(&mut *proto);
    let mut locations = Vec::with_capacity(MAX_LOCATIONS);
    let mut message = [0; 256];

    for (kind, unit) in [(LIVE_OBJECTS, COUNT), (LIVE_SPACE, BYTES)] {
        field_message(&mut output, 1, &mut message, |nested| {
            field_num(nested, 1, kind)?;
            field_num(nested, 2, unit)
        })?;
    }
    for sample in snapshot.live_samples() {
        bounded::check_capture(cancelled, deadline)?;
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
        bounded::check_capture(cancelled, deadline)?;
        let id = index as u64 + 1;
        field_message(&mut output, 3, &mut message, |nested| {
            field_num(nested, 1, id)?;
            field_num(nested, 2, mapping.start)?;
            field_num(nested, 3, mapping.end)?;
            field_num(nested, 4, mapping.offset)?;
            field_num(nested, 5, comment_id + id)
        })?;
    }

    // pprof requires exactly one Location per referenced location ID.
    locations.sort_unstable();
    locations.dedup();
    for address in locations {
        bounded::check_capture(cancelled, deadline)?;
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
        "Observed live sample bytes without scaling. Dropped samples since startup: {}",
        snapshot.dropped_samples()
    );
    field_bytes(&mut output, 6, comment.as_bytes())?;
    for mapping in mappings {
        field_bytes(&mut output, 6, mapping.path.as_bytes())?;
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| i64::try_from(time.as_nanos()).ok())
        .unwrap_or_default();
    field_num(&mut output, 9, timestamp as u64)?;
    field_message(&mut output, 11, &mut message, |nested| {
        field_num(nested, 1, SPACE)?;
        field_num(nested, 2, BYTES)
    })?;
    field_num(&mut output, 12, super::SAMPLE_BYTES as u64)?;
    field_num(&mut output, 13, comment_id)?;
    field_num(&mut output, 14, LIVE_SPACE)?;

    let length = output.position() as usize;
    let mut encoder = GzEncoder::new(Cursor::new(gzip), Compression::fast());
    for chunk in proto[..length].chunks(8 * 1024) {
        bounded::check_capture(cancelled, deadline)?;
        encoder.write_all(chunk)?;
    }
    let output = encoder.finish()?;
    bounded::check_capture(cancelled, deadline)?;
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
                encode(&snapshot, &[], proto, gzip, &cancelled, deadline)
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
                &mut [],
                &mut [],
                &AtomicBool::new(cancelled),
                deadline,
            )
            .unwrap_err();
            assert_eq!(error.kind(), expected);
        }
    }
}
