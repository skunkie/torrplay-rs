// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! A scripted [`Engine`] over the `torrplay-fixtures` catalog, for tests
//! that run without a torrent engine.
//!
//! [`FakeEngine`] recognizes the exact metainfo bytes and the magnet URIs of
//! the fixtures it holds, rejects other torrent files as invalid and the
//! catalog's v2-only torrent as unsupported, and serves file content from
//! `torrplay_fixtures::generator`. It never contacts peers: a magnet torrent
//! gets its fixture's metadata only once a test marks the metadata
//! retrievable, and failures, readiness, and statistics change only when a
//! test sets them.

use std::collections::{HashMap, HashSet};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, ReadBuf};
use torrplay_fixtures::{FixtureSpec, Layout, catalog, generator};

use crate::engine::{
    ByteRange, CacheStatistics, DhtState, Engine, EngineError, EngineStatistics, Inspection,
    Source, SourceRejection, TorrentStatistics, TorrentStatus,
};
use crate::id::{InfoHashV1, PreloadId, TorrentId};
use crate::lifecycle::{DesiredState, Failure, Readiness, StorageMode};
use crate::metadata::{FileIndex, ReportedFile, ReportedMetadata};
use crate::preload::{
    self, PreloadRequest, PreloadState, PreloadStatus, TorrentTransferStatistics,
};
use crate::settings::Settings;

/// The detail of a rejected torrent file.
const INVALID_TORRENT_FILE: &str = "Must be a valid torrent file.";

/// The detail of a rejected magnet URI.
const INVALID_MAGNET_URI: &str = "Must be a magnet URI with a BitTorrent v1 info hash.";

/// The detail of a v2-only torrent.
const V2_ONLY: &str = "BitTorrent v2-only torrents are not supported.";

/// A scripted engine; see the [module documentation](self).
pub struct FakeEngine {
    state: Mutex<State>,
}

struct State {
    fixtures: HashMap<InfoHashV1, Fixture>,
    unsupported: Vec<Vec<u8>>,
    torrents: HashMap<TorrentId, Torrent>,
    reservations: HashMap<PreloadId, (TorrentId, FileIndex)>,
    retrievable: HashSet<InfoHashV1>,
    readiness: Readiness,
    /// The detail of an unexpected failure every operation reports, while
    /// one is injected.
    fault: Option<String>,
    fail_removal: bool,
    fail_next_start: bool,
    fail_next_dht: bool,
    fail_next_cleanup: bool,
    reject_next_activation: bool,
    /// The settings last applied.
    settings: Settings,
    additional_trackers: Vec<String>,
    trackers_at_remove_all: Option<Vec<String>>,
    /// Whether the DHT is on, as last set.
    dht: DhtState,
    /// The piece length a smaller cache capacity is refused below.
    longest_piece_bytes: u64,
    memory_admissions: HashMap<u32, usize>,
    /// The free space a torrent in disk storage may use.
    disk_free_bytes: u64,
    /// The detail storage mode transitions fail with, while one is set.
    transition_failure: Option<String>,
    /// Holds transitions until notified, while set.
    transition_gate: Option<Arc<tokio::sync::Notify>>,
    next_dht_change: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    next_release: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    next_index: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    next_add: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    next_teardown: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    transition_entered: Arc<tokio::sync::Notify>,
    cache_statistics: CacheStatistics,
    engine_statistics: EngineStatistics,
    /// The torrents whose disk data the last removal of every torrent kept.
    kept_disk_data: Option<HashSet<TorrentId>>,
}

struct Fixture {
    metainfo: Vec<u8>,
    /// Other torrent files of the same metadata, with the trackers each
    /// announces to.
    announcing: Vec<(Vec<u8>, Vec<String>)>,
    metadata: Arc<ReportedMetadata>,
    piece_length: u32,
    /// The content of each file in the metadata's list.
    contents: Vec<Content>,
}

struct Torrent {
    deferred: bool,
    cleanup_pending: bool,
    info_hash: InfoHashV1,
    desired_state: DesiredState,
    storage_mode: StorageMode,
    metadata: Option<Arc<ReportedMetadata>>,
    failure: Option<Failure>,
    statistics: TorrentStatistics,
    /// Its preloads, in creation order.
    preloads: Vec<PreloadStatus>,
    last_demand_end: Option<tokio::time::Instant>,
}

impl Torrent {
    fn torrent_transfer_statistics(&self) -> TorrentTransferStatistics {
        if self.desired_state != DesiredState::Started || self.failure.is_some() {
            return TorrentTransferStatistics::default();
        }
        TorrentTransferStatistics {
            peer_count: self.statistics.peer_count,
            download_rate_bytes_per_second: self.statistics.download_rate_bytes_per_second,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Content {
    Generated { seed: u64 },
    Zeros,
}

impl Default for FakeEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeEngine {
    /// Creates a ready engine without fixtures that rejects the catalog's
    /// v2-only torrent as unsupported.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                fixtures: HashMap::new(),
                unsupported: vec![catalog::v2_only().v2_only_metainfo()],
                torrents: HashMap::new(),
                reservations: HashMap::new(),
                retrievable: HashSet::new(),
                readiness: Readiness::Ready,
                fault: None,
                fail_removal: false,
                fail_next_start: false,
                fail_next_dht: false,
                fail_next_cleanup: false,
                reject_next_activation: false,
                settings: Settings::DEFAULT,
                dht: DhtState::Enabled,
                longest_piece_bytes: 0,
                memory_admissions: HashMap::new(),
                disk_free_bytes: u64::MAX,
                transition_failure: None,
                transition_gate: None,
                next_add: None,
                next_teardown: None,
                next_index: None,
                next_dht_change: None,
                next_release: None,
                transition_entered: Arc::default(),
                cache_statistics: CacheStatistics::default(),
                engine_statistics: EngineStatistics::default(),
                kept_disk_data: None,
                additional_trackers: Vec::new(),
                trackers_at_remove_all: None,
            }),
        }
    }

    /// Creates a ready engine with the catalog's small fixtures:
    /// `single-small`, `multi-boundary`, `many-files`, and `media-names` as
    /// v1 torrents, and `hybrid` and `hybrid-equal-padding` as hybrid
    /// torrents with BEP 47 padding files.
    pub fn with_catalog() -> Self {
        let engine = Self::new();
        for spec in [
            catalog::single_small(),
            catalog::multi_boundary(),
            catalog::many_files(),
            catalog::media_names(),
        ] {
            engine.add_fixture(&spec);
        }
        for spec in [catalog::hybrid(), catalog::hybrid_equal_padding()] {
            engine.add_hybrid_fixture(&spec);
        }
        engine
    }

    /// Adds a fixture whose torrent file is [`FixtureSpec::metainfo`] and
    /// returns its info hash.
    pub fn add_fixture(&self, spec: &FixtureSpec) -> InfoHashV1 {
        let metainfo = spec.metainfo();
        let name = spec.torrent_name.as_bytes().to_vec();
        let (files, contents) = match &spec.layout {
            Layout::SingleFile { size_bytes } => (
                vec![ReportedFile {
                    path: vec![name.clone()],
                    size_bytes: *size_bytes,
                    padding: false,
                }],
                vec![Content::Generated {
                    seed: spec.file_seed(0),
                }],
            ),
            Layout::MultiFile { files } => files
                .iter()
                .enumerate()
                .map(|(index, file)| {
                    (
                        ReportedFile {
                            path: full_path(&name, &file.path),
                            size_bytes: file.size_bytes,
                            padding: false,
                        },
                        Content::Generated {
                            seed: spec.file_seed(index),
                        },
                    )
                })
                .unzip(),
        };
        self.insert_fixture(metainfo.info_hash, metainfo.bytes, spec, files, contents)
    }

    /// Adds a fixture whose torrent file is
    /// [`FixtureSpec::hybrid_metainfo`], with the padding files that metainfo
    /// lists, and returns its v1 info hash.
    pub fn add_hybrid_fixture(&self, spec: &FixtureSpec) -> InfoHashV1 {
        let metainfo = spec.hybrid_metainfo();
        let name = spec.torrent_name.as_bytes().to_vec();
        let piece_length = u64::from(spec.piece_length);
        let spec_files = spec.files();
        let mut files = Vec::new();
        let mut contents = Vec::new();
        for (index, file) in spec_files.iter().enumerate() {
            files.push(ReportedFile {
                path: full_path(&name, &file.path),
                size_bytes: file.size_bytes,
                padding: false,
            });
            contents.push(Content::Generated {
                seed: spec.file_seed(index),
            });
            let remainder = file.size_bytes % piece_length;
            if index + 1 < spec_files.len() && remainder != 0 {
                let padding = piece_length - remainder;
                files.push(ReportedFile {
                    path: vec![
                        name.clone(),
                        b".pad".to_vec(),
                        padding.to_string().into_bytes(),
                    ],
                    size_bytes: padding,
                    padding: true,
                });
                contents.push(Content::Zeros);
            }
        }
        self.insert_fixture(metainfo.info_hash, metainfo.bytes, spec, files, contents)
    }

    fn insert_fixture(
        &self,
        info_hash: [u8; 20],
        metainfo: Vec<u8>,
        spec: &FixtureSpec,
        files: Vec<ReportedFile>,
        contents: Vec<Content>,
    ) -> InfoHashV1 {
        let info_hash = InfoHashV1::from_bytes(info_hash);
        let fixture = Fixture {
            metainfo,
            announcing: Vec::new(),
            metadata: Arc::new(ReportedMetadata {
                name: spec.torrent_name.as_bytes().to_vec(),
                files,
            }),
            piece_length: spec.piece_length,
            contents,
        };
        self.lock().fixtures.insert(info_hash, fixture);
        info_hash
    }

    /// Adds [`FixtureSpec::metainfo_announcing`] `announce` as another
    /// torrent file of `spec`'s fixture, which must have been added.
    pub fn add_announcing(&self, spec: &FixtureSpec, announce: &str) {
        let metainfo = spec.metainfo_announcing(announce);
        let info_hash = InfoHashV1::from_bytes(metainfo.info_hash);
        if let Some(fixture) = self.lock().fixtures.get_mut(&info_hash) {
            fixture
                .announcing
                .push((metainfo.bytes, vec![announce.to_owned()]));
        }
    }

    /// Sets whether peers supply the metadata of the fixture with
    /// `info_hash`. While it is retrievable, a started magnet torrent with
    /// that info hash has the fixture's metadata from its next status.
    pub fn set_metadata_retrievable(&self, info_hash: InfoHashV1, retrievable: bool) {
        let mut state = self.lock();
        if retrievable {
            state.retrievable.insert(info_hash);
        } else {
            state.retrievable.remove(&info_hash);
        }
    }

    /// Fails a torrent with `detail`. It stays failed until it is paused and
    /// started again.
    pub fn inject_failure(&self, id: &TorrentId, detail: &str) -> Result<(), EngineError> {
        let mut state = self.lock();
        let torrent = state
            .torrents
            .get_mut(id)
            .ok_or(EngineError::UnknownTorrent)?;
        torrent.failure = Some(Failure {
            detail: detail.to_owned(),
        });
        Ok(())
    }

    /// Makes every asynchronous operation fail with
    /// [`EngineError::Internal`] carrying `detail`, or stops doing so for
    /// `None`. Readiness is unaffected: the engine is ready but failing.
    pub fn inject_fault(&self, detail: Option<&str>) {
        self.lock().fault = detail.map(str::to_owned);
    }

    /// Whether the DHT is on, as last set.
    pub fn dht_enabled(&self) -> bool {
        self.lock().dht == DhtState::Enabled
    }

    /// Simulate a failed socket bind the next time DHT is enabled.
    pub fn fail_next_dht_bind(&self) {
        self.lock().fail_next_dht = true;
    }

    /// The settings last applied, or the defaults.
    pub fn settings(&self) -> Settings {
        self.lock().settings
    }

    /// The last additional tracker list applied to the engine.
    pub fn additional_trackers(&self) -> Vec<String> {
        self.lock().additional_trackers.clone()
    }

    /// The additional tracker list in use at the last library teardown.
    pub fn trackers_at_remove_all(&self) -> Option<Vec<String>> {
        self.lock().trackers_at_remove_all.clone()
    }

    /// Sets the free space available for a new torrent directory.
    /// An open disk torrent already has its directory.
    pub fn set_disk_free_bytes(&self, bytes: u64) {
        self.lock().disk_free_bytes = bytes;
    }

    /// Simulates unavailable teardown without affecting torrent admission.
    pub fn fail_removal(&self, fail: bool) {
        self.lock().fail_removal = fail;
    }

    /// Makes storage mode transitions fail with `detail`, or succeed again
    /// for `None`.
    pub fn fail_transitions(&self, detail: Option<&str>) {
        self.lock().transition_failure = detail.map(str::to_owned);
    }

    /// Fail one memory release after detaching the handle, before cleanup.
    pub fn fail_next_memory_cleanup(&self) {
        self.lock().fail_next_cleanup = true;
    }

    /// Pause the next DHT change until the caller releases it.
    pub fn hold_next_dht_change(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        self.lock().next_dht_change = Some((entered, gate));
        (wait, release)
    }

    /// Pause the next memory release until the caller releases it.
    pub fn hold_next_release(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        self.lock().next_release = Some((entered, gate));
        (wait, release)
    }

    /// Reject the next activation after successful metainfo inspection.
    pub fn reject_next_activation(&self) {
        self.lock().reject_next_activation = true;
    }

    /// Pause the next internal range open until the caller releases it.
    pub fn hold_next_index(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        self.lock().next_index = Some((entered, gate));
        (wait, release)
    }

    /// Pause the next registration after inspection until the caller releases it.
    pub fn hold_next_add(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        self.lock().next_add = Some((entered, gate));
        (wait, release)
    }

    /// Pause the next bulk removal until the caller releases it.
    pub fn hold_next_teardown(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        self.lock().next_teardown = Some((entered, gate));
        (wait, release)
    }

    /// Holds every later storage mode transition until the returned gate is
    /// notified, so tests can observe one in progress.
    pub fn hold_transitions(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        self.lock().transition_gate = Some(gate.clone());
        gate
    }

    /// Waits until a held storage transition reaches the engine.
    pub async fn wait_for_transition(&self) {
        let entered = self.lock().transition_entered.clone();
        entered.notified().await;
    }

    /// Moves a preload to `state`, as the engine would as it downloads,
    /// expires, or fails with `failure`. An ended preload records the time.
    pub fn set_preload_state(
        &self,
        id: &TorrentId,
        preload: &str,
        state: PreloadState,
        failure: Option<&str>,
    ) {
        let mut engine = self.lock();
        let Some(torrent) = engine.torrents.get_mut(id) else {
            return;
        };
        let Some(status) = torrent
            .preloads
            .iter_mut()
            .find(|status| status.id.as_str() == preload)
        else {
            return;
        };
        if !status.state.is_ended() && state.is_ended() {
            torrent.last_demand_end = Some(tokio::time::Instant::now());
        }
        status.state = state;
        status.completed_bytes = if state == PreloadState::Ready {
            status.target_bytes
        } else {
            0
        };
        status.ended_at = state.is_ended().then(std::time::SystemTime::now);
        status.failure = failure.map(|detail| Failure {
            detail: detail.to_owned(),
        });
    }

    /// The storage mode a torrent was added in.
    pub fn storage_mode(&self, id: &TorrentId) -> Option<StorageMode> {
        self.lock()
            .torrents
            .get(id)
            .map(|torrent| torrent.storage_mode)
    }

    /// Makes the engine refuse a cache capacity smaller than its current
    /// one and below `bytes`, as if a torrent had pieces of that length.
    pub fn set_longest_piece(&self, bytes: u64) {
        self.lock().longest_piece_bytes = bytes;
    }

    /// Sets the engine's readiness.
    pub fn set_readiness(&self, readiness: Readiness) {
        self.lock().readiness = readiness;
    }

    /// Refuse one explicit engine start without changing the paused handle.
    pub fn fail_next_start(&self) {
        self.lock().fail_next_start = true;
    }

    /// Sets the statistics a torrent reports.
    pub fn set_torrent_statistics(
        &self,
        id: &TorrentId,
        statistics: TorrentStatistics,
    ) -> Result<(), EngineError> {
        let mut state = self.lock();
        let torrent = state
            .torrents
            .get_mut(id)
            .ok_or(EngineError::UnknownTorrent)?;
        if !torrent.statistics.readers.is_empty() && statistics.readers.is_empty() {
            torrent.last_demand_end = Some(tokio::time::Instant::now());
        }
        torrent.statistics = statistics;
        Ok(())
    }

    /// Sets the statistics the piece cache reports.
    pub fn set_cache_statistics(&self, statistics: CacheStatistics) {
        self.lock().cache_statistics = statistics;
    }

    /// Sets the measurements across torrents and readers the engine reports.
    pub fn set_engine_statistics(&self, statistics: EngineStatistics) {
        self.lock().engine_statistics = statistics;
    }

    /// Returns the torrents whose disk data the last
    /// [`remove_all`](Engine::remove_all) kept, if it ran.
    pub fn kept_disk_data(&self) -> Option<HashSet<TorrentId>> {
        self.lock().kept_disk_data.clone()
    }

    /// Returns the desired state the engine last accepted for a torrent, or
    /// `None` if it holds no torrent with the ID.
    pub fn desired_state(&self, id: &TorrentId) -> Option<DesiredState> {
        self.lock()
            .torrents
            .get(id)
            .map(|torrent| torrent.desired_state)
    }

    /// Locks the state. Updates leave it consistent before any point that
    /// can panic, so a poisoned lock's state is still usable.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Locks the state if the engine is ready and no fault is injected.
    fn ready(&self) -> Result<MutexGuard<'_, State>, EngineError> {
        let state = self.lock();
        if let Some(detail) = &state.fault {
            return Err(EngineError::Internal(
                io::Error::other(detail.clone()).into(),
            ));
        }
        match state.readiness {
            Readiness::Ready => Ok(state),
            Readiness::Unavailable { retry_after } => Err(EngineError::Unavailable { retry_after }),
        }
    }
}

impl State {
    fn check_preload_limit(&self, id: &TorrentId, file: FileIndex) -> Result<(), EngineError> {
        let live = self.torrents.iter().flat_map(|(torrent, entry)| {
            entry
                .preloads
                .iter()
                .filter(|p| !p.state.is_ended())
                .map(move |p| (torrent, p.file))
        });
        let reserved = self.reservations.values().map(|(t, f)| (t, *f));
        let mut total = 0;
        let mut same = 0;
        for (t, f) in live.chain(reserved) {
            total += 1;
            same += usize::from(t == id && f == file);
        }
        if same >= preload::PER_FILE_LIMIT || total >= preload::TOTAL_LIMIT {
            return Err(EngineError::TooManyPreloads);
        }
        Ok(())
    }

    fn check_piece_length(&self, piece_length: u32) -> Result<(), EngineError> {
        let capacity = self.settings.cache_capacity_bytes;
        if u64::from(piece_length) > capacity {
            return Err(SourceRejection::Unsupported {
                detail: format!(
                    "The torrent's {piece_length}-byte pieces exceed the {capacity}-byte cache capacity."
                ),
            }
            .into());
        }
        Ok(())
    }

    fn inspect(&self, source: &Source) -> Result<Inspection, SourceRejection> {
        match source {
            Source::Metainfo(bytes) => {
                let found = self.fixtures.iter().find_map(|(info_hash, fixture)| {
                    if &fixture.metainfo == bytes {
                        return Some((info_hash, fixture, Vec::new()));
                    }
                    fixture
                        .announcing
                        .iter()
                        .find(|(metainfo, _)| metainfo == bytes)
                        .map(|(_, trackers)| (info_hash, fixture, trackers.clone()))
                });
                if let Some((info_hash, fixture, trackers)) = found {
                    Ok(Inspection {
                        info_hash: *info_hash,
                        metadata: Some(Arc::clone(&fixture.metadata)),
                        piece_length: Some(fixture.piece_length),
                        trackers,
                    })
                } else if self.unsupported.contains(bytes) {
                    Err(SourceRejection::Unsupported {
                        detail: V2_ONLY.to_owned(),
                    })
                } else {
                    Err(SourceRejection::Invalid {
                        detail: INVALID_TORRENT_FILE.to_owned(),
                    })
                }
            }
            Source::MagnetUri(uri) => Ok(Inspection {
                info_hash: parse_magnet_uri(uri)?,
                metadata: None,
                piece_length: None,
                trackers: Vec::new(),
            }),
        }
    }

    fn torrent(&mut self, id: &TorrentId) -> Result<&mut Torrent, EngineError> {
        let State {
            fixtures,
            torrents,
            retrievable,
            ..
        } = self;
        let torrent = torrents.get_mut(id).ok_or(EngineError::UnknownTorrent)?;
        // Simulated metadata retrieval, which runs only while started.
        if torrent.metadata.is_none()
            && torrent.desired_state == DesiredState::Started
            && torrent.failure.is_none()
            && retrievable.contains(&torrent.info_hash)
        {
            torrent.metadata = fixtures
                .get(&torrent.info_hash)
                .map(|fixture| Arc::clone(&fixture.metadata));
        }
        Ok(torrent)
    }
}

struct MemoryAdmission<'a> {
    engine: &'a FakeEngine,
    piece_length: u32,
}

impl Drop for MemoryAdmission<'_> {
    fn drop(&mut self) {
        let mut state = self.engine.lock();
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            state.memory_admissions.entry(self.piece_length)
        {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

impl Engine for FakeEngine {
    type Reader = FakeReader;

    fn readiness(&self) -> Readiness {
        self.lock().readiness
    }

    fn set_additional_trackers(&self, trackers: &[String]) {
        self.lock().additional_trackers = trackers.to_vec();
    }

    fn apply_settings(&self, settings: &Settings) -> Result<(), EngineError> {
        let mut state = self.lock();
        let piece_length_bytes = state
            .memory_admissions
            .keys()
            .map(|&length| u64::from(length))
            .chain([state.longest_piece_bytes])
            .max()
            .unwrap_or_default();
        if settings.cache_capacity_bytes < state.settings.cache_capacity_bytes
            && settings.cache_capacity_bytes < piece_length_bytes
        {
            return Err(EngineError::CapacityBelowPieceLength { piece_length_bytes });
        }
        state.settings = *settings;
        Ok(())
    }

    async fn replace_dht(&self, next: DhtState) -> Result<DhtState, EngineError> {
        let gate = self.lock().next_dht_change.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        let mut state = self.lock();
        if next == DhtState::Enabled
            && state.dht != next
            && std::mem::take(&mut state.fail_next_dht)
        {
            return Err(EngineError::NotStarted);
        }
        Ok(std::mem::replace(&mut state.dht, next))
    }

    async fn inspect(&self, source: &Source) -> Result<Inspection, EngineError> {
        Ok(self.ready()?.inspect(source)?)
    }

    fn reserve_memory(&self, piece_length: u32) -> Result<impl Send, EngineError> {
        let mut state = self.ready()?;
        state.check_piece_length(piece_length)?;
        *state.memory_admissions.entry(piece_length).or_default() += 1;
        Ok(MemoryAdmission {
            engine: self,
            piece_length,
        })
    }

    async fn defer_memory(&self, id: &TorrentId, source: &Source) -> Result<(), EngineError> {
        self.add(id, source, DesiredState::Started).await?;
        self.ready()?.torrent(id)?.deferred = true;
        Ok(())
    }
    fn is_deferred(&self, id: &TorrentId) -> bool {
        self.lock()
            .torrents
            .get(id)
            .is_some_and(|entry| entry.deferred)
    }
    fn memory_cleanup_pending(&self, id: &TorrentId) -> bool {
        self.lock()
            .torrents
            .get(id)
            .is_some_and(|t| t.cleanup_pending)
    }

    async fn reconcile_memory(&self, id: &TorrentId) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        let entry = state.torrent(id)?;
        if entry.cleanup_pending {
            entry.failure = None;
            entry.cleanup_pending = false;
        }
        Ok(())
    }

    fn has_demand(&self, id: &TorrentId) -> bool {
        self.lock().torrents.get(id).is_some_and(|entry| {
            !entry.statistics.readers.is_empty()
                || entry.preloads.iter().any(|p| !p.state.is_ended())
        })
    }
    fn last_demand_end(&self, id: &TorrentId) -> Option<tokio::time::Instant> {
        self.lock().torrents.get(id)?.last_demand_end
    }

    async fn release_memory(&self, id: &TorrentId) -> Result<(), EngineError> {
        if self.has_demand(id) {
            return Err(EngineError::NotStarted);
        }
        let gate = self.lock().next_release.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        let mut state = self.ready()?;
        if state.fail_removal {
            return Err(EngineError::Unavailable { retry_after: None });
        }
        let fail_cleanup = std::mem::take(&mut state.fail_next_cleanup);
        let entry = state.torrent(id)?;
        if entry.storage_mode != StorageMode::Memory || entry.failure.is_some() {
            return Err(EngineError::NotStarted);
        }
        entry.deferred = true;
        entry.statistics = TorrentStatistics {
            downloaded_bytes: entry.statistics.downloaded_bytes,
            ..Default::default()
        };
        if fail_cleanup {
            entry.cleanup_pending = true;
            entry.failure = Some(Failure {
                detail: "Session cleanup is pending.".to_owned(),
            });
            return Err(EngineError::Unavailable { retry_after: None });
        }
        Ok(())
    }
    async fn activate_memory(
        &self,
        id: &TorrentId,
        bytes: Vec<u8>,
        desired: DesiredState,
    ) -> Result<(), EngineError> {
        let gate = self.lock().next_add.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        let mut state = self.ready()?;
        let info = state.inspect(&Source::Metainfo(bytes))?;
        if std::mem::take(&mut state.reject_next_activation) {
            return Err(SourceRejection::Unsupported {
                detail: "Unsupported registration.".into(),
            }
            .into());
        }
        let entry = state.torrent(id)?;
        if entry.info_hash != info.info_hash {
            return Err(EngineError::MetadataMismatch);
        }
        entry.deferred = false;
        entry.desired_state = desired;
        Ok(())
    }
    async fn add_in(
        &self,
        id: &TorrentId,
        source: &Source,
        desired_state: DesiredState,
        storage_mode: StorageMode,
    ) -> Result<(), EngineError> {
        let gate = self.lock().next_add.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        let mut state = self.ready()?;
        let inspection = state.inspect(source)?;
        if storage_mode == StorageMode::Memory
            && let Some(length) = inspection.piece_length
        {
            state.check_piece_length(length)?;
        }
        if storage_mode == StorageMode::Disk
            && !state.torrents.get(id).is_some_and(|torrent| {
                torrent.storage_mode == StorageMode::Disk && torrent.metadata.is_some()
            })
            && let Some(metadata) = &inspection.metadata
        {
            let needed_bytes = metadata.files.iter().map(|file| file.size_bytes).sum();
            if needed_bytes > state.disk_free_bytes {
                return Err(EngineError::InsufficientStorage {
                    needed_bytes,
                    available_bytes: state.disk_free_bytes,
                });
            }
        }
        if state.torrents.contains_key(id) {
            return Err(EngineError::DuplicateTorrent);
        }
        state.torrents.insert(
            id.clone(),
            Torrent {
                deferred: false,
                cleanup_pending: false,
                info_hash: inspection.info_hash,
                desired_state,
                storage_mode,
                metadata: inspection.metadata,
                failure: None,
                statistics: TorrentStatistics::default(),
                preloads: Vec::new(),
                last_demand_end: None,
            },
        );
        Ok(())
    }

    async fn check_storage_mode(
        &self,
        id: &TorrentId,
        storage_mode: StorageMode,
    ) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        let free = state.disk_free_bytes;
        let torrent = state.torrent(id)?;
        if storage_mode == StorageMode::Disk
            && torrent.storage_mode != StorageMode::Disk
            && let Some(metadata) = &torrent.metadata
        {
            let needed_bytes = metadata.files.iter().map(|file| file.size_bytes).sum();
            if needed_bytes > free {
                return Err(EngineError::InsufficientStorage {
                    needed_bytes,
                    available_bytes: free,
                });
            }
        }
        Ok(())
    }

    async fn change_storage_mode(
        &self,
        id: &TorrentId,
        storage_mode: StorageMode,
    ) -> Result<(), EngineError> {
        let gate = {
            let mut state = self.ready()?;
            state.torrent(id)?;
            if state.transition_gate.is_some() {
                state.transition_entered.notify_one();
            }
            state.transition_gate.clone()
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let mut state = self.ready()?;
        if let Some(detail) = state.transition_failure.clone() {
            return Err(EngineError::TransitionFailed { detail });
        }
        state.torrent(id)?.storage_mode = storage_mode;
        Ok(())
    }

    async fn supply_metadata(&self, id: &TorrentId, metainfo: &[u8]) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        let inspection = state.inspect(&Source::Metainfo(metainfo.to_vec()))?;
        let torrent = state.torrent(id)?;
        if inspection.info_hash != torrent.info_hash {
            return Err(EngineError::MetadataMismatch);
        }
        if torrent.metadata.is_none() {
            torrent.metadata = inspection.metadata;
        }
        Ok(())
    }

    async fn set_desired_state(
        &self,
        id: &TorrentId,
        desired_state: DesiredState,
    ) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        if desired_state == DesiredState::Started && std::mem::take(&mut state.fail_next_start) {
            return Err(EngineError::NotStarted);
        }
        let torrent = state.torrent(id)?;
        if torrent.desired_state == DesiredState::Paused && desired_state == DesiredState::Started {
            torrent.failure = None;
        }
        torrent.desired_state = desired_state;
        if desired_state == DesiredState::Paused {
            fail_preloads(torrent, "The torrent was paused.");
        }
        Ok(())
    }

    async fn pause_for_grace(&self, id: &TorrentId) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        if torrent.failure.is_some() || torrent.metadata.is_none() {
            return Err(EngineError::NotStarted);
        }
        torrent.desired_state = DesiredState::Paused;
        torrent.preloads.clear();
        let statistics = &mut torrent.statistics;
        *statistics = TorrentStatistics {
            downloaded_bytes: statistics.downloaded_bytes,
            completion_ratio: crate::engine::Ratio::new(0.0),
            pieces: statistics.pieces.take().map(|mut pieces| {
                pieces.verified.fill(0);
                pieces.partial.fill(0);
                pieces
            }),
            ..TorrentStatistics::default()
        };
        Ok(())
    }

    async fn resume_from_grace(&self, id: &TorrentId) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        if torrent.failure.is_some() || torrent.desired_state != DesiredState::Paused {
            return Err(EngineError::NotStarted);
        }
        torrent.desired_state = DesiredState::Started;
        Ok(())
    }

    async fn remove(&self, id: &TorrentId) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        if state.fail_removal {
            return Err(EngineError::Unavailable { retry_after: None });
        }
        state
            .torrents
            .remove(id)
            .map(drop)
            .ok_or(EngineError::UnknownTorrent)
    }

    async fn remove_all(&self, keep: &HashSet<TorrentId>) -> Result<(), EngineError> {
        let gate = self.lock().next_teardown.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        let mut state = self.ready()?;
        state.trackers_at_remove_all = Some(state.additional_trackers.clone());
        state.torrents.clear();
        state.kept_disk_data = Some(keep.clone());
        Ok(())
    }

    async fn status(&self, id: &TorrentId) -> Result<TorrentStatus, EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        Ok(TorrentStatus {
            metadata: torrent.metadata.clone(),
            failure: torrent.failure.clone(),
        })
    }

    async fn metainfo(&self, id: &TorrentId) -> Result<Option<Vec<u8>>, EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        if torrent.metadata.is_none() {
            return Ok(None);
        }
        let info_hash = torrent.info_hash;
        Ok(state
            .fixtures
            .get(&info_hash)
            .map(|fixture| fixture.metainfo.clone()))
    }

    async fn open_internal_reader(
        &self,
        id: &TorrentId,
        file: FileIndex,
        range: ByteRange,
    ) -> Result<FakeReader, EngineError> {
        let gate = self.lock().next_index.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        self.open_reader(id, file, range).await
    }

    async fn open_reader(
        &self,
        id: &TorrentId,
        file: FileIndex,
        range: ByteRange,
    ) -> Result<FakeReader, EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        let metadata = torrent
            .metadata
            .clone()
            .ok_or(EngineError::MetadataUnavailable)?;
        if torrent.deferred
            || torrent.desired_state != DesiredState::Started
            || torrent.failure.is_some()
        {
            return Err(EngineError::NotStarted);
        }
        let info_hash = torrent.info_hash;
        let size_bytes = metadata
            .files
            .get(file.0)
            .ok_or(EngineError::UnknownFile)?
            .size_bytes;
        if range.end() > size_bytes {
            return Err(EngineError::RangeOutOfBounds);
        }
        let content = state
            .fixtures
            .get(&info_hash)
            .and_then(|fixture| fixture.contents.get(file.0))
            .copied()
            .ok_or(EngineError::UnknownFile)?;
        Ok(FakeReader {
            content,
            position: range.start(),
            end: range.end(),
        })
    }

    fn reserve_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: &PreloadId,
    ) -> Result<impl Send, EngineError> {
        struct Claim<'a>(&'a FakeEngine, PreloadId);
        impl Drop for Claim<'_> {
            fn drop(&mut self) {
                self.0.lock().reservations.remove(&self.1);
            }
        }
        let mut state = self.ready()?;
        state.check_preload_limit(id, file)?;
        state
            .reservations
            .insert(preload.clone(), (id.clone(), file));
        Ok(Claim(self, preload.clone()))
    }

    async fn create_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: PreloadId,
        request: PreloadRequest,
    ) -> Result<PreloadStatus, EngineError> {
        let mut state = self.ready()?;
        state.reservations.remove(&preload);
        state.check_preload_limit(id, file)?;
        let torrent = state.torrent(id)?;
        let size_bytes = file_size(torrent, file)?;
        if torrent.deferred
            || torrent.desired_state != DesiredState::Started
            || torrent.failure.is_some()
        {
            return Err(EngineError::NotStarted);
        }
        if request
            .offset_bytes
            .is_some_and(|offset| offset >= size_bytes)
        {
            return Err(EngineError::RangeOutOfBounds);
        }
        let ranges = fake_ranges(size_bytes, request.offset_bytes);
        let created_at = std::time::SystemTime::now();
        let status = PreloadStatus {
            id: preload,
            file,
            state: PreloadState::Downloading,
            offset_bytes: request.offset_bytes,
            target_bytes: ranges.iter().map(|range| range.len_bytes()).sum(),
            ranges,
            completed_bytes: 0,
            torrent_statistics: Default::default(),
            created_at,
            expires_at: created_at + request.expires_in,
            ended_at: None,
            failure: None,
        };
        torrent.preloads.push(status.clone());
        let mut excess = torrent
            .preloads
            .iter()
            .filter(|preload| preload.file == file)
            .count()
            .saturating_sub(preload::LISTED_LIMIT);
        torrent.preloads.retain(|preload| {
            if excess > 0 && preload.file == file && preload.state.is_ended() {
                excess -= 1;
                return false;
            }
            true
        });
        Ok(PreloadStatus {
            torrent_statistics: torrent.torrent_transfer_statistics(),
            ..status
        })
    }

    async fn preloads(
        &self,
        id: &TorrentId,
        file: FileIndex,
    ) -> Result<Vec<PreloadStatus>, EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        file_size(torrent, file)?;
        let torrent_statistics = torrent.torrent_transfer_statistics();
        Ok(torrent
            .preloads
            .iter()
            .filter(|preload| preload.file == file)
            .map(|preload| PreloadStatus {
                torrent_statistics,
                ..preload.clone()
            })
            .collect())
    }

    async fn preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: &PreloadId,
    ) -> Result<PreloadStatus, EngineError> {
        self.preloads(id, file)
            .await?
            .into_iter()
            .find(|status| &status.id == preload)
            .ok_or(EngineError::UnknownPreload)
    }

    async fn cancel_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: &PreloadId,
    ) -> Result<(), EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        file_size(torrent, file)?;
        let index = torrent
            .preloads
            .iter()
            .position(|status| status.file == file && &status.id == preload)
            .ok_or(EngineError::UnknownPreload)?;
        if !torrent.preloads.remove(index).state.is_ended() {
            torrent.last_demand_end = Some(tokio::time::Instant::now());
        }
        Ok(())
    }

    async fn torrent_statistics(&self, id: &TorrentId) -> Result<TorrentStatistics, EngineError> {
        let mut state = self.ready()?;
        let torrent = state.torrent(id)?;
        let transfer = torrent.torrent_transfer_statistics();
        Ok(TorrentStatistics {
            peer_count: transfer.peer_count,
            download_rate_bytes_per_second: transfer.download_rate_bytes_per_second,
            ..torrent.statistics.clone()
        })
    }

    async fn cache_statistics(&self) -> Result<CacheStatistics, EngineError> {
        Ok(self.ready()?.cache_statistics)
    }

    async fn engine_statistics(&self) -> Result<EngineStatistics, EngineError> {
        Ok(self.ready()?.engine_statistics.clone())
    }
}

/// The size of the file at `file`, with the errors preload operations
/// return for a torrent without metadata or an index outside its files.
fn file_size(torrent: &Torrent, file: FileIndex) -> Result<u64, EngineError> {
    Ok(torrent
        .metadata
        .as_ref()
        .ok_or(EngineError::MetadataUnavailable)?
        .files
        .get(file.0)
        .ok_or(EngineError::UnknownFile)?
        .size_bytes)
}

/// Ranges shaped like the engine's, without pieces: the whole file when it
/// fits, or else its head and tail, or a window at `offset`.
fn fake_ranges(size_bytes: u64, offset: Option<u64>) -> Vec<ByteRange> {
    let limit = preload::PRELOAD_MAX_BYTES;
    if size_bytes <= limit {
        return ByteRange::new(0, size_bytes).into_iter().collect();
    }
    let tail = ByteRange::new(size_bytes - preload::TAIL_MIN_BYTES, size_bytes);
    let head = match offset {
        None => ByteRange::new(0, limit - preload::TAIL_MIN_BYTES),
        Some(offset) => {
            let start = offset.min(size_bytes - limit);
            ByteRange::new(start, start + limit - preload::TAIL_MIN_BYTES)
        }
    };
    head.into_iter().chain(tail).collect()
}

/// Ends a torrent's active preloads with a failure.
fn fail_preloads(torrent: &mut Torrent, detail: &str) {
    for preload in &mut torrent.preloads {
        if !preload.state.is_ended() {
            torrent.last_demand_end = Some(tokio::time::Instant::now());
            preload.state = PreloadState::Failed;
            preload.ended_at = Some(std::time::SystemTime::now());
            preload.failure = Some(Failure {
                detail: detail.to_owned(),
            });
        }
    }
}

/// A reader over a fixture file's generated content.
#[derive(Debug)]
pub struct FakeReader {
    content: Content,
    position: u64,
    end: u64,
}

impl AsyncRead for FakeReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let remaining = self.end - self.position;
        // Bounded by the buffer's remaining length, so it fits in usize.
        let len = remaining.min(buf.remaining() as u64) as usize;
        let chunk = buf.initialize_unfilled_to(len);
        match self.content {
            Content::Generated { seed } => generator::fill(seed, self.position, chunk),
            Content::Zeros => chunk.fill(0),
        }
        buf.advance(len);
        self.position += len as u64;
        Poll::Ready(Ok(()))
    }
}

fn full_path(name: &[u8], path: &[String]) -> Vec<Vec<u8>> {
    std::iter::once(name.to_vec())
        .chain(path.iter().map(|part| part.as_bytes().to_vec()))
        .collect()
}

/// Parses a magnet URI's v1 info hash from an `xt` parameter of the form
/// `urn:btih:` followed by 40 hexadecimal or 32 base32 digits. A URI with
/// only a v2 `urn:btmh:` hash is unsupported.
fn parse_magnet_uri(uri: &str) -> Result<InfoHashV1, SourceRejection> {
    let invalid = || SourceRejection::Invalid {
        detail: INVALID_MAGNET_URI.to_owned(),
    };
    let query = uri.strip_prefix("magnet:?").ok_or_else(invalid)?;
    let mut v1 = None;
    let mut v2 = false;
    for parameter in query.split('&') {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name != "xt" && !name.starts_with("xt.") {
            continue;
        }
        if let Some(hash) = value.strip_prefix("urn:btih:") {
            v1 = Some(parse_btih(hash).ok_or_else(invalid)?);
        } else if value.starts_with("urn:btmh:") {
            v2 = true;
        }
    }
    match (v1, v2) {
        (Some(info_hash), _) => Ok(info_hash),
        (None, true) => Err(SourceRejection::Unsupported {
            detail: V2_ONLY.to_owned(),
        }),
        (None, false) => Err(invalid()),
    }
}

fn parse_btih(hash: &str) -> Option<InfoHashV1> {
    match hash.len() {
        40 => InfoHashV1::from_hex(hash),
        32 => crate::base32::decode(&hash.to_ascii_lowercase())
            .and_then(|bytes| <[u8; 20]>::try_from(bytes).ok())
            .map(InfoHashV1::from_bytes),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::AsyncReadExt;
    use torrplay_fixtures::{FileSpec, hex};

    use super::*;
    use crate::engine::Ratio;
    use crate::metadata::{Metadata, MetadataError};

    fn id(n: u8) -> TorrentId {
        TorrentId::from_random_bytes([n; 16])
    }

    fn magnet(spec: &FixtureSpec) -> Source {
        let info_hash = spec.metainfo().info_hash;
        Source::MagnetUri(spec.magnet_uri(&info_hash))
    }

    fn file(spec: &FixtureSpec) -> Source {
        Source::Metainfo(spec.metainfo().bytes)
    }

    async fn read(reader: FakeReader) -> Vec<u8> {
        let mut reader = reader;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        bytes
    }

    #[tokio::test]
    async fn recognizes_catalog_metainfo_and_magnets() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::multi_boundary();
        let expected = InfoHashV1::from_bytes(spec.metainfo().info_hash);

        let from_file = engine.inspect(&file(&spec)).await.unwrap();
        assert_eq!(from_file.info_hash, expected);
        let metadata = Metadata::identify(&from_file.metadata.unwrap()).unwrap();
        assert_eq!(metadata.display_name(), "multi-boundary");
        assert_eq!(metadata.size_bytes(), spec.total_size_bytes());
        assert_eq!(
            metadata.files()[0].display_path(),
            ["multi-boundary", "part-1.bin"]
        );

        let from_magnet = engine.inspect(&magnet(&spec)).await.unwrap();
        assert_eq!(from_magnet.info_hash, expected);
        assert_eq!(from_magnet.metadata, None);

        let base32_magnet = format!(
            "magnet:?xt=urn:btih:{}",
            crate::base32::encode(expected.as_bytes()).to_uppercase()
        );
        assert_eq!(
            engine
                .inspect(&Source::MagnetUri(base32_magnet))
                .await
                .unwrap()
                .info_hash,
            expected
        );
    }

    #[tokio::test]
    async fn rejects_invalid_and_v2_only_sources() {
        let engine = FakeEngine::with_catalog();
        let v2_hash = format!("1220{}", "ab".repeat(32));
        let cases = [
            (
                Source::Metainfo(catalog::invalid_metainfo()),
                SourceRejection::Invalid {
                    detail: INVALID_TORRENT_FILE.into(),
                },
            ),
            (
                Source::MagnetUri("magnet:?dn=no-hash".into()),
                SourceRejection::Invalid {
                    detail: INVALID_MAGNET_URI.into(),
                },
            ),
            (
                Source::MagnetUri("https://example.test/a.torrent".into()),
                SourceRejection::Invalid {
                    detail: INVALID_MAGNET_URI.into(),
                },
            ),
            (
                Source::MagnetUri("magnet:?xt=urn:btih:0123".into()),
                SourceRejection::Invalid {
                    detail: INVALID_MAGNET_URI.into(),
                },
            ),
            (
                Source::Metainfo(catalog::v2_only().v2_only_metainfo()),
                SourceRejection::Unsupported {
                    detail: V2_ONLY.into(),
                },
            ),
            (
                Source::MagnetUri(format!("magnet:?xt=urn:btmh:{v2_hash}")),
                SourceRejection::Unsupported {
                    detail: V2_ONLY.into(),
                },
            ),
        ];
        for (source, expected) in cases {
            match engine.inspect(&source).await {
                Err(EngineError::Rejected(rejection)) => {
                    assert_eq!(rejection, expected, "{source:?}");
                }
                other => panic!("{source:?} must be rejected, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn hybrid_torrents_report_padding_files_the_api_omits() {
        let engine = FakeEngine::with_catalog();
        for spec in [catalog::hybrid(), catalog::hybrid_equal_padding()] {
            let bytes = spec.hybrid_metainfo().bytes;
            let inspection = engine.inspect(&Source::Metainfo(bytes)).await.unwrap();
            let reported = inspection.metadata.unwrap();
            assert!(
                reported.files.iter().any(|file| file.padding),
                "{}",
                spec.id
            );
            let metadata = Metadata::identify(&reported).unwrap();
            assert_eq!(metadata.files().len(), 3, "{}", spec.id);
            assert_eq!(
                metadata.size_bytes(),
                spec.total_size_bytes(),
                "{}",
                spec.id
            );
        }
    }

    #[tokio::test]
    async fn duplicate_paths_reach_metadata_validation() {
        let engine = FakeEngine::new();
        let mut spec = catalog::single_small();
        spec.id = "duplicate-paths".into();
        spec.torrent_name = "duplicate-paths".into();
        let part = FileSpec {
            path: vec!["same.bin".into()],
            size_bytes: 100,
        };
        spec.layout = Layout::MultiFile {
            files: vec![part.clone(), part],
        };
        engine.add_fixture(&spec);
        let reported = engine
            .inspect(&file(&spec))
            .await
            .unwrap()
            .metadata
            .unwrap();
        assert!(matches!(
            Metadata::identify(&reported),
            Err(MetadataError::DuplicatePath { .. })
        ));
    }

    #[tokio::test]
    async fn magnet_metadata_arrives_only_when_retrievable_and_started() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::single_small();
        let info_hash = InfoHashV1::from_bytes(spec.metainfo().info_hash);
        engine
            .add(&id(1), &magnet(&spec), DesiredState::Started)
            .await
            .unwrap();
        engine
            .add(&id(2), &magnet(&spec), DesiredState::Paused)
            .await
            .unwrap();
        assert_eq!(engine.status(&id(1)).await.unwrap().metadata, None);

        engine.set_metadata_retrievable(info_hash, true);
        let metadata = engine.status(&id(1)).await.unwrap().metadata.unwrap();
        assert_eq!(metadata.name, b"single-small.bin");
        assert_eq!(
            engine.status(&id(2)).await.unwrap().metadata,
            None,
            "a paused torrent does not retrieve metadata"
        );
    }

    #[tokio::test]
    async fn unknown_magnets_never_get_metadata() {
        let engine = FakeEngine::with_catalog();
        let info_hash = InfoHashV1::from_bytes([0x42; 20]);
        let uri = format!(
            "magnet:?xt=urn:btih:{}&dn=unknown",
            hex(info_hash.as_bytes())
        );
        engine
            .add(&id(1), &Source::MagnetUri(uri), DesiredState::Started)
            .await
            .unwrap();
        engine.set_metadata_retrievable(info_hash, true);
        let status = engine.status(&id(1)).await.unwrap();
        assert_eq!(status.metadata, None);
        assert!(matches!(
            engine
                .open_reader(&id(1), FileIndex(0), ByteRange::new(0, 1).unwrap())
                .await,
            Err(EngineError::MetadataUnavailable)
        ));
    }

    #[tokio::test]
    async fn supplied_metadata_ends_retrieval_and_must_match() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::media_names();
        engine
            .add(&id(1), &magnet(&spec), DesiredState::Started)
            .await
            .unwrap();
        assert!(matches!(
            engine
                .supply_metadata(&id(1), &catalog::single_small().metainfo().bytes)
                .await,
            Err(EngineError::MetadataMismatch)
        ));
        engine
            .supply_metadata(&id(1), &spec.metainfo().bytes)
            .await
            .unwrap();
        let metadata = engine.status(&id(1)).await.unwrap().metadata.unwrap();
        assert_eq!(metadata.files.len(), 8);
        assert!(matches!(
            engine.supply_metadata(&id(9), &spec.metainfo().bytes).await,
            Err(EngineError::UnknownTorrent)
        ));
    }

    #[tokio::test]
    async fn failures_clear_only_after_pause_and_start() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::single_small();
        engine
            .add(&id(1), &file(&spec), DesiredState::Started)
            .await
            .unwrap();
        engine
            .inject_failure(&id(1), "A piece could not be written.")
            .unwrap();
        let failure = |engine: &FakeEngine| {
            let state = engine.lock();
            state.torrents[&id(1)].failure.clone()
        };
        engine
            .set_desired_state(&id(1), DesiredState::Started)
            .await
            .unwrap();
        assert!(
            failure(&engine).is_some(),
            "starting again keeps the failure"
        );
        assert!(matches!(
            engine
                .open_reader(&id(1), FileIndex(0), ByteRange::new(0, 1).unwrap())
                .await,
            Err(EngineError::NotStarted)
        ));
        engine
            .set_desired_state(&id(1), DesiredState::Paused)
            .await
            .unwrap();
        assert_eq!(
            engine.status(&id(1)).await.unwrap().failure,
            Some(Failure {
                detail: "A piece could not be written.".into()
            })
        );
        engine
            .set_desired_state(&id(1), DesiredState::Started)
            .await
            .unwrap();
        assert_eq!(engine.status(&id(1)).await.unwrap().failure, None);
        assert_eq!(engine.desired_state(&id(1)), Some(DesiredState::Started));
    }

    #[tokio::test]
    async fn readers_serve_generated_content() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::multi_boundary();
        engine
            .add(&id(1), &file(&spec), DesiredState::Started)
            .await
            .unwrap();
        let size = spec.files()[3].size_bytes;
        let range = ByteRange::new(1_000, size).unwrap();
        let bytes = read(
            engine
                .open_reader(&id(1), FileIndex(3), range)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bytes.len() as u64, range.len_bytes());
        assert_eq!(
            generator::first_mismatch(spec.file_seed(3), 1_000, &bytes),
            None
        );

        let empty = ByteRange::new(size, size).unwrap();
        assert!(
            read(
                engine
                    .open_reader(&id(1), FileIndex(3), empty)
                    .await
                    .unwrap()
            )
            .await
            .is_empty()
        );
        assert!(matches!(
            engine
                .open_reader(&id(1), FileIndex(3), ByteRange::new(0, size + 1).unwrap())
                .await,
            Err(EngineError::RangeOutOfBounds)
        ));
        assert!(matches!(
            engine
                .open_reader(&id(1), FileIndex(5), ByteRange::new(0, 1).unwrap())
                .await,
            Err(EngineError::UnknownFile)
        ));
        engine
            .set_desired_state(&id(1), DesiredState::Paused)
            .await
            .unwrap();
        assert!(matches!(
            engine
                .open_reader(&id(1), FileIndex(0), ByteRange::new(0, 1).unwrap())
                .await,
            Err(EngineError::NotStarted)
        ));
    }

    #[tokio::test]
    async fn padding_files_read_as_zeros() {
        let engine = FakeEngine::with_catalog();
        let bytes = catalog::hybrid().hybrid_metainfo().bytes;
        engine
            .add(&id(1), &Source::Metainfo(bytes), DesiredState::Started)
            .await
            .unwrap();
        let reported = engine.status(&id(1)).await.unwrap().metadata.unwrap();
        let index = reported.files.iter().position(|file| file.padding).unwrap();
        let size = reported.files[index].size_bytes;
        let range = ByteRange::new(0, size).unwrap();
        let bytes = read(
            engine
                .open_reader(&id(1), FileIndex(index), range)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bytes, vec![0; size as usize]);
    }

    #[tokio::test]
    async fn readiness_gates_every_operation() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::single_small();
        engine
            .add(&id(1), &file(&spec), DesiredState::Started)
            .await
            .unwrap();
        let retry_after = Some(Duration::from_secs(5));
        engine.set_readiness(Readiness::Unavailable { retry_after });
        assert!(!engine.readiness().is_ready());
        let unavailable = |result: Result<(), EngineError>| matches!(result, Err(EngineError::Unavailable { retry_after: r }) if r == retry_after);
        assert!(unavailable(engine.inspect(&file(&spec)).await.map(drop)));
        assert!(unavailable(
            engine
                .add(&id(2), &file(&spec), DesiredState::Started)
                .await
        ));
        assert!(unavailable(engine.status(&id(1)).await.map(drop)));
        assert!(unavailable(
            engine.set_desired_state(&id(1), DesiredState::Paused).await
        ));
        assert!(unavailable(
            engine.torrent_statistics(&id(1)).await.map(drop)
        ));
        assert!(unavailable(engine.cache_statistics().await.map(drop)));
        assert!(unavailable(engine.engine_statistics().await.map(drop)));
        assert!(unavailable(
            engine
                .open_reader(&id(1), FileIndex(0), ByteRange::new(0, 1).unwrap())
                .await
                .map(drop)
        ));
        assert!(unavailable(engine.remove(&id(1)).await));

        engine.set_readiness(Readiness::Ready);
        engine.remove(&id(1)).await.unwrap();
        assert!(matches!(
            engine.remove(&id(1)).await,
            Err(EngineError::UnknownTorrent)
        ));
        assert_eq!(engine.desired_state(&id(1)), None);
    }

    #[tokio::test]
    async fn injected_faults_fail_every_operation() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::single_small();
        engine
            .add(&id(1), &file(&spec), DesiredState::Started)
            .await
            .unwrap();
        engine.inject_fault(Some("disk on fire"));
        assert!(engine.readiness().is_ready(), "a failing engine is ready");
        let internal = |result: Result<(), EngineError>| match result {
            Err(EngineError::Internal(source)) => source.to_string() == "disk on fire",
            _ => false,
        };
        assert!(internal(engine.inspect(&file(&spec)).await.map(drop)));
        assert!(internal(engine.status(&id(1)).await.map(drop)));
        assert!(internal(engine.cache_statistics().await.map(drop)));
        assert!(internal(engine.engine_statistics().await.map(drop)));
        assert!(internal(
            engine
                .open_reader(&id(1), FileIndex(0), ByteRange::new(0, 1).unwrap())
                .await
                .map(drop)
        ));
        assert!(internal(engine.remove(&id(1)).await));

        engine.inject_fault(None);
        engine.remove(&id(1)).await.unwrap();
    }

    #[tokio::test]
    async fn statistics_are_scripted() {
        let engine = FakeEngine::with_catalog();
        engine
            .add(
                &id(1),
                &file(&catalog::single_small()),
                DesiredState::Started,
            )
            .await
            .unwrap();
        assert_eq!(
            engine.torrent_statistics(&id(1)).await.unwrap(),
            TorrentStatistics::default()
        );
        let statistics = TorrentStatistics {
            downloaded_bytes: 536_870_912,
            download_rate_bytes_per_second: 4_194_304,
            peer_count: 12,
            completion_ratio: Ratio::new(0.5),
            ..TorrentStatistics::default()
        };
        engine
            .set_torrent_statistics(&id(1), statistics.clone())
            .unwrap();
        assert_eq!(engine.torrent_statistics(&id(1)).await.unwrap(), statistics);

        let cache = CacheStatistics {
            capacity_bytes: 268_435_456,
            usage_bytes: 201_326_592,
            resident_bytes: 187_432_960,
            pinned_bytes: 33_554_432,
            eviction_count: 140,
        };
        engine.set_cache_statistics(cache);
        assert_eq!(engine.cache_statistics().await.unwrap(), cache);

        let totals = EngineStatistics {
            active_reader_count: 1,
            downloaded_bytes: 1024,
            ..EngineStatistics::default()
        };
        engine.set_engine_statistics(totals.clone());
        assert_eq!(engine.engine_statistics().await.unwrap(), totals);
        assert!(matches!(
            engine.set_torrent_statistics(&id(2), statistics),
            Err(EngineError::UnknownTorrent)
        ));
    }

    #[tokio::test]
    async fn storage_checks_precede_duplicate_id_detection() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::oversized_piece();
        engine.add_fixture(&spec);
        let source = file(&spec);
        engine
            .apply_settings(&Settings {
                cache_capacity_bytes: 8 << 20,
                ..Settings::DEFAULT
            })
            .unwrap();
        assert_eq!(
            engine.inspect(&source).await.unwrap().piece_length,
            Some(spec.piece_length)
        );
        engine
            .add_in(&id(1), &source, DesiredState::Paused, StorageMode::Disk)
            .await
            .unwrap();
        assert!(matches!(
            engine.add(&id(1), &source, DesiredState::Started).await,
            Err(EngineError::Rejected(SourceRejection::Unsupported { .. }))
        ));
        assert_eq!(engine.storage_mode(&id(1)), Some(StorageMode::Disk));

        // Only the memory torrent still needs a new disk directory.
        let small = file(&catalog::single_small());
        engine
            .add(&id(2), &small, DesiredState::Paused)
            .await
            .unwrap();
        engine.set_disk_free_bytes(1);
        engine
            .check_storage_mode(&id(1), StorageMode::Disk)
            .await
            .unwrap();
        assert!(matches!(
            engine
                .add_in(&id(2), &small, DesiredState::Started, StorageMode::Disk)
                .await,
            Err(EngineError::InsufficientStorage { .. })
        ));
        assert_eq!(engine.storage_mode(&id(2)), Some(StorageMode::Memory));
        assert!(matches!(
            engine
                .add_in(&id(1), &source, DesiredState::Started, StorageMode::Disk)
                .await,
            Err(EngineError::DuplicateTorrent)
        ));
    }

    #[tokio::test]
    async fn adding_a_taken_id_fails() {
        let engine = FakeEngine::with_catalog();
        let spec = catalog::single_small();
        engine
            .add(&id(1), &file(&spec), DesiredState::Started)
            .await
            .unwrap();
        assert!(matches!(
            engine
                .add(&id(1), &magnet(&spec), DesiredState::Started)
                .await,
            Err(EngineError::DuplicateTorrent)
        ));
    }
}
