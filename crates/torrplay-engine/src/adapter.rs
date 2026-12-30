// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! [`LibrqbitEngine`], the [`Engine`] facade over librqbit.
//!
//! Torrents are added paused with their scheduler as the piece selector.
//! The adapter binds the scheduler to the piece cache or disk storage and
//! waits for the initial check before starting the torrent. Disk torrents
//! can upload. Each torrent bounds its request window and drops peers that
//! stop delivering after the piece wait bound (fork patch P6).
//!
//! A magnet torrent's metadata is retrieved by a task the adapter owns:
//! librqbit adds the torrent only once its metadata has arrived. Pausing
//! cancels the task and starting runs it again, and a retrieval that fails,
//! for example without any known peer, is retried with a growing delay, so a
//! lack of peers never fails the torrent. Retrieved metadata whose pieces are
//! longer than the cache capacity fails a memory torrent, as ADR 5 decides.
//!
//! The cache capacity changes with settings. A torrent's piece length is
//! checked against the capacity in effect once its storage is registered
//! with the cache, which refuses to shrink below a registered piece length,
//! so a concurrent shrink and addition can never leave a torrent whose
//! pieces exceed the capacity.
//!
//! [`Playback`] tracks active and idle readers across all torrents. Memory
//! readers share the global readahead budget, and each disk torrent divides
//! a separate budget among its readers. A reader becomes idle when its
//! stream ends and can continue on the next stream of the same file.
//! Pausing, failing, or deleting a torrent closes its scheduler, which
//! cancels its streams and releases its readers. A memory write failure or
//! a runtime disk read or write failure also ends preloads. After the
//! storage reports a disk failure, the adapter pauses the engine handle
//! asynchronously to stop its peer activity.
//!
//! librqbit's error text can quote tracker URLs or internal state, so it is
//! logged redacted and never becomes a failure detail.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::SeekFrom;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, ListenerMode, ListenerOptions, ManagedTorrent,
    PeerConnectionOptions, Session, SessionOptions, TorrentStats, TorrentStatsState,
};
use tokio::io::AsyncSeekExt;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use torrplay_core::engine::{
    ByteRange, CacheStatistics, ConnectionOutcomes, DhtState, Engine, EngineError,
    EngineStatistics, HashChecks, Inspection, InspectionCapacity, PeerConnections, PieceMap, Ratio,
    Source, SourceRejection, TorrentStatistics, TorrentStatus,
};
use torrplay_core::id::{InfoHashV1, PreloadId, TorrentId};
use torrplay_core::lifecycle::{DesiredState, Failure, Readiness, StorageMode};
use torrplay_core::metadata::{FileIndex, ReportedMetadata};
use torrplay_core::preload::{PreloadRequest, PreloadStatus, TorrentTransferStatistics};
use torrplay_core::redact::redact;
use torrplay_core::settings::Settings;
use torrplay_core::telemetry::PieceWaitRecorder;

use crate::cache::TorrentKey;
use crate::cache::{CacheError, PieceCache};
use crate::disk::{self, DiskFiles, DiskRefusal, DiskStorageFactory, bitfield};
use crate::evictor::Evictor;
use crate::inspect;
use crate::playback::{
    IDLE_READER_LIMIT_DEFAULT, IDLE_READER_TIMEOUT_DEFAULT, Playback, PlaybackConfig,
    READAHEAD_RAMP_BYTES_DEFAULT, Reaper, TORRENT_IDLE_READER_LIMIT_DEFAULT,
};
use crate::preload::{PreloadTimer, Preloads};
use crate::reader::RangeReader;
use crate::scheduler::{OpenError, TorrentScheduler};
use crate::storage::{CachedTorrent, Layout, MemoryStorageFactory};

const MIB: u64 = 1024 * 1024;

/// The default cache capacity, as ADR 5's milestone 4 defaults fix it.
pub const CACHE_CAPACITY_BYTES_DEFAULT: u64 = 256 * MIB;

/// The default piece wait bound.
pub const PIECE_WAIT_TIMEOUT_DEFAULT: Duration = Duration::from_secs(60);

/// The default request window, in blocks per peer.
pub const REQUEST_WINDOW_BLOCKS_DEFAULT: usize = 32;

/// The default number of peers one torrent connects to at a time, connecting
/// ones included, as Go TorrPlay's engine keeps about 50 established
/// connections per torrent. Each peer holds a socket and some memory, and a
/// stream rarely needs more than a few dozen good peers; librqbit's default
/// of 128 let a few busy torrents exhaust the 256 open files a macOS
/// terminal allows.
pub const TORRENT_PEER_LIMIT_DEFAULT: usize = 50;

/// The default interval between keep-alive messages to an idle peer. It is
/// shorter than any peer's idle timeout we know of: librqbit drops a peer
/// that sends nothing for 10 seconds, so a torrent without readers would
/// otherwise lose its peers and make its next stream wait for a reconnect.
pub const PEER_KEEP_ALIVE_INTERVAL_DEFAULT: Duration = Duration::from_secs(5);

/// The default time a peer may send nothing before it is dropped. It is
/// longer than the two-minute keep-alive interval BEP 3 suggests, which
/// librqbit and other clients use, so idle peers are kept.
pub const PEER_READ_TIMEOUT_DEFAULT: Duration = Duration::from_secs(150);

/// The default peer listen port, as ADR 2's network configuration fixes it.
pub const PEER_PORT_DEFAULT: u16 = 4240;

/// The first delay before a failed metadata retrieval runs again; it
/// doubles up to [`RETRIEVAL_DELAY_MAX`].
const FIRST_RETRIEVAL_DELAY: Duration = Duration::from_secs(1);

/// The longest delay between metadata retrieval attempts.
const RETRIEVAL_DELAY_MAX: Duration = Duration::from_secs(60);

/// How long a move to memory can wait for already discarded piece buffers.
const SEED_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// The public detail for a torrent's runtime storage or engine failure.
const ENGINE_FAILURE: &str = "The torrent engine stopped the torrent after an error.";

/// How the engine reaches peers.
#[derive(Clone, Debug)]
pub struct NetworkConfig {
    /// The address the peer listener binds.
    pub listen: SocketAddr,
    /// Whether DHT finds peers when the engine starts;
    /// [`Engine::set_dht`] changes it. Its state is never persisted.
    pub dht: bool,
    /// The nodes the DHT bootstraps from, or `None` for librqbit's public
    /// routers.
    pub dht_bootstrap: Option<Vec<String>>,
    /// Whether the engine contacts source trackers and configured additional trackers.
    pub trackers: bool,
    /// Operator-configured trackers for torrents with verified public metadata.
    pub additional_trackers: HashSet<url::Url>,
    /// Peers every torrent connects to, besides those DHT and trackers
    /// find. Tests use it to reach local seeders.
    pub initial_peers: Vec<SocketAddr>,
}

impl NetworkConfig {
    /// ADR 2's network configuration: TCP on port 4240 on every interface,
    /// with DHT and trackers on.
    pub fn public() -> Self {
        Self {
            listen: (std::net::Ipv6Addr::UNSPECIFIED, PEER_PORT_DEFAULT).into(),
            dht: true,
            dht_bootstrap: None,
            trackers: true,
            additional_trackers: HashSet::new(),
            initial_peers: Vec::new(),
        }
    }

    /// An ephemeral loopback port without DHT or trackers, reaching only
    /// `peers`, for tests that must never touch a public swarm. A DHT
    /// turned on later bootstraps from no node.
    pub fn isolated(peers: Vec<SocketAddr>) -> Self {
        Self {
            listen: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            dht: false,
            dht_bootstrap: Some(Vec::new()),
            trackers: false,
            additional_trackers: HashSet::new(),
            initial_peers: peers,
        }
    }
}

/// Process-wide engine counters carried between successive engine sessions.
#[derive(Debug, Default)]
pub struct EngineTotals {
    previous: Mutex<Counters>,
    waits: PieceWaitRecorder,
}

struct Measurements {
    session: Arc<Session>,
    cache: Arc<PieceCache>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Counters {
    downloaded: u64,
    uploaded: u64,
    connections: PeerConnections,
    checks: HashChecks,
    evictions: u64,
}

impl EngineTotals {
    /// Keep the guard for the lifetime of one backend run. Drop it before
    /// constructing a replacement, even when graceful shutdown times out.
    pub fn new_engine(&self, config: EngineConfig) -> (Arc<LibrqbitEngine>, impl Drop + '_) {
        let guard = EngineRun {
            totals: self,
            session: Arc::default(),
        };
        let previous = *self.previous.lock().unwrap_or_else(PoisonError::into_inner);
        let engine = LibrqbitEngine::create(
            config,
            previous,
            Arc::downgrade(&guard.session),
            Arc::new(self.waits.new_session()),
        );
        (engine, guard)
    }
}

// The service can time out before it reaches Engine::shutdown or during
// session teardown. Keep the counters accessible independently of Phase.
struct EngineRun<'a> {
    totals: &'a EngineTotals,
    session: Arc<OnceLock<Measurements>>,
}

impl Drop for EngineRun<'_> {
    fn drop(&mut self) {
        if let Some(run) = self.session.get() {
            let evictions = run.cache.evictions();
            let mut totals = self
                .totals
                .previous
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *totals = totals.snapshot(&run.session).totals;
            totals.evictions = totals.evictions.saturating_add(evictions);
        }
    }
}

// Rates and live peers belong only to the current session.
struct SessionSample {
    totals: Counters,
    peer_count: u64,
    download_rate_bytes_per_second: u64,
    upload_rate_bytes_per_second: u64,
}

impl Counters {
    fn snapshot(self, session: &Session) -> SessionSample {
        let stats = session.stats_snapshot();
        // librqbit does not export the snapshot types.
        macro_rules! outcomes {
            ($family:ident) => {{
                let current = stats.connections.$family;
                let prior = self.connections.$family;
                ConnectionOutcomes {
                    succeeded: prior
                        .succeeded
                        .saturating_add(current.v4.successes)
                        .saturating_add(current.v6.successes),
                    failed: prior
                        .failed
                        .saturating_add(current.v4.errors)
                        .saturating_add(current.v6.errors),
                }
            }};
        }
        let totals = Self {
            downloaded: self.downloaded.saturating_add(stats.counters.fetched_bytes),
            uploaded: self.uploaded.saturating_add(stats.counters.uploaded_bytes),
            connections: PeerConnections {
                tcp: outcomes!(tcp),
                utp: outcomes!(utp),
                socks: outcomes!(socks),
            },
            checks: HashChecks {
                passed: self
                    .checks
                    .passed
                    .saturating_add(stats.counters.hash_checks_passed),
                failed: self
                    .checks
                    .failed
                    .saturating_add(stats.counters.hash_checks_failed),
            },
            evictions: self.evictions,
        };
        SessionSample {
            totals,
            peer_count: u64::from(stats.peers.live),
            download_rate_bytes_per_second: stats.download_speed.as_bytes(),
            upload_rate_bytes_per_second: stats.upload_speed.as_bytes(),
        }
    }
}

/// The engine's configuration.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// Network interface approved by the mobile service for this session.
    pub bind_device: Option<String>,
    /// Restore registrations without starting peer traffic until the
    /// private service applies its first transfer policy.
    pub start_suspended: bool,
    /// Optional per-source allocation estimate before expanding metainfo paths.
    pub inspection_budget_bytes: Option<usize>,
    /// The global cache capacity.
    pub cache_capacity_bytes: u64,
    /// The readahead budget before subtracting memory preload pins.
    pub readahead_bytes: u64,
    /// The least a new reader, or one after a seek, reads ahead while it
    /// ramps up; zero gives every reader its share at once.
    pub readahead_ramp_bytes: u64,
    /// How long a read waits for missing piece data, and how long a peer
    /// may hold requests without delivering.
    pub piece_wait_timeout: Duration,
    /// How long a reader stays idle after its stream ends.
    pub idle_reader_timeout: Duration,
    /// The most idle readers one torrent keeps.
    pub torrent_idle_reader_limit: usize,
    /// The most idle readers all torrents keep together.
    pub idle_reader_limit: usize,
    /// The most chunk requests outstanding to one peer.
    pub request_window_blocks: usize,
    /// The most peers one torrent connects to at a time.
    pub torrent_peer_limit: usize,
    /// How often an idle peer is sent a keep-alive message.
    pub peer_keep_alive_interval: Duration,
    /// How long a peer may send nothing before it is dropped.
    pub peer_read_timeout: Duration,
    /// The session's folder. Memory storage writes nothing there.
    pub folder: PathBuf,
    /// Where torrents in disk storage keep their files, one directory per
    /// torrent named by its ID; ADR 9 gives TorrPlay every entry named like
    /// a torrent ID.
    pub download_dir: PathBuf,
    /// How the engine reaches peers.
    pub network: NetworkConfig,
}

impl EngineConfig {
    /// The milestone 4 defaults with `network`, using `folder` as the
    /// session's folder.
    pub fn new(folder: PathBuf, network: NetworkConfig) -> Self {
        Self {
            bind_device: None,
            start_suspended: false,
            inspection_budget_bytes: None,
            cache_capacity_bytes: CACHE_CAPACITY_BYTES_DEFAULT,
            readahead_bytes: CACHE_CAPACITY_BYTES_DEFAULT / 2,
            readahead_ramp_bytes: READAHEAD_RAMP_BYTES_DEFAULT,
            piece_wait_timeout: PIECE_WAIT_TIMEOUT_DEFAULT,
            idle_reader_timeout: IDLE_READER_TIMEOUT_DEFAULT,
            torrent_idle_reader_limit: TORRENT_IDLE_READER_LIMIT_DEFAULT,
            idle_reader_limit: IDLE_READER_LIMIT_DEFAULT,
            request_window_blocks: REQUEST_WINDOW_BLOCKS_DEFAULT,
            torrent_peer_limit: TORRENT_PEER_LIMIT_DEFAULT,
            peer_keep_alive_interval: PEER_KEEP_ALIVE_INTERVAL_DEFAULT,
            peer_read_timeout: PEER_READ_TIMEOUT_DEFAULT,
            download_dir: folder.join("downloads"),
            folder,
            network,
        }
    }

    /// Sets the cache capacity and a readahead budget of half of it.
    pub fn with_cache_capacity(mut self, capacity_bytes: u64) -> Self {
        self.cache_capacity_bytes = capacity_bytes;
        self.readahead_bytes = capacity_bytes / 2;
        self
    }
}

/// What the running engine holds.
struct Running {
    session: Arc<Session>,
    cache: Arc<PieceCache>,
    factory: MemoryStorageFactory,
    disk: DiskStorageFactory,
    playback: Arc<Playback>,
    evictor: Mutex<Option<Evictor>>,
    reaper: Mutex<Option<Reaper>>,
    preloads: Arc<Preloads>,
    preload_timer: Mutex<Option<PreloadTimer>>,
    disk_failures: mpsc::UnboundedSender<DiskFailure>,
    // Disk pause can block on I/O, so memory failure reporting runs separately.
    memory_failure_monitor: Mutex<Option<JoinHandle<()>>>,
    disk_failure_stop: CancellationToken,
    disk_failure_monitor: Mutex<Option<JoinHandle<()>>>,
}

enum Phase {
    Starting,
    Ready(Arc<Running>),
    Stopped,
}

/// A torrent in the session, with its pieces in the cache or on disk.
struct Live {
    handle: Arc<ManagedTorrent>,
    // Its pieces in the cache; `None` in disk storage.
    cached: Option<CachedTorrent>,
    // Its files; `None` in memory storage.
    files: Option<Arc<DiskFiles>>,
    scheduler: Arc<TorrentScheduler>,
}

// Only a cache constraint survives session removal. The store owns metainfo.
struct Deferred {
    _layout: crate::cache::MemoryAdmission,
    piece_count: u32,
}

// Never republish a closed scheduler. Keep the exact handle and the cache
// attachment until the session confirms removal.
struct PendingRemoval {
    handle: Arc<ManagedTorrent>,
    cached: Option<CachedTorrent>,
}

struct TorrentState {
    pending_removal: Option<PendingRemoval>,
    deferred: Option<Deferred>,
    handoff: Option<TorrentStatistics>,
    id: TorrentId,
    desired: DesiredState,
    storage_mode: StorageMode,
    metadata: Option<Arc<ReportedMetadata>>,
    // A failure the adapter decided, such as pieces longer than the cache.
    failure: Option<Failure>,
    // Whether librqbit's error was logged, so it is logged once.
    engine_error_logged: bool,
    live: Option<Live>,
    // Metainfo kept while a failed torrent is detached for restart.
    restart: Option<(Arc<[u8]>, u32)>,
    retrieval: Option<JoinHandle<()>>,
    // Transfers from earlier live states, which pausing ends.
    previously_downloaded_bytes: u64,
    previously_uploaded_bytes: u64,
}

// Readers must keep seeing the last live counters while librqbit pauses
// or replaces the handle. The operations lock serializes this with other handoffs.
struct TransferSnapshot<'a>(&'a Torrent);

impl Drop for TransferSnapshot<'_> {
    fn drop(&mut self) {
        self.0.state().handoff = None;
    }
}

// Retain this generation before detaching the handle, but read its final
// counters only once the session has stopped transferring data.
fn generation_totals(handle: &ManagedTorrent) -> impl FnOnce() -> (u64, u64) + use<> {
    let generation = handle.live();
    move || {
        generation.map_or((0, 0), |live| {
            let stats = live.stats_snapshot();
            (stats.fetched_bytes, stats.uploaded_bytes)
        })
    }
}

impl TorrentState {
    fn finish_generation(&mut self, (fetched, uploaded): (u64, u64)) {
        self.previously_downloaded_bytes += fetched;
        self.previously_uploaded_bytes += uploaded;
        if let Some(snapshot) = &self.handoff {
            self.previously_downloaded_bytes = self
                .previously_downloaded_bytes
                .max(snapshot.downloaded_bytes);
            self.previously_uploaded_bytes =
                self.previously_uploaded_bytes.max(snapshot.uploaded_bytes);
        }
    }

    fn transfer_statistics(&self) -> TorrentStatistics {
        let mut statistics = TorrentStatistics {
            completion_ratio: self.deferred.as_ref().and_then(|_| Ratio::new(0.0)),
            pieces: self.deferred.as_ref().map(|d| {
                let len = bitfield::bitfield_bytes(d.piece_count);
                PieceMap {
                    piece_count: d.piece_count,
                    verified: vec![0; len],
                    partial: vec![0; len],
                }
            }),
            downloaded_bytes: self.previously_downloaded_bytes,
            uploaded_bytes: self.previously_uploaded_bytes,
            ..TorrentStatistics::default()
        };
        if let Some(live) = &self.live {
            let stats = live.handle.stats();
            if stats.total_bytes > 0 && self.metadata.is_some() {
                statistics.completion_ratio =
                    Ratio::new(stats.progress_bytes as f64 / stats.total_bytes as f64);
            }
            if let Some(live_stats) = stats.live {
                let fetched = live_stats.snapshot.fetched_bytes;
                statistics.downloaded_bytes += match &live.cached {
                    Some(cached) if cached.has_failed() => cached.failed_downloads(fetched),
                    _ => fetched,
                };
                statistics.uploaded_bytes += live_stats.snapshot.uploaded_bytes;
                statistics.upload_rate_bytes_per_second = live_stats.upload_speed.as_bytes();
                statistics.download_rate_bytes_per_second = live_stats.download_speed.as_bytes();
                statistics.peer_count = u64::from(live_stats.snapshot.peer_stats.live);
            } else if matches!(stats.state, TorrentStatsState::Error)
                && let Some(cached) = &live.cached
            {
                statistics.downloaded_bytes += cached.failed_downloads(0);
            }
        }
        statistics
    }

    fn statistics(&self) -> Result<TorrentStatistics, EngineError> {
        if let Some(snapshot) = &self.handoff {
            return Ok(snapshot.clone());
        }
        let mut statistics = self.transfer_statistics();
        if self.metadata.is_some()
            && let Some(live) = &self.live
            && let Some(layout) = live.scheduler.layout()
        {
            statistics.pieces = piece_map(&live.handle, &layout);
            statistics.readers = live
                .scheduler
                .reader_statistics(&layout)
                .map_err(internal)?;
        }
        Ok(statistics)
    }

    fn disk_registration(&self) -> bool {
        self.storage_mode == StorageMode::Disk
            && self.live.as_ref().is_none_or(|live| live.files.is_some())
    }

    fn publish_live(&mut self, live: Live, running: &Running) {
        if let Some(files) = &live.files {
            let disk_failures = running.disk_failures.clone();
            let failure = DiskFailure {
                id: self.id.clone(),
                files: Arc::downgrade(files),
            };
            files.report_failure_with(move || {
                let _ = disk_failures.send(failure);
            });
        }
        if let Some(cached) = &live.cached {
            cached.track_downloads(&live.handle);
        }
        self.live = Some(live);
    }
}

/// A report for one disk storage instance, even if the torrent ID is reused.
struct DiskFailure {
    id: TorrentId,
    files: Weak<DiskFiles>,
}

/// One torrent the engine holds.
struct Torrent {
    info_hash: InfoHashV1,
    magnet_uri: Option<String>,
    // A canceled magnet can still have a tracker driver shutting down
    // before librqbit has created a managed torrent.
    retrieval_workers: tokio_util::task::TaskTracker,
    // Its directory in the download directory, in disk storage.
    directory: PathBuf,
    // Serializes operations on the torrent; held across awaits.
    operations: tokio::sync::Mutex<()>,
    state: Mutex<TorrentState>,
}

impl Torrent {
    fn state(&self) -> MutexGuard<'_, TorrentState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn torrent_transfer_statistics(&self) -> TorrentTransferStatistics {
        let state = self.state();
        if let Some(snapshot) = &state.handoff {
            return TorrentTransferStatistics {
                peer_count: snapshot.peer_count,
                download_rate_bytes_per_second: snapshot.download_rate_bytes_per_second,
            };
        }
        let Some(live) = state.live.as_ref().and_then(|l| l.handle.live()) else {
            return TorrentTransferStatistics::default();
        };
        let peers = live.stats_snapshot().peer_stats;
        TorrentTransferStatistics {
            peer_count: u64::from(peers.live),
            download_rate_bytes_per_second: live.down_speed_estimator().bps(),
        }
    }
}

/// Address-free, process-local peer table samples. Column names are shared
/// across the rows to fit alongside the other counters in 8 KiB of metadata.
#[derive(serde::Serialize)]
pub struct PeerTableDiagnostics {
    columns: [&'static str; 18],
    rows: Vec<[u64; 18]>,
    registered: usize,
    truncated: bool,
}

#[derive(Default)]
struct Torrents {
    all: HashMap<TorrentId, Arc<Torrent>>,
    // Keep the diagnostic sample bounded even when the library contains
    // thousands of deferred entries. Paused registrations still count.
    registered: BTreeSet<TorrentId>,
    // The Android service can temporarily restrict a live session without
    // changing a saved configuration or deleting any registration.
    restriction: Option<Vec<Weak<Torrent>>>,
    // During library restore, keep new mutations fenced but let already
    // staged handles join the target policy, even after their resume pass.
    restoring_library: bool,
    suspended: HashMap<TorrentId, Weak<Torrent>>,
    disk_only: bool,
    allowed_disk: HashSet<String>,
    initialized: bool,
}

enum GraceStart {
    Playback,
    Promotion,
}

impl Torrents {
    fn remove(&mut self, id: &TorrentId) {
        self.suspended.remove(id);
        self.registered.remove(id);
        self.all.remove(id);
    }
}

// One backend-owned mutation at a time. Dropping the HTTP future releases
// the waiter, but the next revision (or shutdown) must join the same task.
#[derive(Default)]
struct PolicyLane {
    job: JoinSet<Result<(), EngineError>>,
    failed: bool,
}

impl PolicyLane {
    async fn join(&mut self) -> Result<(), EngineError> {
        if let Some(result) = self.job.join_next().await {
            let result = result.map_err(internal).and_then(|result| result);
            self.failed = result.is_err();
            return result;
        }
        if self.failed {
            return Err(internal(anyhow::anyhow!(
                "transfer policy requires backend restart"
            )));
        }
        Ok(())
    }
}

/// The [`Engine`] facade over librqbit for memory and disk storage.
pub struct LibrqbitEngine {
    previous: Counters,
    measurements: Weak<OnceLock<Measurements>>,
    // The engine itself, for the retrieval tasks it spawns.
    this: Weak<LibrqbitEngine>,
    #[cfg(test)]
    fail_memory_removal: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_initialization: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    resume_started: Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>,
    #[cfg(test)]
    pause_completed: Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>,
    #[cfg(test)]
    hold_disk_open: Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>,
    #[cfg(test)]
    hold_magnet: Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>,
    #[cfg(test)]
    fail_disk_add: Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>,
    config: EngineConfig,
    admission: Option<Arc<librqbit_core::spawn_utils::NetworkGate>>,
    /// The configuration's values that settings change while the engine
    /// runs.
    tunables: Mutex<Tunables>,
    phase: Mutex<Phase>,
    inspection_lane: Arc<tokio::sync::Semaphore>,
    // A rollback must see either the old policy or the fully applied one,
    // including the resume pass. Acquire before individual torrent lanes.
    policy_lane: tokio::sync::Mutex<PolicyLane>,
    transfer_policy: tokio::sync::Mutex<()>,
    disk_changes: tokio::sync::Notify,
    torrents: Mutex<Torrents>,
    // Whether disk torrents start from their resume bitfields; not after an
    // unclean shutdown, when a bitfield may be newer than its data.
    trust_bitfields: std::sync::atomic::AtomicBool,
    /// Requested DHT setting. The lock serializes startup and runtime changes
    /// even when the listener is unavailable.
    dht_requested: tokio::sync::Mutex<bool>,
    additional_trackers: Mutex<HashSet<url::Url>>,
    /// Every reader's waits for missing pieces.
    piece_waits: Arc<PieceWaitRecorder>,
}

/// The values [`Engine::apply_settings`] changes.
#[derive(Clone, Copy, Debug)]
struct Tunables {
    piece_wait_timeout: Duration,
    idle_reader_timeout: Duration,
    torrent_idle_reader_limit: usize,
    idle_reader_limit: usize,
    torrent_peer_limit: usize,
    cache_capacity_bytes: u64,
    readahead_bytes: u64,
    background_downloads_enabled: bool,
}

/// Why a torrent did not join the session.
enum AddFailure {
    /// Its storage cannot hold it: in memory, pieces longer than the cache
    /// capacity in effect; on disk, files that do not map to file names.
    /// The detail names the cause.
    Unsupported(String),
    /// Its files need more free space than their filesystem has.
    InsufficientStorage {
        needed_bytes: u64,
        available_bytes: u64,
    },
    /// librqbit or the cache failed.
    Engine(anyhow::Error),
}

impl AddFailure {
    /// The failure for `error` from adding a torrent, which names a disk
    /// refusal when a magnet URI's storage opened only once its metadata
    /// arrived.
    fn from_engine(error: anyhow::Error) -> Self {
        if error.is::<inspect::InspectionLimit>() {
            return Self::Unsupported(inspect::InspectionLimit.to_string());
        }
        match error.downcast_ref::<DiskRefusal>() {
            Some(DiskRefusal::Unmappable(paths)) => Self::Unsupported(paths.to_string()),
            Some(&DiskRefusal::InsufficientStorage {
                needed_bytes,
                available_bytes,
            }) => Self::InsufficientStorage {
                needed_bytes,
                available_bytes,
            },
            Some(DiskRefusal::Io(_)) | None => Self::Engine(error),
        }
    }

    /// The error for an addition the API requested.
    fn into_engine_error(self) -> EngineError {
        match self {
            Self::Unsupported(detail) => SourceRejection::Unsupported { detail }.into(),
            Self::InsufficientStorage {
                needed_bytes,
                available_bytes,
            } => EngineError::InsufficientStorage {
                needed_bytes,
                available_bytes,
            },
            Self::Engine(error) => internal(error),
        }
    }

    /// The failure detail of a torrent that cannot continue, for a magnet
    /// URI whose metadata showed its storage cannot hold it.
    fn detail(&self) -> Option<String> {
        match self {
            Self::Unsupported(detail) => Some(detail.clone()),
            Self::InsufficientStorage {
                needed_bytes,
                available_bytes,
            } => Some(format!(
                "The torrent's files need {needed_bytes} bytes, and the download directory has {available_bytes} free."
            )),
            Self::Engine(_) => None,
        }
    }
}

/// Which of `handle`'s pieces are held and arriving, or `None` until its first
/// check has finished. It looks at every piece not held, which is bounded by
/// the torrent's size and only done when a client asks.
fn piece_map(handle: &ManagedTorrent, layout: &Layout) -> Option<PieceMap> {
    let verified = handle.have_pieces().ok()?;
    let piece_count = layout.lengths.total_pieces();
    let held = |piece: u32| {
        verified
            .get((piece / 8) as usize)
            .is_some_and(|byte| byte & (0x80 >> (piece % 8)) != 0)
    };
    let missing: Vec<u32> = (0..piece_count).filter(|&piece| !held(piece)).collect();
    let received = handle.received_piece_bytes(&missing).ok()?;
    let mut partial = vec![0; verified.len()];
    for (&piece, &bytes) in missing.iter().zip(&received) {
        if bytes > 0
            && let Some(byte) = partial.get_mut((piece / 8) as usize)
        {
            *byte |= 0x80 >> (piece % 8);
        }
    }
    Some(PieceMap {
        piece_count,
        verified,
        partial,
    })
}

/// Loads the recorded bitfield or supplies an all-zero bitfield for a new
/// directory. Returns `None` when existing files need a full check.
fn initial_pieces(directory: &Path, piece_count: u32) -> anyhow::Result<Option<Vec<u8>>> {
    if let Some(bits) = bitfield::load(&bitfield::path_for(directory), piece_count)? {
        return Ok(Some(bits));
    }
    Ok((!directory.exists()).then(|| vec![0; bitfield::bitfield_bytes(piece_count)]))
}

async fn delete_registration(running: &Running, id: usize) -> anyhow::Result<()> {
    let session = running.session.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(session.delete(TorrentIdOrHash::Id(id), false))
    })
    .await?
}

/// Deletes a disk torrent's directory and resume bitfield. What it cannot
/// delete, such as a file another process holds open on Windows, is left
/// for the startup sweep.
async fn delete_disk_data(directory: PathBuf) {
    let deleted = tokio::task::spawn_blocking(move || {
        let bitfield = bitfield::path_for(&directory);
        for result in [
            std::fs::remove_dir_all(&directory),
            std::fs::remove_file(&bitfield),
        ] {
            match result {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })
    .await;
    match deleted {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::error!(%error, "a deleted torrent's data could not be deleted"),
        Err(error) => tracing::error!(%error, "deleting a torrent's data panicked"),
    }
}

/// The DHT's configuration: an ephemeral routing table, since torrents
/// persist in the store and the DHT bootstraps within seconds.
fn dht_config(network: &NetworkConfig) -> librqbit::DhtSessionConfig {
    librqbit::DhtSessionConfig {
        bootstrap_addrs: network.dht_bootstrap.clone(),
        persistence: None,
        ..Default::default()
    }
}

fn internal(error: impl Into<anyhow::Error>) -> EngineError {
    let error: anyhow::Error = error.into();
    EngineError::Internal(error.into())
}

impl LibrqbitEngine {
    /// Creates an engine that reports itself unavailable until
    /// [`start`](Self::start) has finished.
    pub fn new(config: EngineConfig) -> Arc<Self> {
        Self::create(config, Counters::default(), Weak::new(), Arc::default())
    }

    fn create(
        config: EngineConfig,
        previous: Counters,
        measurements: Weak<OnceLock<Measurements>>,
        piece_waits: Arc<PieceWaitRecorder>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            previous,
            measurements,
            this: this.clone(),
            #[cfg(test)]
            fail_memory_removal: Default::default(),
            #[cfg(test)]
            fail_initialization: Default::default(),
            #[cfg(test)]
            resume_started: Default::default(),
            #[cfg(test)]
            pause_completed: Default::default(),
            #[cfg(test)]
            hold_disk_open: Default::default(),
            #[cfg(test)]
            hold_magnet: Default::default(),
            #[cfg(test)]
            fail_disk_add: Default::default(),
            tunables: Mutex::new(Tunables {
                piece_wait_timeout: config.piece_wait_timeout,
                idle_reader_timeout: config.idle_reader_timeout,
                torrent_idle_reader_limit: config.torrent_idle_reader_limit,
                idle_reader_limit: config.idle_reader_limit,
                torrent_peer_limit: config.torrent_peer_limit,
                cache_capacity_bytes: config.cache_capacity_bytes,
                readahead_bytes: config.readahead_bytes,
                background_downloads_enabled: true,
            }),
            phase: Mutex::new(Phase::Starting),
            inspection_lane: Arc::new(tokio::sync::Semaphore::new(1)),
            policy_lane: Default::default(),
            transfer_policy: Default::default(),
            disk_changes: Default::default(),
            torrents: Mutex::default(),
            trust_bitfields: std::sync::atomic::AtomicBool::new(true),
            admission: config.start_suspended.then(Arc::default),
            dht_requested: tokio::sync::Mutex::new(config.network.dht),
            additional_trackers: Mutex::new(config.network.additional_trackers.clone()),
            piece_waits,
            config,
        })
    }

    /// The DHT's local address while it runs.
    pub fn dht_address(&self) -> Option<SocketAddr> {
        match &*self.lock_phase() {
            Phase::Ready(running) => running.session.get_dht().map(|dht| dht.listen_addr()),
            Phase::Starting | Phase::Stopped => None,
        }
    }

    /// Starts the session, the piece cache, and its evictor.
    pub async fn start(&self) -> anyhow::Result<()> {
        let network = &self.config.network;
        // Held until the session exists, so set_dht waits for it.
        let dht_requested = self.dht_requested.lock().await;
        let options = SessionOptions {
            network_gate: self.admission.clone(),
            // Share the maximum encoded size of a single admissible source
            // across concurrent peers, including separate magnet lookups.
            peer_info_buffer_bytes: self
                .config
                .inspection_budget_bytes
                .map(|limit| limit / inspect::ENCODED_BYTE_COST),
            peer_info_check: self.config.inspection_budget_bytes.map(|limit| {
                Arc::new(move |bytes: &[u8]| inspect::peer_info(bytes, limit).map_err(Into::into))
                    as _
            }),
            dht: (*dht_requested && self.admission.is_none()).then(|| dht_config(network)),
            bind_device_name: self.config.bind_device.clone(),
            disable_trackers: !network.trackers,
            disable_local_service_discovery: true,
            fastresume: false,
            persistence: None,
            ipv4_only: network.listen.is_ipv4(),
            listen: (!cfg!(target_os = "android") && self.admission.is_none()).then_some(
                ListenerOptions {
                    mode: ListenerMode::TcpOnly,
                    listen_addr: network.listen,
                    enable_upnp_port_forwarding: false,
                    ipv4_only: network.listen.is_ipv4(),
                    ..Default::default()
                },
            ),
            ..Default::default()
        };
        let session = Session::new_with_opts(self.config.folder.clone(), options).await?;
        // The bound session can still use outbound TCP and HTTP trackers
        // when the device does not permit an isolated DHT socket.
        if self.admission.is_some()
            && *dht_requested
            && session.set_dht(Some(dht_config(network))).await.is_err()
        {
            tracing::warn!("DHT binding unavailable; keeping DHT disabled");
        }
        // Held until the engine is ready, so settings applied meanwhile
        // reach the cache and playback built here.
        let tunables = self.tunables.lock().unwrap_or_else(PoisonError::into_inner);
        let cache = PieceCache::new(tunables.cache_capacity_bytes);
        let playback = Playback::new(PlaybackConfig {
            readahead_bytes: tunables.readahead_bytes,
            readahead_ramp_bytes: self.config.readahead_ramp_bytes,
            idle_reader_timeout: tunables.idle_reader_timeout,
            torrent_idle_reader_limit: tunables.torrent_idle_reader_limit,
            idle_reader_limit: tunables.idle_reader_limit,
        });
        playback.set_background_downloads(tunables.background_downloads_enabled);
        playback.allow_service_downloads(!self.config.start_suspended);
        let preloads = Preloads::new(&playback, tunables.piece_wait_timeout);
        let (failures, failed) = mpsc::unbounded_channel();
        let (disk_failures, disk_failed) = mpsc::unbounded_channel();
        let disk_failure_stop = CancellationToken::new();
        let running = Arc::new(Running {
            factory: MemoryStorageFactory::new(cache.clone())
                .with_inspection_budget(self.config.inspection_budget_bytes)
                .with_failure_reports(failures),
            disk: DiskStorageFactory::new()
                .with_inspection_budget(self.config.inspection_budget_bytes),
            evictor: Mutex::new(Some(Evictor::spawn_with_fallback(
                cache.clone(),
                playback.clone(),
            ))),
            reaper: Mutex::new(Some(playback.spawn_reaper())),
            preload_timer: Mutex::new(Some(preloads.spawn_timer())),
            preloads,
            disk_failures,
            memory_failure_monitor: Mutex::new(Some(tokio::spawn(monitor_memory_failures(
                self.this.clone(),
                failed,
            )))),
            disk_failure_monitor: Mutex::new(Some(tokio::spawn(monitor_disk_failures(
                self.this.clone(),
                disk_failed,
                disk_failure_stop.clone(),
            )))),
            disk_failure_stop,
            playback,
            cache,
            session,
        });
        let trackers = self
            .additional_trackers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        running.session.set_trackers(trackers.clone());
        if let Some(slot) = self.measurements.upgrade() {
            slot.get_or_init(|| Measurements {
                session: running.session.clone(),
                cache: running.cache.clone(),
            });
        }
        *self.lock_phase() = Phase::Ready(running);
        drop(tunables);
        Ok(())
    }

    /// Stops the engine: it reports itself unavailable, cancels the streams
    /// still running and releases every reader, idle ones included, cancels
    /// metadata retrieval, stops the session, which closes every peer
    /// connection, and stops the engine's tasks, returning the first
    /// failure.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        if let Some(gate) = &self.admission {
            gate.close();
        }
        let mut lane = self.policy_lane.lock().await;
        let policy_result = lane.join().await;
        let running = match std::mem::replace(&mut *self.lock_phase(), Phase::Stopped) {
            Phase::Ready(running) => running,
            Phase::Starting | Phase::Stopped => return Ok(()),
        };
        drop(lane);
        // Own the evictor here so cancellation also stops its workers when
        // other references to the running engine outlive this future.
        let evictor = take(&running.evictor);
        let mut scheduler_error = None;
        let torrents: Vec<_> = self.lock_torrents().all.values().cloned().collect();
        for torrent in torrents {
            let (retrieval, scheduler) = {
                let mut state = torrent.state();
                (
                    state.retrieval.take(),
                    state.live.as_ref().map(|live| live.scheduler.clone()),
                )
            };
            if let Some(scheduler) = scheduler
                && let Err(error) = scheduler.close()
            {
                scheduler_error.get_or_insert(error);
            }
            if let Some(retrieval) = retrieval {
                retrieval.abort();
                let _ = retrieval.await;
            }
        }
        running.playback.release_idle_readers();
        if let Some(gate) = &self.admission {
            gate.wait_drained().await;
        }
        // Disk torrents' data and bitfields reach stable storage before the
        // application records a clean shutdown.
        tracing::info!("flushing the data of disk torrents");
        let flushed = self.flush_disk_data().await;
        running.disk_failure_stop.cancel();
        if let Some(monitor) = take(&running.memory_failure_monitor) {
            monitor.abort();
            let _ = monitor.await;
        }
        let disk_failures_stopped = match take(&running.disk_failure_monitor) {
            Some(monitor) => monitor.await,
            None => Ok(()),
        };
        tracing::info!("stopping the BitTorrent session");
        running.session.stop().await;
        tracing::info!("stopping the engine's tasks");
        let reaper = take(&running.reaper);
        let preload_timer = take(&running.preload_timer);
        let reaped = match reaper {
            Some(reaper) => reaper.shutdown().await,
            None => Ok(()),
        };
        let preloads_stopped = match preload_timer {
            Some(timer) => timer.shutdown().await,
            None => Ok(()),
        };
        let evicted = match evictor {
            Some(evictor) => evictor.shutdown().await,
            None => Ok(()),
        };
        if let Some(error) = scheduler_error {
            return Err(error);
        }
        reaped?;
        preloads_stopped?;
        evicted?;
        flushed?;
        disk_failures_stopped?;
        policy_result?;
        Ok(())
    }

    /// Makes every disk torrent's data and resume bitfield durable.
    async fn flush_disk_data(&self) -> anyhow::Result<()> {
        let files: Vec<Arc<DiskFiles>> = self
            .lock_torrents()
            .all
            .values()
            .filter_map(|torrent| torrent.state().live.as_ref()?.files.clone())
            .collect();
        use anyhow::Context as _;
        tokio::task::spawn_blocking(move || {
            for files in files {
                files.flush().context("flushing a disk torrent's data")?;
            }
            Ok(())
        })
        .await
        .context("flushing disk data panicked")?
    }

    /// Makes disk torrents added from now on check their data in full
    /// instead of starting from their resume bitfields, as after an unclean
    /// shutdown, which can leave a bitfield newer than the data it records.
    pub fn distrust_resume_bitfields(&self) {
        self.trust_bitfields
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Attempts to remove entries named like torrent IDs, with or without
    /// the resume bitfield's extension. Preserves entries for the torrents
    /// in `keep`. Returns the deleted paths on success or the first
    /// filesystem error. Run before adding torrents to the engine.
    pub fn sweep_download_dir(&self, keep: &HashSet<TorrentId>) -> std::io::Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(&self.config.download_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut deleted = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(id) = crate::disk::download_entry_torrent_id(&entry.file_name()) else {
                continue;
            };
            if keep.contains(&id) {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
            deleted.push(path);
        }
        Ok(deleted)
    }

    /// Cancels every stream in progress and releases every reader, idle
    /// ones included, as shutdown does once its drain period ends. Torrents
    /// open no readers afterward.
    pub fn cancel_streams(&self) -> anyhow::Result<()> {
        let torrents: Vec<_> = self.lock_torrents().all.values().cloned().collect();
        // A failed replan on one old torrent must not leave the others
        // serving data after a restore has committed.
        let mut outcome = Ok(());
        for torrent in torrents {
            let scheduler = torrent
                .state()
                .live
                .as_ref()
                .map(|live| live.scheduler.clone());
            if let Some(scheduler) = scheduler {
                outcome = outcome.and(scheduler.close());
            }
        }
        if let Ok(running) = self.running() {
            running.playback.release_idle_readers();
        }
        outcome
    }

    async fn start_from_grace(
        &self,
        id: &TorrentId,
        reason: GraceStart,
    ) -> Result<(), EngineError> {
        // The external player can be the first reader after a slow preload.
        // Authorize only its selected registration, never a different grace
        // torrent or a replacement that reused the same public ID.
        let _policy = self.transfer_policy.lock().await;
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        {
            let mut state = torrent.state();
            if state.failure.is_some()
                || Self::engine_failure(&mut state).is_some()
                || !state.live.as_ref().is_some_and(|live| {
                    matches!(live.handle.stats().state, TorrentStatsState::Paused)
                })
            {
                return Err(EngineError::NotStarted);
            }
        }
        {
            let mut torrents = self.lock_torrents();
            if !torrents
                .all
                .get(id)
                .is_some_and(|owner| Arc::ptr_eq(owner, &torrent))
            {
                return Err(EngineError::UnknownTorrent);
            }
            if torrents.restriction.as_ref().is_some_and(|selected| {
                !selected
                    .iter()
                    .any(|owner| owner.ptr_eq(&Arc::downgrade(&torrent)))
            }) {
                match reason {
                    GraceStart::Playback => return Err(EngineError::NotStarted),
                    GraceStart::Promotion => {
                        torrents
                            .suspended
                            .insert(id.clone(), Arc::downgrade(&torrent));
                        return Ok(());
                    }
                }
            }
        }
        self.change_state_locked(id, DesiredState::Started, &torrent, true)
            .await
    }

    async fn change_state_locked(
        &self,
        id: &TorrentId,
        desired_state: DesiredState,
        torrent: &Arc<Torrent>,
        service: bool,
    ) -> Result<(), EngineError> {
        let running = self.running()?;
        if !Arc::ptr_eq(torrent, &self.torrent(id)?) {
            return Err(EngineError::UnknownTorrent);
        }
        if !service {
            let mut torrents = self.lock_torrents();
            if desired_state == DesiredState::Started && torrents.restriction.is_some() {
                return Err(EngineError::NotStarted);
            }
            // An explicit pause takes ownership even if already suspended.
            let was_suspended = torrents.suspended.remove(id).is_some();
            drop(torrents);
            if was_suspended
                && desired_state == DesiredState::Paused
                && let Some(live) = torrent.state().live.as_ref()
            {
                live.scheduler.close().map_err(internal)?;
            }
        }
        if torrent.state().deferred.is_some() {
            torrent.state().desired = desired_state;
            return Ok(());
        }
        let previous = torrent.state().desired;
        if previous == desired_state {
            return Ok(());
        }
        match desired_state {
            DesiredState::Paused => {
                self.cancel_retrieval(&running, torrent).await?;
                let handle = {
                    let mut state = torrent.state();
                    state.desired = DesiredState::Paused;
                    // A failed memory torrent releases its cache storage
                    // when librqbit stops it.
                    let failed = Self::engine_failure(&mut state).is_some();
                    state.live.as_ref().map(|live| {
                        let totals = generation_totals(&live.handle);
                        // Service isolation stops peer work without discarding
                        // idle readers, their pins or their global pause.
                        let mut closed = if service && !failed {
                            Ok(())
                        } else {
                            live.scheduler.close()
                        };
                        if !failed && let Some(cached) = &live.cached {
                            closed = closed.and(cached.set_started(false).map_err(Into::into));
                        }
                        (
                            live.handle.clone(),
                            closed,
                            totals,
                            failed,
                            live.files.is_some(),
                        )
                    })
                };
                if let Some((handle, started, totals, failed, uses_disk)) = handle {
                    started.map_err(internal)?;
                    let _snapshot = {
                        let mut state = torrent.state();
                        state.handoff = Some(state.statistics()?);
                        TransferSnapshot(torrent)
                    };
                    // A reported disk failure can precede the engine pause.
                    // Ignore a pause error once a storage or engine failure
                    // has been recorded.
                    if failed && !uses_disk {
                        // The failed generation still belongs to this registration
                        // until restart, a storage change or removal detaches it.
                        return Ok(());
                    }
                    if !handle.is_paused()
                        && matches!(handle.stats().state, TorrentStatsState::Live)
                    {
                        let result = {
                            let session = running.session.clone();
                            let runtime = tokio::runtime::Handle::current();
                            tokio::task::spawn_blocking(move || {
                                runtime.block_on(session.pause(&handle))
                            })
                            .await
                            .map_err(internal)?
                        };
                        match result {
                            Ok(()) => {
                                #[cfg(test)]
                                self.hold_after_pause().await;
                                torrent.state().finish_generation(totals());
                            }
                            Err(error) if Self::engine_failure(&mut torrent.state()).is_none() => {
                                return Err(internal(error));
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
            DesiredState::Started => {
                let failed = {
                    let mut state = torrent.state();
                    state.restart.is_some() || Self::engine_failure(&mut state).is_some()
                };
                if failed {
                    // A failure can arrive while suspended. Only an explicit
                    // user start may replace the failed registration.
                    if service {
                        return Ok(());
                    }
                    self.restart_failed(&running, torrent).await?;
                    torrent.state().desired = DesiredState::Started;
                    return Ok(());
                }
                #[cfg(test)]
                if service {
                    self.hold_before_resume().await?;
                }
                let live = torrent.state().live.as_ref().map(|live| {
                    let reopened = live.scheduler.reopen();
                    (
                        live.handle.clone(),
                        reopened.and(match &live.cached {
                            Some(cached) => cached.set_started(true).map_err(Into::into),
                            None => Ok(()),
                        }),
                    )
                });
                let retrieve = live.is_none();
                if let Some((handle, started)) = live {
                    started.map_err(internal)?;
                    running.session.unpause(&handle).await.map_err(internal)?;
                    if let Some(cached) = torrent
                        .state()
                        .live
                        .as_ref()
                        .and_then(|live| live.cached.as_ref())
                    {
                        cached.track_downloads(&handle);
                    }
                }
                {
                    let mut state = torrent.state();
                    state.desired = DesiredState::Started;
                    state.failure = None;
                }
                if retrieve {
                    self.spawn_retrieval(torrent);
                }
            }
        }
        Ok(())
    }

    /// Inspect without touching the piece map, creating readers or waking
    /// deferred torrents. Return false once a disk download has completed.
    pub fn needs_disk_data(&self, id: &str) -> bool {
        let torrent = self.lock_torrents().all.get(id).cloned();
        torrent.is_some_and(|torrent| {
            let mut state = torrent.state();
            // A swap temporarily detaches the old handle. The handoff
            // snapshot is authoritative until commit or rollback.
            (state.disk_registration() || state.handoff.is_some())
                && state
                    .handoff
                    .as_ref()
                    .and_then(|s| s.completion_ratio)
                    .is_none_or(|ratio| ratio.get() < 1.0)
                && state.failure.is_none()
                // A BEP 53 selection can finish with zero selected bytes.
                // Check failure and completion on one per-file snapshot.
                && Self::live_stats(&mut state).is_ok_and(|live| live.is_none_or(|stats| !stats.finished))
        })
    }

    /// Wait on the current live handles only. A metadata result, failure or
    /// storage swap causes the caller to take a new snapshot and resubscribe.
    pub async fn disk_activity_changed(&self, admitted: &HashSet<String>) {
        let changed = self.disk_changes.notified();
        let entries: Vec<_> = {
            let torrents = self.lock_torrents();
            admitted
                .iter()
                .filter_map(|id| torrents.all.get(id.as_str()).cloned())
                .collect()
        };
        if entries.len() != admitted.len() {
            return;
        }
        let handles: Vec<_> = entries
            .iter()
            .filter_map(|entry| entry.state().live.as_ref().map(|live| live.handle.clone()))
            .collect();
        let mut waits: Vec<_> = handles
            .iter()
            .map(|handle| handle.wait_until_completed())
            .collect();
        tokio::select! {
            () = changed => (),
            () = std::future::poll_fn(|cx| {
                for wait in &mut waits {
                    if wait.as_mut().poll(cx).is_ready() {
                        return std::task::Poll::Ready(());
                    }
                }
                std::task::Poll::Pending
            }) => (),
        }
    }

    /// Aggregate rates without per-file or per-peer details.
    pub fn transfer_rates(&self) -> Result<(u64, u64), EngineError> {
        let stats = self.running()?.session.stats_snapshot();
        Ok((
            stats.download_speed.as_bytes(),
            stats.upload_speed.as_bytes(),
        ))
    }

    /// Install a cancellable resolver before opening a suspended session.
    pub fn set_network_resolver<F>(
        &self,
        resolve: impl Fn(String) -> F + Send + Sync + 'static,
    ) -> bool
    where
        F: std::future::Future<Output = std::io::Result<Vec<std::net::IpAddr>>> + Send + 'static,
    {
        self.admission
            .as_ref()
            .is_some_and(|gate| gate.set_resolver(resolve))
    }

    /// Close admission immediately, even when the async policy lane is busy.
    pub fn fence_network(&self) -> u64 {
        self.admission.as_ref().map_or(0, |gate| gate.close())
    }

    pub fn network_revision_current(&self, revision: u64) -> bool {
        self.admission
            .as_ref()
            .is_some_and(|gate| gate.current(revision))
    }

    /// Stage the new set behind a closed gate. No worker may use the
    /// snapshot until the application rechecks its saved intent.
    pub async fn prepare_downloads(
        &self,
        revision: u64,
        allowed: &HashSet<String>,
    ) -> Result<bool, EngineError> {
        self.prepare_policy(revision, None, Some(allowed), false)
            .await
    }

    /// Called synchronously during the application's final admission check.
    pub fn admit_downloads(&self, revision: u64, allowed: &HashSet<String>) -> bool {
        let Some(gate) = &self.admission else {
            return false;
        };
        if allowed.is_empty() {
            return gate.current(revision);
        }
        if !allowed.iter().all(|id| self.needs_disk_data(id)) {
            return false;
        }
        let settings = self.tunables.lock().unwrap_or_else(PoisonError::into_inner);
        let torrents = self.lock_torrents();
        settings.background_downloads_enabled
            && torrents.disk_only
            && torrents.allowed_disk == *allowed
            && !torrents
                .suspended
                .keys()
                .any(|id| allowed.contains(id.as_str()))
            && gate.open(revision)
    }

    /// Restore library handles or suspend them all behind a closed fence.
    pub async fn prepare_library(&self, revision: u64, restore: bool) -> Result<bool, EngineError> {
        self.prepare_policy(revision, None, None, restore).await
    }

    /// Publish the restored library under the caller's read admission lock.
    pub fn admit_library(&self, revision: u64) -> bool {
        self.admission
            .as_ref()
            .is_some_and(|gate| gate.open(revision))
    }

    #[cfg(test)]
    async fn apply_network_policy(
        &self,
        revision: u64,
        selected: Option<&str>,
        restore: bool,
    ) -> Result<bool, EngineError> {
        if let Some(id) = selected {
            let ids = HashSet::from([id.to_owned()]);
            return Ok(
                self.prepare_streams(revision, &ids).await? && self.admit_streams(revision, &ids)
            );
        }
        Ok(self.prepare_library(revision, restore).await?
            && (!restore || self.admit_library(revision)))
    }

    /// Stage only the registrations selected by pending content reads.
    pub async fn prepare_streams(
        &self,
        revision: u64,
        ids: &HashSet<String>,
    ) -> Result<bool, EngineError> {
        self.prepare_policy(revision, Some(ids), None, false).await
    }

    /// The caller holds the current reader set stable through admission.
    pub fn admit_streams(&self, revision: u64, ids: &HashSet<String>) -> bool {
        let Some(gate) = &self.admission else {
            return false;
        };
        let torrents = self.lock_torrents();
        let Some(owners) = &torrents.restriction else {
            return false;
        };
        !ids.is_empty()
            && ids.len() == owners.len()
            && ids.iter().all(|id| {
                torrents.all.iter().any(|(key, torrent)| {
                    key.as_str() == id
                        && owners
                            .iter()
                            .any(|owner| owner.ptr_eq(&Arc::downgrade(torrent)))
                })
            })
            && gate.open(revision)
    }

    async fn prepare_policy(
        &self,
        revision: u64,
        selected: Option<&HashSet<String>>,
        downloads: Option<&HashSet<String>>,
        restore: bool,
    ) -> Result<bool, EngineError> {
        let gate = self.admission.as_ref().ok_or(EngineError::NotStarted)?;
        gate.wait_drained().await;
        if !gate.current(revision) {
            return Ok(false);
        }
        Box::pin(self.apply_restriction(selected, downloads, restore, Some(revision))).await?;
        Ok(gate.current(revision))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn restrict_transfers(&self, selected: Option<&str>) -> Result<(), EngineError> {
        let ids = selected.map(|id| HashSet::from([id.to_owned()]));
        self.apply_restriction(ids.as_ref(), None, false, None)
            .await
    }

    #[cfg(test)]
    pub async fn restrict_to_downloads(
        &self,
        allowed: &HashSet<String>,
    ) -> Result<(), EngineError> {
        self.apply_restriction(None, Some(allowed), false, None)
            .await
    }

    pub async fn restore_transfers(&self) -> Result<(), EngineError> {
        Box::pin(self.apply_restriction(None, None, true, None)).await
    }

    // The service serializes revisions. Close admission first, pause all
    // excluded registrations, then resume only matching suspended owners.
    async fn apply_restriction(
        &self,
        selected: Option<&HashSet<String>>,
        downloads: Option<&HashSet<String>>,
        restore: bool,
        revision: Option<u64>,
    ) -> Result<(), EngineError> {
        let mut lane = self.policy_lane.lock().await;
        lane.join().await?;
        self.running()?;
        if let (Some(gate), Some(revision)) = (&self.admission, revision)
            && !gate.current(revision)
        {
            return Ok(());
        }
        let engine = self.this.upgrade().ok_or(EngineError::NotStarted)?;
        let selected = selected.cloned();
        let downloads = downloads.cloned();
        lane.job.spawn(async move {
            Box::pin(engine.commit_restriction(
                selected.as_ref(),
                downloads.as_ref(),
                restore,
                revision,
            ))
            .await
        });
        lane.join().await
    }

    async fn commit_restriction(
        &self,
        selected: Option<&HashSet<String>>,
        downloads: Option<&HashSet<String>>,
        restore: bool,
        revision: Option<u64>,
    ) -> Result<(), EngineError> {
        let running = self.running()?;
        let _policy = self.transfer_policy.lock().await;
        let (candidates, continuing_downloads) = {
            let mut torrents = self.lock_torrents();
            let continuing = downloads.is_some() && torrents.disk_only;
            let owners = torrents
                .all
                .iter()
                .filter(|(key, _)| selected.is_some_and(|ids| ids.contains(key.as_str())))
                .map(|(_, t)| Arc::downgrade(t))
                .collect();
            torrents.restoring_library = restore;
            torrents.restriction = Some(owners);
            torrents.initialized = true;
            torrents.disk_only = false;
            torrents.allowed_disk = downloads.cloned().unwrap_or_default();
            let candidates: Vec<_> = torrents
                .all
                .iter()
                .map(|(id, t)| (id.clone(), t.clone()))
                .collect();
            (candidates, continuing)
        };
        if !continuing_downloads {
            running.playback.allow_service_downloads(false);
        }
        let mut resume = Vec::new();
        for (id, torrent) in candidates {
            let _guard = torrent.operations.lock().await;
            if !self.torrent(&id).is_ok_and(|t| Arc::ptr_eq(&t, &torrent)) {
                continue;
            }
            let allowed = restore
                || selected.is_some_and(|ids| ids.contains(id.as_str()))
                || downloads.is_some_and(|set| {
                    set.contains(id.as_str()) && torrent.state().disk_registration()
                });
            if allowed {
                resume.push((id, torrent.clone()));
                continue;
            }
            let pause = {
                let mut state = torrent.state();
                state.desired == DesiredState::Started
                    && state.failure.is_none()
                    && state.deferred.is_none()
                    && state.restart.is_none()
                    && Self::engine_failure(&mut state).is_none()
            };
            if pause {
                self.change_state_locked(&id, DesiredState::Paused, &torrent, true)
                    .await?;
                self.lock_torrents()
                    .suspended
                    .insert(id, Arc::downgrade(&torrent));
            }
        }
        for (id, torrent) in resume {
            let _guard = torrent.operations.lock().await;
            if !self.torrent(&id).is_ok_and(|t| Arc::ptr_eq(&t, &torrent)) {
                continue;
            }
            if downloads.is_some() && !torrent.state().disk_registration() {
                continue;
            }
            if let (Some(gate), Some(revision)) = (&self.admission, revision)
                && !gate.current(revision)
            {
                return Ok(());
            }
            let suspended = self
                .lock_torrents()
                .suspended
                .get(&id)
                .is_some_and(|owner| owner.ptr_eq(&Arc::downgrade(&torrent)));
            if suspended {
                // Keep the service's claim until resume succeeds. The operation
                // lock excludes replacement and explicit pauses until we finish.
                if torrent.state().failure.is_none() {
                    self.change_state_locked(&id, DesiredState::Started, &torrent, true)
                        .await?;
                }
                self.lock_torrents().suspended.remove(&id);
            }
        }
        {
            let mut torrents = self.lock_torrents();
            if restore {
                torrents.restoring_library = false;
                torrents.restriction = None;
            }
            torrents.disk_only = downloads.is_some();
        }
        running
            .playback
            .allow_service_downloads(restore || downloads.is_some());
        Ok(())
    }

    /// The readers across torrents, once started: their counts and the
    /// active playback signal background work waits on.
    pub fn playback(&self) -> Option<Arc<Playback>> {
        match &*self.lock_phase() {
            Phase::Ready(running) => Some(running.playback.clone()),
            Phase::Starting | Phase::Stopped => None,
        }
    }

    /// Makes every later storage write of the torrent with ID `id` fail, as
    /// LIF-06's injected storage failure does. It takes the ID as text, as
    /// tests read it from API responses.
    #[cfg(feature = "faults")]
    pub fn fail_storage_writes(&self, id: &str) -> Result<(), EngineError> {
        let torrent = self
            .lock_torrents()
            .all
            .get(id)
            .cloned()
            .ok_or(EngineError::UnknownTorrent)?;
        let state = torrent.state();
        let cached = state
            .live
            .as_ref()
            .and_then(|live| live.cached.as_ref())
            .ok_or(EngineError::MetadataUnavailable)?;
        cached.fail_writes();
        Ok(())
    }

    /// The address the session's peer listener bound, once started.
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        match &*self.lock_phase() {
            Phase::Ready(running) => running.session.listen_addr(),
            Phase::Starting | Phase::Stopped => None,
        }
    }

    /// The download directory, where torrents in disk storage keep their
    /// files.
    pub fn download_dir(&self) -> &Path {
        &self.config.download_dir
    }

    /// The piece cache, once started, for tests that audit its accounting.
    pub fn cache(&self) -> Option<Arc<PieceCache>> {
        match &*self.lock_phase() {
            Phase::Ready(running) => Some(running.cache.clone()),
            Phase::Starting | Phase::Stopped => None,
        }
    }

    /// The cache for a diagnostic snapshot, without waiting for engine startup.
    pub fn diagnostic_cache(&self) -> Option<Arc<PieceCache>> {
        match &*self.phase.try_lock().ok()? {
            Phase::Ready(running) => Some(running.cache.clone()),
            Phase::Starting | Phase::Stopped => None,
        }
    }

    /// Copy a bounded set of references before inspecting individual tables.
    /// A busy registry or shard must never delay a heap capture.
    pub fn diagnostic_peer_tables(&self) -> Option<PeerTableDiagnostics> {
        const ROW_LIMIT: usize = 24;
        const CANDIDATE_LIMIT: usize = 128;
        let (registered, torrents) = {
            let registry = self.torrents.try_lock().ok()?;
            (
                registry.registered.len(),
                registry
                    .registered
                    .iter()
                    .take(CANDIDATE_LIMIT)
                    .filter_map(|id| registry.all.get(id).cloned())
                    .collect::<Vec<_>>(),
            )
        };
        let mut tables = PeerTableDiagnostics {
            columns: [
                "serial",
                "entries",
                "capacity",
                "queued",
                "connecting",
                "live",
                "dead",
                "not_needed",
                "dead_without_address",
                "not_needed_without_address",
                "queue_depth",
                "retry_waits",
                "inserted",
                "removed",
                "rejected_ipv6",
                "rejected_port_zero",
                "rejected_blocklist",
                "rejected_allowlist",
            ],
            registered,
            truncated: registered > CANDIDATE_LIMIT,
            rows: Vec::new(),
        };
        for torrent in torrents {
            let Ok(state) = torrent.state.try_lock() else {
                tables.truncated = true;
                continue;
            };
            let Some(live) = &state.live else {
                continue;
            };
            let handle = live.handle.clone();
            drop(state);
            let s = match handle.try_peer_table_stats() {
                librqbit::PeerTableSample::Live(stats) => stats,
                librqbit::PeerTableSample::Inactive => continue,
                librqbit::PeerTableSample::Busy => {
                    tables.truncated = true;
                    continue;
                }
            };
            if tables.rows.len() == ROW_LIMIT {
                tables.truncated = true;
                break;
            }
            tables.rows.push([
                s.serial.into(),
                s.entries as u64,
                s.capacity as u64,
                s.queued.into(),
                s.connecting.into(),
                s.live.into(),
                s.dead.into(),
                s.not_needed.into(),
                s.dead_without_address.into(),
                s.not_needed_without_address.into(),
                s.queue_depth.into(),
                s.retry_waits.into(),
                s.inserted.into(),
                s.removed.into(),
                s.rejected_ipv6.into(),
                s.rejected_port_zero.into(),
                s.rejected_blocklist.into(),
                s.rejected_allowlist.into(),
            ]);
        }
        tables.rows.sort_unstable_by_key(|row| row[0]);
        Some(tables)
    }

    fn tunables(&self) -> Tunables {
        *self.tunables.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_phase(&self) -> MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_torrents(&self) -> MutexGuard<'_, Torrents> {
        self.torrents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn running(&self) -> Result<Arc<Running>, EngineError> {
        match &*self.lock_phase() {
            Phase::Ready(running) => Ok(running.clone()),
            Phase::Starting | Phase::Stopped => Err(EngineError::Unavailable { retry_after: None }),
        }
    }

    /// Returns the torrent after checking that its metadata lists the file.
    fn torrent_with_file(
        &self,
        id: &TorrentId,
        file: FileIndex,
    ) -> Result<Arc<Torrent>, EngineError> {
        let torrent = self.torrent(id)?;
        let state = torrent.state();
        let metadata = state
            .metadata
            .as_ref()
            .ok_or(EngineError::MetadataUnavailable)?;
        metadata.files.get(file.0).ok_or(EngineError::UnknownFile)?;
        drop(state);
        Ok(torrent)
    }

    fn torrent(&self, id: &TorrentId) -> Result<Arc<Torrent>, EngineError> {
        self.lock_torrents()
            .all
            .get(id)
            .cloned()
            .ok_or(EngineError::UnknownTorrent)
    }

    /// The cache capacity in effect.
    fn capacity_bytes(&self) -> u64 {
        let cache = match &*self.lock_phase() {
            Phase::Ready(running) => Some(running.cache.clone()),
            Phase::Starting | Phase::Stopped => None,
        };
        cache
            .and_then(|cache| cache.capacity_bytes().ok())
            .unwrap_or_else(|| self.tunables().cache_capacity_bytes)
    }

    fn too_large(&self, piece_length: u32) -> Option<String> {
        let capacity = self.capacity_bytes();
        (u64::from(piece_length) > capacity).then(|| oversized_piece(piece_length, capacity))
    }

    /// Checks that a torrent file's torrent can use `storage_mode`, in
    /// `directory` for disk storage.
    fn check_storage(
        &self,
        inspected: &inspect::InspectedFile,
        storage_mode: StorageMode,
        directory: &Path,
    ) -> Result<(), EngineError> {
        match storage_mode {
            StorageMode::Memory => match self.too_large(inspected.piece_length) {
                Some(detail) => Err(SourceRejection::Unsupported { detail }.into()),
                None => Ok(()),
            },
            StorageMode::Disk => match disk::check(directory, &inspected.metadata) {
                Ok(()) => Ok(()),
                Err(DiskRefusal::Unmappable(paths)) => Err(SourceRejection::Unsupported {
                    detail: paths.to_string(),
                }
                .into()),
                Err(DiskRefusal::InsufficientStorage {
                    needed_bytes,
                    available_bytes,
                }) => Err(EngineError::InsufficientStorage {
                    needed_bytes,
                    available_bytes,
                }),
                Err(DiskRefusal::Io(error)) => Err(internal(error)),
            },
        }
    }

    /// The options that add a torrent with `scheduler`, in memory storage,
    /// or in disk storage starting from `initial_pieces`.
    fn add_options(
        &self,
        running: &Running,
        scheduler: &Arc<TorrentScheduler>,
        storage_mode: StorageMode,
        initial_pieces: Option<Vec<u8>>,
    ) -> AddTorrentOptions {
        let tunables = self.tunables();
        let disk = storage_mode == StorageMode::Disk;
        AddTorrentOptions {
            storage_factory: Some(if disk {
                running.disk.clone().into_boxed()
            } else {
                running.factory.clone().into_boxed()
            }),
            piece_selector: Some(scheduler.clone()),
            // ADR 3: only disk torrents upload, since memory evicts.
            // The engine fixes upload permission at registration time. A
            // mobile disk registration can outlive the visible activity.
            disable_upload: !disk || cfg!(target_os = "android"),
            initial_pieces,
            paused: true,
            overwrite: true,
            initial_peers: Some(self.config.network.initial_peers.clone()),
            peer_limit: Some(tunables.torrent_peer_limit),
            peer_opts: Some(PeerConnectionOptions {
                max_request_window: Some(self.config.request_window_blocks),
                request_stall_timeout: Some(tunables.piece_wait_timeout),
                keep_alive_interval: Some(self.config.peer_keep_alive_interval),
                read_write_timeout: Some(self.config.peer_read_timeout),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Adds `add` to the session, waits for its initial check, and starts it
    /// if `desired` is `Started`. Memory storage attaches to the cache and
    /// requires its pieces to fit the current cache capacity. A magnet URI
    /// waits for its metadata first.
    async fn add_to_session(
        &self,
        running: &Running,
        torrent: &Torrent,
        add: AddTorrent<'_>,
        desired: DesiredState,
        initial_pieces: Option<Vec<u8>>,
    ) -> Result<Live, AddFailure> {
        self.add_with_scheduler(running, torrent, add, desired, initial_pieces, None)
            .await
    }

    /// Adds a torrent as [`add_to_session`](Self::add_to_session) does, with
    /// `scheduler` and its readers when a transition keeps them.
    async fn add_with_scheduler(
        &self,
        running: &Running,
        torrent: &Torrent,
        add: AddTorrent<'_>,
        desired: DesiredState,
        initial_pieces: Option<Vec<u8>>,
        scheduler: Option<Arc<TorrentScheduler>>,
    ) -> Result<Live, AddFailure> {
        let storage_mode = torrent.state().storage_mode;
        #[cfg(test)]
        if let Some(entered) = take(&self.hold_magnet) {
            let (resume, wait) = tokio::sync::oneshot::channel();
            let _ = entered.send(resume);
            let _ = wait.await;
        }
        #[cfg(test)]
        if storage_mode == StorageMode::Disk
            && let Some(entered) = take(&self.fail_disk_add)
        {
            let (resume, wait) = tokio::sync::oneshot::channel();
            let _ = entered.send(resume);
            let _ = wait.await;
            return Err(AddFailure::Engine(anyhow::anyhow!("disk add interrupted")));
        }
        let live = self
            .join_session(
                running,
                torrent,
                add,
                storage_mode,
                initial_pieces,
                scheduler,
            )
            .await
            .map_err(AddFailure::from_engine)?;
        let piece_length = live
            .handle
            .with_metadata(|metadata| metadata.info.info().piece_length)
            .map_err(AddFailure::Engine)?;
        if storage_mode == StorageMode::Memory
            && let Some(detail) = self.too_large(piece_length)
        {
            self.delete_live(running, live)
                .await
                .map_err(AddFailure::Engine)?;
            return Err(AddFailure::Unsupported(detail));
        }
        let desired = self.admitted_state(torrent, storage_mode, desired);
        let started = match desired {
            // A storage swap can reuse a scheduler closed by the old
            // torrent's storage failure.
            DesiredState::Started => running
                .session
                .unpause(&live.handle)
                .await
                .and_then(|()| live.scheduler.reopen()),
            DesiredState::Paused => {
                // A policy fence can arrive during either half of a swap.
                // Only an explicit pause releases the shared scheduler's readers.
                let id = torrent.state().id.clone();
                let suspended = self
                    .lock_torrents()
                    .suspended
                    .get(&id)
                    .is_some_and(|owner| std::ptr::eq(owner.as_ptr(), torrent));
                let paused = if suspended {
                    Ok(())
                } else {
                    live.scheduler.close()
                };
                paused.and_then(|()| match &live.cached {
                    Some(cached) => cached.set_started(false).map_err(Into::into),
                    None => Ok(()),
                })
            }
        };
        started.map_err(AddFailure::Engine)?;
        Ok(live)
    }

    // A storage swap or deferred activation may have started before the
    // service narrowed admission. Check before starting either a metadata
    // lookup in the replacement mode or a staged handle.
    fn admitted_state(
        &self,
        torrent: &Torrent,
        storage_mode: StorageMode,
        desired: DesiredState,
    ) -> DesiredState {
        if desired == DesiredState::Started && self.admission.is_some() {
            let id = torrent.state().id.clone();
            let mut torrents = self.lock_torrents();
            if !torrents.restoring_library
                && torrents.restriction.as_ref().is_some_and(|owner| {
                    !owner
                        .iter()
                        .any(|entry| std::ptr::eq(entry.as_ptr(), torrent))
                        && !(storage_mode == StorageMode::Disk
                            && torrents.allowed_disk.contains(id.as_str()))
                })
            {
                if let Some(owner) = torrents.all.get(&id).map(Arc::downgrade) {
                    torrents.suspended.insert(id, owner);
                }
                drop(torrents);
                torrent.state().desired = DesiredState::Paused;
                DesiredState::Paused
            } else {
                desired
            }
        } else {
            desired
        }
    }

    /// Adds `add` to the session paused, in `storage_mode`, binds its
    /// scheduler, and waits for its initial check. A disk torrent's resume
    /// bitfield then records what the check found.
    async fn join_session(
        &self,
        running: &Running,
        torrent: &Torrent,
        add: AddTorrent<'_>,
        storage_mode: StorageMode,
        initial_pieces: Option<Vec<u8>>,
        scheduler: Option<Arc<TorrentScheduler>>,
    ) -> anyhow::Result<Live> {
        let info_hash = librqbit_core::hash_id::Id20::new(*torrent.info_hash.as_bytes());
        if storage_mode == StorageMode::Disk {
            running
                .disk
                .expect(info_hash, torrent.directory.clone(), initial_pieces.clone())?;
        }
        let scheduler = scheduler.unwrap_or_else(|| TorrentScheduler::new(&running.playback));
        let options = self.add_options(running, &scheduler, storage_mode, initial_pieces);
        let handle = running
            .session
            .add_torrent(add, Some(options))
            .await?
            .into_handle()
            .ok_or_else(|| anyhow::anyhow!("the session did not add the torrent"))?;
        let (cached, files): (_, Option<Arc<DiskFiles>>) = match storage_mode {
            StorageMode::Memory => {
                let cached = running.factory.attach(&handle)?;
                scheduler.bind(&cached, &handle)?;
                (Some(cached), None)
            }
            StorageMode::Disk => {
                let files = running
                    .disk
                    .take_opened(info_hash)?
                    .ok_or_else(|| anyhow::anyhow!("the torrent's disk storage did not open"))?;
                let layout = handle.with_metadata(|metadata| Layout::of(metadata))?;
                scheduler.bind_disk(layout, &handle)?;
                #[cfg(test)]
                if let Some(entered) = take(&self.hold_disk_open) {
                    let (resume, wait) = tokio::sync::oneshot::channel();
                    let _ = entered.send(resume);
                    let _ = wait.await;
                }
                (None, Some(files))
            }
        };
        if torrent.state().deferred.is_some() {
            #[cfg(test)]
            anyhow::ensure!(
                !self
                    .fail_initialization
                    .load(std::sync::atomic::Ordering::Relaxed),
                "initialization interrupted"
            );
            // A timed-out initialization has already published a handle.
            // Its caller retains the operations lock and settles that handle.
            tokio::time::timeout(Duration::from_secs(5), handle.wait_until_initialized()).await??;
        } else {
            handle.wait_until_initialized().await?;
        }
        if let Some(files) = &files {
            files.bitfield().replace(&handle.have_pieces()?)?;
            files.arm_failures();
        }
        Ok(Live {
            handle,
            cached,
            files,
            scheduler,
        })
    }

    /// Spawns metadata retrieval for a magnet torrent.
    fn spawn_retrieval(&self, torrent: &Arc<Torrent>) {
        let (Some(magnet_uri), Some(engine)) = (torrent.magnet_uri.clone(), self.this.upgrade())
        else {
            return;
        };
        let task_torrent = Arc::clone(torrent);
        let task =
            torrent
                .retrieval_workers
                .spawn(librqbit_core::spawn_utils::with_torrent_workers(
                    torrent.retrieval_workers.clone(),
                    async move {
                        engine.retrieve(&task_torrent, &magnet_uri).await;
                        engine.disk_changes.notify_one();
                    },
                ));
        torrent.state().retrieval = Some(task);
    }

    async fn retrieve(&self, torrent: &Torrent, magnet_uri: &str) {
        let mut delay = FIRST_RETRIEVAL_DELAY;
        loop {
            let Ok(running) = self.running() else {
                return;
            };
            let desired = torrent.state().desired;
            match self
                .add_to_session(
                    &running,
                    torrent,
                    AddTorrent::from_url(magnet_uri),
                    desired,
                    None,
                )
                .await
            {
                Ok(live) => {
                    self.retrieved(&running, torrent, live).await;
                    return;
                }
                Err(failure) if failure.detail().is_some() => {
                    // Peers would send the same metadata again.
                    torrent.state().failure = failure.detail().map(|detail| Failure { detail });
                    return;
                }
                Err(AddFailure::Unsupported(_) | AddFailure::InsufficientStorage { .. }) => return,
                Err(AddFailure::Engine(error)) => {
                    tracing::debug!(
                        error = %redact(&format!("{error:#}")),
                        "metadata retrieval failed; retrying"
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(RETRIEVAL_DELAY_MAX);
                }
            }
        }
    }

    /// Records a magnet torrent's retrieved metadata.
    async fn retrieved(&self, running: &Running, torrent: &Torrent, live: Live) {
        let checked = live
            .handle
            .with_metadata(|metadata| inspect::reported_metadata(&metadata.info));
        let metadata = match checked {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::error!(error = %redact(&format!("{error:#}")), "retrieved metadata is unreadable");
                let _ = self.delete_live(running, live).await;
                torrent.state().failure = Some(Failure {
                    detail: ENGINE_FAILURE.to_owned(),
                });
                return;
            }
        };
        let mut state = torrent.state();
        state.metadata = Some(Arc::new(metadata));
        state.publish_live(live, running);
    }

    async fn delete_live(&self, running: &Running, live: Live) -> anyhow::Result<()> {
        live.scheduler.close()?;
        self.leave_session(running, live).await
    }

    /// Deletes a live torrent from the session, detaching its cached pieces
    /// and closing its files, while keeping its scheduler and readers for a
    /// transition that adds it again.
    async fn leave_session(&self, running: &Running, live: Live) -> anyhow::Result<()> {
        let result = running
            .session
            .delete(TorrentIdOrHash::Id(live.handle.id()), false)
            .await;
        if let Some(cached) = &live.cached {
            cached.release()?;
        }
        result
    }

    /// Copies verified cache pieces into disk files, then adds the
    /// torrent again with those files. Readers wait during the swap.
    /// On failure, the adapter attempts to clean up disk files and
    /// preserve memory storage.
    async fn move_to_disk(
        &self,
        running: &Running,
        torrent: &Torrent,
        live: Live,
        metadata: &ReportedMetadata,
    ) -> Result<(), EngineError> {
        let failed = |detail: String| EngineError::TransitionFailed { detail };
        let (bytes, layout, pieces) = live
            .handle
            .with_metadata(|metadata| {
                (
                    metadata.torrent_bytes.to_vec(),
                    Layout::of(metadata),
                    metadata.lengths().total_pieces(),
                )
            })
            .map_err(internal)?;
        // The swap removes the registered layout before the disk add can
        // succeed. Keep its piece length admissible until rollback is over.
        let _rollback_layout = match running
            .cache
            .reserve_layout(layout.lengths.default_piece_length())
        {
            Ok(reservation) => reservation,
            Err(error) => {
                torrent.state().live = Some(live);
                return Err(failed(error.to_string()));
            }
        };
        let directory = torrent.directory.clone();
        let copied = match disk::check(&directory, metadata) {
            Err(refusal) => Err(anyhow::Error::new(refusal)),
            Ok(()) => {
                let cached = live
                    .cached
                    .as_ref()
                    .map(|cached| (cached.cache.clone(), cached.key));
                let metadata = metadata.clone();
                let directory = directory.clone();
                let layout = layout.clone();
                tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
                    let zeros = vec![0; bitfield::bitfield_bytes(pieces)];
                    let files = DiskFiles::open(&directory, &metadata, &zeros)?;
                    if let Some((cache, key)) = cached {
                        for piece in cache.verified_pieces(key)? {
                            let Some(length) = layout.piece_length(piece) else {
                                continue;
                            };
                            let mut buf = vec![0; length];
                            // Copy only pieces whose buffers are still
                            // verified when the read acquires them.
                            if cache.read_verified(key, piece, &mut buf).is_ok() {
                                files.write_piece(&layout, piece, &buf)?;
                            }
                        }
                    }
                    files.flush()?;
                    Ok(files.bitfield().bits())
                })
                .await
                .map_err(anyhow::Error::new)
                .and_then(|copied| copied)
            }
        };
        let bits = match copied {
            Ok(bits) => bits,
            Err(error) => {
                torrent.state().live = Some(live);
                delete_disk_data(directory).await;
                return Err(failed(format!(
                    "The torrent's files could not be prepared: {}",
                    redact(&format!("{error:#}"))
                )));
            }
        };
        self.swap(
            running,
            torrent,
            live,
            bytes,
            StorageMode::Disk,
            Some(bits),
            Some(directory),
        )
        .await
    }

    /// Stages verified pieces in scheduler priority order and adds the
    /// torrent again in memory storage. Readers wait during the swap.
    /// After a successful move, TorrPlay attempts to delete the disk
    /// directory and resume bitfield.
    async fn move_to_memory(
        &self,
        running: &Running,
        torrent: &Torrent,
        live: Live,
    ) -> Result<(), EngineError> {
        let (bytes, layout, piece_length, info_hash) = live
            .handle
            .with_metadata(|metadata| {
                (
                    metadata.torrent_bytes.to_vec(),
                    Layout::of(metadata),
                    metadata.info.info().piece_length,
                    live.handle.info_hash(),
                )
            })
            .map_err(internal)?;
        if let Some(detail) = self.too_large(piece_length) {
            torrent.state().live = Some(live);
            return Err(EngineError::TransitionFailed { detail });
        }
        let Some(files) = live.files.clone() else {
            torrent.state().live = Some(live);
            return Err(internal(anyhow::anyhow!("a disk torrent has no files")));
        };
        // Stage verified pieces in scheduler priority order up to the
        // configured readahead budget, before subtracting preload pins.
        let have = files.bitfield().bits();
        let budget = running.playback.readahead_bytes();
        let priorities = live.scheduler.priorities().map_err(internal)?;
        let seeded = {
            let files = files.clone();
            let layout = layout.clone();
            tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(u32, Vec<u8>)>> {
                let mut seeds = Vec::new();
                let mut bytes = 0;
                for piece in priorities {
                    let held = have
                        .get((piece / 8) as usize)
                        .is_some_and(|byte| byte & (0x80 >> (piece % 8)) != 0);
                    let Some(length) = layout.piece_length(piece) else {
                        continue;
                    };
                    if !held || bytes + length as u64 > budget {
                        continue;
                    }
                    let mut buf = vec![0; length];
                    files.read_piece(&layout, piece, &mut buf)?;
                    bytes += length as u64;
                    seeds.push((piece, buf));
                }
                Ok(seeds)
            })
            .await
            .map_err(anyhow::Error::new)
            .and_then(|seeds| seeds)
        };
        let seeds = match seeded {
            Ok(seeds) => seeds,
            Err(error) => {
                torrent.state().live = Some(live);
                return Err(EngineError::TransitionFailed {
                    detail: format!(
                        "The torrent's files could not be read: {}",
                        redact(&format!("{error:#}"))
                    ),
                });
            }
        };
        let mut bits = vec![0; files.bitfield().bits().len()];
        for (piece, _) in &seeds {
            bits[(*piece / 8) as usize] |= 0x80 >> (piece % 8);
        }
        let seed_bytes = seeds.iter().map(|(_, bytes)| bytes.len() as u64).sum();
        // Leave the disk torrent available while waiting. If the operation
        // is canceled, the live handle is still in its original state.
        torrent.state().live = Some(live);
        if !running
            .cache
            .wait_for_seed_room(seed_bytes, SEED_TEARDOWN_TIMEOUT)
            .await
            .map_err(internal)?
        {
            return Err(EngineError::TransitionFailed {
                detail: "The memory cache is still releasing discarded piece buffers.".into(),
            });
        }
        let live = torrent
            .state()
            .live
            .take()
            .ok_or_else(|| internal(anyhow::anyhow!("the disk torrent is no longer live")))?;
        if let Err(error) = running.factory.seed(info_hash, seeds) {
            torrent.state().live = Some(live);
            return Err(internal(error));
        }
        drop(files);
        let directory = torrent.directory.clone();
        let result = self
            .swap(
                running,
                torrent,
                live,
                bytes,
                StorageMode::Memory,
                Some(bits),
                None,
            )
            .await;
        // A failed move to memory keeps the torrent's files, and drops the
        // seeds a failed addition left unused.
        match &result {
            Ok(()) => delete_disk_data(directory).await,
            Err(_) => running
                .factory
                .seed(info_hash, Vec::new())
                .map_err(internal)?,
        }
        result
    }

    /// Deletes a live torrent from the session and adds it again from
    /// `bytes` in `storage_mode`, starting from `initial_pieces`, with its
    /// scheduler, whose readers wait meanwhile and then continue. If adding
    /// the torrent fails, rollback tries to add it in its previous storage
    /// mode and attempts to remove any staging directory in `discard`.
    /// The torrent fails if rollback cannot add it again.
    #[allow(clippy::too_many_arguments)]
    async fn swap(
        &self,
        running: &Running,
        torrent: &Torrent,
        live: Live,
        bytes: Vec<u8>,
        storage_mode: StorageMode,
        initial_pieces: Option<Vec<u8>>,
        discard: Option<PathBuf>,
    ) -> Result<(), EngineError> {
        let scheduler = live.scheduler.clone();
        let previous = torrent.state().storage_mode;
        let previous_bits = live.files.as_ref().map(|files| files.bitfield().bits());
        let desired = torrent.state().desired;
        scheduler.begin_swap().map_err(internal)?;
        let result = async {
            let totals = generation_totals(&live.handle);
            let removal = self.leave_session(running, live).await;
            torrent.state().finish_generation(totals());
            removal.map_err(|error| redact(&format!("{error:#}")))?;
            torrent.state().storage_mode = storage_mode;
            match self
                .add_with_scheduler(
                    running,
                    torrent,
                    AddTorrent::from_bytes(bytes.clone()),
                    desired,
                    initial_pieces,
                    Some(scheduler.clone()),
                )
                .await
            {
                Ok(added) => {
                    torrent.state().publish_live(added, running);
                    Ok(())
                }
                Err(failure) => {
                    let detail = failure
                        .detail()
                        .unwrap_or_else(|| "The engine could not add the torrent again.".into());
                    torrent.state().storage_mode = previous;
                    let restored = self
                        .add_with_scheduler(
                            running,
                            torrent,
                            AddTorrent::from_bytes(bytes.clone()),
                            desired,
                            previous_bits,
                            Some(scheduler.clone()),
                        )
                        .await;
                    match restored {
                        Ok(added) => torrent.state().publish_live(added, running),
                        Err(_) => {
                            let _ = scheduler.close();
                            torrent.state().failure = Some(Failure {
                                detail: format!(
                                    "The torrent could not return to {} storage.",
                                    previous.as_str()
                                ),
                            });
                        }
                    }
                    if let Some(directory) = discard {
                        delete_disk_data(directory).await;
                    }
                    Err(detail)
                }
            }
        }
        .await;
        scheduler.end_swap().map_err(internal)?;
        result.map_err(|detail| EngineError::TransitionFailed { detail })
    }

    /// Removes torrent `id` as [`Engine::remove`] does, deleting its disk
    /// data unless `keep_data`.
    async fn remove_keeping(&self, id: &TorrentId, keep_data: bool) -> Result<(), EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        self.finish_memory_removal(&running, &torrent).await?;
        self.cancel_retrieval(&running, &torrent).await?;
        let (live, storage_mode) = {
            let mut state = torrent.state();
            (state.live.take(), state.storage_mode)
        };
        running.preloads.remove_torrent(id);
        if let Some(live) = live {
            let result = async {
                live.scheduler.close()?;
                if running
                    .session
                    .get(TorrentIdOrHash::Id(live.handle.id()))
                    .is_some()
                {
                    delete_registration(&running, live.handle.id()).await?;
                }
                if let Some(cached) = &live.cached {
                    cached.release()?;
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                torrent.state().live = Some(live);
                return Err(internal(error));
            }
        }
        self.lock_torrents().remove(id);
        if storage_mode == StorageMode::Disk && !keep_data {
            delete_disk_data(torrent.directory.clone()).await;
        }
        Ok(())
    }

    /// Cancels a torrent's metadata retrieval and removes anything it added
    /// to the session but did not record.
    async fn cancel_retrieval(
        &self,
        running: &Running,
        torrent: &Torrent,
    ) -> Result<(), EngineError> {
        let retrieval = torrent.state().retrieval.take();
        if let Some(retrieval) = retrieval {
            retrieval.abort();
            let _ = retrieval.await;
        }
        // Abort and join the owner before waiting so it cannot start a
        // new transport after the tracker becomes empty.
        torrent.retrieval_workers.close();
        torrent.retrieval_workers.wait().await;
        if torrent.state().live.is_none()
            && let Some(orphan) =
                running
                    .session
                    .get(TorrentIdOrHash::Hash(librqbit_core::hash_id::Id20::new(
                        *torrent.info_hash.as_bytes(),
                    )))
        {
            delete_registration(running, orphan.id())
                .await
                .map_err(internal)?;
        }
        if torrent.state().live.is_none() {
            running
                .disk
                .discard_pending(librqbit_core::hash_id::Id20::new(
                    *torrent.info_hash.as_bytes(),
                ))
                .map_err(internal)?;
        }
        Ok(())
    }

    /// Reports a live torrent's storage failure or librqbit's error, which
    /// is logged once.
    fn engine_failure(state: &mut TorrentState) -> Option<Failure> {
        Self::live_stats(state).err()
    }

    fn live_stats(state: &mut TorrentState) -> Result<Option<TorrentStats>, Failure> {
        let Some(live) = state.live.as_ref() else {
            return Ok(None);
        };
        let failure = || Failure {
            detail: ENGINE_FAILURE.to_owned(),
        };
        if live.cached.as_ref().is_some_and(CachedTorrent::has_failed)
            || live.files.as_ref().is_some_and(|files| files.has_failed())
        {
            return Err(failure());
        }
        let stats = live.handle.stats();
        if !matches!(stats.state, TorrentStatsState::Error) {
            return Ok(Some(stats));
        }
        if !state.engine_error_logged {
            state.engine_error_logged = true;
            tracing::error!(
                error = %redact(stats.error.as_deref().unwrap_or("unknown")),
                "the torrent engine stopped a torrent"
            );
        }
        Err(failure())
    }

    /// Cancels playback after a failed write to the piece cache.
    fn memory_storage_failed(&self, key: TorrentKey) {
        let torrents: Vec<_> = self
            .lock_torrents()
            .all
            .iter()
            .map(|(id, torrent)| (id.clone(), torrent.clone()))
            .collect();
        let found = torrents.iter().find_map(|(id, torrent)| {
            let state = torrent.state();
            let live = state.live.as_ref()?;
            (live.cached.as_ref()?.key == key).then(|| (id.clone(), live.scheduler.clone()))
        });
        if let Some((id, scheduler)) = found
            && let Ok(running) = self.running()
        {
            Self::cancel_failed_playback(
                &running,
                &id,
                &scheduler,
                "The torrent's storage failed a write.",
            );
        }
    }

    #[cfg(test)]
    async fn hold_before_resume(&self) -> Result<(), EngineError> {
        let notify = self.resume_started.lock().unwrap().take();
        if let Some(notify) = notify {
            let (resume, wait) = tokio::sync::oneshot::channel();
            notify.send(resume).unwrap();
            // Dropping the release simulates a transient resume failure.
            wait.await.map_err(|_| EngineError::NotStarted)?;
        }
        Ok(())
    }

    #[cfg(test)]
    async fn hold_after_pause(&self) {
        let notify = self.pause_completed.lock().unwrap().take();
        if let Some(notify) = notify {
            let (resume, wait) = tokio::sync::oneshot::channel();
            notify.send(resume).unwrap();
            wait.await.unwrap();
        }
    }

    async fn disk_storage_failed(&self, failure: DiskFailure) {
        let (Ok(running), Ok(torrent)) = (self.running(), self.torrent(&failure.id)) else {
            return;
        };
        // Keep the report's reference weak so it cannot hold disk files
        // open while a removal or storage swap holds the operation lock.
        let _operations = torrent.operations.lock().await;
        let (handle, scheduler) = {
            let state = torrent.state();
            let Some(live) = state.live.as_ref().filter(|live| {
                live.files
                    .as_ref()
                    .is_some_and(|files| failure.files.ptr_eq(&Arc::downgrade(files)))
            }) else {
                return;
            };
            (live.handle.clone(), live.scheduler.clone())
        };
        self.disk_changes.notify_one();
        Self::cancel_failed_playback(
            &running,
            &failure.id,
            &scheduler,
            "The torrent's disk storage failed.",
        );
        // librqbit requeues a piece when storage completion fails. Stop
        // the live torrent here so it cannot keep requesting that piece.
        if handle.live().is_some() {
            let totals = generation_totals(&handle);
            let _snapshot = {
                let mut state = torrent.state();
                // Reader statistics may be unavailable after storage failure.
                state.handoff = Some(state.transfer_statistics());
                TransferSnapshot(&torrent)
            };
            match running.session.pause(&handle).await {
                Ok(()) => {
                    #[cfg(test)]
                    self.hold_after_pause().await;
                    torrent.state().finish_generation(totals());
                }
                Err(error) if matches!(handle.stats().state, TorrentStatsState::Live) => {
                    tracing::error!(error = %redact(&format!("{error:#}")), "pausing a failed disk torrent failed");
                }
                _ => {}
            }
        }
    }

    fn cancel_failed_playback(
        running: &Running,
        id: &TorrentId,
        scheduler: &TorrentScheduler,
        detail: &str,
    ) {
        running.preloads.fail_torrent(id, detail);
        tracing::error!("a torrent's storage failed; its streams are canceled");
        if let Err(error) = scheduler.close() {
            tracing::error!(error = %redact(&format!("{error:#}")), "canceling the streams failed");
        }
    }

    /// Adds a failed torrent again from its metainfo so memory storage
    /// reattaches to the cache and disk storage runs a full check.
    async fn restart_failed(
        &self,
        running: &Running,
        torrent: &Torrent,
    ) -> Result<(), EngineError> {
        let (bytes, piece_length, storage_mode) = {
            let state = torrent.state();
            let (bytes, piece_length) = if let Some((bytes, length)) = &state.restart {
                (Arc::clone(bytes), *length)
            } else {
                let live = state.live.as_ref().ok_or(EngineError::NotStarted)?;
                live.handle
                    .with_metadata(|metadata| {
                        (
                            Arc::from(metadata.torrent_bytes.as_ref()),
                            metadata.info.info().piece_length,
                        )
                    })
                    .map_err(internal)?
            };
            (bytes, piece_length, state.storage_mode)
        };
        // The failed torrent may already have lost its cache layout. Hold
        // the piece length until the replacement is attached.
        let _memory = if storage_mode == StorageMode::Memory {
            match self.reserve_memory(piece_length) {
                Ok(reservation) => Some(reservation),
                Err(EngineError::Rejected(SourceRejection::Unsupported { detail })) => {
                    torrent.state().failure = Some(Failure { detail });
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let live = {
            let mut state = torrent.state();
            state.restart = Some((Arc::clone(&bytes), piece_length));
            state.failure = Some(Failure {
                detail: ENGINE_FAILURE.to_owned(),
            });
            if state.live.is_some() {
                state.handoff = Some(state.transfer_statistics());
            }
            state.live.take()
        };
        if let Some(live) = live {
            let _snapshot = TransferSnapshot(torrent);
            let totals = generation_totals(&live.handle);
            let removal = self.delete_live(running, live).await;
            torrent.state().finish_generation(totals());
            removal.map_err(internal)?;
        } else {
            // A failed attempt may have joined before its attachment failed.
            self.cancel_retrieval(running, torrent).await?;
        }
        // A disk torrent checks its data in full, since a failed read or
        // write may have left it unlike its bitfield.
        let live = self
            .add_to_session(
                running,
                torrent,
                AddTorrent::from_bytes(bytes.to_vec()),
                DesiredState::Started,
                None,
            )
            .await
            .map_err(AddFailure::into_engine_error)?;
        let mut state = torrent.state();
        state.publish_live(live, running);
        state.restart = None;
        state.failure = None;
        state.engine_error_logged = false;
        Ok(())
    }
}

fn oversized_piece(piece_length: u32, capacity: u64) -> String {
    format!("The torrent's {piece_length}-byte pieces exceed the {capacity}-byte cache capacity.")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Registration {
    New,
    Restore,
    Deferred,
}

impl LibrqbitEngine {
    fn registration(running: &Running, torrent: &Torrent) -> Option<Arc<ManagedTorrent>> {
        running
            .session
            .get(TorrentIdOrHash::Hash(librqbit_core::hash_id::Id20::new(
                *torrent.info_hash.as_bytes(),
            )))
    }

    // The caller owns torrent.operations throughout deletion and settlement.
    async fn finish_memory_removal(
        &self,
        running: &Running,
        torrent: &Torrent,
    ) -> Result<(), EngineError> {
        let Some(handle) = torrent
            .state()
            .pending_removal
            .as_ref()
            .map(|pending| pending.handle.clone())
        else {
            return Ok(());
        };
        let totals = generation_totals(&handle);
        let mut result = Ok(());
        for delay in [0, 100, 500] {
            if delay != 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let Some(current) = Self::registration(running, torrent) else {
                break;
            };
            if !Arc::ptr_eq(&current, &handle) {
                break;
            }
            #[cfg(test)]
            if self
                .fail_memory_removal
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                break;
            }
            result = delete_registration(running, handle.id()).await;
            if Self::registration(running, torrent).is_none() {
                break;
            }
        }
        if Self::registration(running, torrent).is_some() {
            torrent.state().failure = Some(Failure {
                detail: ENGINE_FAILURE.to_owned(),
            });
            return Err(internal(
                result
                    .err()
                    .unwrap_or_else(|| anyhow::anyhow!("session removal incomplete")),
            ));
        }
        let mut state = torrent.state();
        let pending = state
            .pending_removal
            .take()
            .ok_or(EngineError::NotStarted)?;
        state.finish_generation(totals());
        state.handoff = None;
        state.failure = None;
        if let Some(cached) = pending.cached {
            cached.release().map_err(internal)?;
        }
        result.map_err(internal)
    }

    fn hold_layout(&self, piece_length: u32) -> Result<crate::cache::MemoryAdmission, EngineError> {
        self.running()?
            .cache
            .reserve_layout(piece_length)
            .map_err(|error| match error {
                CacheError::CapacityBelowPieceLength { capacity_bytes, .. } => {
                    SourceRejection::Unsupported {
                        detail: oversized_piece(piece_length, capacity_bytes),
                    }
                    .into()
                }
                error => internal(error),
            })
    }

    // Android inspection includes a structural pass before decoding. Admit
    // one owned input at a time, even if its caller drops the future.
    async fn inspect_file(&self, bytes: &[u8]) -> Result<inspect::InspectedFile, EngineError> {
        let Some(budget) = self.config.inspection_budget_bytes else {
            return Ok(inspect::inspect_file(bytes, None)?);
        };
        // Refuse oversized inputs before making the worker's owned copy.
        if bytes.len() > budget / inspect::ENCODED_BYTE_COST {
            return Err(SourceRejection::Unsupported {
                detail: InspectionCapacity::Memory.to_string(),
            }
            .into());
        }
        let permit = self
            .inspection_lane
            .clone()
            .acquire_owned()
            .await
            .map_err(internal)?;
        let bytes = bytes.to_owned();
        let inspected = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            inspect::inspect_file(&bytes, Some(budget))
        })
        .await
        .map_err(internal)??;
        Ok(inspected)
    }

    async fn register(
        &self,
        id: &TorrentId,
        source: &Source,
        desired_state: DesiredState,
        storage_mode: StorageMode,
        registration: Registration,
    ) -> Result<(), EngineError> {
        let deferred = registration == Registration::Deferred;
        let running = self.running()?;
        let directory = self.config.download_dir.join(id.as_str());
        let mut deferred_registration = None;
        let (info_hash, metadata, magnet_uri, initial) = match source {
            Source::Metainfo(bytes) => {
                let inspected = self.inspect_file(bytes).await?;
                self.check_storage(&inspected, storage_mode, &directory)?;
                if deferred {
                    deferred_registration = Some(Deferred {
                        _layout: self.hold_layout(inspected.piece_length)?,
                        piece_count: inspected.piece_count,
                    });
                }
                let initial = match storage_mode {
                    StorageMode::Memory => None,
                    StorageMode::Disk
                        if self
                            .trust_bitfields
                            .load(std::sync::atomic::Ordering::Acquire) =>
                    {
                        initial_pieces(&directory, inspected.piece_count).map_err(internal)?
                    }
                    // A new directory holds nothing; an existing one is
                    // checked in full.
                    StorageMode::Disk => (!directory.exists())
                        .then(|| vec![0; bitfield::bitfield_bytes(inspected.piece_count)]),
                };
                (
                    inspected.info_hash,
                    Some(Arc::new(inspected.metadata)),
                    None,
                    initial,
                )
            }
            Source::MagnetUri(uri) => (inspect::magnet_uri(uri)?, None, Some(uri.clone()), None),
        };
        let torrent = Arc::new(Torrent {
            retrieval_workers: tokio_util::task::TaskTracker::new(),
            info_hash,
            magnet_uri,
            directory,
            operations: tokio::sync::Mutex::new(()),
            state: Mutex::new(TorrentState {
                deferred: deferred_registration,
                pending_removal: None,
                handoff: None,
                id: id.clone(),
                desired: desired_state,
                storage_mode,
                metadata,
                failure: None,
                engine_error_logged: false,
                live: None,
                restart: None,
                retrieval: None,
                previously_downloaded_bytes: 0,
                previously_uploaded_bytes: 0,
            }),
        });
        // Join any in-flight policy transition before publishing a restored
        // handle. A later transition sees it and waits for its operation lock.
        let restoring = registration != Registration::New && self.config.start_suspended;
        let policy = if restoring {
            Some(self.transfer_policy.lock().await)
        } else {
            None
        };
        let _operations = torrent.operations.lock().await;
        let desired_state = {
            let mut torrents = self.lock_torrents();
            if torrents.restriction.is_some() && !restoring {
                return Err(EngineError::NotStarted);
            }
            if torrents.all.contains_key(id) {
                return Err(EngineError::DuplicateTorrent);
            }
            torrents.all.insert(id.clone(), Arc::clone(&torrent));
            if !deferred {
                torrents.registered.insert(id.clone());
            }
            if self.config.start_suspended
                && (!torrents.initialized || torrents.restriction.is_some())
                && !deferred
                && desired_state == DesiredState::Started
            {
                torrents
                    .suspended
                    .insert(id.clone(), Arc::downgrade(&torrent));
                DesiredState::Paused
            } else {
                desired_state
            }
        };
        drop(policy);
        torrent.state().desired = desired_state;
        if deferred {
            return Ok(());
        }
        match source {
            Source::Metainfo(bytes) => {
                match self
                    .add_to_session(
                        &running,
                        &torrent,
                        AddTorrent::from_bytes(bytes.clone()),
                        desired_state,
                        initial,
                    )
                    .await
                {
                    Ok(live) => torrent.state().publish_live(live, &running),
                    Err(failure) => {
                        self.lock_torrents().remove(id);
                        return Err(failure.into_engine_error());
                    }
                }
            }
            Source::MagnetUri(_) => {
                if desired_state == DesiredState::Started {
                    self.spawn_retrieval(&torrent);
                }
            }
        }
        Ok(())
    }

    async fn reader(
        &self,
        id: &TorrentId,
        file: FileIndex,
        range: ByteRange,
        internal_read: bool,
    ) -> Result<RangeReader, EngineError> {
        self.running()?;
        let torrent = self.torrent(id)?;
        let (handle, scheduler) = {
            let mut state = torrent.state();
            let metadata = state
                .metadata
                .clone()
                .ok_or(EngineError::MetadataUnavailable)?;
            if state.desired != DesiredState::Started
                || state.failure.is_some()
                || Self::engine_failure(&mut state).is_some()
            {
                return Err(EngineError::NotStarted);
            }
            let size_bytes = metadata
                .files
                .get(file.0)
                .ok_or(EngineError::UnknownFile)?
                .size_bytes;
            if range.end() > size_bytes {
                return Err(EngineError::RangeOutOfBounds);
            }
            let live = state.live.as_ref().ok_or(EngineError::NotStarted)?;
            (live.handle.clone(), live.scheduler.clone())
        };
        // A torrent without streams may have lost its peers, and librqbit
        // would reconnect them only after a backoff; this stream needs data
        // now.
        handle.reconnect_peers();
        let mut reader = match if internal_read {
            None
        } else {
            scheduler.take_idle(file.0, range.start())
        } {
            Some(reader) => reader,
            None => scheduler
                .open_reader(&handle, file.0, internal_read)
                .await
                .map_err(|error| match error {
                    OpenError::Closed => EngineError::NotStarted,
                    OpenError::Engine(error) => internal(error),
                })?,
        };
        reader
            .seek(SeekFrom::Start(range.start()))
            .await
            .map_err(internal)?;
        Ok(RangeReader::new(
            reader,
            range.len_bytes(),
            self.tunables().piece_wait_timeout,
            self.piece_waits.clone(),
        ))
    }
}

impl Engine for LibrqbitEngine {
    type Reader = RangeReader;

    fn set_additional_trackers(&self, trackers: &[String]) {
        if !self.config.network.additional_trackers.is_empty() {
            return;
        }
        let mut configured = self
            .additional_trackers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *configured = trackers
            .iter()
            .filter_map(|url| torrplay_core::settings::parse_additional_tracker(url))
            .collect();
        if let Phase::Ready(running) = &*self.lock_phase() {
            running.session.set_trackers(configured.clone());
        }
    }

    fn apply_settings(&self, settings: &Settings) -> Result<(), EngineError> {
        let (tunables, running, resized) = {
            let mut current = self.tunables.lock().unwrap_or_else(PoisonError::into_inner);
            let running = match &*self.lock_phase() {
                Phase::Ready(running) => Some(Arc::clone(running)),
                Phase::Starting | Phase::Stopped => None,
            };
            // An unchanged capacity keeps a readahead budget the
            // configuration set apart from it.
            let resized = settings.cache_capacity_bytes != current.cache_capacity_bytes;
            if resized && let Some(running) = &running {
                running
                    .cache
                    .set_capacity(settings.cache_capacity_bytes)
                    .map_err(|error| match error {
                        CacheError::CapacityBelowPieceLength {
                            piece_length_bytes, ..
                        } => EngineError::CapacityBelowPieceLength { piece_length_bytes },
                        error => internal(error),
                    })?;
            }
            *current = Tunables {
                piece_wait_timeout: settings.piece_wait_timeout,
                idle_reader_timeout: settings.idle_reader_timeout,
                torrent_idle_reader_limit: settings.torrent_idle_reader_limit,
                idle_reader_limit: settings.idle_reader_limit,
                torrent_peer_limit: settings.torrent_peer_limit,
                cache_capacity_bytes: settings.cache_capacity_bytes,
                readahead_bytes: if resized {
                    settings.cache_capacity_bytes / 2
                } else {
                    current.readahead_bytes
                },
                background_downloads_enabled: settings.background_downloads_enabled,
            };
            (*current, running, resized)
        };
        // A starting engine builds its cache and playback from the
        // tunables. Replanning takes scheduler locks, so it runs unlocked.
        if let Some(running) = running {
            running.playback.set_idle_limits(
                tunables.idle_reader_timeout,
                tunables.torrent_idle_reader_limit,
                tunables.idle_reader_limit,
            );
            if resized {
                running
                    .playback
                    .set_readahead_bytes(tunables.readahead_bytes);
            }
            running
                .playback
                .set_background_downloads(tunables.background_downloads_enabled);
            running
                .preloads
                .set_piece_wait_timeout(tunables.piece_wait_timeout);
        }
        Ok(())
    }

    fn readiness(&self) -> Readiness {
        match &*self.lock_phase() {
            Phase::Ready(_) => Readiness::Ready,
            Phase::Starting | Phase::Stopped => Readiness::Unavailable { retry_after: None },
        }
    }

    async fn replace_dht(&self, next: DhtState) -> Result<DhtState, EngineError> {
        let mut current = self.dht_requested.lock().await;
        let running = match &*self.lock_phase() {
            Phase::Ready(running) => Some(Arc::clone(running)),
            Phase::Starting | Phase::Stopped => None,
        };
        let enabled = next == DhtState::Enabled;
        let bound = running
            .as_ref()
            .is_some_and(|run| run.session.get_dht().is_some());
        let previous = if *current && !bound {
            DhtState::Deferred
        } else {
            DhtState::from(*current)
        };
        if let Some(running) = running
            && bound != enabled
        {
            running
                .session
                .set_dht(enabled.then(|| dht_config(&self.config.network)))
                .await
                .map_err(internal)?;
        }
        *current = next != DhtState::Disabled;
        Ok(previous)
    }

    fn inspect_offline(
        source: &Source,
        remaining: &mut usize,
    ) -> Result<Result<Inspection, EngineError>, InspectionCapacity> {
        inspect::offline(source, remaining)
    }

    async fn inspect(&self, source: &Source) -> Result<Inspection, EngineError> {
        self.running()?;
        if let Source::Metainfo(bytes) = source {
            return Ok(self.inspect_file(bytes).await?.into());
        }
        if let Some(mut remaining) = self.config.inspection_budget_bytes {
            return Self::inspect_offline(source, &mut remaining).unwrap_or_else(|limit| {
                Err(SourceRejection::Unsupported {
                    detail: limit.to_string(),
                }
                .into())
            });
        }
        inspect::source(source)
    }

    fn reserve_memory(&self, piece_length: u32) -> Result<impl Send, EngineError> {
        self.hold_layout(piece_length)
    }

    async fn add_in(
        &self,
        id: &TorrentId,
        source: &Source,
        desired_state: DesiredState,
        storage_mode: StorageMode,
    ) -> Result<(), EngineError> {
        self.register(id, source, desired_state, storage_mode, Registration::New)
            .await
    }

    async fn restore_in(
        &self,
        id: &TorrentId,
        source: &Source,
        desired_state: DesiredState,
        storage_mode: StorageMode,
    ) -> Result<(), EngineError> {
        self.register(
            id,
            source,
            desired_state,
            storage_mode,
            Registration::Restore,
        )
        .await
    }

    async fn defer_memory(&self, id: &TorrentId, source: &Source) -> Result<(), EngineError> {
        if !matches!(source, Source::Metainfo(_)) {
            return Err(EngineError::MetadataUnavailable);
        }
        self.register(
            id,
            source,
            DesiredState::Started,
            StorageMode::Memory,
            Registration::Deferred,
        )
        .await
    }

    fn is_deferred(&self, id: &TorrentId) -> bool {
        self.torrent(id).is_ok_and(|t| {
            let state = t.state();
            state.deferred.is_some() && (state.handoff.is_none() || state.failure.is_some())
        })
    }

    fn has_demand(&self, id: &TorrentId) -> bool {
        let Ok(running) = self.running() else {
            return true;
        };
        if running.preloads.has_demand(id) {
            return true;
        }
        self.torrent(id).is_ok_and(|t| {
            t.state()
                .live
                .as_ref()
                .is_some_and(|live| live.scheduler.has_playback_readers().unwrap_or(true))
        })
    }

    fn last_demand_end(&self, id: &TorrentId) -> Option<tokio::time::Instant> {
        self.torrent(id)
            .ok()?
            .state()
            .live
            .as_ref()?
            .scheduler
            .last_demand_end()
    }

    async fn release_memory(&self, id: &TorrentId) -> Result<(), EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        if !Arc::ptr_eq(&self.torrent(id)?, &torrent) || self.has_demand(id) {
            return Err(EngineError::NotStarted);
        }
        {
            let mut state = torrent.state();
            if state.storage_mode != StorageMode::Memory
                || (state.desired != DesiredState::Paused
                    && (state.failure.is_some() || Self::engine_failure(&mut state).is_some()))
            {
                return Err(EngineError::NotStarted);
            }
            let live = state.live.as_ref().ok_or(EngineError::NotStarted)?;
            if live.scheduler.readers().map_err(internal)? != 0 {
                return Err(EngineError::NotStarted);
            }
            // Readers of statistics take this same lock. No later sample can
            // become visible between capture and publication of the snapshot.
            let snapshot = state.statistics()?;
            let cached = live.cached.as_ref().ok_or(EngineError::NotStarted)?;
            let deferred = Deferred {
                _layout: running
                    .cache
                    .reserve_layout(cached.layout.lengths.default_piece_length())
                    .map_err(internal)?,
                piece_count: cached.layout.lengths.total_pieces(),
            };
            live.scheduler.close().map_err(internal)?;
            let live = state.live.take().ok_or(EngineError::NotStarted)?;
            state.handoff = Some(snapshot);
            state.deferred = Some(deferred);
            state.pending_removal = Some(PendingRemoval {
                handle: live.handle,
                cached: live.cached,
            });
        }
        self.lock_torrents().registered.remove(id);
        self.finish_memory_removal(&running, &torrent).await
    }

    fn memory_cleanup_pending(&self, id: &TorrentId) -> bool {
        self.torrent(id)
            .is_ok_and(|t| t.state().pending_removal.is_some())
    }

    async fn reconcile_memory(&self, id: &TorrentId) -> Result<(), EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        if !Arc::ptr_eq(&self.torrent(id)?, &torrent) {
            return Err(EngineError::UnknownTorrent);
        }
        self.finish_memory_removal(&running, &torrent).await
    }

    async fn activate_memory(
        &self,
        id: &TorrentId,
        bytes: Vec<u8>,
        desired: DesiredState,
    ) -> Result<(), EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        if !Arc::ptr_eq(&self.torrent(id)?, &torrent) {
            return Err(EngineError::UnknownTorrent);
        }
        if desired == DesiredState::Started
            && self
                .lock_torrents()
                .restriction
                .as_ref()
                .is_some_and(|owners| {
                    !owners
                        .iter()
                        .any(|owner| owner.ptr_eq(&Arc::downgrade(&torrent)))
                })
        {
            return Err(EngineError::NotStarted);
        }
        // Only an explicit staged resume may reconcile a failed entry.
        if desired == DesiredState::Started && torrent.state().pending_removal.is_some() {
            return Err(EngineError::NotStarted);
        }
        self.finish_memory_removal(&running, &torrent).await?;
        {
            let state = torrent.state();
            if state.deferred.is_none() {
                return Ok(());
            }
            if state.storage_mode != StorageMode::Memory || state.failure.is_some() {
                return Err(EngineError::NotStarted);
            }
        }
        if self.inspect_file(&bytes).await?.info_hash != torrent.info_hash {
            return Err(EngineError::MetadataMismatch);
        }
        if Self::registration(&running, &torrent).is_some() {
            return Err(EngineError::DuplicateTorrent);
        }
        let live = match self
            .add_to_session(
                &running,
                &torrent,
                AddTorrent::from_bytes(bytes),
                desired,
                None,
            )
            .await
        {
            Ok(live) => live,
            Err(failure) => {
                // An add can fail after librqbit has published its handle.
                // Keep the constraint and settle that handle before a retry.
                if let Some(handle) = Self::registration(&running, &torrent) {
                    torrent.state().pending_removal = Some(PendingRemoval {
                        handle,
                        cached: None,
                    });
                    self.finish_memory_removal(&running, &torrent).await?;
                }
                return Err(failure.into_engine_error());
            }
        };
        let mut state = torrent.state();
        state.publish_live(live, &running);
        state.desired = if desired == DesiredState::Started
            && state
                .live
                .as_ref()
                .is_some_and(|live| live.handle.is_paused())
        {
            DesiredState::Paused
        } else {
            desired
        };
        state.deferred = None;
        drop(state);
        self.lock_torrents().registered.insert(id.clone());
        Ok(())
    }

    fn reserve_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: &PreloadId,
    ) -> Result<impl Send, EngineError> {
        self.running()?.preloads.reserve(id, file, preload)
    }

    async fn check_storage_mode(
        &self,
        id: &TorrentId,
        storage_mode: StorageMode,
    ) -> Result<(), EngineError> {
        self.running()?;
        let torrent = self.torrent(id)?;
        let bytes = {
            let state = torrent.state();
            match &state.live {
                Some(live) => live
                    .handle
                    .with_metadata(|metadata| metadata.torrent_bytes.to_vec())
                    .map_err(internal)?,
                None => return Ok(()),
            }
        };
        let inspected = self.inspect_file(&bytes).await?;
        self.check_storage(&inspected, storage_mode, &torrent.directory)
    }

    async fn change_storage_mode(
        &self,
        id: &TorrentId,
        storage_mode: StorageMode,
    ) -> Result<(), EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        let pending = {
            let state = torrent.state();
            if state.storage_mode == storage_mode {
                return Ok(());
            }
            if state.deferred.is_some() {
                return Err(EngineError::NotStarted);
            }
            state.live.is_none() && state.retrieval.is_some()
        };
        if pending {
            // A lookup captures its storage factory before contacting peers.
            // It may publish a handle while cancellation is draining it.
            self.cancel_retrieval(&running, &torrent).await?;
        }
        // A disk lookup may already have opened files before publishing its
        // live handle. The drained worker can no longer recreate them.
        if storage_mode == StorageMode::Memory && torrent.state().live.is_none() {
            delete_disk_data(torrent.directory.clone()).await;
        }
        let (live, metadata) = {
            let mut state = torrent.state();
            if state.live.is_none() {
                state.storage_mode = storage_mode;
                let restart =
                    pending && state.desired == DesiredState::Started && state.failure.is_none();
                drop(state);
                if restart
                    && self.admitted_state(&torrent, storage_mode, DesiredState::Started)
                        == DesiredState::Started
                {
                    self.spawn_retrieval(&torrent);
                }
                return Ok(());
            }
            let metadata = state
                .metadata
                .clone()
                .ok_or_else(|| internal(anyhow::anyhow!("a live torrent has no metadata")))?;
            // Keep statistics visible until the replacement or rollback settles.
            let snapshot = state.statistics()?;
            let live = state.live.take().ok_or(EngineError::NotStarted)?;
            state.handoff = Some(snapshot);
            (live, metadata)
        };
        let result = match storage_mode {
            StorageMode::Disk => self.move_to_disk(&running, &torrent, live, &metadata).await,
            StorageMode::Memory => self.move_to_memory(&running, &torrent, live).await,
        };
        torrent.state().handoff = None;
        result
    }

    async fn supply_metadata(&self, id: &TorrentId, metainfo: &[u8]) -> Result<(), EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        let inspected = self.inspect_file(metainfo).await?;
        if inspected.info_hash != torrent.info_hash {
            return Err(EngineError::MetadataMismatch);
        }
        let _operations = torrent.operations.lock().await;
        if !Arc::ptr_eq(&torrent, &self.torrent(id)?) {
            return Err(EngineError::UnknownTorrent);
        }
        let storage_mode = {
            let state = torrent.state();
            if state.metadata.is_some() {
                return Ok(());
            }
            state.storage_mode
        };
        let _memory = if storage_mode == StorageMode::Memory {
            Some(self.reserve_memory(inspected.piece_length)?)
        } else {
            self.check_storage(&inspected, storage_mode, &torrent.directory)?;
            None
        };
        self.cancel_retrieval(&running, &torrent).await?;
        // Retrieval can publish its registration while it is being canceled.
        if torrent.state().metadata.is_some() {
            return Ok(());
        }
        let desired = torrent.state().desired;
        let live = self
            .add_to_session(
                &running,
                &torrent,
                AddTorrent::from_bytes(metainfo.to_vec()),
                desired,
                None,
            )
            .await
            .map_err(AddFailure::into_engine_error)?;
        let mut state = torrent.state();
        state.metadata = Some(Arc::new(inspected.metadata));
        state.publish_live(live, &running);
        Ok(())
    }

    async fn set_desired_state(
        &self,
        id: &TorrentId,
        desired_state: DesiredState,
    ) -> Result<(), EngineError> {
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        self.change_state_locked(id, desired_state, &torrent, false)
            .await
    }

    async fn apply_persisted_state(
        &self,
        id: &TorrentId,
        desired: DesiredState,
    ) -> Result<(), EngineError> {
        let _policy = self.transfer_policy.lock().await;
        let torrent = self.torrent(id)?;
        let _operations = torrent.operations.lock().await;
        if desired == DesiredState::Started {
            let disk = torrent.state().disk_registration();
            let mut torrents = self.lock_torrents();
            if !torrents
                .all
                .get(id)
                .is_some_and(|t| Arc::ptr_eq(t, &torrent))
            {
                return Err(EngineError::UnknownTorrent);
            }
            if let Some(selected) = &torrents.restriction
                && !selected
                    .iter()
                    .any(|owner| owner.ptr_eq(&Arc::downgrade(&torrent)))
                && !(disk && torrents.disk_only && torrents.allowed_disk.contains(id.as_str()))
            {
                torrents
                    .suspended
                    .insert(id.clone(), Arc::downgrade(&torrent));
                return Ok(());
            }
        }
        self.change_state_locked(id, desired, &torrent, desired == DesiredState::Started)
            .await
    }

    async fn pause_for_grace(&self, id: &TorrentId) -> Result<(), EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        running.preloads.remove_torrent(id);
        self.set_desired_state(id, DesiredState::Paused).await?;
        let _operations = torrent.operations.lock().await;
        let (handle, key, layout) = {
            let mut state = torrent.state();
            if state.failure.is_some() || Self::engine_failure(&mut state).is_some() {
                return Err(EngineError::NotStarted);
            }
            let live = state.live.as_ref().ok_or(EngineError::NotStarted)?;
            let cached = live.cached.as_ref().ok_or(EngineError::NotStarted)?;
            (live.handle.clone(), cached.key, cached.layout.clone())
        };
        tokio::task::spawn_blocking(move || {
            if !matches!(handle.stats().state, TorrentStatsState::Paused) {
                return Err(EngineError::NotStarted);
            }
            let have = handle.have_pieces().map_err(internal)?;
            let pieces: Vec<_> = (0..layout.lengths.total_pieces())
                .filter(|piece| {
                    have.get((piece / 8) as usize)
                        .is_some_and(|byte| byte & (0x80 >> (piece % 8)) != 0)
                })
                .filter_map(|piece| layout.lengths.validate_piece_index(piece))
                .collect();
            handle.invalidate_pieces(&pieces).map_err(internal)?;
            if !running.cache.drain_paused(key).map_err(internal)?
                || !piece_map(&handle, &layout).is_some_and(|map| {
                    map.verified
                        .iter()
                        .chain(&map.partial)
                        .all(|&byte| byte == 0)
                })
            {
                return Err(internal(anyhow::anyhow!(
                    "paused torrent still holds pieces"
                )));
            }
            Ok(())
        })
        .await
        .map_err(internal)?
    }

    async fn resume_from_grace(&self, id: &TorrentId) -> Result<(), EngineError> {
        self.start_from_grace(id, GraceStart::Playback).await
    }

    async fn promote_from_grace(&self, id: &TorrentId) -> Result<(), EngineError> {
        self.start_from_grace(id, GraceStart::Promotion).await
    }

    async fn remove(&self, id: &TorrentId) -> Result<(), EngineError> {
        self.remove_keeping(id, false).await
    }

    async fn remove_all(&self, keep: &HashSet<TorrentId>) -> Result<(), EngineError> {
        let ids: Vec<TorrentId> = self.lock_torrents().all.keys().cloned().collect();
        for id in ids {
            match self.remove_keeping(&id, keep.contains(&id)).await {
                Ok(()) | Err(EngineError::UnknownTorrent) => {}
                Err(error) => return Err(error),
            }
        }
        // The engine is alive while one of its methods runs.
        let sweeping = self
            .this
            .upgrade()
            .ok_or_else(|| internal(anyhow::anyhow!("the engine was dropped")))?;
        let keep = keep.clone();
        match tokio::task::spawn_blocking(move || sweeping.sweep_download_dir(&keep)).await {
            Ok(Ok(deleted)) => {
                for path in deleted {
                    tracing::info!(path = %path.display(), "deleted disk data a restore replaced");
                }
                Ok(())
            }
            Ok(Err(error)) => Err(internal(error)),
            Err(error) => Err(internal(error)),
        }
    }

    async fn status(&self, id: &TorrentId) -> Result<TorrentStatus, EngineError> {
        self.running()?;
        let torrent = self.torrent(id)?;
        let mut state = torrent.state();
        let failure = state
            .failure
            .clone()
            .or_else(|| Self::engine_failure(&mut state));
        Ok(TorrentStatus {
            metadata: state.metadata.clone(),
            failure,
        })
    }

    async fn metainfo(&self, id: &TorrentId) -> Result<Option<Vec<u8>>, EngineError> {
        self.running()?;
        let torrent = self.torrent(id)?;
        let state = torrent.state();
        if state.metadata.is_none() {
            return Ok(None);
        }
        // librqbit builds a magnet URI's torrent file from the retrieved info
        // dictionary and the URI's trackers when the metadata arrives; while a
        // failed torrent is being restarted it has no live handle.
        let Some(live) = &state.live else {
            return Ok(None);
        };
        live.handle
            .with_metadata(|metadata| metadata.torrent_bytes.to_vec())
            .map(Some)
            .map_err(internal)
    }

    fn retire_library_transfers(&self) {
        if let Ok(running) = self.running() {
            running.preloads.clear_library();
        }
        if let Err(error) = self.cancel_streams() {
            tracing::error!(%error, "could not close old streams after restore");
        }
    }

    fn release_transfers(&self, owner: &torrplay_core::engine::TransferOwner) {
        if let Ok(running) = self.running() {
            running.preloads.release_owner(owner);
            running.playback.release_owner(owner);
        }
    }

    async fn open_reader(
        &self,
        id: &TorrentId,
        file: FileIndex,
        range: ByteRange,
    ) -> Result<RangeReader, EngineError> {
        self.reader(id, file, range, false).await
    }

    async fn open_internal_reader(
        &self,
        id: &TorrentId,
        file: FileIndex,
        range: ByteRange,
    ) -> Result<RangeReader, EngineError> {
        self.reader(id, file, range, true)
            .await
            .map(RangeReader::close_on_drop)
    }

    async fn create_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: PreloadId,
        request: PreloadRequest,
    ) -> Result<PreloadStatus, EngineError> {
        let running = self.running()?;
        let torrent = self.torrent(id)?;
        let scheduler = {
            let mut state = torrent.state();
            let metadata = state
                .metadata
                .clone()
                .ok_or(EngineError::MetadataUnavailable)?;
            let size_bytes = metadata
                .files
                .get(file.0)
                .ok_or(EngineError::UnknownFile)?
                .size_bytes;
            if state.desired != DesiredState::Started
                || state.failure.is_some()
                || Self::engine_failure(&mut state).is_some()
            {
                return Err(EngineError::NotStarted);
            }
            if request
                .offset_bytes
                .is_some_and(|offset| offset >= size_bytes)
            {
                return Err(EngineError::RangeOutOfBounds);
            }
            let live = state.live.as_ref().ok_or(EngineError::NotStarted)?;
            live.scheduler.clone()
        };
        // A transition may be adding the torrent again; its layout stays.
        let layout = scheduler.layout().ok_or(EngineError::NotStarted)?;
        if torrplay_core::engine::TransferOwner::current().is_some_and(|owner| owner.retired()) {
            return Err(EngineError::Unavailable { retry_after: None });
        }
        if let Some(handle) = scheduler.torrent() {
            // As for a stream: the preload needs peers now.
            handle.reconnect_peers();
        }
        let mut status = running
            .preloads
            .create(id, &scheduler, &layout, file, preload, request)?;
        status.torrent_statistics = torrent.torrent_transfer_statistics();
        Ok(status)
    }

    async fn preloads(
        &self,
        id: &TorrentId,
        file: FileIndex,
    ) -> Result<Vec<PreloadStatus>, EngineError> {
        let running = self.running()?;
        let torrent = self.torrent_with_file(id, file)?;
        let mut preloads = running.preloads.of_file(id, file);
        if !preloads.is_empty() {
            let torrent_statistics = torrent.torrent_transfer_statistics();
            for status in &mut preloads {
                status.torrent_statistics = torrent_statistics;
            }
        }
        Ok(preloads)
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
        let running = self.running()?;
        self.torrent_with_file(id, file)?;
        running.preloads.cancel(id, file, preload)
    }

    async fn torrent_statistics(&self, id: &TorrentId) -> Result<TorrentStatistics, EngineError> {
        self.running()?;
        let torrent = self.torrent(id)?;
        let state = torrent.state();
        state.statistics()
    }

    async fn cache_statistics(&self) -> Result<CacheStatistics, EngineError> {
        let running = self.running()?;
        let stats = running.cache.stats().map_err(internal)?;
        Ok(CacheStatistics {
            capacity_bytes: stats.capacity_bytes,
            usage_bytes: stats.usage_bytes,
            resident_bytes: stats.resident_bytes,
            pinned_bytes: stats.pinned_bytes,
            eviction_count: self.previous.evictions.saturating_add(stats.eviction_count),
        })
    }

    async fn engine_statistics(&self) -> Result<EngineStatistics, EngineError> {
        let running = self.running()?;
        let SessionSample {
            totals,
            peer_count,
            download_rate_bytes_per_second,
            upload_rate_bytes_per_second,
        } = self.previous.snapshot(&running.session);
        let readers = running.playback.stats();
        Ok(EngineStatistics {
            active_reader_count: readers.readers.saturating_sub(readers.idle_readers),
            idle_reader_count: readers.idle_readers,
            peer_count,
            downloaded_bytes: totals.downloaded,
            uploaded_bytes: totals.uploaded,
            download_rate_bytes_per_second,
            upload_rate_bytes_per_second,
            peer_connections: totals.connections,
            hash_checks: totals.checks,
            piece_waits: self.piece_waits.snapshot(),
        })
    }
}

fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

async fn monitor_memory_failures(
    engine: Weak<LibrqbitEngine>,
    mut failed: mpsc::UnboundedReceiver<TorrentKey>,
) {
    while let Some(key) = failed.recv().await {
        let Some(engine) = engine.upgrade() else {
            return;
        };
        engine.memory_storage_failed(key);
    }
}

async fn monitor_disk_failures(
    engine: Weak<LibrqbitEngine>,
    mut disk_failed: mpsc::UnboundedReceiver<DiskFailure>,
    stop: CancellationToken,
) {
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            failure = disk_failed.recv() => {
                let (Some(failure), Some(engine)) = (failure, engine.upgrade()) else {
                    break;
                };
                // Each storage instance sends one report. A blocked handoff
                // on one torrent must not hold up another torrent's stop.
                jobs.spawn(async move { engine.disk_storage_failed(failure).await });
            }
            Some(result) = jobs.join_next() => {
                if let Err(error) = result {
                    tracing::error!(%error, "handling a disk storage failure failed");
                }
            }
        }
    }
    jobs.abort_all();
    while let Some(result) = jobs.join_next().await {
        if let Err(error) = result
            && !error.is_cancelled()
        {
            tracing::error!(%error, "handling a disk storage failure failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::io::ErrorKind;
    use std::pin::pin;
    use std::task::{Context, Waker};

    use tokio::io::AsyncReadExt;
    use torrplay_fixtures::catalog;

    use super::*;
    use crate::test_support::Seeder;

    #[tokio::test]
    async fn mobile_inspection_waits_for_admission_before_preview_and_registration()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.inspection_budget_bytes = Some(128 << 20);
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let source = Source::Metainfo(vec![0; 10]);
        let id = TorrentId::from_random_bytes([1; 16]);
        let permit = engine.inspection_lane.acquire().await?;
        let mut preview = pin!(engine.inspect(&source));
        let mut register = pin!(engine.defer_memory(&id, &source));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(preview.as_mut().poll(&mut cx).is_pending());
        assert!(register.as_mut().poll(&mut cx).is_pending());
        drop(permit);
        assert!(matches!(preview.await, Err(EngineError::Rejected(_))));
        assert!(matches!(register.await, Err(EngineError::Rejected(_))));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "manual scheduler latency benchmark"]
    async fn mobile_inspection_latency() -> anyhow::Result<()> {
        use torrplay_fixtures::{FileSpec, FixtureSpec, Layout};
        let files = (0..10000)
            .map(|i| FileSpec {
                path: vec![format!("episode-{i:05}.mkv")],
                size_bytes: 1,
            })
            .collect();
        let fixture = FixtureSpec {
            id: "inspection".into(),
            torrent_name: "episodes".into(),
            seed: 1,
            piece_length: 16384,
            layout: Layout::MultiFile { files },
        };
        let source = Source::Metainfo(fixture.metainfo().bytes);
        for run in 0..12 {
            let dir = tempfile::tempdir()?;
            let mut config =
                EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
            config.inspection_budget_bytes = Some(128 << 20);
            let engine = LibrqbitEngine::new(config);
            engine.start().await?;
            let id = TorrentId::from_random_bytes([1; 16]);
            let start = std::time::Instant::now();
            let mut last = start;
            let mut worst = std::time::Duration::ZERO;
            let work = async {
                drop(engine.inspect(&source).await?);
                engine.defer_memory(&id, &source).await
            };
            tokio::pin!(work);
            let result = loop {
                tokio::select! {
                    biased;
                    result = &mut work => break result,
                    () = tokio::time::sleep(std::time::Duration::from_millis(1)) => {
                        worst = worst.max(last.elapsed());
                        last = std::time::Instant::now();
                    }
                }
            };
            worst = worst.max(last.elapsed());
            println!(
                "inspection_us {run} {} {}",
                start.elapsed().as_micros(),
                worst.as_micros()
            );
            engine.shutdown().await?;
            result?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn storage_swaps_preserve_downloads_during_and_after_rollback() -> anyhow::Result<()> {
        check_storage_swap_downloads(false).await?;
        check_storage_swap_downloads(true).await
    }

    #[tokio::test]
    async fn pausing_keeps_downloads_visible_until_accounted() -> anyhow::Result<()> {
        let (engine, id, _directory, before) = downloaded_torrent().await?;
        let (entered, wait) = tokio::sync::oneshot::channel();
        *engine.pause_completed.lock().unwrap() = Some(entered);
        let mut pause = pin!(engine.set_desired_state(&id, DesiredState::Paused));
        let resume = tokio::select! {
            sender = wait => sender?,
            result = &mut pause => anyhow::bail!("pause not reached: {result:?}"),
        };
        let during = engine.torrent_statistics(&id).await?.downloaded_bytes;
        resume.send(()).unwrap();
        pause.await?;
        let paused = engine.torrent_statistics(&id).await?.downloaded_bytes;
        engine.shutdown().await?;
        assert_eq!([during, paused], [before; 2]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reapplying_enabled_dht_recovers_a_missing_listener() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        config.network.dht = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        engine.running()?.session.set_dht(None).await?;
        assert!(engine.dht_address().is_none());
        let degraded = engine.replace_dht(DhtState::Enabled).await?;
        assert_eq!(degraded, DhtState::Deferred);
        assert!(engine.dht_address().is_some());
        engine.replace_dht(degraded).await?;
        assert!(engine.dht_address().is_none());
        assert_eq!(engine.replace_dht(DhtState::Disabled).await?, degraded);
        engine.replace_dht(degraded).await?;
        assert!(engine.dht_address().is_none());
        engine.set_dht(true).await?;
        assert!(engine.dht_address().is_some());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pausing_a_magnet_waits_for_the_isolated_resolver() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut network = NetworkConfig::isolated(vec![]);
        network.trackers = true;
        let mut config = EngineConfig::new(dir.path().to_owned(), network);
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        let entered = CancellationToken::new();
        let dropped = CancellationToken::new();
        let release = CancellationToken::new();
        let started = entered.clone();
        let stopped = dropped.clone();
        let held = release.clone();
        assert!(engine.set_network_resolver(move |_| {
            let started = started.clone();
            let stopped = stopped.clone().drop_guard();
            let held = held.clone();
            async move {
                let _guard = stopped;
                // Model a driver whose cleanup outlives the lookup future.
                tokio::task::spawn_blocking(move || {
                    started.cancel();
                    tokio::runtime::Handle::current().block_on(held.cancelled());
                })
                .await
                .unwrap();
                std::future::pending().await
            }
        }));
        engine.start().await?;
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let id = TorrentId::from_random_bytes([17; 16]);
            let magnet = Source::MagnetUri(format!(
                "magnet:?xt=urn:btih:{}&tr=http%3A%2F%2Ftracker.invalid%2Fannounce",
                "12".repeat(20)
            ));
            engine.add(&id, &magnet, DesiredState::Started).await?;
            let revision = engine.fence_network();
            anyhow::ensure!(engine.apply_network_policy(revision, None, true).await?);
            entered.cancelled().await;
            let mut pause = pin!(engine.set_desired_state(&id, DesiredState::Paused));
            tokio::select! {
                biased;
                result = &mut pause => anyhow::bail!("pause returned before DNS cleanup: {result:?}"),
                () = dropped.cancelled() => (),
            }
            release.cancel();
            pause.await?;
            anyhow::Ok(())
        }).await;
        release.cancel();
        engine.shutdown().await?;
        result?
    }

    #[tokio::test]
    async fn failed_service_resume_retains_ownership_and_blocks_reopening() -> anyhow::Result<()> {
        for disconnect in [false, true] {
            let dir = tempfile::tempdir()?;
            let mut config =
                EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
            config.start_suspended = true;
            let engine = LibrqbitEngine::new(config);
            engine.start().await?;
            let id = TorrentId::from_random_bytes([8; 16]);
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                let initial = engine.fence_network();
                assert!(engine.apply_network_policy(initial, None, true).await?);
                engine
                    .add(
                        &id,
                        &Source::Metainfo(catalog::single_small().metainfo().bytes),
                        DesiredState::Started,
                    )
                    .await?;
                assert!(
                    engine
                        .apply_network_policy(engine.fence_network(), None, false)
                        .await?
                );
                let (entered, wait) = tokio::sync::oneshot::channel();
                *engine.resume_started.lock().unwrap() = Some(entered);
                let mut request = Box::pin(engine.prepare_library(engine.fence_network(), true));
                let release = tokio::select! {
                    sender = wait => sender?,
                    result = &mut request => anyhow::bail!("resume never held: {result:?}"),
                };
                if disconnect {
                    drop(request);
                    drop(release);
                } else {
                    drop(release);
                    assert!(matches!(request.await, Err(EngineError::NotStarted)));
                }
                // The next revision joins even an abandoned transition. A failed
                // mutation requires restart and cannot silently reopen traffic.
                for _ in 0..2 {
                    assert!(
                        engine
                            .apply_network_policy(engine.fence_network(), None, true)
                            .await
                            .is_err()
                    );
                    assert_eq!(engine.torrent(&id)?.state().desired, DesiredState::Paused);
                    assert!(engine.lock_torrents().suspended.contains_key(&id));
                }
                engine.set_desired_state(&id, DesiredState::Paused).await?;
                assert!(!engine.lock_torrents().suspended.contains_key(&id));
                anyhow::Ok(())
            })
            .await;
            let shutdown = engine.shutdown().await;
            result??;
            assert!(shutdown.is_err());
            assert!(engine.running().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn disconnected_policy_waiter_cannot_lose_pause_or_resume_ownership() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let id = TorrentId::from_random_bytes([8; 16]);
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let initial = engine.fence_network();
            assert!(engine.apply_network_policy(initial, None, true).await?);
            engine
                .add(
                    &id,
                    &Source::Metainfo(catalog::single_small().metainfo().bytes),
                    DesiredState::Started,
                )
                .await?;
            for resuming in [false, true] {
                if resuming {
                    let revision = engine.fence_network();
                    assert!(engine.apply_network_policy(revision, None, false).await?);
                }
                let (entered, wait) = tokio::sync::oneshot::channel();
                let barrier = if resuming {
                    &engine.resume_started
                } else {
                    &engine.pause_completed
                };
                *barrier.lock().unwrap() = Some(entered);
                let old = engine.fence_network();
                let mut request = Box::pin(engine.apply_network_policy(old, None, resuming));
                let release = tokio::select! {
                    sender = wait => sender?,
                    result = &mut request => anyhow::bail!("transition never held: {result:?}"),
                };
                let new = engine.fence_network();
                drop(request);
                let mut next = Box::pin(engine.apply_network_policy(new, None, true));
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(
                        next.as_mut().poll(cx).is_pending()
                    ))
                    .await
                );
                release
                    .send(())
                    .map_err(|_| anyhow::anyhow!("lost policy worker"))?;
                assert!(next.await?);
                assert_eq!(engine.torrent(&id)?.state().desired, DesiredState::Started);
                assert!(!engine.lock_torrents().suspended.contains_key(&id));
            }
            anyhow::Ok(())
        })
        .await;
        engine.shutdown().await?;
        result?
    }

    #[tokio::test]
    async fn late_user_permission_cannot_enable_background_work_during_playback()
    -> anyhow::Result<()> {
        let (engine, id, _dir, _) = downloaded_torrent().await?;
        let playback = engine.playback().unwrap();
        engine.restrict_transfers(Some(id.as_str())).await?;
        playback.set_background_downloads(false);
        playback.set_background_downloads(true);
        playback.release_idle_readers();
        assert!(!playback.background_downloads_enabled());
        playback.set_background_downloads(false);
        engine.restore_transfers().await?;
        assert!(!playback.background_downloads_enabled());
        playback.set_background_downloads(true);
        assert!(playback.background_downloads_enabled());
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_the_selected_external_player_can_resume_from_grace() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let selected = TorrentId::from_random_bytes([1; 16]);
        let other = TorrentId::from_random_bytes([2; 16]);
        let result = async {
            engine.restore_transfers().await?;
            for (id, spec) in [
                (&selected, catalog::single_small()),
                (&other, catalog::multi_boundary()),
            ] {
                engine
                    .add(
                        id,
                        &Source::Metainfo(spec.metainfo().bytes),
                        DesiredState::Started,
                    )
                    .await?;
                engine.pause_for_grace(id).await?;
            }
            engine.restrict_transfers(None).await?;
            anyhow::ensure!(matches!(
                engine.resume_from_grace(&selected).await,
                Err(EngineError::NotStarted)
            ));
            engine.restrict_transfers(Some(selected.as_str())).await?;
            anyhow::ensure!(matches!(
                engine.resume_from_grace(&other).await,
                Err(EngineError::NotStarted)
            ));
            engine.resume_from_grace(&selected).await?;
            anyhow::ensure!(engine.torrent(&selected)?.state().desired == DesiredState::Started);
            anyhow::ensure!(engine.torrent(&other)?.state().desired == DesiredState::Paused);
            let revision = engine.fence_network();
            let both = HashSet::from([selected.as_str().to_owned(), other.as_str().to_owned()]);
            assert!(engine.prepare_streams(revision, &both).await?);
            assert!(
                !engine.admit_streams(revision, &HashSet::from([selected.as_str().to_owned()]))
            );
            assert!(engine.admit_streams(revision, &both));
            engine.resume_from_grace(&other).await?;
            let revision = engine.fence_network();
            let missing = HashSet::from(["unknown".to_owned()]);
            assert!(engine.prepare_streams(revision, &missing).await?);
            assert!(!engine.admit_streams(revision, &missing));
            anyhow::Ok(())
        }
        .await;
        engine.shutdown().await?;
        result
    }

    #[tokio::test]
    async fn staged_start_waits_for_external_player_release() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let player = TorrentId::from_random_bytes([1; 16]);
        let staged = TorrentId::from_random_bytes([2; 16]);
        engine
            .add(
                &player,
                &Source::Metainfo(catalog::single_small().metainfo().bytes),
                DesiredState::Started,
            )
            .await?;
        engine.restore_transfers().await?;
        engine
            .add(
                &staged,
                &Source::Metainfo(catalog::multi_boundary().metainfo().bytes),
                DesiredState::Paused,
            )
            .await?;
        engine.restrict_transfers(Some(player.as_str())).await?;
        engine
            .apply_persisted_state(&staged, DesiredState::Started)
            .await?;
        let torrent = engine.torrent(&staged)?;
        assert_eq!(torrent.state().desired, DesiredState::Paused);
        engine
            .change_storage_mode(&staged, StorageMode::Disk)
            .await?;
        assert_eq!(
            engine.torrent(&staged)?.state().desired,
            DesiredState::Paused
        );
        engine.restore_transfers().await?;
        assert_eq!(
            engine.torrent(&staged)?.state().desired,
            DesiredState::Started
        );
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn download_restriction_during_swap_preserves_idle_readers() -> anyhow::Result<()> {
        for rollback in [false, true] {
            let dir = tempfile::tempdir()?;
            let mut config =
                EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
            config.start_suspended = true;
            let engine = LibrqbitEngine::new(config);
            engine.start().await?;
            let id = TorrentId::from_random_bytes([82; 16]);
            let (initial, target) = if rollback {
                (StorageMode::Memory, StorageMode::Disk)
            } else {
                (StorageMode::Disk, StorageMode::Memory)
            };
            engine
                .add_in(
                    &id,
                    &Source::Metainfo(catalog::single_small().metainfo().bytes),
                    DesiredState::Started,
                    initial,
                )
                .await?;
            engine
                .apply_network_policy(engine.fence_network(), None, true)
                .await?;
            let torrent = engine.torrent(&id)?;
            let (scheduler, handle) = {
                let state = torrent.state();
                let live = state.live.as_ref().unwrap();
                (live.scheduler.clone(), live.handle.clone())
            };
            scheduler
                .open_reader(&handle, 0, false)
                .await
                .unwrap()
                .park();
            let (entered, wait) = tokio::sync::oneshot::channel();
            let hook = if rollback {
                &engine.fail_disk_add
            } else {
                &engine.hold_magnet
            };
            *hook.lock().unwrap() = Some(entered);
            let mut transition = pin!(engine.change_storage_mode(&id, target));
            let resume = tokio::select! {
                sender = wait => sender?,
                result = &mut transition => anyhow::bail!("swap not reached: {result:?}"),
            };
            let allowed = HashSet::new();
            let policy = engine.restrict_to_downloads(&allowed);
            let finish = async {
                while engine.lock_torrents().restriction.is_none() {
                    tokio::task::yield_now().await;
                }
                resume.send(()).unwrap();
                transition.await
            };
            let (policy, result) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(policy, finish)
            })
            .await?;
            policy?;
            if rollback {
                assert!(matches!(result, Err(EngineError::TransitionFailed { .. })));
            } else {
                result?;
            }
            assert_eq!(torrent.state().desired, DesiredState::Paused);
            assert_eq!(scheduler.readers()?, 1, "rollback={rollback}");
            engine.restore_transfers().await?;
            assert_eq!(scheduler.readers()?, 1);
            engine.set_desired_state(&id, DesiredState::Paused).await?;
            assert_eq!(scheduler.readers()?, 0);
            engine.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn service_resumes_only_eligible_disk_downloads_after_playback() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let disk = TorrentId::from_random_bytes([1; 16]);
        let memory = TorrentId::from_random_bytes([2; 16]);
        engine
            .add_in(
                &disk,
                &Source::Metainfo(catalog::single_small().metainfo().bytes),
                DesiredState::Started,
                StorageMode::Disk,
            )
            .await?;
        engine
            .add(
                &memory,
                &Source::Metainfo(catalog::multi_boundary().metainfo().bytes),
                DesiredState::Started,
            )
            .await?;
        let state = |id| engine.torrent(id).unwrap().state().desired;
        assert_eq!(state(&disk), DesiredState::Paused);
        assert!(engine.needs_disk_data(disk.as_str()));
        assert!(!engine.needs_disk_data(memory.as_str()));
        let stale = engine.fence_network();
        let current = engine.fence_network();
        assert!(!engine.apply_network_policy(stale, None, true).await?);
        assert_eq!(state(&memory), DesiredState::Paused);
        assert!(
            engine
                .apply_network_policy(current, Some(memory.as_str()), false)
                .await?
        );
        // The manual pause took ownership but could not be persisted.
        engine
            .set_desired_state(&disk, DesiredState::Paused)
            .await?;
        engine
            .apply_persisted_state(&disk, DesiredState::Started)
            .await?;
        assert_eq!(state(&disk), DesiredState::Paused);
        let (scheduler, handle) = {
            let entry = engine.torrent(&memory)?;
            let locked = entry.state();
            let live = locked.live.as_ref().unwrap();
            (live.scheduler.clone(), live.handle.clone())
        };
        scheduler
            .open_reader(&handle, 0, false)
            .await
            .unwrap()
            .park();
        assert_eq!(state(&memory), DesiredState::Started);
        assert_eq!(state(&disk), DesiredState::Paused);
        let allowed = HashSet::from([disk.as_str().to_owned()]);
        let revision = engine.fence_network();
        assert!(engine.prepare_downloads(revision, &allowed).await?);
        assert!(engine.admit_downloads(revision, &allowed));
        assert_eq!(
            scheduler.readers()?,
            1,
            "idle playback still pauses disk work"
        );
        engine.playback().unwrap().release_idle_readers();
        assert_eq!(scheduler.readers()?, 0);
        assert_eq!(state(&disk), DesiredState::Started);
        assert_eq!(state(&memory), DesiredState::Paused);
        engine
            .change_storage_mode(&disk, StorageMode::Memory)
            .await?;
        assert_eq!(state(&disk), DesiredState::Paused);
        engine.change_storage_mode(&disk, StorageMode::Disk).await?;
        engine.restrict_transfers(None).await?;
        engine
            .set_desired_state(&disk, DesiredState::Paused)
            .await?;
        engine.restore_transfers().await?;
        assert_eq!(state(&disk), DesiredState::Paused);
        assert_eq!(state(&memory), DesiredState::Started);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn late_activation_during_library_restore_is_not_left_suspended() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let first = TorrentId::from_random_bytes([1; 16]);
            let second = TorrentId::from_random_bytes([2; 16]);
            let bytes = catalog::single_small().metainfo().bytes;
            engine
                .add(
                    &first,
                    &Source::Metainfo(bytes.clone()),
                    DesiredState::Started,
                )
                .await?;
            engine
                .add(
                    &second,
                    &Source::Metainfo(catalog::multi_boundary().metainfo().bytes),
                    DesiredState::Started,
                )
                .await?;
            engine.restrict_transfers(Some(first.as_str())).await?;
            let running = engine.running()?;
            let torrent = engine.torrent(&first)?;
            // Stage the same registration between metadata resolution and
            // publication while a different torrent holds up restoration.
            let previous = torrent.state().live.take().unwrap();
            engine.delete_live(&running, previous).await?;
            let (entered, wait) = tokio::sync::oneshot::channel();
            *engine.resume_started.lock().unwrap() = Some(entered);
            let mut restore = pin!(engine.restore_transfers());
            let release = tokio::select! {
                sender = wait => sender?,
                result = &mut restore => anyhow::bail!("restore not held: {result:?}"),
            };
            let live = engine
                .add_to_session(
                    &running,
                    &torrent,
                    AddTorrent::from_bytes(bytes),
                    DesiredState::Started,
                    None,
                )
                .await
                .map_err(AddFailure::into_engine_error)?;
            engine.retrieved(&running, &torrent, live).await;
            // The target must apply immediately, independent of iteration order.
            assert!(!engine.lock_torrents().suspended.contains_key(&first));
            release.send(()).unwrap();
            restore.await?;
            assert_eq!(torrent.state().desired, DesiredState::Started);
            assert!(!engine.lock_torrents().suspended.contains_key(&first));
            assert!(!torrent.state().live.as_ref().unwrap().handle.is_paused());
            anyhow::Ok(())
        })
        .await;
        engine.shutdown().await?;
        result?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_continues_when_library_access_changes_to_downloads_only() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let mut config =
            EngineConfig::new(directory.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let first = TorrentId::from_random_bytes([1; 16]);
        let disk = TorrentId::from_random_bytes([2; 16]);
        let deferred = TorrentId::from_random_bytes([3; 16]);
        engine.restore_transfers().await?;
        engine
            .defer_memory(
                &first,
                &Source::Metainfo(catalog::single_small().metainfo().bytes),
            )
            .await?;
        engine.restrict_to_downloads(&HashSet::new()).await?;
        let source = Source::Metainfo(catalog::multi_boundary().metainfo().bytes);
        assert!(matches!(
            engine
                .add_in(&disk, &source, DesiredState::Started, StorageMode::Disk)
                .await,
            Err(EngineError::NotStarted)
        ));
        engine
            .restore_in(&disk, &source, DesiredState::Started, StorageMode::Disk)
            .await?;
        assert_eq!(engine.torrent(&disk)?.state().desired, DesiredState::Paused);
        engine
            .defer_memory(
                &deferred,
                &Source::Metainfo(catalog::media_names().metainfo().bytes),
            )
            .await?;
        assert!(engine.is_deferred(&deferred));
        // A registration racing the return to full access must not miss
        // the policy's resume snapshot and remain suspended indefinitely.
        let (entered, wait) = tokio::sync::oneshot::channel();
        *engine.resume_started.lock().unwrap() = Some(entered);
        let mut resume = pin!(engine.restore_transfers());
        let release = tokio::select! {
            sender = wait => sender?,
            result = &mut resume => anyhow::bail!("resume not held: {result:?}"),
        };
        let late = TorrentId::from_random_bytes([4; 16]);
        let source = Source::Metainfo(catalog::hybrid().metainfo().bytes);
        let mut reopen =
            pin!(engine.restore_in(&late, &source, DesiredState::Started, StorageMode::Memory));
        tokio::select! {
            biased;
            result = &mut reopen => anyhow::bail!("registration bypassed in-flight policy: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(resume, reopen)
        })
        .await??;
        assert_eq!(
            engine.torrent(&late)?.state().desired,
            DesiredState::Started
        );
        assert_eq!(
            engine.torrent(&disk)?.state().desired,
            DesiredState::Started
        );
        assert!(engine.is_deferred(&deferred));
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn service_restriction_preserves_selected_and_user_paused_state() -> anyhow::Result<()> {
        let (engine, id, _dir, _) = downloaded_torrent().await?;
        engine.restrict_transfers(Some(id.as_str())).await?;
        assert_eq!(engine.torrent(&id)?.state().desired, DesiredState::Started);
        engine.restore_transfers().await?;
        engine.restrict_transfers(None).await?;
        assert_eq!(engine.torrent(&id)?.state().desired, DesiredState::Paused);
        assert!(
            engine
                .set_desired_state(&id, DesiredState::Started)
                .await
                .is_err()
        );
        engine.restore_transfers().await?;
        assert_eq!(engine.torrent(&id)?.state().desired, DesiredState::Started);
        engine.set_desired_state(&id, DesiredState::Paused).await?;
        engine.restrict_transfers(None).await?;
        engine.restore_transfers().await?;
        assert_eq!(engine.torrent(&id)?.state().desired, DesiredState::Paused);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn service_restriction_permits_only_the_selected_deferred_registration()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(vec![]),
        ));
        engine.start().await?;
        let id = TorrentId::from_random_bytes([7; 16]);
        let bytes = catalog::single_small().metainfo().bytes;
        engine
            .defer_memory(&id, &Source::Metainfo(bytes.clone()))
            .await?;
        engine.restrict_transfers(None).await?;
        assert!(
            engine
                .activate_memory(&id, bytes.clone(), DesiredState::Started)
                .await
                .is_err()
        );
        engine.restore_transfers().await?;
        engine.restrict_transfers(Some(id.as_str())).await?;
        engine
            .activate_memory(&id, bytes, DesiredState::Started)
            .await?;
        engine.restore_transfers().await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn disk_admission_rechecks_settings_after_staging() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = EngineConfig::new(dir.path().to_owned(), NetworkConfig::isolated(vec![]));
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let id = TorrentId::from_random_bytes([69; 16]);
        engine
            .add_in(
                &id,
                &Source::Metainfo(catalog::single_small().metainfo().bytes),
                DesiredState::Started,
                StorageMode::Disk,
            )
            .await?;
        let revision = engine.fence_network();
        let allowed = HashSet::from([id.as_str().to_owned()]);
        let torrent = engine.torrent(&id)?;
        let lock = torrent.operations.lock().await;
        let mut stage = pin!(engine.prepare_downloads(revision, &allowed));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(stage.as_mut().poll(cx).is_pending()))
                .await
        );
        engine.apply_settings(&Settings {
            background_downloads_enabled: false,
            ..Settings::DEFAULT
        })?;
        drop(lock);
        assert!(stage.await?);
        assert!(!engine.admit_downloads(revision, &allowed));
        let empty = HashSet::new();
        assert!(engine.prepare_downloads(revision, &empty).await?);
        assert!(engine.admit_downloads(revision, &empty));
        assert_eq!(torrent.state().desired, DesiredState::Paused);
        assert_eq!(engine.admission.as_ref().unwrap().generation(), revision);
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_magnet_switches_factory_before_background_download() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let spec = catalog::single_small();
        let metainfo = spec.metainfo();
        let seeder = Seeder::start(&spec, &metainfo.bytes).await?;
        let mut config = EngineConfig::new(
            dir.path().to_owned(),
            NetworkConfig::isolated(vec![seeder.addr]),
        );
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            let id = TorrentId::from_random_bytes([67; 16]);
            let magnet = Source::MagnetUri(spec.magnet_uri(&metainfo.info_hash));
            let (entered, wait) = tokio::sync::oneshot::channel();
            *engine.hold_magnet.lock().unwrap() = Some(entered);
            engine.add(&id, &magnet, DesiredState::Started).await?;
            let revision = engine.fence_network();
            anyhow::ensure!(engine.apply_network_policy(revision, None, true).await?);
            let old_lookup = wait.await?;
            let revision = engine.fence_network();
            engine.change_storage_mode(&id, StorageMode::Disk).await?;
            anyhow::ensure!(
                old_lookup.is_closed(),
                "memory lookup survived storage change"
            );
            let allowed = HashSet::from([id.to_string()]);
            anyhow::ensure!(engine.prepare_downloads(revision, &allowed).await?);
            anyhow::ensure!(engine.admit_downloads(revision, &allowed));
            while engine.needs_disk_data(id.as_str()) {
                engine.disk_activity_changed(&allowed).await;
            }
            let entry = engine.torrent(&id)?;
            let state = entry.state();
            anyhow::ensure!(state.live.as_ref().is_some_and(|live| live.files.is_some()));
            anyhow::ensure!(state.desired == DesiredState::Started);
            anyhow::Ok(())
        })
        .await;
        engine.shutdown().await?;
        seeder.stop().await;
        result?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_disk_magnet_releases_unpublished_files_on_memory_switch() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let spec = catalog::single_small();
        let metainfo = spec.metainfo();
        let seeder = Seeder::start(&spec, &metainfo.bytes).await?;
        let config = EngineConfig::new(
            dir.path().to_owned(),
            NetworkConfig::isolated(vec![seeder.addr]),
        );
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            let id = TorrentId::from_random_bytes([68; 16]);
            let magnet = Source::MagnetUri(spec.magnet_uri(&metainfo.info_hash));
            let (entered, wait) = tokio::sync::oneshot::channel();
            *engine.hold_disk_open.lock().unwrap() = Some(entered);
            engine
                .add_in(&id, &magnet, DesiredState::Started, StorageMode::Disk)
                .await?;
            let old_lookup = wait.await?;
            let entry = engine.torrent(&id)?;
            let bits = bitfield::path_for(&entry.directory);
            anyhow::ensure!(entry.directory.exists() && bits.exists());
            engine.change_storage_mode(&id, StorageMode::Memory).await?;
            anyhow::ensure!(old_lookup.is_closed());
            anyhow::ensure!(!entry.directory.exists() && !bits.exists());
            while entry.state().live.is_none() {
                tokio::task::yield_now().await;
            }
            anyhow::ensure!(
                entry
                    .state()
                    .live
                    .as_ref()
                    .is_some_and(|live| live.cached.is_some())
            );
            anyhow::Ok(())
        })
        .await;
        engine.shutdown().await?;
        seeder.stop().await;
        result?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_file_selection_finishes_after_disk_magnet_lookup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut spec = catalog::multi_boundary();
        let torrplay_fixtures::Layout::MultiFile { files } = &mut spec.layout else {
            unreachable!()
        };
        files[0].size_bytes = 0;
        let metainfo = spec.metainfo();
        let magnet = Source::MagnetUri(format!("{}&so=0", spec.magnet_uri(&metainfo.info_hash)));
        let seeder = Seeder::start(&spec, &metainfo.bytes).await?;
        let mut config = EngineConfig::new(
            dir.path().to_owned(),
            NetworkConfig::isolated(vec![seeder.addr]),
        );
        config.start_suspended = true;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            let id = TorrentId::from_random_bytes([69; 16]);
            engine
                .add_in(&id, &magnet, DesiredState::Started, StorageMode::Disk)
                .await?;
            let allowed = HashSet::from([id.to_string()]);
            let revision = engine.fence_network();
            anyhow::ensure!(engine.needs_disk_data(id.as_str()));
            anyhow::ensure!(engine.prepare_downloads(revision, &allowed).await?);
            anyhow::ensure!(engine.admit_downloads(revision, &allowed));
            engine.disk_activity_changed(&allowed).await;
            let entry = engine.torrent(&id)?;
            anyhow::ensure!(entry.state().live.as_ref().is_some_and(|live| {
                let stats = live.handle.stats();
                stats.finished && stats.total_bytes == 0
            }));
            anyhow::ensure!(!engine.needs_disk_data(id.as_str()));
            anyhow::Ok(())
        })
        .await;
        engine.shutdown().await?;
        seeder.stop().await;
        result?
    }

    #[tokio::test]
    async fn disk_completion_wakes_observer_without_an_api_mutation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let spec = catalog::single_small();
        let bytes = spec.metainfo().bytes;
        let seeder = Seeder::start(&spec, &bytes).await?;
        let config = EngineConfig::new(
            dir.path().to_owned(),
            NetworkConfig::isolated(vec![seeder.addr]),
        );
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let id = TorrentId::from_random_bytes([68; 16]);
        engine
            .add_in(
                &id,
                &Source::Metainfo(bytes),
                DesiredState::Started,
                StorageMode::Disk,
            )
            .await?;
        let observed = tokio::time::timeout(
            Duration::from_secs(10),
            engine.disk_activity_changed(&HashSet::from([id.as_str().to_owned()])),
        )
        .await;
        let incomplete = engine.needs_disk_data(id.as_str());
        engine.shutdown().await?;
        seeder.stop().await;
        observed?;
        assert!(!incomplete);
        Ok(())
    }

    #[tokio::test]
    async fn restore_retires_readers_and_preloads_before_removal() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(Vec::new()),
        ));
        engine.start().await?;
        let id = TorrentId::from_random_bytes([17; 16]);
        engine
            .add(
                &id,
                &Source::Metainfo(catalog::single_small().metainfo().bytes),
                DesiredState::Started,
            )
            .await?;
        let file = FileIndex(0);
        let mut reader = engine
            .open_reader(&id, file, ByteRange::new(0, 1).unwrap())
            .await?;
        engine
            .create_preload(
                &id,
                file,
                PreloadId::from_random_bytes([1; 16]),
                PreloadRequest {
                    offset_bytes: None,
                    expires_in: Duration::from_secs(60),
                },
            )
            .await?;
        assert_eq!(engine.preloads(&id, file).await?.len(), 1);
        // Model a stream that finished before restore but has not yet
        // acquired the idle pool lock to return its reader.
        let (scheduler, handle) = {
            let torrent = engine.torrent(&id)?;
            let state = torrent.state();
            let live = state.live.as_ref().unwrap();
            (live.scheduler.clone(), live.handle.clone())
        };
        let late = scheduler.open_reader(&handle, file.0, false).await.unwrap();
        assert!(!late.is_canceled());
        engine.retire_library_transfers();
        let playback = engine.playback().unwrap();
        playback.park(late);
        let idle = playback.stats().idle_readers;
        let read = tokio::time::timeout(Duration::from_secs(1), reader.read_u8()).await;
        let remaining = engine.preloads(&id, file).await?;
        drop(reader);
        engine.shutdown().await?;
        assert_eq!(idle, 0, "restore must prevent late idle reader returns");
        assert!(read?.is_err());
        assert!(remaining.is_empty());
        Ok(())
    }

    async fn downloaded_torrent()
    -> anyhow::Result<(Arc<LibrqbitEngine>, TorrentId, tempfile::TempDir, u64)> {
        let directory = tempfile::tempdir()?;
        let spec = catalog::single_small();
        let bytes = spec.metainfo().bytes;
        let seeder = Seeder::start(&spec, &bytes).await?;
        let mut config = EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(vec![seeder.addr]),
        );
        config.idle_reader_timeout = Duration::ZERO;
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let id = TorrentId::from_random_bytes([79; 16]);
        engine
            .add(&id, &Source::Metainfo(bytes.clone()), DesiredState::Started)
            .await?;
        engine.release_memory(&id).await?;
        engine
            .activate_memory(&id, bytes, DesiredState::Started)
            .await?;
        let mut reader = engine
            .open_reader(
                &id,
                FileIndex(0),
                ByteRange::new(0, spec.total_size_bytes()).unwrap(),
            )
            .await?;
        let mut payload = Vec::new();
        tokio::time::timeout(Duration::from_secs(8), reader.read_to_end(&mut payload)).await??;
        drop(reader);
        seeder.stop().await;
        let before = engine.torrent_statistics(&id).await?.downloaded_bytes;
        assert!(before > 0);
        Ok((engine, id, directory, before))
    }

    async fn check_storage_swap_downloads(rollback: bool) -> anyhow::Result<()> {
        let (engine, id, _directory, before) = downloaded_torrent().await?;
        if rollback {
            let (entered, wait) = tokio::sync::oneshot::channel();
            *engine.fail_disk_add.lock().unwrap() = Some(entered);
            let mut transition = pin!(engine.change_storage_mode(&id, StorageMode::Disk));
            let resume = tokio::select! {
                sender = wait => sender?,
                result = &mut transition => anyhow::bail!("disk add not reached: {result:?}"),
            };
            let during = engine.torrent_statistics(&id).await?.downloaded_bytes;
            resume.send(()).unwrap();
            assert!(matches!(
                transition.await,
                Err(EngineError::TransitionFailed { .. })
            ));
            let rolled_back = engine.torrent_statistics(&id).await?.downloaded_bytes;
            assert_eq!([during, rolled_back], [before; 2]);
        }
        engine.change_storage_mode(&id, StorageMode::Disk).await?;
        let disk = engine.torrent_statistics(&id).await?.downloaded_bytes;
        engine.change_storage_mode(&id, StorageMode::Memory).await?;
        let memory = engine.torrent_statistics(&id).await?.downloaded_bytes;
        engine.shutdown().await?;
        assert_eq!([disk, memory], [before; 2]);
        Ok(())
    }

    #[tokio::test]
    async fn failed_disk_add_keeps_memory_rollback_possible_during_cache_shrink()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(Vec::new()),
        ));
        engine.start().await?;
        let id = TorrentId::from_random_bytes([78; 16]);
        let spec = catalog::single_small();
        let bytes = spec.metainfo().bytes;
        engine
            .add(&id, &Source::Metainfo(bytes.clone()), DesiredState::Started)
            .await?;
        engine.release_memory(&id).await?;
        engine
            .activate_memory(&id, bytes, DesiredState::Paused)
            .await?;
        let cache = engine.running()?.cache.clone();
        let smaller = u64::from(spec.piece_length) - 1;
        let (entered, wait) = tokio::sync::oneshot::channel();
        *engine.fail_disk_add.lock().unwrap() = Some(entered);
        let mut transition = pin!(engine.change_storage_mode(&id, StorageMode::Disk));
        let resume = tokio::select! {
            sender = wait => sender?,
            result = &mut transition => anyhow::bail!("disk add not reached: {result:?}"),
        };
        let shrink = cache.set_capacity(smaller);
        resume.send(()).unwrap();
        assert!(matches!(
            transition.await,
            Err(EngineError::TransitionFailed { .. })
        ));
        assert!(matches!(
            shrink,
            Err(CacheError::CapacityBelowPieceLength { .. })
        ));
        assert!(engine.status(&id).await?.failure.is_none());
        engine.set_desired_state(&id, DesiredState::Started).await?;
        engine.change_storage_mode(&id, StorageMode::Disk).await?;
        cache.set_capacity(smaller)?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_release_and_orphaned_activation_recover_without_duplicate_handles()
    -> anyhow::Result<()> {
        use std::sync::atomic::Ordering::Relaxed;
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(Vec::new()),
        ));
        engine.start().await?;
        let id = TorrentId::from_random_bytes([77; 16]);
        let bytes = catalog::single_small().metainfo().bytes;
        engine
            .add(&id, &Source::Metainfo(bytes.clone()), DesiredState::Started)
            .await?;
        engine.fail_memory_removal.store(true, Relaxed);
        assert!(engine.release_memory(&id).await.is_err());
        assert!(engine.memory_cleanup_pending(&id));
        assert!(engine.status(&id).await?.failure.is_some());
        assert!(
            engine
                .activate_memory(&id, bytes.clone(), DesiredState::Started)
                .await
                .is_err()
        );
        engine.fail_memory_removal.store(false, Relaxed);
        engine.reconcile_memory(&id).await?;
        assert!(engine.status(&id).await?.failure.is_none());
        assert!(engine.is_deferred(&id));
        engine.fail_initialization.store(true, Relaxed);
        engine.fail_memory_removal.store(true, Relaxed);
        assert!(
            engine
                .activate_memory(&id, bytes.clone(), DesiredState::Started)
                .await
                .is_err()
        );
        assert!(engine.memory_cleanup_pending(&id));
        engine.set_desired_state(&id, DesiredState::Paused).await?;
        engine.fail_memory_removal.store(false, Relaxed);
        engine.fail_initialization.store(false, Relaxed);
        engine
            .activate_memory(&id, bytes, DesiredState::Paused)
            .await?;
        engine.set_desired_state(&id, DesiredState::Started).await?;
        assert!(engine.status(&id).await?.failure.is_none());
        assert!(!engine.memory_cleanup_pending(&id));
        assert!(!engine.is_deferred(&id));
        engine.release_memory(&id).await?;
        engine.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn deferred_torrents_do_not_exhaust_peer_diagnostics() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(Vec::new()),
        ));
        engine.start().await?;
        let mut spec = catalog::multi_boundary();
        spec.layout = torrplay_fixtures::Layout::SingleFile { size_bytes: 128 };
        for index in 0..129 {
            spec.torrent_name = format!("sample-{index}.bin");
            engine
                .defer_memory(
                    &TorrentId::from_random_bytes([index; 16]),
                    &Source::Metainfo(spec.metainfo().bytes),
                )
                .await?;
        }
        let id = TorrentId::from_random_bytes([200; 16]);
        let bytes = catalog::single_small().metainfo().bytes;
        engine
            .add(&id, &Source::Metainfo(bytes.clone()), DesiredState::Started)
            .await?;
        let active = engine.diagnostic_peer_tables().unwrap();
        engine.release_memory(&id).await?;
        let idle = engine.diagnostic_peer_tables().unwrap();
        engine
            .activate_memory(&id, bytes, DesiredState::Started)
            .await?;
        let awake = engine.diagnostic_peer_tables().unwrap();
        engine.remove(&id).await?;
        let deleted = engine.diagnostic_peer_tables().unwrap();
        engine.shutdown().await?;
        for sample in [active, awake] {
            assert_eq!(
                (sample.registered, sample.rows.len(), sample.truncated),
                (1, 1, false)
            );
        }
        for sample in [idle, deleted] {
            assert_eq!(
                (sample.registered, sample.rows.len(), sample.truncated),
                (0, 0, false)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn paused_torrents_do_not_truncate_peer_diagnostics() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(Vec::new()),
        ));
        engine.start().await?;
        let id = TorrentId::from_random_bytes([1; 16]);
        engine
            .add(
                &id,
                &Source::Metainfo(catalog::single_small().metainfo().bytes),
                DesiredState::Started,
            )
            .await?;
        engine.set_desired_state(&id, DesiredState::Paused).await?;
        let paused = engine.diagnostic_peer_tables().unwrap();
        engine
            .add(
                &TorrentId::from_random_bytes([2; 16]),
                &Source::Metainfo(catalog::multi_boundary().metainfo().bytes),
                DesiredState::Started,
            )
            .await?;
        let mixed = engine.diagnostic_peer_tables().unwrap();
        let torrent = engine.torrent(&id)?;
        let busy = {
            let _guard = torrent.state();
            engine.diagnostic_peer_tables().unwrap()
        };
        engine.shutdown().await?;
        assert_eq!(
            (paused.registered, paused.rows.len(), paused.truncated),
            (1, 0, false)
        );
        assert_eq!(
            (mixed.registered, mixed.rows.len(), mixed.truncated),
            (2, 1, false)
        );
        assert!(busy.truncated);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_disk_failure_leaves_storage_free_to_close_during_removal()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(Vec::new()),
        ));
        engine.start().await?;
        let id = TorrentId::from_random_bytes([1; 16]);
        engine
            .add_in(
                &id,
                &Source::Metainfo(catalog::single_small().metainfo().bytes),
                DesiredState::Paused,
                StorageMode::Disk,
            )
            .await?;
        let running = engine.running()?;
        let torrent = engine.torrent(&id)?;
        let operation = torrent.operations.lock().await;
        let live = torrent.state().live.take().unwrap();
        let files = Arc::downgrade(live.files.as_ref().unwrap());
        let mut report = pin!(engine.disk_storage_failed(DiskFailure {
            id,
            files: files.clone(),
        }));
        let pending = report
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending();

        engine.delete_live(&running, live).await?;
        let files_closed = files.upgrade().is_none();
        drop(operation);
        report.await;
        engine.shutdown().await?;

        assert!(pending, "the report waits for the ongoing removal");
        assert!(
            files_closed,
            "the queued report leaves no disk handles open"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn disk_failure_keeps_downloads_visible_stops_playback_and_allows_memory_recovery()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = EngineConfig::new(
            directory.path().to_owned(),
            NetworkConfig::isolated(Vec::new()),
        );
        config.piece_wait_timeout = Duration::from_secs(600);
        let engine = LibrqbitEngine::new(config);
        engine.start().await?;
        let spec = catalog::single_small();
        let id = TorrentId::from_random_bytes([1; 16]);
        engine
            .add_in(
                &id,
                &Source::Metainfo(spec.metainfo().bytes),
                DesiredState::Started,
                StorageMode::Disk,
            )
            .await?;
        let handle = {
            let torrent = engine.torrent(&id)?;
            let state = torrent.state();
            let live = state.live.as_ref().unwrap();
            live.files.as_ref().unwrap().fail_bitfield_writes();
            live.handle.clone()
        };
        let mut reader = engine
            .open_reader(&id, FileIndex(0), ByteRange::new(0, 1).unwrap())
            .await?;
        let (entered, wait) = tokio::sync::oneshot::channel();
        *engine.pause_completed.lock().unwrap() = Some(entered);
        let seeder = Seeder::start_with_peers(
            &spec,
            &spec.metainfo().bytes,
            &[engine.listen_addr().unwrap()],
        )
        .await?;

        let mut bytes = Vec::new();
        let read =
            tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut bytes)).await;
        let resume = tokio::time::timeout(Duration::from_secs(5), wait).await??;
        let during = engine.torrent_statistics(&id).await?.downloaded_bytes;
        resume.send(()).unwrap();
        let torrent = engine.torrent(&id)?;
        drop(tokio::time::timeout(Duration::from_secs(5), torrent.operations.lock()).await?);
        let after = engine.torrent_statistics(&id).await?.downloaded_bytes;
        let paused = handle.is_paused();
        let status = engine.status(&id).await?;
        let progress = handle.stats().progress_bytes;
        engine.restrict_transfers(None).await?;
        assert!(!engine.lock_torrents().suspended.contains_key(&id));
        engine.restore_transfers().await?;
        assert!(engine.status(&id).await?.failure.is_some());
        assert!(Arc::ptr_eq(
            &handle,
            &torrent.state().live.as_ref().unwrap().handle
        ));
        let recovered = if paused {
            match engine.change_storage_mode(&id, StorageMode::Memory).await {
                Ok(()) => engine
                    .open_reader(&id, FileIndex(0), ByteRange::new(0, 1).unwrap())
                    .await
                    .map(drop),
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        engine.shutdown().await?;
        seeder.stop().await;

        assert_eq!(read?.unwrap_err().kind(), ErrorKind::ConnectionAborted);
        assert!(bytes.is_empty());
        assert!(paused);
        assert!(during > 0);
        assert!(after >= during);
        assert!(status.failure.is_some());
        assert_eq!(progress, 0);
        recovered?;
        Ok(())
    }
    #[tokio::test]
    async fn a_detached_failed_torrent_stays_failed_until_it_can_reattach() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let engine = LibrqbitEngine::new(EngineConfig::new(
            directory.path().join("downloads"),
            NetworkConfig::isolated(Vec::new()),
        ));
        engine.start().await?;
        let spec = torrplay_fixtures::catalog::single_small();
        let bytes = spec.metainfo().bytes;
        let id = TorrentId::from_random_bytes([1; 16]);
        engine
            .add(&id, &Source::Metainfo(bytes.clone()), DesiredState::Paused)
            .await?;

        let torrent = engine.torrent(&id)?;
        let running = engine.running()?;
        let live = torrent.state().live.take().expect("the upload is attached");
        engine.delete_live(&running, live).await?;
        {
            // Recreate the engine state of a restart that fails after
            // detaching the old registration and before attaching a new one.
            let mut state = torrent.state();
            state.restart = Some((Arc::from(bytes.clone()), spec.piece_length));
            state.failure = Some(Failure {
                detail: ENGINE_FAILURE.to_owned(),
            });
        }

        running
            .cache
            .set_capacity(u64::from(spec.piece_length) - 1)?;
        engine.set_desired_state(&id, DesiredState::Started).await?;
        assert!(engine.status(&id).await?.failure.is_some());
        assert!(torrent.state().live.is_none());

        engine.set_desired_state(&id, DesiredState::Paused).await?;
        running.cache.set_capacity(u64::from(spec.piece_length))?;
        engine.set_desired_state(&id, DesiredState::Started).await?;
        assert!(engine.status(&id).await?.failure.is_none());
        assert_eq!(engine.metainfo(&id).await?, Some(bytes));
        assert!(torrent.state().live.is_some());
        engine.shutdown().await?;
        Ok(())
    }
}
