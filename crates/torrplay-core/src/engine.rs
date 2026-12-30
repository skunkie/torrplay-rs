// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The torrent engine facade the server talks to.
//!
//! [`Engine`] hides the torrent engine behind operations on torrent IDs,
//! file indexes, and byte ranges, so the server never sees an engine handle
//! or type. The librqbit adapter implements it in `torrplay-engine`; the
//! `fake` feature provides a scripted implementation for tests.
//!
//! The server registers a torrent in the [`Registry`](crate::registry::Registry)
//! before adding it to the engine, keeps desired state in the registry's
//! configuration, and derives observed state from the configuration and
//! [`TorrentStatus`]. Engine methods therefore take IDs the registry issued
//! and never decide whether a torrent exists from the client's point of
//! view.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncRead;

use crate::id::{InfoHashV1, PreloadId, TorrentId};
use crate::lifecycle::{DesiredState, Failure, Readiness, StorageMode};
use crate::metadata::{FileIndex, ReportedMetadata};
use crate::preload::{PreloadRequest, PreloadStatus};
use crate::settings::Settings;
use crate::telemetry::PieceWaits;

/// The input a torrent is created from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The bytes of an uploaded torrent file.
    Metainfo(Vec<u8>),
    /// A magnet URI.
    MagnetUri(String),
}

impl Source {
    /// Returns the JSON Pointer of the request member that carries the
    /// source, for the `errors` entry of a `validation-failed` problem.
    pub fn pointer(&self) -> &'static str {
        match self {
            Self::Metainfo(_) => "/metainfo",
            Self::MagnetUri(_) => "/magnet_uri",
        }
    }
}

/// What the engine learned from a source without adding it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inspection {
    /// The v1 info hash.
    pub info_hash: InfoHashV1,
    /// The metadata of a torrent file; `None` for a magnet URI.
    pub metadata: Option<Arc<ReportedMetadata>>,
    /// The nominal piece length of an uploaded torrent file, in bytes.
    pub piece_length: Option<u32>,
    /// The trackers' announce URLs, in the source's order and without
    /// duplicates. They may carry a private tracker's passkey.
    pub trackers: Vec<String>,
}

/// Why offline inspection could not fit the device's limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InspectionCapacity {
    /// The remaining allowance cannot cover this source.
    #[error("The torrent metadata exceeds this device's inspection budget.")]
    Memory,
    /// A single file path or encoded name cannot fit the client.
    #[error("A torrent name or file path exceeds this device's limit.")]
    Path,
}

/// A source the engine cannot use.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SourceRejection {
    /// The source is not valid torrent metainfo or a parsable magnet URI: a
    /// `validation-failed` problem whose error entry has the source's
    /// [`pointer`](Source::pointer) and this detail.
    #[error("{detail}")]
    Invalid {
        /// What is wrong with the value, phrased for an error entry, such as
        /// "Must be a valid torrent file."
        detail: String,
    },
    /// The source is a valid torrent the engine cannot handle, such as a
    /// v2-only torrent: an `unsupported-torrent` problem.
    #[error("{detail}")]
    Unsupported {
        /// Why the torrent is unsupported.
        detail: String,
    },
}

/// An engine operation that failed.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The engine is not ready: `engine-unavailable`.
    #[error("the torrent engine is unavailable")]
    Unavailable {
        /// When a retry may succeed, if known.
        retry_after: Option<Duration>,
    },
    /// The source cannot be used.
    #[error(transparent)]
    Rejected(#[from] SourceRejection),
    /// The engine has no torrent with the ID.
    #[error("the engine has no torrent with this ID")]
    UnknownTorrent,
    /// The engine already has a torrent with the ID.
    #[error("the engine already has a torrent with this ID")]
    DuplicateTorrent,
    /// The supplied metadata belongs to another info hash.
    #[error("the metadata does not match the torrent's info hash")]
    MetadataMismatch,
    /// The torrent's metadata is not available yet.
    #[error("the torrent's metadata is not available")]
    MetadataUnavailable,
    /// The torrent is paused or failed, so its content cannot be read.
    #[error("the torrent is not started")]
    NotStarted,
    /// The torrent's metadata has no file at the index.
    #[error("the torrent has no file at this index")]
    UnknownFile,
    /// The byte range does not lie within the file.
    #[error("the byte range lies outside the file")]
    RangeOutOfBounds,
    /// The download directory's filesystem has too little free space for a
    /// torrent in disk storage: `insufficient-storage`.
    #[error("the torrent's files need {needed_bytes} bytes, and {available_bytes} are free")]
    InsufficientStorage {
        /// The torrent's total size.
        needed_bytes: u64,
        /// The free space where its files would go.
        available_bytes: u64,
    },
    /// A storage mode transition failed. The detail names the cause.
    #[error("the storage mode transition failed: {detail}")]
    TransitionFailed {
        /// Why, for the torrent resource's `storage_failure`.
        detail: String,
    },
    /// A new cache capacity is below a torrent's piece length.
    #[error("a torrent's {piece_length_bytes}-byte pieces exceed the new cache capacity")]
    CapacityBelowPieceLength {
        /// The longest piece length among the engine's torrents.
        piece_length_bytes: u64,
    },
    /// Creating a preload would exceed the limit of active preloads of one
    /// file, or of all files: `too-many-preloads`.
    #[error("the file, or the engine, has the most active preloads it allows")]
    TooManyPreloads,
    /// The file has no preload with the ID.
    #[error("the file has no preload with this ID")]
    UnknownPreload,
    /// An unexpected engine failure: `internal-error`.
    #[error("the torrent engine failed")]
    Internal(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// The engine's view of a torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentStatus {
    /// The metadata, once uploaded or retrieved. The server validates it
    /// with [`Metadata::identify`](crate::metadata::Metadata::identify).
    pub metadata: Option<Arc<ReportedMetadata>>,
    /// Why the torrent failed, if it did.
    pub failure: Option<Failure>,
}

/// A half-open range of byte offsets within a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    start: u64,
    end: u64,
}

impl ByteRange {
    /// Returns the range from `start` up to, but excluding, `end`, or `None`
    /// if `start` exceeds `end`.
    pub fn new(start: u64, end: u64) -> Option<Self> {
        (start <= end).then_some(Self { start, end })
    }

    /// Returns the first offset.
    pub fn start(self) -> u64 {
        self.start
    }

    /// Returns the offset after the last byte.
    pub fn end(self) -> u64 {
        self.end
    }

    /// Returns the number of bytes.
    pub fn len_bytes(self) -> u64 {
        self.end - self.start
    }

    /// Returns whether the range has no bytes.
    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// A fraction from 0.0 to 1.0 inclusive.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct Ratio(f64);

impl Ratio {
    /// Returns the ratio, or `None` outside 0.0 to 1.0 or for NaN.
    pub fn new(value: f64) -> Option<Self> {
        (0.0..=1.0).contains(&value).then_some(Self(value))
    }

    /// Returns the value.
    pub fn get(self) -> f64 {
        self.0
    }
}

/// A torrent's pieces as BEP 3 bitfields, the contract's `pieces` member of
/// `TorrentStatistics`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PieceMap {
    /// The number of pieces in the torrent.
    pub piece_count: u32,
    /// The pieces held that have passed their hash checks.
    pub verified: Vec<u8>,
    /// The pieces not yet verified of which some bytes have been received.
    pub partial: Vec<u8>,
}

/// Whether a stream is using a reader, or it waits for one to continue it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderState {
    /// A stream is reading.
    Active,
    /// The reader waits for a stream to continue it.
    Idle,
}

/// A reader of one of a torrent's files, the contract's `TorrentReader` with
/// the file's position in the engine's list in place of its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TorrentReader {
    /// The file being read.
    pub file_index: FileIndex,
    /// The reader's offset in the file, as of the last piece it reached.
    pub offset_bytes: u64,
    /// The index of the torrent's piece at that offset.
    pub piece_index: u32,
    /// Whether a stream is reading.
    pub state: ReaderState,
}

/// Transfer and peer measurements, pieces, and readers for a torrent, the
/// contract's `TorrentStatistics` without links.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TorrentStatistics {
    /// Bytes downloaded in this process across pause, idle release and
    /// storage changes. A restart or backup restore resets the count.
    pub downloaded_bytes: u64,
    /// Bytes uploaded from disk in this process, retained across pause,
    /// idle release and storage changes until restart or backup restore.
    pub uploaded_bytes: u64,
    /// The current download rate.
    pub download_rate_bytes_per_second: u64,
    /// The current upload rate; 0 in memory storage mode.
    pub upload_rate_bytes_per_second: u64,
    /// The number of connected peers.
    pub peer_count: u64,
    /// The fraction of the torrent's pieces currently held, or `None` until
    /// metadata is available.
    pub completion_ratio: Option<Ratio>,
    /// Held pieces, or `None` when unknown. Storage swaps and idle release
    /// retain a snapshot until settlement. Idle maps have all bits clear.
    pub pieces: Option<PieceMap>,
    /// The torrent's active and idle readers.
    pub readers: Vec<TorrentReader>,
}

/// The global piece cache's capacity and usage, the contract's
/// `CacheStatistics` without links.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStatistics {
    /// The configured cache capacity.
    pub capacity_bytes: u64,
    /// Cache usage includes pending allocations, resident piece buffers,
    /// retained reusable buffers, and detached buffers awaiting teardown.
    pub usage_bytes: u64,
    /// Bytes in resident piece buffers.
    pub resident_bytes: u64,
    /// The full length of each resident piece covered by at least one
    /// pinned range, counted once.
    pub pinned_bytes: u64,
    /// The number of pieces evicted since the process started.
    pub eviction_count: u64,
}

/// Peer connection attempts that ended, by outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnectionOutcomes {
    /// Attempts that connected.
    pub succeeded: u64,
    /// Attempts that failed.
    pub failed: u64,
}

/// Peer connection attempts since the process started, by transport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerConnections {
    /// Over TCP.
    pub tcp: ConnectionOutcomes,
    /// Over uTP.
    pub utp: ConnectionOutcomes,
    /// Through a SOCKS proxy.
    pub socks: ConnectionOutcomes,
}

/// Hash checks of downloaded pieces since the process started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HashChecks {
    /// Pieces whose hash matched.
    pub passed: u64,
    /// Pieces whose hash did not match: bad data from a peer.
    pub failed: u64,
}

/// Measurements across every torrent and reader of the engine, the parts of
/// the contract's `Statistics` the engine knows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EngineStatistics {
    /// Readers serving a stream in progress.
    pub active_reader_count: u64,
    /// Idle readers.
    pub idle_reader_count: u64,
    /// Connected peers summed over torrents.
    pub peer_count: u64,
    /// Piece data downloaded from peers since the process started, without
    /// duplicates.
    pub downloaded_bytes: u64,
    /// Piece data uploaded to peers since the process started.
    pub uploaded_bytes: u64,
    /// The download rate of every torrent together.
    pub download_rate_bytes_per_second: u64,
    /// The upload rate of every torrent together.
    pub upload_rate_bytes_per_second: u64,
    /// Connection attempts to peers.
    pub peer_connections: PeerConnections,
    /// Hash checks of downloaded pieces.
    pub hash_checks: HashChecks,
    /// Readers' waits for missing pieces.
    pub piece_waits: PieceWaits,
}

/// One lifetime of remote demand. A missing owner denotes private playback.
#[derive(Clone, Debug, Default)]
pub struct TransferOwner(Arc<std::sync::atomic::AtomicBool>);

impl PartialEq for TransferOwner {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for TransferOwner {}

tokio::task_local! { static OWNER: TransferOwner; }

impl TransferOwner {
    pub fn current() -> Option<Self> {
        OWNER.try_with(Clone::clone).ok()
    }
    pub async fn scope<T>(&self, work: impl Future<Output = T>) -> T {
        OWNER.scope(self.clone(), work).await
    }
    pub fn retire(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
    pub fn retired(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// A requested DHT can lack a socket after a mobile startup bind failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhtState {
    Disabled,
    Deferred,
    Enabled,
}

impl From<bool> for DhtState {
    fn from(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// The torrent engine facade.
///
/// Every asynchronous method returns [`EngineError::Unavailable`] while
/// [`readiness`](Self::readiness) is not [`Readiness::Ready`]. Methods that
/// take a torrent ID return [`EngineError::UnknownTorrent`] for an ID the
/// engine does not hold. Implementations bound their waits, keep blocking
/// work off the async runtime, and never block a caller on another torrent's
/// operation.
pub trait Engine: Send + Sync + 'static {
    /// Remove retained demand for a listener after closing admission.
    fn release_transfers(&self, _owner: &TransferOwner) {}

    /// Close all demand on the old library at the restore commit boundary.
    fn retire_library_transfers(&self) {}

    /// A byte-range reader over a file's content.
    type Reader: AsyncRead + Send + Unpin + 'static;

    /// Returns whether the engine can serve requests. It answers from state
    /// the engine already holds and never waits.
    fn readiness(&self) -> Readiness;

    /// Takes the settings the engine uses, before it starts or while it
    /// runs, as the lifecycle's Settings section describes: the piece wait
    /// bound for waits that begin afterward, the idle timeout and limits at
    /// once, releasing idle readers past them, the peer limit for torrents
    /// that start afterward, and the cache capacity at once, evicting down
    /// to a smaller one. The drain period is the application's.
    ///
    /// Only a smaller cache capacity can be refused: one below the piece
    /// length of a torrent the engine holds is
    /// [`EngineError::CapacityBelowPieceLength`], and a refused change
    /// changes nothing.
    fn apply_settings(&self, settings: &Settings) -> Result<(), EngineError>;

    /// Applies the operator's stored extra trackers to public torrents.
    fn set_additional_trackers(&self, _trackers: &[String]) {}

    /// Turns the DHT on or off, before the engine starts or while it runs.
    /// Turning it off ends every torrent's DHT search at once, while their
    /// trackers and connected peers remain; turning it on serves torrents
    /// as they start. Settings' own `dht_enabled` is not read by
    /// [`apply_settings`](Self::apply_settings), since the application
    /// decides it with the command line's override. A DHT that cannot start,
    /// such as when its socket cannot be bound, leaves it off and is
    /// [`EngineError::Internal`].
    fn set_dht(&self, enabled: bool) -> impl Future<Output = Result<(), EngineError>> + Send {
        async move { self.replace_dht(enabled.into()).await.map(drop) }
    }

    /// Return the previous request and socket state together for rollback.
    fn replace_dht(
        &self,
        state: DhtState,
    ) -> impl Future<Output = Result<DhtState, EngineError>> + Send;

    /// Inspects a source without adding a torrent, contacting peers, or
    /// prefetching. Returns the v1 info hash and, for a torrent file, its
    /// metadata as the engine would report it, or
    /// [`EngineError::Rejected`]: [`SourceRejection::Invalid`] for input
    /// that is not valid metainfo or a parsable magnet URI, and
    /// [`SourceRejection::Unsupported`] for a v2-only torrent. A hybrid
    /// torrent is accepted as a v1 torrent. Inspection reports the piece
    /// length independently of the storage mode.
    fn inspect(
        &self,
        source: &Source,
    ) -> impl Future<Output = Result<Inspection, EngineError>> + Send;

    /// Validate a source without starting a session during backup preflight.
    /// Report device limits separately from validation failures.
    fn inspect_offline(
        _source: &Source,
        _remaining: &mut usize,
    ) -> Result<Result<Inspection, EngineError>, InspectionCapacity> {
        Err(InspectionCapacity::Memory)
    }

    /// Adds a torrent under `id`, which the registry issued, from a source
    /// [`inspect`](Self::inspect) accepted. A torrent file's metadata is used
    /// immediately; a magnet URI starts metadata retrieval while the torrent
    /// is started. Returns once the engine holds the torrent, without waiting
    /// for peers. Returns [`EngineError::DuplicateTorrent`] if `id` is taken.
    fn add(
        &self,
        id: &TorrentId,
        source: &Source,
        desired_state: DesiredState,
    ) -> impl Future<Output = Result<(), EngineError>> + Send {
        self.add_in(id, source, desired_state, StorageMode::Memory)
    }

    /// Checks that the cache can hold a piece of this size and prevents it
    /// from shrinking below that size until the returned guard is dropped.
    fn reserve_memory(&self, piece_length: u32) -> Result<impl Send, EngineError>;

    /// Adds a torrent as [`add`](Self::add) does, in `storage_mode`. Memory
    /// storage rejects pieces larger than the cache capacity with
    /// [`SourceRejection::Unsupported`]. A torrent file in disk storage
    /// whose files the download directory cannot hold is
    /// [`SourceRejection::Unsupported`], and one with too little free space
    /// for them [`EngineError::InsufficientStorage`].
    /// A disk torrent can start from a resume bitfield when the engine
    /// accepts it and startup permits reuse. A magnet URI in disk storage
    /// is checked once its metadata arrives.
    fn add_in(
        &self,
        id: &TorrentId,
        source: &Source,
        desired_state: DesiredState,
        storage_mode: StorageMode,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Reopen a stored registration. A restricted engine may install it
    /// suspended until transfer policy permits it to run.
    fn restore_in(
        &self,
        id: &TorrentId,
        source: &Source,
        desired_state: DesiredState,
        storage_mode: StorageMode,
    ) -> impl Future<Output = Result<(), EngineError>> + Send {
        self.add_in(id, source, desired_state, storage_mode)
    }

    /// Restore a validated memory torrent without starting discovery.
    fn defer_memory(
        &self,
        id: &TorrentId,
        source: &Source,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Whether a memory torrent is awaiting activation.
    fn is_deferred(&self, id: &TorrentId) -> bool;

    /// Whether a failed memory operation still owns a session registration.
    fn memory_cleanup_pending(&self, id: &TorrentId) -> bool;

    /// Retry removal of the exact session entry held by the failed operation.
    fn reconcile_memory(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Playback readers (including parked ones) and nonterminal preloads.
    /// Internal index readers protect teardown but do not renew user demand.
    fn has_demand(&self, id: &TorrentId) -> bool;

    /// Most recent departure of a playback reader or nonterminal preload
    /// on this registration. Consult only after checking for active demand.
    fn last_demand_end(&self, id: &TorrentId) -> Option<tokio::time::Instant>;

    /// Release the session handle while retaining the identity and cache constraint.
    fn release_memory(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Install a session handle for this registration from saved metainfo.
    fn activate_memory(
        &self,
        id: &TorrentId,
        bytes: Vec<u8>,
        desired: DesiredState,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Open an internal reader that cannot consume or park a playback reader.
    fn open_internal_reader(
        &self,
        id: &TorrentId,
        file: FileIndex,
        range: ByteRange,
    ) -> impl Future<Output = Result<Self::Reader, EngineError>> + Send {
        self.open_reader(id, file, range)
    }

    /// Reserve admission before discovery. Dropping an unused reservation cancels it.
    fn reserve_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: &PreloadId,
    ) -> Result<impl Send, EngineError>;

    /// Gives a torrent without metadata the metadata of an uploaded torrent
    /// file with the same info hash, ending metadata retrieval. The torrent
    /// keeps its desired state; peers found during retrieval may have to
    /// connect again. Does nothing if the torrent already has metadata.
    /// Returns [`EngineError::MetadataMismatch`] for another info hash and
    /// [`EngineError::Rejected`] for bytes `inspect` would reject.
    fn supply_metadata(
        &self,
        id: &TorrentId,
        metainfo: &[u8],
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Checks that a torrent can move to `storage_mode` without changing
    /// anything: disk storage for files the download directory cannot hold
    /// is [`SourceRejection::Unsupported`], too little free space for them
    /// [`EngineError::InsufficientStorage`], and memory storage for pieces
    /// longer than cache capacity [`SourceRejection::Unsupported`]. A
    /// torrent without metadata passes; it is checked once metadata arrives.
    fn check_storage_mode(
        &self,
        id: &TorrentId,
        storage_mode: StorageMode,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Moves a torrent to `storage_mode` and returns when the engine uses it.
    /// Readers continue after a successful swap or rollback. If adding the
    /// replacement fails, the engine tries to restore the previous mode.
    /// If that also fails, it fails the torrent and cancels its streams.
    /// A torrent without metadata records the mode for use when metadata
    /// arrives.
    fn change_storage_mode(
        &self,
        id: &TorrentId,
        storage_mode: StorageMode,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Applies a desired state and returns once the engine accepted it; the
    /// status follows when the change is applied. Pausing closes peer
    /// connections, stops metadata retrieval, and releases the torrent's
    /// readers. Starting a failed torrent that was paused since it failed
    /// clears its failure and restarts it. Setting the current value again
    /// does nothing.
    fn set_desired_state(
        &self,
        id: &TorrentId,
        desired_state: DesiredState,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Apply committed intent after a staged activation or configuration rollback.
    /// A service restriction may defer resuming until admission reopens.
    fn apply_persisted_state(
        &self,
        id: &TorrentId,
        desired_state: DesiredState,
    ) -> impl Future<Output = Result<(), EngineError>> + Send {
        self.set_desired_state(id, desired_state)
    }

    /// Pauses a metadata-ready memory torrent, removes its preloads, evicts
    /// its pieces, and confirms that it can be resumed with an empty cache.
    fn pause_for_grace(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Resumes the same verified registration without retrying a failed one.
    fn resume_from_grace(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Starts a grace registration after promotion commits. Unlike a reader,
    /// a persisted start can wait for a transfer restriction to end.
    fn promote_from_grace(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<(), EngineError>> + Send {
        self.resume_from_grace(id)
    }

    /// Removes a torrent, cancels its readers, stops metadata retrieval,
    /// closes its peer connections, and detaches its cached pieces without
    /// counting evictions. Detached buffers stay charged until background
    /// teardown frees them. For disk storage, the engine closes its files
    /// and attempts to remove the directory and resume bitfield.
    fn remove(&self, id: &TorrentId) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Removes torrents for a restore, preserving directories and resume
    /// bitfields for IDs in `keep`. It then attempts to remove remaining
    /// entries named like torrent IDs outside `keep`.
    fn remove_all(
        &self,
        keep: &HashSet<TorrentId>,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Returns a torrent's metadata, once available, and failure. In memory
    /// storage, metadata with pieces longer than the cache capacity fails
    /// the torrent with a detail naming both lengths.
    fn status(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<TorrentStatus, EngineError>> + Send;

    /// Returns a torrent's torrent file once its metadata is available: an
    /// uploaded one's original bytes, or, for a magnet URI, the one built from
    /// the retrieved info dictionary and the URI's trackers, which the
    /// application stores. `None` while metadata is unavailable, or while the
    /// engine cannot produce the bytes yet.
    fn metainfo(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, EngineError>> + Send;

    /// Opens a reader for `range` of the file at `file` in the engine's file
    /// list, continuing an idle reader of the file where one exists. The
    /// reader yields exactly the range's bytes, waiting for each missing
    /// piece for at most the piece wait bound and then failing with an I/O
    /// error. Pausing, failure, and removal cancel it, and it fails with an
    /// I/O error too. Dropping a reader that has not failed keeps it idle for
    /// the idle timeout, with its pins and piece priorities, so the next
    /// range of the file can continue it.
    /// Returns [`EngineError::MetadataUnavailable`] without metadata,
    /// [`EngineError::NotStarted`] for a paused or failed torrent,
    /// [`EngineError::UnknownFile`] for an index outside the file list, and
    /// [`EngineError::RangeOutOfBounds`] for a range past the file's end.
    fn open_reader(
        &self,
        id: &TorrentId,
        file: FileIndex,
        range: ByteRange,
    ) -> impl Future<Output = Result<Self::Reader, EngineError>> + Send;

    /// Creates a preload of the file at `file` under `preload`, which the
    /// server issued, and returns its status at once, while it downloads, as
    /// the lifecycle's Preloads section describes. Returns
    /// [`EngineError::MetadataUnavailable`] without metadata,
    /// [`EngineError::NotStarted`] for a paused or failed torrent,
    /// [`EngineError::UnknownFile`] for an index outside the file list,
    /// [`EngineError::RangeOutOfBounds`] for an offset at or past the
    /// file's end, and [`EngineError::TooManyPreloads`] past the limits.
    fn create_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: PreloadId,
        request: PreloadRequest,
    ) -> impl Future<Output = Result<PreloadStatus, EngineError>> + Send;

    /// Returns the file's preloads, active and recently ended, in creation
    /// order. Returns [`EngineError::MetadataUnavailable`] without metadata
    /// and [`EngineError::UnknownFile`] for an index outside the file list.
    fn preloads(
        &self,
        id: &TorrentId,
        file: FileIndex,
    ) -> impl Future<Output = Result<Vec<PreloadStatus>, EngineError>> + Send;

    /// Returns one of the file's preloads, or
    /// [`EngineError::UnknownPreload`], as well as the errors of
    /// [`preloads`](Self::preloads).
    fn preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: &PreloadId,
    ) -> impl Future<Output = Result<PreloadStatus, EngineError>> + Send;

    /// Cancels and removes one of the file's preloads, releasing its pins
    /// and piece priorities, with the errors of [`preload`](Self::preload).
    fn cancel_preload(
        &self,
        id: &TorrentId,
        file: FileIndex,
        preload: &PreloadId,
    ) -> impl Future<Output = Result<(), EngineError>> + Send;

    /// Returns a torrent's transfer and peer statistics.
    fn torrent_statistics(
        &self,
        id: &TorrentId,
    ) -> impl Future<Output = Result<TorrentStatistics, EngineError>> + Send;

    /// Returns the piece cache's statistics.
    fn cache_statistics(&self)
    -> impl Future<Output = Result<CacheStatistics, EngineError>> + Send;

    /// Returns the measurements across every torrent and reader.
    fn engine_statistics(
        &self,
    ) -> impl Future<Output = Result<EngineStatistics, EngineError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ranges_are_half_open() {
        let range = ByteRange::new(10, 15).unwrap();
        assert_eq!(range.len_bytes(), 5);
        assert!(!range.is_empty());
        assert!(ByteRange::new(7, 7).unwrap().is_empty());
        assert_eq!(ByteRange::new(8, 7), None);
    }

    #[test]
    fn ratios_lie_between_zero_and_one() {
        for valid in [0.0, 0.5, 1.0] {
            assert_eq!(Ratio::new(valid).map(Ratio::get), Some(valid));
        }
        for invalid in [-0.1, 1.000_001, f64::NAN, f64::INFINITY] {
            assert_eq!(Ratio::new(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn sources_name_their_request_member() {
        assert_eq!(Source::Metainfo(Vec::new()).pointer(), "/metainfo");
        assert_eq!(Source::MagnetUri(String::new()).pointer(), "/magnet_uri");
    }
}
