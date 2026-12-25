// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! librqbit storage backed by the [`PieceCache`], for torrents in memory
//! storage mode.
//!
//! librqbit addresses storage by file and file-relative offset. Pieces can
//! span files, so each read and write is translated to torrent offsets and
//! split at piece boundaries before it reaches the cache.
//!
//! librqbit asks [`TorrentStorage::reserve_piece`] before it requests a
//! piece, and the cache reserves the piece's room then or makes the request
//! wait for the evictor. Eviction goes through librqbit's completion
//! invalidation, which calls [`TorrentStorage::on_piece_invalidated_if`]
//! under the state lock of the torrent whose piece is being evicted. A
//! reader that races with invalidation retries its completion check.
//! A write to an unreserved piece may evict verified pieces to cover a
//! shortfall beyond the capacity already being released. The cache checks
//! that the initiating writer is still active under the lock that removes
//! the victim's piece. If room is still unavailable, the write is dropped.
//! The missing chunk causes the piece to fail its hash check and be fetched
//! again.
//!
//! The storage reports write failures through the factory's failure channel
//! so the engine can cancel the torrent's streams promptly. Revoking a
//! storage instance during pause rejects its late writes without recording
//! a storage failure.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use anyhow::Context;
use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{ManagedTorrent, ManagedTorrentShared, TorrentMetadata};
use librqbit_core::hash_id::Id20;
use librqbit_core::lengths::{Lengths, ValidPieceIndex};
use tokio::sync::mpsc::UnboundedSender;

use crate::cache::{CacheError, EngineTorrent, PieceCache, Reservation, TorrentKey};

/// The maximum eviction rounds before the final attempt to write a block.
const EVICTION_ROUND_LIMIT: usize = 4;

/// Creates a [`MemoryStorage`] for each torrent added with it.
#[derive(Clone)]
pub struct MemoryStorageFactory {
    inspection_budget: Option<usize>,
    cache: Arc<PieceCache>,
    // Torrents created but not attached yet, by librqbit torrent ID.
    unattached: Arc<Mutex<HashMap<usize, Unattached>>>,
    // Where torrents whose storage failed a write are reported.
    failures: Option<UnboundedSender<TorrentKey>>,
    // Verified pieces to store for torrents about to be added, by info hash.
    seeds: Arc<Mutex<HashMap<Id20, Seeds>>>,
}

/// Verified pieces a torrent starts with in the cache: each piece index and
/// its bytes.
type Seeds = Vec<(u32, Vec<u8>)>;

/// A torrent's storage that is not attached yet.
struct Unattached {
    key: TorrentKey,
    layout: Layout,
    health: Arc<Health>,
}

/// Whether a torrent's storage failed, shared by its storage and its
/// [`CachedTorrent`].
#[derive(Default)]
struct Health {
    failed: AtomicBool,
    fetched: Mutex<Option<Box<dyn Fn() -> u64 + Send + Sync>>>,
    failed_downloads: AtomicU64,
    // Makes every later write fail, for tests of storage failure.
    #[cfg(feature = "faults")]
    fail_writes: AtomicBool,
}

/// Where a torrent's pieces and files lie.
#[derive(Clone)]
pub(crate) struct Layout {
    pub(crate) lengths: Lengths,
    /// The offset in the torrent and the length of each file.
    pub(crate) files: Vec<(u64, u64)>,
}

impl Layout {
    /// Where piece `piece` lies in the torrent's files: for each file it
    /// touches, the file's index, the offset in the file, and the range of
    /// the piece's bytes there.
    pub(crate) fn piece_spans(
        &self,
        piece: u32,
    ) -> anyhow::Result<Vec<(usize, u64, Range<usize>)>> {
        let index = self
            .lengths
            .validate_piece_index(piece)
            .with_context(|| format!("no piece {piece} in the torrent"))?;
        let start = u64::from(piece) * u64::from(self.lengths.default_piece_length());
        let end = start + u64::from(self.lengths.piece_length(index));
        let mut spans = Vec::new();
        for (file_id, &(file_start, file_length)) in self.files.iter().enumerate() {
            let from = start.max(file_start);
            let to = end.min(file_start + file_length);
            if from < to {
                spans.push((
                    file_id,
                    from - file_start,
                    usize::try_from(from - start)?..usize::try_from(to - start)?,
                ));
            }
        }
        Ok(spans)
    }

    /// The length of piece `piece`.
    pub(crate) fn piece_length(&self, piece: u32) -> Option<usize> {
        let index = self.lengths.validate_piece_index(piece)?;
        Some(self.lengths.piece_length(index) as usize)
    }

    /// The layout of a torrent with `metadata`.
    pub(crate) fn of(metadata: &TorrentMetadata) -> Self {
        Self {
            lengths: *metadata.lengths(),
            files: metadata
                .file_infos
                .iter()
                .map(|file| (file.offset_in_torrent, file.len))
                .collect(),
        }
    }
}

impl MemoryStorageFactory {
    pub(crate) fn with_inspection_budget(mut self, budget: Option<usize>) -> Self {
        self.inspection_budget = budget;
        self
    }

    /// Creates a factory whose torrents share `cache`.
    pub fn new(cache: Arc<PieceCache>) -> Self {
        Self {
            cache,
            inspection_budget: None,
            unattached: Arc::default(),
            failures: None,
            seeds: Arc::default(),
        }
    }

    /// Makes the next torrent added with `info_hash` start with `pieces` in
    /// the cache as verified pieces, each a piece index and its bytes, as a
    /// transition from disk storage does. The addition fails if one does not
    /// fit.
    pub fn seed(&self, info_hash: Id20, pieces: Seeds) -> anyhow::Result<()> {
        self.seeds
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .insert(info_hash, pieces);
        Ok(())
    }

    /// Reports the key of each torrent whose storage fails a write to
    /// `failures`, once per torrent.
    pub fn with_failure_reports(mut self, failures: UnboundedSender<TorrentKey>) -> Self {
        self.failures = Some(failures);
        self
    }

    /// Returns the factory in the boxed form librqbit's options take.
    pub fn into_boxed(self) -> BoxStorageFactory {
        self.boxed()
    }

    /// Lets the cache evict the pieces of `torrent`, which was added with
    /// this factory, by invalidating their completion in the engine.
    pub fn attach(&self, torrent: &Arc<ManagedTorrent>) -> anyhow::Result<CachedTorrent> {
        let Unattached {
            key,
            layout,
            health,
        } = self
            .unattached
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .remove(&torrent.id())
            .context("the torrent has no memory storage from this factory")?;
        let engine = Arc::new(EngineHandle {
            torrent: Arc::downgrade(torrent),
            lengths: layout.lengths,
        });
        self.cache.attach_engine(key, engine.clone())?;
        Ok(CachedTorrent {
            cache: self.cache.clone(),
            key,
            layout,
            engine,
            health,
        })
    }
}

/// A torrent whose pieces the cache may evict.
pub struct CachedTorrent {
    pub(crate) cache: Arc<PieceCache>,
    pub(crate) key: TorrentKey,
    pub(crate) layout: Layout,
    engine: Arc<EngineHandle>,
    health: Arc<Health>,
}

impl CachedTorrent {
    /// Records whether the torrent is started. The pieces of paused and
    /// failed torrents are evicted first.
    pub fn set_started(&self, started: bool) -> Result<(), CacheError> {
        self.cache.set_started(self.key, started)
    }

    /// Detaches every piece after torrent deletion so cleanup can start
    /// before librqbit drops the storage on its last peer task. Detached
    /// buffers stay charged until freed. Reusable buffers stay charged in
    /// the retained pool until reused or freed. Later reads and writes of
    /// the torrent fail.
    pub fn release(&self) -> Result<(), CacheError> {
        self.cache.release_torrent(self.key)
    }

    /// Evicts the given verified pieces through completion invalidation and
    /// returns how many the engine marked missing.
    pub fn evict(&self, pieces: &[u32]) -> anyhow::Result<usize> {
        self.engine.invalidate(pieces, None)
    }

    // librqbit discards its live counters after a fatal write. Read the
    // generation's atomics before returning that error, without locking the
    // parent handle or keeping its peer session alive.
    pub(crate) fn track_downloads(&self, handle: &ManagedTorrent) {
        if let Some(live) = handle.live() {
            let weak = Arc::downgrade(&live);
            *self
                .health
                .fetched
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
                weak.upgrade()
                    .map_or(0, |live| live.stats_snapshot().fetched_bytes)
            }));
        }
    }

    // A peer can still deliver a block between the failed write and
    // librqbit stopping the live generation. Preserve any later observation.
    pub(crate) fn failed_downloads(&self, observed: u64) -> u64 {
        self.health
            .failed_downloads
            .fetch_max(observed, Ordering::AcqRel)
            .max(observed)
    }

    /// Whether the torrent's storage failed a write, which fails the torrent.
    pub fn has_failed(&self) -> bool {
        self.health.failed.load(Ordering::Acquire)
    }

    /// Makes every later write of the torrent fail, as a storage failure
    /// would.
    #[cfg(feature = "faults")]
    pub fn fail_writes(&self) {
        self.health.fail_writes.store(true, Ordering::Release);
    }

    /// Whether a piece of the torrent has a buffer in the cache.
    pub fn is_resident(&self, piece: u32) -> Result<bool, CacheError> {
        self.cache.is_resident(self.key, piece)
    }
}

struct EngineHandle {
    // Weak, so the cache never keeps a deleted torrent alive.
    torrent: Weak<ManagedTorrent>,
    lengths: Lengths,
}

impl EngineTorrent for EngineHandle {
    fn reselect(&self) {
        if let Some(torrent) = self.torrent.upgrade() {
            torrent.reselect_pieces();
        }
    }

    fn invalidate(
        &self,
        pieces: &[u32],
        writes_enabled: Option<&AtomicBool>,
    ) -> anyhow::Result<usize> {
        let torrent = self.torrent.upgrade().context("the torrent was deleted")?;
        let pieces: Vec<_> = pieces
            .iter()
            .filter_map(|&piece| self.lengths.validate_piece_index(piece))
            .collect();
        torrent.invalidate_pieces_if(&pieces, writes_enabled)
    }
}

impl StorageFactory for MemoryStorageFactory {
    type Storage = MemoryStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<MemoryStorage> {
        crate::inspect::admit(metadata, self.inspection_budget)?;
        let key = self
            .cache
            .register_torrent(metadata.lengths().default_piece_length())?;
        let seeds = self
            .seeds
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .remove(&shared.info_hash)
            .unwrap_or_default();
        for (piece, bytes) in seeds {
            if let Err(error) = self.cache.seed(key, piece, &bytes) {
                self.cache.release_torrent(key)?;
                return Err(anyhow::Error::new(error)
                    .context("the cache has no room for the pieces carried over"));
            }
        }
        let health = Arc::new(Health::default());
        self.unattached
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .insert(
                shared.id,
                Unattached {
                    key,
                    layout: Layout::of(metadata),
                    health: health.clone(),
                },
            );
        let pieces = TorrentPieces {
            cache: self.cache.clone(),
            key,
            lengths: *metadata.lengths(),
            file_offsets: metadata
                .file_infos
                .iter()
                .map(|file| file.offset_in_torrent)
                .collect(),
            health,
            failures: self.failures.clone(),
        };
        Ok(MemoryStorage {
            pieces: Mutex::new(Some(Arc::new(pieces))),
            writes_enabled: AtomicBool::new(true),
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

/// One torrent's view of the cache. Dropping the last holder, when the
/// torrent is deleted, releases its pieces.
struct TorrentPieces {
    cache: Arc<PieceCache>,
    key: TorrentKey,
    lengths: Lengths,
    file_offsets: Vec<u64>,
    health: Arc<Health>,
    failures: Option<UnboundedSender<TorrentKey>>,
}

impl TorrentPieces {
    /// Calls `op` for each piece that bytes `offset..offset + len` of file
    /// `file_id` touch, with the piece index, the piece's length, the offset
    /// within the piece, and the range of the caller's buffer it covers.
    fn for_each_piece(
        &self,
        file_id: usize,
        offset: u64,
        len: usize,
        mut op: impl FnMut(u32, usize, usize, std::ops::Range<usize>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let file_offset = *self
            .file_offsets
            .get(file_id)
            .with_context(|| format!("no file {file_id} in the torrent"))?;
        let piece_length = u64::from(self.lengths.default_piece_length());
        let mut position = file_offset + offset;
        let mut done = 0;
        while done < len {
            let index = u32::try_from(position / piece_length)?;
            let piece = self
                .lengths
                .validate_piece_index(index)
                .with_context(|| format!("torrent offset {position} is past the last piece"))?;
            let this_length = self.lengths.piece_length(piece) as usize;
            let in_piece = usize::try_from(position % piece_length)?;
            let take = (len - done).min(this_length.saturating_sub(in_piece));
            if take == 0 {
                anyhow::bail!("torrent offset {position} is past the end of piece {index}");
            }
            op(index, this_length, in_piece, done..done + take)?;
            done += take;
            position += take as u64;
        }
        Ok(())
    }
}

impl TorrentPieces {
    /// Records a failed write, reporting the torrent the first time.
    fn failed(&self) {
        let first = !self.health.failed.swap(true, Ordering::AcqRel);
        if let Some(fetched) = self
            .health
            .fetched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            self.health
                .failed_downloads
                .fetch_max(fetched(), Ordering::Release);
        }
        if first && let Some(failures) = &self.failures {
            // A closed channel means the engine is stopping.
            let _ = failures.send(self.key);
        }
    }

    fn write(
        &self,
        piece: u32,
        piece_length: usize,
        offset: usize,
        data: &[u8],
        writes_enabled: &AtomicBool,
    ) -> anyhow::Result<()> {
        #[cfg(feature = "faults")]
        if self.health.fail_writes.load(Ordering::Acquire) {
            anyhow::bail!("an injected storage failure");
        }
        for _ in 0..EVICTION_ROUND_LIMIT {
            match self.cache.write_from_storage(
                self.key,
                piece,
                piece_length,
                offset,
                data,
                writes_enabled,
            ) {
                Err(CacheError::CapacityExceeded { needed_bytes, .. }) => {
                    let batches = self
                        .cache
                        .write_eviction_candidates(needed_bytes, writes_enabled)?;
                    if batches.is_empty() {
                        break;
                    }
                    for batch in batches {
                        if !writes_enabled.load(Ordering::Acquire) {
                            return Err(CacheError::StorageTaken.into());
                        }
                        // A torrent that cannot invalidate, for example
                        // because it was deleted, frees nothing; the next
                        // round picks other pieces, and the last write
                        // reports the shortfall.
                        let _ = batch.engine.invalidate(&batch.pieces, Some(writes_enabled));
                    }
                }
                result => return Ok(result?),
            }
        }
        match self.cache.write_from_storage(
            self.key,
            piece,
            piece_length,
            offset,
            data,
            writes_enabled,
        ) {
            Err(CacheError::CapacityExceeded {
                usage_bytes,
                capacity_bytes,
                ..
            }) => {
                tracing::warn!(
                    piece,
                    usage_bytes,
                    capacity_bytes,
                    "a write to a piece without a reservation found the cache full and was dropped"
                );
                Ok(())
            }
            result => Ok(result?),
        }
    }
}

impl Drop for TorrentPieces {
    fn drop(&mut self) {
        // A poisoned cache cannot be repaired here; its later operations
        // report the poisoning instead.
        let _ = self.cache.release_torrent(self.key);
    }
}

/// A torrent's storage in the piece cache.
pub struct MemoryStorage {
    // `take` moves the pieces to a new storage when librqbit pauses the
    // torrent, which leaves this one unusable, as the trait requires.
    pieces: Mutex<Option<Arc<TorrentPieces>>>,
    writes_enabled: AtomicBool,
}

impl MemoryStorage {
    fn pieces(&self) -> anyhow::Result<Arc<TorrentPieces>> {
        self.pieces
            .lock()
            .map_err(|_| anyhow::anyhow!("the storage was poisoned"))?
            .clone()
            .context("the storage was taken by a later state of the torrent")
    }
}

impl TorrentStorage for MemoryStorage {
    fn init(
        &mut self,
        _shared: &ManagedTorrentShared,
        _metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let pieces = self.pieces()?;
        pieces.for_each_piece(file_id, offset, buf.len(), |piece, _, in_piece, range| {
            Ok(pieces
                .cache
                .read(pieces.key, piece, in_piece, &mut buf[range])?)
        })
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let pieces = self.pieces()?;
        let result = pieces.for_each_piece(
            file_id,
            offset,
            buf.len(),
            |piece, length, in_piece, range| {
                pieces.write(piece, length, in_piece, &buf[range], &self.writes_enabled)
            },
        );
        if let Err(error) = &result
            && error.downcast_ref::<CacheError>() != Some(&CacheError::StorageTaken)
        {
            pieces.failed();
        }
        result
    }

    fn remove_file(&self, _file_id: usize, _filename: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn remove_directory_if_empty(&self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, _file_id: usize, _length: u64) -> anyhow::Result<()> {
        Ok(())
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        let mut slot = self
            .pieces
            .lock()
            .map_err(|_| anyhow::anyhow!("the storage was poisoned"))?;
        let pieces = slot.as_ref().context("the storage was already taken")?;
        pieces.cache.revoke_storage_writes(&self.writes_enabled)?;
        Ok(Box::new(MemoryStorage {
            pieces: Mutex::new(slot.take()),
            writes_enabled: AtomicBool::new(true),
        }))
    }

    fn on_piece_completed(&self, piece: ValidPieceIndex) -> anyhow::Result<()> {
        let pieces = self.pieces()?;
        Ok(pieces.cache.mark_verified(pieces.key, piece.get())?)
    }

    fn on_piece_invalidated(&self, piece: ValidPieceIndex) -> anyhow::Result<()> {
        self.on_piece_invalidated_if(piece, None)
    }

    fn on_piece_invalidated_if(
        &self,
        piece: ValidPieceIndex,
        writes_enabled: Option<&AtomicBool>,
    ) -> anyhow::Result<()> {
        let pieces = self.pieces()?;
        Ok(pieces
            .cache
            .evict_if_writable(pieces.key, piece.get(), writes_enabled)?)
    }

    fn reserve_piece(&self, piece: ValidPieceIndex) -> bool {
        let Ok(pieces) = self.pieces() else {
            return false;
        };
        let length = pieces.lengths.piece_length(piece) as usize;
        // An error, such as a released torrent, leaves the piece unrequested.
        matches!(
            pieces.cache.reserve(pieces.key, piece.get(), length),
            Ok(Reservation::Reserved)
        )
    }

    fn release_piece(&self, piece: ValidPieceIndex) {
        if let Ok(pieces) = self.pieces() {
            // A poisoned cache reports itself on its next operation.
            let _ = pieces.cache.release_unverified(pieces.key, piece.get());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revoked_write_cannot_evict_a_piece_from_another_torrent() {
        struct RevokingVictim {
            cache: Weak<PieceCache>,
            key: TorrentKey,
        }

        impl EngineTorrent for RevokingVictim {
            fn invalidate(
                &self,
                pieces: &[u32],
                writes_enabled: Option<&AtomicBool>,
            ) -> anyhow::Result<usize> {
                let cache = self.cache.upgrade().context("the cache was released")?;
                let active = writes_enabled.context("a write must carry its permission")?;
                // Simulate pause after selection and the writer's early
                // check, before the victim gets to drop the piece.
                cache.revoke_storage_writes(active)?;
                for &piece in pieces {
                    cache.evict_if_writable(self.key, piece, writes_enabled)?;
                }
                Ok(pieces.len())
            }

            fn reselect(&self) {}
        }

        let cache = PieceCache::new(16);
        let victim = cache.register_torrent(16).unwrap();
        cache.seed(victim, 0, &[3; 16]).unwrap();
        cache
            .attach_engine(
                victim,
                Arc::new(RevokingVictim {
                    cache: Arc::downgrade(&cache),
                    key: victim,
                }),
            )
            .unwrap();
        let writer = TorrentPieces {
            key: cache.register_torrent(16).unwrap(),
            cache: cache.clone(),
            lengths: Lengths::new(16, 16).unwrap(),
            file_offsets: vec![0],
            health: Arc::default(),
            failures: None,
        };
        let active = AtomicBool::new(true);
        let error = writer.write(0, 16, 0, &[1], &active).unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&CacheError::StorageTaken));
        assert_eq!(cache.verified_pieces(victim).unwrap(), [0]);
        assert_eq!(cache.audit().unwrap().eviction_count, 0);
    }

    #[test]
    fn a_late_write_preserves_verified_pieces_when_teardown_covers_the_shortfall() {
        struct TestTorrent {
            cache: Weak<PieceCache>,
            key: TorrentKey,
        }

        impl EngineTorrent for TestTorrent {
            fn invalidate(
                &self,
                pieces: &[u32],
                writes_enabled: Option<&AtomicBool>,
            ) -> anyhow::Result<usize> {
                let cache = self.cache.upgrade().context("the cache was released")?;
                for &piece in pieces {
                    cache.evict_if_writable(self.key, piece, writes_enabled)?;
                }
                Ok(pieces.len())
            }

            fn reselect(&self) {}
        }

        let cache = PieceCache::new(100);
        let verified = cache.register_torrent(60).unwrap();
        cache.seed(verified, 0, &[3; 60]).unwrap();
        cache
            .attach_engine(
                verified,
                Arc::new(TestTorrent {
                    cache: Arc::downgrade(&cache),
                    key: verified,
                }),
            )
            .unwrap();
        let detached = cache.register_torrent(40).unwrap();
        cache.write(detached, 0, 40, 0, &[1]).unwrap();
        let writer = cache.register_torrent(40).unwrap();
        assert_eq!(cache.reserve(writer, 1, 40).unwrap(), Reservation::Waiting);
        cache.release_unverified(detached, 0).unwrap();
        assert_eq!(cache.audit().unwrap().usage_bytes, 100);

        let pieces = TorrentPieces {
            cache: Arc::clone(&cache),
            key: writer,
            lengths: Lengths::new(80, 40).unwrap(),
            file_offsets: vec![0],
            health: Arc::default(),
            failures: None,
        };
        pieces
            .write(0, 40, 0, &[2; 40], &AtomicBool::new(true))
            .unwrap();
        assert_eq!(cache.verified_pieces(verified).unwrap(), [0]);
        assert!(!cache.is_resident(writer, 0).unwrap());
        assert_eq!(cache.audit().unwrap().eviction_count, 0);

        cache.drain_teardown().unwrap();
        pieces
            .write(0, 40, 0, &[2; 40], &AtomicBool::new(true))
            .unwrap();
        let mut data = [0; 40];
        cache.read(writer, 0, 0, &mut data).unwrap();
        assert_eq!(data, [2; 40]);
        assert_eq!(cache.verified_pieces(verified).unwrap(), [0]);
    }

    /// librqbit stops a torrent whose storage fails a write. A write to a
    /// piece nobody reserved, while pinned and partial pieces fill the
    /// cache, stopped streams on a television.
    #[test]
    fn a_write_that_finds_the_cache_full_is_dropped() {
        let cache = Arc::new(PieceCache::new(100));
        let key = cache.register_torrent(0).unwrap();
        let pieces = TorrentPieces {
            cache: Arc::clone(&cache),
            key,
            lengths: Lengths::new(200, 100).unwrap(),
            file_offsets: vec![0],
            health: Arc::default(),
            failures: None,
        };
        assert_eq!(cache.reserve(key, 0, 100).unwrap(), Reservation::Reserved);
        pieces
            .write(0, 100, 0, &[1], &AtomicBool::new(true))
            .unwrap();

        pieces
            .write(1, 100, 0, &[1], &AtomicBool::new(true))
            .expect("a write without room is dropped, not failed");
        assert!(!pieces.health.failed.load(Ordering::Acquire));
        let mut buf = [0];
        assert!(
            cache.read(key, 1, 0, &mut buf).is_err(),
            "nothing was stored"
        );
        cache.read(key, 0, 0, &mut buf).unwrap();
        assert_eq!(buf, [1]);
    }
}
