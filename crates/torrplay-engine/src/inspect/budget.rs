// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Measure collection sizes without allocating the vectors that librqbit
//! builds. Even an empty tracker tier occupies a full vector header.

use librqbit_core::lengths::Lengths;
use serde::Deserialize;
use serde::de::{Deserializer, SeqAccess, Visitor};

#[derive(Deserialize)]
pub(super) struct Layout<'a> {
    #[serde(borrow)]
    pub(super) info: Info<'a>,
    #[serde(default, rename = "announce-list", deserialize_with = "tiers")]
    tracker_bytes: usize,
}

#[derive(Deserialize)]
pub(super) struct Info<'a> {
    length: Option<u64>,
    #[serde(rename = "piece length")]
    piece_length: u32,
    #[serde(borrow)]
    pieces: &'a [u8],
    #[serde(borrow)]
    name: Option<&'a [u8]>,
    #[serde(default, deserialize_with = "files")]
    files: Files,
    #[serde(default, rename = "symlink path")]
    symlink: Components,
}

#[derive(Deserialize)]
struct File {
    length: u64,
    path: Components,
    #[serde(default, rename = "symlink path")]
    symlink: Components,
}

#[derive(Default)]
struct Files {
    length: u64,
    overflow: bool,
    count: usize,
    longest: usize,
    overhead: usize,
}

#[derive(Default)]
struct Components {
    length: usize,
    overhead: usize,
}

// The decoder bounds nesting. Fold each list as it arrives so the amount
// of retained state is independent of its width.
struct Fold<A, T>(fn(&mut A, T));

impl<'de, A: Default, T: Deserialize<'de>> Visitor<'de> for Fold<A, T> {
    type Value = A;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a bencoded list")
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut items: S) -> Result<A, S::Error> {
        let mut total = A::default();
        while let Some(item) = items.next_element()? {
            (self.0)(&mut total, item);
        }
        Ok(total)
    }
}

impl<'de> Deserialize<'de> for Components {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_seq(Fold(|total: &mut Self, part: &'de [u8]| {
            total.length = total.length.saturating_add(1).saturating_add(part.len());
            // Allow for parsed, reported, identified and replacement copies.
            total.overhead = total.overhead.saturating_add(4 * size_of::<Vec<u8>>());
        }))
    }
}

fn tiers<'de, D: Deserializer<'de>>(decoder: D) -> Result<usize, D::Error> {
    decoder.deserialize_seq(Fold(|total: &mut usize, tier: Components| {
        // Include spare capacity in the outer vector, even for empty tiers.
        *total = total
            .saturating_add(2 * size_of::<Vec<u8>>())
            .saturating_add(tier.overhead);
    }))
}

fn files<'de, D: Deserializer<'de>>(decoder: D) -> Result<Files, D::Error> {
    decoder.deserialize_seq(Fold(|total: &mut Files, file: File| {
        total.count += 1;
        let (length, overflow) = total.length.overflowing_add(file.length);
        total.length = length;
        total.overflow |= overflow;
        total.longest = total.longest.max(file.path.length);
        total.overhead = total
            .overhead
            .saturating_add(file.path.overhead)
            .saturating_add(file.symlink.overhead);
    }))
}

impl Layout<'_> {
    pub(super) fn cost(&self, lengths: &Lengths) -> Option<usize> {
        self.tracker_bytes.checked_add(self.info.cost(lengths)?)
    }
}

impl Info<'_> {
    pub(super) fn lengths(&self) -> Option<Lengths> {
        let length = match (self.length, self.files.count) {
            (Some(length), 0) => length,
            (None, 1..) if !self.files.overflow => self.files.length,
            _ => return None,
        };
        Lengths::from_v1(length, self.piece_length, self.pieces.len()).ok()
    }

    pub(super) fn paths_fit(&self) -> bool {
        let name = self.name.unwrap_or_default();
        // One entry must fit the mobile bridge even with six-byte escapes.
        // Up Next also repeats the name outside the file path.
        const PATH_BUDGET: usize = 1024 * 1024;
        if name.len().saturating_add(self.files.longest) > PATH_BUDGET {
            return false;
        }
        let encoded_name = String::from_utf8_lossy(name)
            .bytes()
            .map(|byte| match byte {
                0..=31 => 6,
                b'"' | b'\\' => 2,
                _ => 1,
            })
            .sum::<usize>();
        encoded_name <= PATH_BUDGET
    }

    pub(super) fn cost(&self, lengths: &Lengths) -> Option<usize> {
        let files = &self.files;
        let name = self.name.unwrap_or_default();
        let per_file = name.len().checked_mul(4)?.checked_add(2048)?;
        self.symlink
            .overhead
            .checked_add(files.overhead)?
            .checked_add(lengths.piece_bitfield_bytes().checked_mul(4)?)?
            .checked_add(lengths.chunk_bitfield_bytes())?
            .checked_add(files.count.max(1).checked_mul(per_file)?)
    }
}
