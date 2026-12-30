// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Inspecting torrent files and magnet URIs without adding them.
//!
//! librqbit reads only BitTorrent v1 info dictionaries, so a hybrid torrent
//! loads as a v1 torrent with its BEP 47 padding files, and a v2-only torrent
//! does not parse at all. The inspection tells a v2-only torrent, which is
//! unsupported, from input that is not metainfo, which is invalid, by its
//! `meta version`. Inspection reports the piece length. The adapter checks
//! it against cache capacity when opening the torrent in memory.

mod budget;

use std::collections::HashSet;
use std::sync::Arc;

use librqbit::{Magnet, ValidatedTorrentMetaV1Info, torrent_from_bytes};
use serde::Deserialize;
use torrplay_core::engine::{EngineError, Inspection, InspectionCapacity, Source, SourceRejection};
use torrplay_core::id::InfoHashV1;
use torrplay_core::metadata::{ReportedFile, ReportedMetadata};

/// The detail of a torrent file that is not valid metainfo.
const INVALID_TORRENT_FILE: &str = "Must be a valid torrent file.";

/// The detail of a magnet URI that cannot be used.
const INVALID_MAGNET_URI: &str = "Must be a magnet URI with a BitTorrent v1 info hash.";

/// The detail of a v2-only torrent or magnet URI.
const V2_ONLY: &str = "BitTorrent v2-only torrents are not supported.";

/// The detail of a torrent file librqbit cannot load although it parses.
const UNSUPPORTED_FILES: &str =
    "Torrents that list two files with the same path are not supported.";

/// A torrent file's v1 info hash and metadata.
pub(crate) struct InspectedFile {
    pub(crate) info_hash: InfoHashV1,
    pub(crate) metadata: ReportedMetadata,
    pub(crate) piece_length: u32,
    pub(crate) piece_count: u32,
    /// The announce URLs, from `announce-list`, or else `announce`.
    pub(crate) trackers: Vec<String>,
}

impl From<InspectedFile> for Inspection {
    fn from(file: InspectedFile) -> Self {
        Self {
            info_hash: file.info_hash,
            metadata: Some(Arc::new(file.metadata)),
            piece_length: Some(file.piece_length),
            trackers: file.trackers,
        }
    }
}

/// Encoded bytes are charged before any expansion into owned metadata.
pub(crate) const ENCODED_BYTE_COST: usize = 8;

/// Charge the encoded source even for invalid input. Never fall through to
/// the allocating decoder if the structural pass could not read the input.
fn reserve(
    bytes: &[u8],
    remaining: &mut usize,
) -> Result<Result<(), SourceRejection>, InspectionCapacity> {
    charge(remaining, bytes.len().checked_mul(ENCODED_BYTE_COST))?;
    let Ok(layout) = bencode::from_bytes::<budget::Layout>(bytes) else {
        return Ok(Err(unreadable_metainfo(bytes)));
    };
    let Some(lengths) = layout.info.lengths() else {
        return Ok(Err(SourceRejection::Invalid {
            detail: INVALID_TORRENT_FILE.to_owned(),
        }));
    };
    if !layout.info.paths_fit() {
        return Err(InspectionCapacity::Path);
    }
    charge(remaining, layout.cost(&lengths))?;
    Ok(Ok(()))
}

pub(crate) fn offline(
    input: &Source,
    remaining: &mut usize,
) -> Result<Result<Inspection, EngineError>, InspectionCapacity> {
    match input {
        Source::Metainfo(bytes) => {
            if let Err(error) = reserve(bytes, remaining)? {
                return Ok(Err(error.into()));
            }
        }
        Source::MagnetUri(uri) => {
            // Account for vector growth before expanding any BEP 53 ranges.
            const ENTRY: usize = 2 * size_of::<usize>();
            charge(remaining, uri.len().checked_mul(8).map(|n| n.max(4096)))?;
            let max = *remaining / ENTRY;
            let magnet = match Magnet::parse_with_selection_limit(uri, max) {
                Ok(magnet) => magnet,
                Err(error)
                    if max < Magnet::MAX_SELECTIONS
                        && matches!(
                            error.downcast_ref::<librqbit_core::magnet::MagnetError>(),
                            Some(librqbit_core::magnet::MagnetError::SelectionLimit)
                        ) =>
                {
                    return Err(InspectionCapacity::Memory);
                }
                Err(_) => return Ok(Err(invalid_magnet().into())),
            };
            *remaining -= ENTRY * magnet.selection_count();
            return Ok(magnet_inspection(uri, &magnet));
        }
    }
    Ok(source(input))
}

fn charge(remaining: &mut usize, cost: Option<usize>) -> Result<(), InspectionCapacity> {
    *remaining = cost
        .and_then(|n| remaining.checked_sub(n))
        .ok_or(InspectionCapacity::Memory)?;
    Ok(())
}

/// Registration and deferred activation may bypass the preview route.
pub(crate) fn inspect_file(
    bytes: &[u8],
    budget: Option<usize>,
) -> Result<InspectedFile, SourceRejection> {
    if let Some(mut remaining) = budget {
        reserve(bytes, &mut remaining).map_err(|limit| SourceRejection::Unsupported {
            detail: limit.to_string(),
        })??;
    }
    metainfo(bytes)
}

#[derive(Debug, thiserror::Error)]
#[error("The torrent metadata exceeds this device's inspection budget.")]
pub(crate) struct InspectionLimit;

/// Peers send just the info dictionary. Check it before librqbit constructs
/// the owned file list, then charge the complete torrent at storage creation.
pub(crate) fn peer_info(bytes: &[u8], limit: usize) -> Result<(), InspectionLimit> {
    let remaining = limit
        .checked_sub(
            bytes
                .len()
                .checked_mul(ENCODED_BYTE_COST)
                .ok_or(InspectionLimit)?,
        )
        .ok_or(InspectionLimit)?;
    let info = bencode::from_bytes::<budget::Info>(bytes).map_err(|_| InspectionLimit)?;
    if !info.paths_fit() {
        return Err(InspectionLimit);
    }
    remaining
        .checked_sub(
            info.cost(&info.lengths().ok_or(InspectionLimit)?)
                .ok_or(InspectionLimit)?,
        )
        .ok_or(InspectionLimit)?;
    Ok(())
}

/// Include trackers added while constructing the complete torrent file.
pub(crate) fn admit(
    metadata: &librqbit::TorrentMetadata,
    budget: Option<usize>,
) -> Result<(), InspectionLimit> {
    if let Some(mut remaining) = budget {
        reserve(&metadata.torrent_bytes, &mut remaining)
            .ok()
            .and_then(Result::ok)
            .ok_or(InspectionLimit)?;
    }
    Ok(())
}

/// Inspects the bytes of a torrent file.
fn metainfo(bytes: &[u8]) -> Result<InspectedFile, SourceRejection> {
    let invalid = || SourceRejection::Invalid {
        detail: INVALID_TORRENT_FILE.to_owned(),
    };
    let Ok(parsed) = torrent_from_bytes(bytes) else {
        return Err(unreadable_metainfo(bytes));
    };
    let info_hash = InfoHashV1::from_bytes(parsed.info_hash.0);
    let trackers = distinct(
        parsed
            .iter_announce()
            .filter_map(|url| std::str::from_utf8(url.as_ref()).ok()),
    );
    let validated = match parsed.info.data.validate() {
        Ok(validated) => validated,
        Err(librqbit_core::Error::BadTorrentDuplicateFilenames) => {
            // Hybrid torrents may list padding files of equal length under
            // one name; librqbit refuses them until upstream PR #701.
            return Err(SourceRejection::Unsupported {
                detail: UNSUPPORTED_FILES.to_owned(),
            });
        }
        Err(_) => return Err(invalid()),
    };
    Ok(InspectedFile {
        info_hash,
        trackers,
        piece_length: validated.info().piece_length,
        piece_count: validated.lengths().total_pieces(),
        metadata: reported_metadata(&validated),
    })
}

/// Returns the metadata of validated info as the engine reports it, with
/// every file of its list, padding files included.
pub(crate) fn reported_metadata<B: AsRef<[u8]>>(
    info: &ValidatedTorrentMetaV1Info<B>,
) -> ReportedMetadata {
    let name = info
        .info()
        .name
        .as_ref()
        .map(|name| name.as_ref().to_vec())
        .unwrap_or_default();
    let multi_file = info.info().files.is_some();
    let files = info
        .iter_file_details()
        .map(|file| {
            let components = file.filename.iter_components_bytes().map(<[u8]>::to_vec);
            let path = if multi_file {
                std::iter::once(name.clone()).chain(components).collect()
            } else {
                components.collect()
            };
            ReportedFile {
                path,
                size_bytes: file.len,
                padding: file.attrs().padding,
            }
        })
        .collect();
    ReportedMetadata { name, files }
}

/// Inspects a magnet URI for its v1 info hash.
pub(crate) fn magnet_uri(uri: &str) -> Result<InfoHashV1, SourceRejection> {
    let magnet = Magnet::parse(uri).map_err(|_| invalid_magnet())?;
    magnet_hash(uri, &magnet)
}

fn invalid_magnet() -> SourceRejection {
    SourceRejection::Invalid {
        detail: INVALID_MAGNET_URI.to_owned(),
    }
}

fn magnet_inspection(uri: &str, magnet: &Magnet) -> Result<Inspection, EngineError> {
    Ok(Inspection {
        info_hash: magnet_hash(uri, magnet)?,
        metadata: None,
        piece_length: None,
        trackers: distinct(magnet.trackers.iter().map(String::as_str)),
    })
}

fn magnet_hash(uri: &str, magnet: &Magnet) -> Result<InfoHashV1, SourceRejection> {
    // librqbit also accepts a bare hash, which the contract excludes.
    if !uri.starts_with("magnet:?") {
        return Err(invalid_magnet());
    }
    match (magnet.as_id20(), magnet.as_id32()) {
        (Some(id20), _) => Ok(InfoHashV1::from_bytes(id20.0)),
        (None, Some(_)) => Err(SourceRejection::Unsupported {
            detail: V2_ONLY.to_owned(),
        }),
        (None, None) => Err(invalid_magnet()),
    }
}

/// `urls` in order, each once.
fn distinct<'a>(urls: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    urls.filter(|url| seen.insert(*url))
        .map(str::to_owned)
        .collect()
}

fn unreadable_metainfo(bytes: &[u8]) -> SourceRejection {
    if is_v2_only(bytes) {
        SourceRejection::Unsupported {
            detail: V2_ONLY.to_owned(),
        }
    } else {
        SourceRejection::Invalid {
            detail: INVALID_TORRENT_FILE.to_owned(),
        }
    }
}

/// Returns whether `bytes` are bencoded metainfo whose info dictionary
/// declares `meta version` 2 and has no v1 piece hashes.
fn is_v2_only(bytes: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Probe {
        info: ProbeInfo,
    }

    #[derive(Deserialize)]
    struct ProbeInfo {
        #[serde(rename = "meta version")]
        meta_version: Option<u64>,
        pieces: Option<serde::de::IgnoredAny>,
    }

    bencode::from_bytes::<Probe>(bytes)
        .is_ok_and(|probe| probe.info.meta_version == Some(2) && probe.info.pieces.is_none())
}

/// Inspects `source` as the engine does before adding it, without a
/// session, so a stopped application can check a backup's torrents.
pub fn source(source: &Source) -> Result<Inspection, EngineError> {
    match source {
        Source::Metainfo(bytes) => Ok(metainfo(bytes)?.into()),
        Source::MagnetUri(uri) => {
            let magnet = Magnet::parse(uri).map_err(|_| invalid_magnet())?;
            magnet_inspection(uri, &magnet)
        }
    }
}

#[cfg(test)]
mod tests {
    use torrplay_fixtures::catalog;

    use super::*;

    #[test]
    fn malformed_piece_geometry_is_refused_before_registration_or_restore() {
        for (size, piece) in [(3_000_000_000_u64, 1), (1, 0), (1 << 32, 1)] {
            let info = format!(
                "d6:lengthi{size}e4:name1:n12:piece lengthi{piece}e6:pieces20:01234567890123456789e"
            );
            assert!(peer_info(info.as_bytes(), 128 << 20).is_err());
            let bytes = format!("d4:info{info}e").into_bytes();
            for budget in [None, Some(128 << 20)] {
                assert!(matches!(
                    inspect_file(&bytes, budget),
                    Err(SourceRejection::Invalid { .. })
                ));
            }
            assert!(
                offline(&Source::Metainfo(bytes), &mut (128 << 20))
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[test]
    fn overflowing_file_totals_cannot_wrap_to_one_valid_piece() {
        let info = b"d5:filesld6:lengthi18446744073709551615e4:pathl1:aeed6:lengthi2e4:pathl1:beee4:name1:n12:piece lengthi16384e6:pieces20:01234567890123456789e";
        assert!(peer_info(info, 128 << 20).is_err());
        let bytes = [b"d4:info".as_slice(), info, b"e"].concat();
        assert!(inspect_file(&bytes, None).is_err());
    }

    #[test]
    fn chunk_bitfield_is_charged_even_when_piece_hashes_are_small() {
        let info = b"d6:lengthi4294967295e4:name1:n12:piece lengthi4294967295e6:pieces20:01234567890123456789e";
        assert!(peer_info(info, 16384).is_err());
        assert!(peer_info(info, 65536).is_ok());
    }

    #[test]
    fn tracker_lists_are_charged_before_full_decoding() {
        for tiers in ["le".repeat(4096), format!("l{}e", "0:".repeat(4096))] {
            let bytes = format!("d13:announce-listl{tiers}e4:infod6:lengthi1e4:name1:n12:piece lengthi16384e6:pieces20:01234567890123456789ee").into_bytes();
            let mut budget = bytes.len() * 8 + 4096;
            let source = Source::Metainfo(bytes);
            assert!(offline(&source, &mut budget).is_err());
            assert!(offline(&source, &mut (1024 * 1024)).unwrap().is_ok());
        }
    }

    #[test]
    fn mobile_up_next_accounts_for_repeated_escaped_names() {
        for (name, fits) in [
            ("\u{1}".repeat(180 * 1024), false),
            ("Ж".repeat(400 * 1024), true),
        ] {
            let bytes = format!(
                "d4:infod6:lengthi1e4:name{}:{name}12:piece lengthi16384e6:pieces20:01234567890123456789ee",
                name.len()
            );
            let source = Source::Metainfo(bytes.into_bytes());
            assert!(super::source(&source).is_ok());
            for tier in [16, 32, 64, 128] {
                let result = offline(&source, &mut (tier << 20));
                if fits {
                    assert!(result.unwrap().is_ok());
                } else {
                    assert_eq!(result.unwrap_err(), super::InspectionCapacity::Path);
                }
            }
        }
    }

    #[test]
    fn individual_mobile_paths_must_fit_even_on_a_single_item_page() {
        for extra in [0, 1] {
            let len = 1024 * 1024 - 2 + extra;
            let bytes = format!(
                "d4:infod5:filesld6:lengthi1e4:pathl{len}:{}eee4:name1:n12:piece lengthi16384e6:pieces20:01234567890123456789ee",
                "x".repeat(len)
            );
            let source = Source::Metainfo(bytes.into_bytes());
            assert_eq!(
                offline(&source, &mut (128 * 1024 * 1024)).is_ok(),
                extra == 0
            );
        }
    }

    #[test]
    fn short_path_components_count_toward_inspection_budget() {
        let bytes = format!(
            "d4:infod5:filesld6:lengthi1e4:pathl{}eee4:name1:n12:piece lengthi16384e6:pieces20:01234567890123456789ee",
            "1:x".repeat(1024)
        );
        let info = &bytes.as_bytes()[7..bytes.len() - 1];
        assert!(super::peer_info(info, 32768).is_err());
        assert!(super::peer_info(info, 256 * 1024).is_ok());
        let source = Source::Metainfo(bytes.into_bytes());
        assert!(super::source(&source).is_ok());
        assert!(offline(&source, &mut 32768).is_err());
    }

    fn rejection(result: Result<InspectedFile, SourceRejection>) -> SourceRejection {
        match result {
            Ok(_) => panic!("the torrent file was accepted"),
            Err(rejection) => rejection,
        }
    }

    #[test]
    fn v1_torrent_files_report_their_files_under_the_torrent_name() {
        let spec = catalog::multi_boundary();
        let metainfo = spec.metainfo();
        let inspected = super::metainfo(&metainfo.bytes).unwrap();
        assert_eq!(inspected.info_hash.as_bytes(), &metainfo.info_hash);
        assert_eq!(inspected.piece_length, spec.piece_length);
        assert_eq!(inspected.metadata.name, b"multi-boundary");
        let files = &inspected.metadata.files;
        assert_eq!(files.len(), 5);
        assert_eq!(
            files[0].path,
            [b"multi-boundary".to_vec(), b"part-1.bin".to_vec()]
        );
        assert_eq!(files[1].size_bytes, 1);
        assert!(files.iter().all(|file| !file.padding));

        let single = catalog::single_small().metainfo();
        let inspected = super::metainfo(&single.bytes).unwrap();
        assert_eq!(
            inspected.metadata.files[0].path,
            [b"single-small.bin".to_vec()]
        );
    }

    #[test]
    fn wide_tracker_lists_keep_first_occurrence_order() {
        let urls: Vec<_> = (0..100_000)
            .rev()
            .map(|id| format!("udp://tracker.test/{id}"))
            .collect();
        let repeated = urls.iter().chain(urls.iter().rev()).map(String::as_str);
        assert_eq!(distinct(repeated), urls);
    }

    #[test]
    fn trackers_come_from_the_announce_urls() {
        let spec = catalog::single_small();
        assert!(
            metainfo(&spec.metainfo().bytes)
                .unwrap()
                .trackers
                .is_empty()
        );
        let announce = "http://tracker.test/announce?passkey=secret";
        let announcing = spec.metainfo_announcing(announce);
        assert_eq!(metainfo(&announcing.bytes).unwrap().trackers, [announce]);

        let info_hash = spec.metainfo().info_hash;
        let uri = format!(
            "{}&tr=udp%3A%2F%2Ftracker.test%3A6969",
            spec.magnet_uri_announcing(&info_hash, announce)
        );
        let repeated = format!("{uri}&tr=udp%3A%2F%2Ftracker.test%3A6969");
        assert_eq!(
            source(&Source::MagnetUri(repeated)).unwrap().trackers,
            [announce, "udp://tracker.test:6969"],
            "in order, each once"
        );
        assert!(source(&Source::MagnetUri("not a magnet".to_owned())).is_err());
    }

    #[test]
    fn hybrid_torrents_load_as_v1_with_padding_files() {
        let spec = catalog::hybrid();
        let metainfo = spec.hybrid_metainfo();
        let inspected = super::metainfo(&metainfo.bytes).unwrap();
        assert_eq!(inspected.info_hash.as_bytes(), &metainfo.info_hash);
        assert!(inspected.metadata.files.iter().any(|file| file.padding));
    }

    #[test]
    fn invalid_v2_only_and_unloadable_files_are_told_apart() {
        assert_eq!(
            rejection(inspect_file(
                &catalog::v2_only().v2_only_metainfo(),
                Some(128 << 20)
            )),
            SourceRejection::Unsupported {
                detail: V2_ONLY.to_owned()
            }
        );
        assert!(matches!(
            rejection(metainfo(&catalog::invalid_metainfo())),
            SourceRejection::Invalid { .. }
        ));
        assert!(matches!(
            rejection(metainfo(b"not bencode")),
            SourceRejection::Invalid { .. }
        ));
        assert_eq!(
            rejection(metainfo(&catalog::v2_only().v2_only_metainfo())),
            SourceRejection::Unsupported {
                detail: V2_ONLY.to_owned()
            }
        );
        assert!(matches!(
            rejection(metainfo(
                &catalog::hybrid_equal_padding().hybrid_metainfo().bytes
            )),
            SourceRejection::Unsupported { .. }
        ));
    }

    #[test]
    fn mobile_magnet_budget_counts_ranges_and_repeated_selections() {
        let uri = format!("magnet:?xt=urn:btih:{}&so=1-8&so=1,2", "ab".repeat(20));
        let source = Source::MagnetUri(uri.clone());
        let cost = 4096 + 10 * 2 * size_of::<usize>();
        assert!(offline(&source, &mut (cost - 1)).is_err());
        let mut budget = cost;
        assert!(offline(&source, &mut budget).unwrap().is_ok());
        assert_eq!(budget, 0);
    }

    #[test]
    fn magnet_selection_limit_counts_duplicate_indices_across_parameters() {
        let uri = format!("magnet:?xt=urn:btih:{}&so=0-65534&so=0", "ab".repeat(20));
        assert!(magnet_uri(&uri).is_ok());
        assert!(matches!(
            magnet_uri(&format!("{uri},0")),
            Err(SourceRejection::Invalid { .. })
        ));
    }

    #[test]
    fn magnet_uris_need_a_v1_info_hash() {
        let spec = catalog::single_small();
        let info_hash = spec.metainfo().info_hash;
        assert_eq!(
            magnet_uri(&spec.magnet_uri(&info_hash)).unwrap().as_bytes(),
            &info_hash
        );
        let hex = torrplay_fixtures::hex(&info_hash);
        for invalid in [
            hex.as_str(),
            "magnet:?dn=x",
            "magnet:?xt=urn:btih:zz",
            "http://x",
        ] {
            assert!(
                matches!(magnet_uri(invalid), Err(SourceRejection::Invalid { .. })),
                "{invalid}"
            );
        }
        let v2 = format!("magnet:?xt=urn:btmh:1220{}", "ab".repeat(32));
        assert!(matches!(
            magnet_uri(&v2),
            Err(SourceRejection::Unsupported { .. })
        ));
    }
}
