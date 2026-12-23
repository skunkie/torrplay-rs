// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Rust constant names across the repository follow `docs/naming.md`.

// Helpers assert as tests do; clippy's test exemption covers only test
// functions.
#![allow(clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

/// Constants named for what a protocol or the contract names, which keep
/// that name: SSDP's `max-age` and the `min_level` query parameter.
const EXTERNAL_NAMES: &[&str] = &["MAX_AGE_SECONDS", "MIN_LEVEL"];

/// Qualifiers that come last in a constant's name.
const QUALIFIERS: &[&str] = &["MAX_", "MIN_", "DEFAULT_"];

/// The units a size or duration bound ends in.
const UNITS: &[&str] = &["BYTES", "CHARS", "SECONDS", "MS", "NS", "PX", "PIXELS"];

/// Every handwritten Rust file under a workspace root.
fn sources(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).expect("a readable directory") {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            if !path.ends_with("generated") && !path.ends_with("target") {
                sources(&path, found);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

/// Read a constant's name and declared type, excluding const functions.
fn constant(line: &str) -> Option<(&str, &str)> {
    let declaration = line.trim_start();
    let rest = [
        "pub const ",
        "pub(crate) const ",
        "pub(super) const ",
        "const ",
    ]
    .iter()
    .find_map(|prefix| declaration.strip_prefix(prefix))?;
    let (name, declaration) = rest.split_once(':')?;
    let name = name.trim();
    if name.contains(char::is_whitespace) {
        return None;
    }
    let ty = declaration.split(['=', ';']).next()?.trim();
    Some((name, ty))
}

/// Collect each constant's location, name and type.
fn declared_constants() -> Vec<(String, String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the repository root");
    let mut files = Vec::new();
    for directory in ["crates", "desktop", "player", "bench"] {
        let before = files.len();
        sources(&root.join(directory), &mut files);
        assert!(files.len() > before, "no Rust sources found in {directory}");
    }
    let mut declared = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).expect("a readable source");
        for (number, line) in text.lines().enumerate() {
            if let Some((name, ty)) = constant(line) {
                declared.push((
                    format!("{}:{}", file.display(), number + 1),
                    name.to_owned(),
                    ty.to_owned(),
                ));
            }
        }
    }
    declared
}

#[test]
fn constants_put_their_qualifier_last() {
    let misnamed: Vec<String> = declared_constants()
        .into_iter()
        .filter(|(_, name, _)| {
            QUALIFIERS
                .iter()
                .any(|qualifier| name.starts_with(qualifier))
                && !EXTERNAL_NAMES.contains(&name.as_str())
        })
        .map(|(at, name, _)| format!("{at}: {name}"))
        .collect();
    assert!(
        misnamed.is_empty(),
        "these constants put a qualifier first; docs/naming.md puts it last:\n{}",
        misnamed.join("\n")
    );
}

fn misplaced_bound(name: &str, ty: &str) -> bool {
    if ty.rsplit("::").next() == Some("Duration") && name.ends_with("_LIMIT") {
        return true;
    }
    let parts = name.split('_');
    parts.clone().zip(parts.skip(1)).any(|(left, right)| {
        (left == "LIMIT" && UNITS.contains(&right))
            || (UNITS.contains(&left) && matches!(right, "LIMIT" | "MIN" | "MAX"))
    })
}

#[test]
fn size_and_duration_bounds_say_max_or_min() {
    let misnamed: Vec<String> = declared_constants()
        .into_iter()
        .filter(|(_, name, ty)| misplaced_bound(name, ty))
        .map(|(at, name, _)| format!("{at}: {name}"))
        .collect();
    assert!(
        misnamed.is_empty(),
        "use _MIN or _MAX before the unit and reserve _LIMIT for counts:\n{}",
        misnamed.join("\n")
    );
}

#[test]
fn bounds_distinguish_counts_from_sizes_and_durations() {
    for (line, invalid) in [
        ("const EXCESS_BYTES_MIN: u64 = 1;", true),
        ("const IMAGE_PIXELS_MAX: usize = 1;", true),
        ("const BODY_LIMIT_BYTES: usize = 1;", true),
        ("const BODY_BYTES_LIMIT: usize = 1;", true),
        ("const ROW_LIMIT_MSVC: usize = 1;", false),
        ("const FLUSH_LIMIT: std::time::Duration = timeout();", true),
        ("const FLUSH_MAX: Duration = timeout();", false),
        ("const ROW_LIMIT: usize = 1;", false),
        ("const EXCESS_MIN_BYTES: u64 = 1;", false),
    ] {
        let (name, ty) = constant(line).expect("a constant declaration");
        assert_eq!(misplaced_bound(name, ty), invalid, "{line}");
    }
}

#[test]
fn a_misnamed_constant_is_found() {
    assert_eq!(
        constant("    pub const MAX_BODY_BYTES: usize = 1;"),
        Some(("MAX_BODY_BYTES", "usize"))
    );
    assert_eq!(
        constant("const BODY_MAX_BYTES: usize = 1;"),
        Some(("BODY_MAX_BYTES", "usize"))
    );
    assert_eq!(constant("let x = 1;"), None);
    assert_eq!(constant("pub const fn value(n: usize) -> usize {"), None);
}
