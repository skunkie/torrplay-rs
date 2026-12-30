// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Readers and the pieces they need.
//!
//! A [`TorrentScheduler`] is a torrent's librqbit [`PieceSelector`]. It
//! prioritizes pieces needed by readers and preloads. Disk torrents can
//! also download in the background when enabled and playback is idle.
//! Each reader's readahead window starts at its current piece. Memory
//! readers share the global [`Playback`] readahead budget, and each disk
//! torrent divides a separate budget among its readers. A piece covered by
//! several windows has the priority of its most urgent window.
//!
//! A new reader, and one after a seek, ramps its window up: it reads ahead
//! at most twice what it has read since, and at least the playback's ramp
//! bytes, until its share allows no more, as Go TorrPlay's readers do. A
//! player that reads a container header and seeks, or plays a few seconds
//! at each of several positions, then downloads little it never plays. A
//! reader that continues where it stopped, as an idle reader taken for the
//! next range request does, keeps its ramp.
//!
//! librqbit downloads a piece from one peer unless the scheduler shares it,
//! so a small window leaves peers idle between pieces. A window therefore
//! spans at least one piece more than the torrent has live peers, and each
//! reader's current and next pieces are shared: free peers join them,
//! fetching their chunks from the other end, before starting later pieces,
//! so the piece a reader needs now arrives at several peers' rate. Every
//! reader's current piece is in the first tier and every next piece in the
//! second: librqbit gives each piece of a tier a peer, then helps them,
//! before turning to the next tier, so one reader's pieces cannot keep every
//! peer from another's, and a lone reader's next piece waits for the one it
//! reads. A preload's pieces are shared too, since a client waits for them
//! before playback starts: in the first tier on a torrent without readers,
//! and otherwise in the second, level with the readers' next pieces, so a
//! preload cannot hold up a piece a reader needs now.
//!
//! Closing the scheduler, when its torrent pauses, fails, or is deleted,
//! cancels its streams and releases its readers, idle ones included, at
//! once: their pins and priorities go even while a canceled stream's
//! response is not being polled.
//!
//! Each memory reader pins its current piece. Within the readahead budget,
//! memory readers also pin the first and last pieces of their files, which
//! players read repeatedly for container headers and indexes, and then their
//! next pieces. The rest of a window has priority but no pin: it stays resident
//! through eviction order rather than a guarantee. This is ADR 5's bounded
//! fallback taken ahead of time: every pinned piece beyond the budget is a
//! reader's current piece, which that reader can read and leave, so pins
//! never deadlock the cache however many readers there are.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io::SeekFrom;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};

use librqbit::{FileStream, ManagedTorrent, PieceSelector};
use librqbit_core::lengths::ValidPieceIndex;
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use torrplay_core::engine::{ReaderState, TorrentReader};
use torrplay_core::id::PreloadId;
use torrplay_core::metadata::FileIndex;

use crate::cache::{CacheError, PieceCache, TorrentKey};
use crate::playback::Playback;
use crate::storage::{CachedTorrent, Layout};

/// A reader's place in a torrent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReaderPosition {
    internal: bool,
    /// The file the reader reads.
    pub(crate) file_index: usize,
    /// The reader's offset in that file.
    pub(crate) offset: u64,
    /// Where the reader's current run of sequential reading started: where
    /// it opened or last seeked to.
    pub(crate) run_start: u64,
}

impl ReaderPosition {
    /// A reader of `file_index` starting a run at `offset`.
    pub(crate) fn new(file_index: usize, offset: u64) -> Self {
        Self {
            file_index,
            offset,
            run_start: offset,
            internal: false,
        }
    }

    /// The most this reader reads ahead while it ramps up from at least
    /// `ramp_bytes`; zero means no ramp.
    fn ramp_limit(&self, ramp_bytes: u64) -> u64 {
        if ramp_bytes == 0 {
            return u64::MAX;
        }
        (2 * self.offset.saturating_sub(self.run_start)).max(ramp_bytes)
    }
}

/// The pieces a torrent's readers need.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The pieces to request, most urgent first, each once.
    pub(crate) priorities: Vec<u32>,
    /// The pieces eviction must skip.
    pub(crate) pins: HashSet<u32>,
    /// Pieces that several peers may fetch at once, with their tiers.
    /// Readers' current pieces use tier 0 and their next pieces use tier 1.
    /// Preloads use tier 1 when readers are present and tier 0 otherwise.
    pub(crate) shared: Vec<(u32, u8)>,
}

/// Appends new preload pieces after readers' pieces in the ordered list.
/// Adds them to the shared plan without changing an existing piece's tier.
/// Pins the pieces of each preload that requests pins when the torrent is
/// `cached`.
pub(crate) fn add_preloads(plan: &mut Plan, preloads: &[ScheduledPreload], cached: bool) {
    let mut planned: HashSet<u32> = plan.priorities.iter().copied().collect();
    let tier = u8::from(!plan.shared.is_empty());
    for preload in preloads {
        for &piece in &preload.pieces {
            if planned.insert(piece) {
                plan.priorities.push(piece);
            }
            if !plan.shared.iter().any(|&(shared, _)| shared == piece) {
                plan.shared.push((piece, tier));
            }
            if cached && preload.pinned {
                plan.pins.insert(piece);
            }
        }
    }
}

/// Returns a torrent's share of the global readahead budget: its readers'
/// part of all readers.
pub(crate) fn torrent_budget(readahead_bytes: u64, readers: u64, all_readers: u64) -> u64 {
    let all_readers = all_readers.max(readers);
    if all_readers == 0 {
        return 0;
    }
    (u128::from(readahead_bytes) * u128::from(readers) / u128::from(all_readers)) as u64
}

/// Plans the pieces for `readers`, whose readahead windows share
/// `readahead_bytes`, ramp up from `ramp_bytes`, and span at least one piece
/// more than the torrent's `live_peers` while their shares allow.
pub(crate) fn plan(
    layout: &Layout,
    readers: &[ReaderPosition],
    readahead_bytes: u64,
    ramp_bytes: u64,
    live_peers: u64,
) -> Plan {
    struct Span {
        current: u64,
        first: u64,
        last: u64,
        // The pieces the window spans, the current one included.
        window: u64,
    }

    let piece_length = u64::from(layout.lengths.default_piece_length());
    let Some(share) = readahead_bytes.checked_div(readers.len() as u64) else {
        return Plan::default();
    };
    let spans: Vec<Span> = readers
        .iter()
        .filter_map(|reader| {
            let &(file_offset, file_length) = layout.files.get(reader.file_index)?;
            let last_byte = file_offset + file_length.checked_sub(1)?;
            Some(Span {
                current: (file_offset + reader.offset).min(last_byte) / piece_length,
                first: file_offset / piece_length,
                last: last_byte / piece_length,
                window: (share / piece_length)
                    .min(
                        reader
                            .ramp_limit(ramp_bytes)
                            .div_ceil(piece_length)
                            .max(live_peers + 1),
                    )
                    .max(2),
            })
        })
        .collect();
    let window = spans.iter().map(|span| span.window).max().unwrap_or(0);

    let pin_budget = (readahead_bytes / piece_length) as usize;
    let mut plan = Plan::default();
    // Pins `piece` if `always` or the budget allows it.
    let add = |plan: &mut Plan, piece: u64, always: bool, pin: bool| {
        let Ok(piece) = u32::try_from(piece) else {
            return;
        };
        if !plan.priorities.contains(&piece) {
            plan.priorities.push(piece);
        }
        if always || (pin && plan.pins.len() < pin_budget) {
            plan.pins.insert(piece);
        }
    };
    for span in &spans {
        add(&mut plan, span.current, true, true);
    }
    // Every reader's current piece comes before any next piece, so peers
    // help the reader that waits now before the one reading ahead.
    for tier in [0, 1] {
        for span in &spans {
            if let Ok(piece) = u32::try_from(span.current + u64::from(tier))
                && piece as u64 <= span.last
                && !plan.shared.iter().any(|&(shared, _)| shared == piece)
            {
                plan.shared.push((piece, tier));
            }
        }
    }
    for span in &spans {
        add(&mut plan, span.first, false, true);
        add(&mut plan, span.last, false, true);
    }
    for distance in 1..window {
        for span in &spans {
            let piece = span.current + distance;
            if distance < span.window && piece <= span.last {
                add(&mut plan, piece, false, distance == 1);
            }
        }
    }
    plan
}

struct Binding {
    // The torrent's pieces in the cache; `None` in disk storage, which pins
    // nothing.
    cache: Option<(Arc<PieceCache>, TorrentKey)>,
    layout: Layout,
    torrent: Weak<ManagedTorrent>,
}

/// A storage binding sampled before reading a preload's progress.
pub(crate) struct PreloadBinding {
    pub(crate) epoch: u64,
    pub(crate) torrent: Arc<ManagedTorrent>,
    pub(crate) layout: Layout,
    pub(crate) cached: bool,
}

/// A preload's piece requests and whether it needs cache pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScheduledPreload {
    pub(crate) id: PreloadId,
    pub(crate) pieces: Vec<u32>,
    pub(crate) pinned: bool,
}

struct State {
    binding: Option<Binding>,
    readers: BTreeMap<u64, ReaderPosition>,
    // The torrent's downloading and ready preloads, in creation order.
    preloads: Vec<ScheduledPreload>,
    next_reader: u64,
    priorities: Vec<ValidPieceIndex>,
    // The plan's shared pieces, with their tiers.
    shared: Vec<(ValidPieceIndex, u8)>,
    closed: bool,
    // Canceled when the scheduler closes; readers hold its child tokens.
    streams: CancellationToken,
    // Advances each time the torrent is added again with other storage;
    // a reader whose stream belongs to an earlier torrent reopens it.
    epoch: u64,
    // Present while the torrent is being added again, and canceled once it
    // has been, which wakes the readers waiting for it.
    swapping: Option<CancellationToken>,
    // Canceled when the next swap begins, waking readers waiting in their
    // stream.
    swap_begun: CancellationToken,
}

/// Why a reader could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The scheduler is closed because its torrent paused, failed, or was
    /// deleted.
    #[error("the torrent's readers are closed")]
    Closed,
    /// librqbit could not open a stream.
    #[error(transparent)]
    Engine(#[from] anyhow::Error),
}

/// Selects the pieces a torrent requests from its readers' positions.
pub struct TorrentScheduler {
    id: u64,
    playback: Arc<Playback>,
    // Whether the torrent is in memory storage, so its readers share the
    // readahead budget. Readers open only once the scheduler is bound.
    cached: AtomicBool,
    // Preloads can end under the preload lock. Keep this timestamp independent
    // of the scheduler state lock and never acquire another lock while holding it.
    last_demand_end: Mutex<Option<Instant>>,
    state: Mutex<State>,
}

impl TorrentScheduler {
    pub(crate) fn record_demand_end(&self, now: Instant) {
        let mut end = self
            .last_demand_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *end = (*end).max(Some(now));
    }

    pub(crate) fn last_demand_end(&self) -> Option<Instant> {
        *self
            .last_demand_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Creates a scheduler registered with `playback`. Pass it as the
    /// torrent's `piece_selector` when adding it.
    pub fn new(playback: &Arc<Playback>) -> Arc<Self> {
        let scheduler = Arc::new(Self {
            id: playback.next_scheduler_id(),
            playback: playback.clone(),
            cached: AtomicBool::new(true),
            last_demand_end: Mutex::new(None),
            state: Mutex::new(State {
                binding: None,
                readers: BTreeMap::new(),
                preloads: Vec::new(),
                next_reader: 0,
                priorities: Vec::new(),
                shared: Vec::new(),
                closed: false,
                streams: CancellationToken::new(),
                epoch: 0,
                swapping: None,
                swap_begun: CancellationToken::new(),
            }),
        });
        playback.register(Arc::downgrade(&scheduler));
        scheduler
    }

    fn lock(&self) -> anyhow::Result<std::sync::MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("the scheduler was poisoned"))
    }

    /// Connects the scheduler to its torrent once the torrent is attached
    /// to the cache.
    pub fn bind(
        &self,
        cached: &CachedTorrent,
        torrent: &Arc<ManagedTorrent>,
    ) -> anyhow::Result<()> {
        self.set_cached(true)?;
        self.lock()?.binding = Some(Binding {
            cache: Some((cached.cache.clone(), cached.key)),
            layout: cached.layout.clone(),
            torrent: Arc::downgrade(torrent),
        });
        self.replan()
    }

    /// Connects the scheduler to its torrent in disk storage, laid out as
    /// `layout`. Its readers divide a per-torrent readahead budget and
    /// skip cache pinning.
    pub(crate) fn bind_disk(
        &self,
        layout: Layout,
        torrent: &Arc<ManagedTorrent>,
    ) -> anyhow::Result<()> {
        self.set_cached(false)?;
        self.lock()?.binding = Some(Binding {
            cache: None,
            layout,
            torrent: Arc::downgrade(torrent),
        });
        self.replan()
    }

    // Records whether the torrent is in memory storage, moving its readers'
    // share of the readahead budget when that changes.
    fn set_cached(&self, cached: bool) -> anyhow::Result<()> {
        if self.cached.swap(cached, Ordering::AcqRel) != cached {
            let readers = self.lock()?.readers.len() as u64;
            self.playback.move_cache_readers(readers, cached);
        }
        Ok(())
    }

    /// Whether the torrent is in memory storage, the last it was bound to.
    pub(crate) fn is_cached(&self) -> bool {
        self.cached.load(Ordering::Acquire)
    }

    /// Whether a reader, idle or not, has file `file_index` open.
    pub(crate) fn has_reader_of(&self, file_index: usize) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .readers
                .values()
                .any(|reader| reader.file_index == file_index)
        })
    }

    /// Whether the scheduler closed because its torrent paused, failed, or
    /// is being deleted.
    pub(crate) fn is_closed(&self) -> bool {
        self.state.lock().map_or(true, |state| state.closed)
    }

    /// The torrent bound now, if it is still in the session.
    pub(crate) fn torrent(&self) -> Option<Arc<ManagedTorrent>> {
        self.state.lock().ok()?.binding.as_ref()?.torrent.upgrade()
    }

    /// The layout of the torrent bound now.
    pub(crate) fn layout(&self) -> Option<Layout> {
        Some(self.state.lock().ok()?.binding.as_ref()?.layout.clone())
    }

    /// Samples the handle, layout, and storage mode from one binding.
    pub(crate) fn preload_binding(&self) -> Option<PreloadBinding> {
        let state = self.lock().ok()?;
        if state.closed || state.swapping.is_some() {
            return None;
        }
        let binding = state.binding.as_ref()?;
        Some(PreloadBinding {
            epoch: state.epoch,
            torrent: binding.torrent.upgrade()?,
            layout: binding.layout.clone(),
            cached: binding.cache.is_some(),
        })
    }

    /// Applies sampled progress while a storage swap cannot invalidate it.
    /// The callback touches only preload state already locked by the caller.
    pub(crate) fn with_preload_epoch<T>(&self, epoch: u64, apply: impl FnOnce() -> T) -> Option<T> {
        let state = self.lock().ok()?;
        if state.epoch != epoch || state.closed || state.swapping.is_some() {
            return None;
        }
        Some(apply())
    }

    /// Checks that this preload's verified pieces are pinned in the plan
    /// for the same torrent whose progress was read.
    pub(crate) fn has_verified_preload(
        &self,
        torrent: &Arc<ManagedTorrent>,
        id: &PreloadId,
    ) -> bool {
        self.lock().is_ok_and(|state| {
            if state.closed {
                return false;
            }
            let Some(preload) = state
                .preloads
                .iter()
                .find(|entry| entry.id == *id && entry.pinned)
            else {
                return false;
            };
            state.binding.as_ref().is_some_and(|binding| {
                std::ptr::eq(binding.torrent.as_ptr(), Arc::as_ptr(torrent))
                    && binding
                        .cache
                        .as_ref()
                        .is_some_and(|(cache, key)| cache.has_verified_pins(*key, &preload.pieces))
            })
        })
    }

    /// Requests and pins `preloads` from now on, replacing the earlier ones.
    pub(crate) fn set_preloads(&self, preloads: Vec<ScheduledPreload>) -> anyhow::Result<()> {
        self.replan_with_preloads(Some(preloads))
    }

    /// Starts adding the torrent again with other storage: its readers stop
    /// reading from the old torrent and wait until
    /// [`end_swap`](Self::end_swap), then reopen their streams on the torrent
    /// bound by then, at their positions.
    pub(crate) fn begin_swap(&self) -> anyhow::Result<()> {
        let begun = {
            let mut state = self.lock()?;
            state.epoch += 1;
            state.swapping = Some(CancellationToken::new());
            std::mem::take(&mut state.swap_begun)
        };
        begun.cancel();
        Ok(())
    }

    /// Ends a swap [`begin_swap`](Self::begin_swap) started, waking its
    /// readers. Call it once the torrent is bound again, or failed to be.
    pub(crate) fn end_swap(&self) -> anyhow::Result<()> {
        let done = self.lock()?.swapping.take();
        if let Some(done) = done {
            done.cancel();
        }
        Ok(())
    }

    fn readers_changed(&self, added: u64, removed: u64) {
        self.playback
            .readers_changed(self.cached.load(Ordering::Acquire), added, removed);
    }

    /// Opens a reader at the start of file `file_index`, failing with
    /// [`OpenError::Closed`] while the scheduler is closed.
    pub async fn open(
        self: &Arc<Self>,
        torrent: &Arc<ManagedTorrent>,
        file_index: usize,
    ) -> Result<Reader, OpenError> {
        self.open_reader(torrent, file_index, false).await
    }

    pub(crate) fn has_playback_readers(&self) -> anyhow::Result<bool> {
        Ok(self.lock()?.readers.values().any(|reader| !reader.internal))
    }

    pub(crate) async fn open_reader(
        self: &Arc<Self>,
        torrent: &Arc<ManagedTorrent>,
        file_index: usize,
        internal: bool,
    ) -> Result<Reader, OpenError> {
        let stream = torrent.clone().stream(file_index).await?;
        let (id, streams, epoch, swap_begun) = {
            let mut state = self.lock()?;
            if state.closed {
                return Err(OpenError::Closed);
            }
            let id = state.next_reader;
            state.next_reader += 1;
            state.readers.insert(
                id,
                ReaderPosition {
                    internal,
                    ..ReaderPosition::new(file_index, 0)
                },
            );
            (
                id,
                state.streams.child_token(),
                state.epoch,
                state.swap_begun.clone(),
            )
        };
        self.playback.opened();
        self.readers_changed(1, 0);
        Ok(Reader {
            owner: torrplay_core::engine::TransferOwner::current(),
            stream,
            id,
            file_index,
            piece: None,
            canceled: Box::pin(streams.clone().cancelled_owned()),
            streams,
            epoch,
            swap_begun: Box::pin(swap_begun.cancelled_owned()),
            swap_done: None,
            reopening: None,
            scheduler: self.clone(),
        })
    }

    /// Takes an idle reader of `file_index` nearest to `offset`, if one exists.
    pub fn take_idle(&self, file_index: usize, offset: u64) -> Option<Reader> {
        self.playback.take_idle(self.id, file_index, offset)
    }

    /// Cancels every stream of the torrent and releases its readers, idle
    /// ones included, with their pins and priorities. Readers cannot be
    /// opened until [`reopen`](Self::reopen).
    pub fn close(&self) -> anyhow::Result<()> {
        let (removed, streams) = {
            let mut state = self.lock()?;
            state.closed = true;
            let streams = std::mem::take(&mut state.streams);
            let removed = state.readers.len() as u64;
            if state.readers.values().any(|reader| !reader.internal) {
                self.record_demand_end(Instant::now());
            }
            state.readers.clear();
            state.preloads.clear();
            (removed, streams)
        };
        // Released idle readers find their entries gone, so they count
        // nothing again.
        self.playback.release_idle_of(self.id);
        let result = if removed > 0 {
            self.readers_changed(0, removed);
            Ok(())
        } else {
            self.replan()
        };
        // Streams are canceled last, so whoever sees a stream end also sees
        // its reader released in the playback counts.
        streams.cancel();
        result
    }

    /// Lets readers be opened again after [`close`](Self::close).
    pub fn reopen(&self) -> anyhow::Result<()> {
        self.lock()?.closed = false;
        Ok(())
    }

    /// The pieces the torrent requests first, most urgent first.
    pub fn priorities(&self) -> anyhow::Result<Vec<u32>> {
        Ok(self
            .lock()?
            .priorities
            .iter()
            .map(|piece| piece.get())
            .collect())
    }

    /// The torrent's active and idle readers.
    pub fn readers(&self) -> anyhow::Result<usize> {
        Ok(self.lock()?.readers.len())
    }

    /// The torrent's readers, each with the piece at its offset, for the
    /// torrent's statistics. A reader that goes idle in between may count as
    /// active once, because the scheduler's and the playback's locks are not
    /// held together.
    pub(crate) fn reader_statistics(&self, layout: &Layout) -> anyhow::Result<Vec<TorrentReader>> {
        let readers: Vec<_> = self
            .lock()?
            .readers
            .iter()
            .map(|(&id, &position)| (id, position))
            .collect();
        let idle = self.playback.idle_reader_ids(self.id);
        let piece_length = u64::from(layout.lengths.default_piece_length()).max(1);
        let last_piece = layout.lengths.total_pieces().saturating_sub(1);
        Ok(readers
            .into_iter()
            .map(|(id, position)| {
                let start = layout
                    .files
                    .get(position.file_index)
                    .map_or(0, |file| file.0);
                let piece_index = u32::try_from((start + position.offset) / piece_length)
                    .unwrap_or(u32::MAX)
                    .min(last_piece);
                TorrentReader {
                    file_index: FileIndex(position.file_index),
                    offset_bytes: position.offset,
                    piece_index,
                    state: if idle.contains(&id) {
                        ReaderState::Idle
                    } else {
                        ReaderState::Active
                    },
                }
            })
            .collect())
    }

    /// Moves reader `id` to `offset`, starting a new run there if
    /// `restart`.
    fn move_reader(&self, id: u64, offset: u64, restart: bool) -> anyhow::Result<()> {
        if let Some(reader) = self.lock()?.readers.get_mut(&id) {
            reader.offset = offset;
            if restart {
                reader.run_start = offset;
            }
        }
        self.replan()
    }

    fn remove_reader(&self, id: u64) -> anyhow::Result<()> {
        let mut state = self.lock()?;
        if let Some(reader) = state.readers.remove(&id) {
            if !reader.internal {
                self.record_demand_end(Instant::now());
            }
            drop(state);
            self.readers_changed(0, 1);
        }
        Ok(())
    }

    // Recomputes the plan, pins its pieces, and asks the torrent to select
    // pieces again. The cache lock is taken under the scheduler's, which
    // nothing takes the other way round; the torrent is called with neither
    // held, because it calls priority_pieces() under its own lock.
    pub(crate) fn replan(&self) -> anyhow::Result<()> {
        self.replan_with_preloads(None)
    }

    fn replan_with_preloads(&self, preloads: Option<Vec<ScheduledPreload>>) -> anyhow::Result<()> {
        let unchanged = |state: &State| {
            preloads
                .as_ref()
                .is_some_and(|preloads| state.closed || state.preloads == *preloads)
        };
        let bound = {
            let state = self.lock()?;
            if unchanged(&state) {
                return Ok(());
            }
            state
                .binding
                .as_ref()
                .map(|binding| binding.torrent.clone())
        };
        // The torrent calls priority_pieces() under its own lock.
        let live_peers = bound
            .and_then(|torrent| torrent.upgrade()?.live())
            .map_or(0, |live| live.stats_snapshot().peer_stats.live as u64);
        let torrent = {
            let mut state = self.lock()?;
            let state = &mut *state;
            if unchanged(state) {
                return Ok(());
            }
            let Some(binding) = &state.binding else {
                if let Some(preloads) = preloads {
                    state.preloads = preloads;
                }
                return Ok(());
            };
            let readers: Vec<_> = state.readers.values().copied().collect();
            let all_readers = if binding.cache.is_some() {
                self.playback.cache_readers()
            } else {
                readers.len() as u64
            };
            let budget = torrent_budget(
                self.playback.reader_budget(),
                readers.len() as u64,
                all_readers,
            );
            let mut plan = plan(
                &binding.layout,
                &readers,
                budget,
                self.playback.readahead_ramp_bytes(),
                live_peers,
            );
            add_preloads(
                &mut plan,
                preloads.as_deref().unwrap_or(&state.preloads),
                binding.cache.is_some(),
            );
            // Publish cache pins before recording their owning preloads.
            // Both become visible to readiness checks under this lock.
            if let Some((cache, key)) = &binding.cache {
                match cache.set_plan(*key, plan.pins, &plan.priorities) {
                    // The torrent's storage left the cache; there is nothing to pin.
                    Ok(()) | Err(CacheError::UnknownTorrent(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            if let Some(preloads) = preloads {
                state.preloads = preloads;
            }
            state.priorities = plan
                .priorities
                .iter()
                .filter_map(|&piece| binding.layout.lengths.validate_piece_index(piece))
                .collect();
            state.shared = plan
                .shared
                .iter()
                .filter_map(|&(piece, tier)| {
                    Some((binding.layout.lengths.validate_piece_index(piece)?, tier))
                })
                .collect();
            tracing::debug!(
                readers = ?readers,
                budget,
                live_peers,
                priorities = plan.priorities.len(),
                first_priorities = ?&plan.priorities[..plan.priorities.len().min(8)],
                shared = ?plan.shared,
                "replanned"
            );
            binding.torrent.clone()
        };
        if let Some(torrent) = torrent.upgrade() {
            torrent.reselect_pieces();
        }
        Ok(())
    }
}

impl PieceSelector for TorrentScheduler {
    fn priority_pieces(&self, f: &mut dyn FnMut(ValidPieceIndex) -> bool) {
        // A poisoned scheduler selects nothing; its owner sees the poisoning
        // on its next call.
        let Ok(state) = self.state.lock() else {
            return;
        };
        for &piece in &state.priorities {
            if !f(piece) {
                break;
            }
        }
    }

    // A disk torrent downloads the rest of itself in the background while
    // background downloads are on and no reader exists anywhere; changes to
    // either replan every torrent, which reselects its pieces, so they take
    // effect at once.
    fn download_other_pieces(&self) -> bool {
        !self.cached.load(Ordering::Acquire)
            && self.playback.background_downloads_enabled()
            && self.playback.readers() == 0
    }

    // librqbit fetches a piece from one peer unless it is shared; sharing
    // the pieces readers need now keeps every peer busy on them.
    fn shared_pieces(&self, f: &mut dyn FnMut(ValidPieceIndex, u8) -> bool) {
        let Ok(state) = self.state.lock() else {
            return;
        };
        for &(piece, tier) in &state.shared {
            if !f(piece, tier) {
                break;
            }
        }
    }
}

/// A stream of one file whose position steers what the torrent downloads.
///
/// Once its scheduler closes, reads fail with
/// [`std::io::ErrorKind::ConnectionAborted`].
pub struct Reader {
    pub(crate) owner: Option<torrplay_core::engine::TransferOwner>,
    stream: FileStream,
    id: u64,
    file_index: usize,
    // The piece last reported to the scheduler, relative to the file start.
    piece: Option<u64>,
    streams: CancellationToken,
    canceled: Pin<Box<WaitForCancellationFutureOwned>>,
    // The scheduler's epoch the stream belongs to.
    epoch: u64,
    // Completes when the next swap begins, so a reader waiting in its
    // stream stops waiting on the old torrent.
    swap_begun: Pin<Box<WaitForCancellationFutureOwned>>,
    // Completes when the swap the reader waits for ends; kept, since
    // dropping it would forget the waker it registered.
    swap_done: Option<Pin<Box<WaitForCancellationFutureOwned>>>,
    // The stream being reopened on the new torrent after a swap.
    reopening: Option<Reopening>,
    scheduler: Arc<TorrentScheduler>,
}

type Reopening = Pin<Box<dyn Future<Output = std::io::Result<FileStream>> + Send>>;

/// What a reader does before reading after a swap.
enum Swap {
    /// Nothing: its stream belongs to the torrent bound now.
    Current,
    /// Wait until the torrent is bound again.
    Wait(CancellationToken),
    /// Reopen its stream on `torrent`, as of `epoch`.
    Reopen {
        epoch: u64,
        torrent: Option<Arc<ManagedTorrent>>,
        swap_begun: CancellationToken,
    },
}

impl Reader {
    /// The file the reader reads.
    pub fn file_index(&self) -> usize {
        self.file_index
    }

    /// The reader's offset in its file.
    pub fn position(&self) -> u64 {
        self.stream.position()
    }

    /// Whether the reader's torrent canceled its streams.
    pub fn is_canceled(&self) -> bool {
        self.streams.is_cancelled()
    }

    /// Keeps the reader idle, with its position, pins, and priorities, so a
    /// later stream of the same file can continue it. A canceled reader is
    /// released instead.
    pub fn park(self) {
        self.scheduler.playback.clone().park(self);
    }

    /// The reader's ID in its scheduler.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn scheduler_id(&self) -> u64 {
        self.scheduler.id
    }

    fn swap(&self) -> Swap {
        let Ok(state) = self.scheduler.state.lock() else {
            return Swap::Current;
        };
        if state.epoch == self.epoch {
            return Swap::Current;
        }
        if let Some(done) = &state.swapping {
            return Swap::Wait(done.clone());
        }
        Swap::Reopen {
            epoch: state.epoch,
            torrent: state
                .binding
                .as_ref()
                .and_then(|binding| binding.torrent.upgrade()),
            swap_begun: state.swap_begun.clone(),
        }
    }

    /// Readies the reader's stream after a swap: waits for the swap to end,
    /// then reopens the stream on the new torrent at the reader's position.
    fn poll_swapped(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        loop {
            if let Some(reopening) = self.reopening.as_mut() {
                let stream = std::task::ready!(reopening.as_mut().poll(cx));
                self.reopening = None;
                self.stream = stream?;
            }
            match self.swap() {
                Swap::Current => return Poll::Ready(Ok(())),
                Swap::Wait(done) => {
                    let waiting = self
                        .swap_done
                        .get_or_insert_with(|| Box::pin(done.cancelled_owned()));
                    std::task::ready!(waiting.as_mut().poll(cx));
                    self.swap_done = None;
                }
                Swap::Reopen {
                    epoch,
                    torrent,
                    swap_begun,
                } => {
                    self.epoch = epoch;
                    self.swap_begun = Box::pin(swap_begun.cancelled_owned());
                    let torrent = torrent.ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "the torrent left the session",
                        )
                    })?;
                    let (file_index, position) = (self.file_index, self.stream.position());
                    self.reopening = Some(Box::pin(async move {
                        let mut stream = torrent
                            .stream(file_index)
                            .await
                            .map_err(std::io::Error::other)?;
                        tokio::io::AsyncSeekExt::seek(&mut stream, SeekFrom::Start(position))
                            .await?;
                        Ok(stream)
                    }));
                }
            }
        }
    }

    fn canceled_error() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "the torrent's streams were canceled",
        )
    }

    /// Starts a new run at the reader's position, ramping its window up
    /// again.
    fn seeked(&mut self) {
        self.piece = None;
        let position = self.stream.position();
        // A failure leaves the old plan in place; the reader still reads.
        let _ = self.scheduler.move_reader(self.id, position, true);
        self.moved();
    }

    // Reports the position when it reaches another piece.
    fn moved(&mut self) {
        let position = self.stream.position();
        let piece = {
            let Ok(state) = self.scheduler.state.lock() else {
                return;
            };
            let Some(binding) = &state.binding else {
                return;
            };
            let Some(&(file_offset, _)) = binding.layout.files.get(self.file_index) else {
                return;
            };
            (file_offset + position) / u64::from(binding.layout.lengths.default_piece_length())
        };
        if self.piece != Some(piece) {
            self.piece = Some(piece);
            // A failure leaves the old plan in place; the reader still reads.
            let _ = self.scheduler.move_reader(self.id, position, false);
        }
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.is_canceled() {
            return Poll::Ready(Err(Self::canceled_error()));
        }
        let this = &mut *self;
        if this.poll_swapped(cx)?.is_pending() {
            // Registers for cancellation while the swap goes on.
            if this.canceled.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(Self::canceled_error()));
            }
            return Poll::Pending;
        }
        let result = Pin::new(&mut this.stream).poll_read(cx, buf);
        match result {
            Poll::Ready(Ok(())) => this.moved(),
            Poll::Pending => {
                // Registers for cancellation while the stream waits.
                if this.canceled.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(Self::canceled_error()));
                }
                // And for a swap, which leaves the old torrent's stream
                // waiting for good.
                if this.swap_begun.as_mut().poll(cx).is_ready() {
                    cx.waker().wake_by_ref();
                }
            }
            // Removal cancels the streams, then deletes the torrent, failing
            // its stream's reads; a read that began before the cancellation
            // reports the cancellation rather than librqbit's error.
            Poll::Ready(Err(_)) if this.is_canceled() => {
                return Poll::Ready(Err(Self::canceled_error()));
            }
            // A swap that began after the check above deletes the old
            // torrent, failing its stream's reads; the reader reopens the
            // stream instead.
            Poll::Ready(Err(_)) if !matches!(this.swap(), Swap::Current) => {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Err(_)) => {}
        }
        result
    }
}

impl AsyncSeek for Reader {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> std::io::Result<()> {
        if self.is_canceled() {
            return Err(Self::canceled_error());
        }
        if self.reopening.take().is_some() {
            // The stream reopens again, at the new position.
            self.epoch = self.epoch.wrapping_sub(1);
        }
        let before = self.stream.position();
        Pin::new(&mut self.stream).start_seek(position)?;
        if self.stream.position() == before {
            // Continuing where it stopped keeps the reader's run.
            self.moved();
        } else {
            self.seeked();
        }
        Ok(())
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Pin::new(&mut self.stream).poll_complete(cx)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.scheduler.remove_reader(self.id);
    }
}

#[cfg(test)]
mod tests {
    use librqbit_core::lengths::Lengths;

    use super::*;

    const PIECE: u64 = 100;

    /// Wakes by recording how many readers playback counts at that moment.
    struct CountOnWake {
        playback: Arc<Playback>,
        readers: Mutex<Option<u64>>,
    }

    impl std::task::Wake for CountOnWake {
        fn wake(self: Arc<Self>) {
            *self.readers.lock().unwrap() = Some(self.playback.stats().readers);
        }
    }

    #[test]
    fn a_stream_closing_cancels_sees_its_reader_released() {
        let playback = Playback::new(crate::playback::PlaybackConfig::new(1000));
        let scheduler = TorrentScheduler::new(&playback);
        // Registers a reader as `open` does, without a librqbit stream.
        let streams = {
            let mut state = scheduler.lock().unwrap();
            state.readers.insert(0, ReaderPosition::new(0, 0));
            state.streams.child_token()
        };
        playback.readers_changed(true, 1, 0);
        let mut canceled = Box::pin(streams.cancelled_owned());
        let wake = Arc::new(CountOnWake {
            playback: playback.clone(),
            readers: Mutex::new(None),
        });
        let waker = std::task::Waker::from(wake.clone());
        assert!(
            canceled
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );

        scheduler.close().unwrap();
        assert_eq!(
            *wake.readers.lock().unwrap(),
            Some(0),
            "the reader is released before its stream is canceled"
        );
    }

    #[tokio::test]
    async fn a_preload_needs_its_own_published_pins() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let session = librqbit::Session::new_with_opts(
            folder.path().to_owned(),
            librqbit::SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                ..Default::default()
            },
        )
        .await?;
        let spec = torrplay_fixtures::catalog::single_small();
        let torrent = session
            .add_torrent(
                librqbit::AddTorrent::from_bytes(spec.metainfo().bytes),
                Some(librqbit::AddTorrentOptions {
                    paused: true,
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .ok_or_else(|| anyhow::anyhow!("the session did not add the torrent"))?;
        let layout = torrent.with_metadata(|metadata| Layout::of(metadata))?;
        let length = layout.lengths.default_piece_length();
        let cache = PieceCache::new(4 * u64::from(length));
        let key = cache.register_torrent(length)?;
        cache.seed(key, 0, &vec![1; length as usize])?;
        let playback = Playback::new(crate::playback::PlaybackConfig::new(4 * u64::from(length)));
        let scheduler = TorrentScheduler::new(&playback);
        {
            let mut state = scheduler.lock()?;
            state.binding = Some(Binding {
                cache: Some((cache.clone(), key)),
                layout,
                torrent: Arc::downgrade(&torrent),
            });
            state.readers.insert(0, ReaderPosition::new(0, 0));
        }
        scheduler.replan()?;

        let id = PreloadId::from_random_bytes([1; 16]);
        assert!(
            cache.has_verified_pins(key, &[0]),
            "the reader pins the piece"
        );
        assert!(!scheduler.has_verified_preload(&torrent, &id));

        scheduler.set_preloads(vec![ScheduledPreload {
            id: id.clone(),
            pieces: vec![0],
            pinned: true,
        }])?;
        assert!(scheduler.has_verified_preload(&torrent, &id));

        scheduler.set_preloads(Vec::new())?;
        assert!(
            cache.has_verified_pins(key, &[0]),
            "the reader still pins the piece"
        );
        assert!(!scheduler.has_verified_preload(&torrent, &id));
        session.stop().await;
        Ok(())
    }

    /// Two files: 0..1000 and 1000..2050, in pieces of 100 bytes.
    fn layout() -> Layout {
        Layout {
            lengths: Lengths::new(2050, PIECE as u32).unwrap(),
            files: vec![(0, 1000), (1000, 1050)],
        }
    }

    /// A reader whose run started long enough ago to read ahead in full.
    fn at(file_index: usize, offset: u64) -> ReaderPosition {
        ReaderPosition {
            run_start: 0,
            ..ReaderPosition::new(file_index, offset)
        }
    }

    const RAMP: u64 = 1024 * 1024;

    /// One 64-piece file in pieces of [`RAMP`] bytes.
    fn ramp_layout() -> Layout {
        let piece = RAMP;
        Layout {
            lengths: Lengths::new(64 * piece, piece as u32).unwrap(),
            files: vec![(0, 64 * piece)],
        }
    }

    /// The pieces after a reader's current one that it reads ahead.
    fn readahead(position: ReaderPosition) -> Vec<u32> {
        let piece = RAMP;
        let current = (position.offset / piece) as u32;
        plan(&ramp_layout(), &[position], 32 * piece, RAMP, 0)
            .priorities
            .into_iter()
            .filter(|&p| p > current && p != 63)
            .collect()
    }

    #[test]
    fn readahead_ramps_up_with_what_a_run_has_read() {
        let piece = RAMP;
        assert_eq!(
            readahead(ReaderPosition::new(0, 0)),
            [1],
            "a new reader reads ahead its two-piece minimum"
        );
        let read_four = ReaderPosition {
            run_start: 0,
            ..ReaderPosition::new(0, 4 * piece)
        };
        assert_eq!(
            readahead(read_four),
            (5..12).collect::<Vec<_>>(),
            "after 4 pieces, twice that, the current piece included"
        );
        let read_twenty = ReaderPosition {
            run_start: 0,
            ..ReaderPosition::new(0, 20 * piece)
        };
        assert_eq!(
            readahead(read_twenty).len(),
            31,
            "the share caps the ramp at 32 pieces"
        );
        assert_eq!(
            readahead(ReaderPosition::new(0, 40 * piece)),
            [41],
            "a seek starts the ramp again"
        );
    }

    #[test]
    fn windows_keep_every_live_peer_busy() {
        let piece = RAMP;
        let ahead = |live_peers: u64| -> usize {
            plan(
                &ramp_layout(),
                &[ReaderPosition::new(0, 0)],
                32 * piece,
                RAMP,
                live_peers,
            )
            .priorities
            .into_iter()
            .filter(|&p| p > 0 && p != 63)
            .count()
        };
        assert_eq!(ahead(0), 1, "the two-piece minimum");
        assert_eq!(
            ahead(5),
            5,
            "six pieces, one more than five live peers, the current one included"
        );
        assert_eq!(ahead(40), 31, "the share still caps the floor");
    }

    #[test]
    fn readers_share_their_current_and_next_pieces() {
        // Pieces 3 and 4 for the first reader, 8 and 9 for the second, whose
        // file ends at piece 9; the third shares the first one's. Current
        // pieces are the first tier, next pieces the second.
        let plan = plan(
            &layout(),
            &[at(0, 350), at(0, 850), at(0, 399)],
            8 * PIECE,
            0,
            0,
        );
        assert_eq!(plan.shared, [(3, 0), (8, 0), (4, 1), (9, 1)]);
        let at_end = super::plan(&layout(), &[at(0, 950)], 8 * PIECE, 0, 0);
        assert_eq!(
            at_end.shared,
            [(9, 0)],
            "nothing past the file's last piece"
        );
        let behind = super::plan(&layout(), &[at(0, 350), at(0, 250)], 8 * PIECE, 0, 0);
        assert_eq!(
            behind.shared,
            [(3, 0), (2, 0), (4, 1)],
            "a piece one reader needs now stays in the first tier"
        );
    }

    #[test]
    fn a_reader_pins_its_minimum_window_and_file_boundaries() {
        let plan = plan(&layout(), &[at(0, 350)], 5 * PIECE, 0, 0);
        assert_eq!(plan.priorities, [3, 0, 9, 4, 5, 6, 7]);
        assert_eq!(plan.pins, HashSet::from([3, 4, 0, 9]));
    }

    #[test]
    fn preload_pieces_follow_the_readers_and_pin_in_memory_storage() {
        let mut planned = plan(&layout(), &[at(0, 350)], 2 * PIECE, 0, 0);
        let readers = planned.priorities.clone();
        let preloads = [
            ScheduledPreload {
                id: PreloadId::from_random_bytes([1; 16]),
                pieces: vec![3, 15, 16],
                pinned: true,
            },
            ScheduledPreload {
                id: PreloadId::from_random_bytes([2; 16]),
                pieces: vec![16, 17],
                pinned: true,
            },
        ];
        add_preloads(&mut planned, &preloads, true);
        assert_eq!(planned.priorities[..readers.len()], readers[..]);
        assert_eq!(
            planned.priorities[readers.len()..],
            [15, 16, 17],
            "after the readers' pieces, each once"
        );
        assert!(
            [15, 16, 17]
                .iter()
                .all(|piece| planned.pins.contains(piece))
        );

        let mut on_disk = plan(&layout(), &[], 2 * PIECE, 0, 0);
        add_preloads(&mut on_disk, &preloads, false);
        assert_eq!(on_disk.priorities, [3, 15, 16, 17]);
        assert!(on_disk.pins.is_empty(), "disk storage pins nothing");
    }

    #[test]
    fn preload_pieces_lead_a_torrent_without_readers() {
        let mut planned = plan(&layout(), &[], 2 * PIECE, 0, 0);
        let preloads = [ScheduledPreload {
            id: PreloadId::from_random_bytes([3; 16]),
            pieces: vec![15, 16],
            pinned: true,
        }];
        add_preloads(&mut planned, &preloads, true);
        assert_eq!(planned.shared, [(15, 0), (16, 0)]);
    }

    #[test]
    fn preload_pieces_are_level_with_a_readers_next_pieces() {
        let mut planned = plan(&layout(), &[at(0, 350)], 2 * PIECE, 0, 0);
        let readers = planned.shared.clone();
        let (current, next) = (readers[0], readers[1]);
        assert_eq!((current.1, next.1), (0, 1));
        let preloads = [ScheduledPreload {
            id: PreloadId::from_random_bytes([4; 16]),
            pieces: vec![current.0, next.0, 15],
            pinned: true,
        }];
        add_preloads(&mut planned, &preloads, true);
        assert_eq!(
            planned.shared,
            [current, next, (15, 1)],
            "a piece a reader needs keeps its tier, and a preload's joins the second"
        );
    }

    #[test]
    fn windows_share_the_budget_and_stop_at_the_file_end() {
        let plan = plan(&layout(), &[at(0, 850), at(1, 0)], 8 * PIECE, 0, 0);
        assert_eq!(
            plan.priorities,
            [8, 10, 0, 9, 20, 11, 12, 13],
            "four pieces each; the first reader's file ends at piece 9"
        );
        let crowded = super::plan(&layout(), &[at(0, 0), at(0, 300), at(1, 0)], PIECE, 0, 0);
        assert_eq!(
            crowded.priorities.len(),
            8,
            "a reader keeps a two-piece window however small its share"
        );
    }

    /// RDR-05: overlapping windows give each piece its most urgent place,
    /// and priorities follow a backward seek.
    #[test]
    fn overlapping_windows_take_the_most_urgent_place() {
        let readers = [at(0, 0), at(0, 200)];
        let before = plan(&layout(), &readers, 8 * PIECE, 0, 0);
        assert_eq!(before.priorities, [0, 2, 9, 1, 3, 4, 5]);
        let after = plan(&layout(), &[at(0, 0), at(0, 0)], 8 * PIECE, 0, 0);
        assert_eq!(
            after.priorities,
            [0, 9, 1, 2, 3],
            "after the second reader seeks back, it shares the first one's pieces"
        );
    }

    /// CAC-05: when the minimum windows exceed the budget, only the
    /// readers' current pieces stay pinned.
    #[test]
    fn pins_beyond_the_budget_shrink_to_current_pieces() {
        let readers = [at(0, 0), at(0, 300), at(0, 600), at(1, 0)];
        let plan = plan(&layout(), &readers, 2 * PIECE, 0, 0);
        assert_eq!(plan.pins, HashSet::from([0, 3, 6, 10]));
        assert_eq!(
            &plan.priorities[..4],
            [0, 3, 6, 10],
            "current pieces still come first"
        );
        let roomy = super::plan(&layout(), &readers, 12 * PIECE, 0, 0);
        assert_eq!(
            roomy.pins,
            HashSet::from([0, 3, 6, 10, 9, 20, 1, 4, 7, 11]),
            "with room, boundaries and next pieces are pinned too"
        );
    }

    /// RDR-06: a torrent's budget is its readers' share of all readers, so
    /// it shrinks as readers open elsewhere and grows back as they close.
    #[test]
    fn torrents_share_the_readahead_budget_by_reader_count() {
        assert_eq!(torrent_budget(1200, 1, 1), 1200);
        assert_eq!(torrent_budget(1200, 1, 3), 400);
        assert_eq!(torrent_budget(1200, 2, 3), 800);
        assert_eq!(torrent_budget(1200, 0, 3), 0);
        assert_eq!(
            torrent_budget(1200, 2, 1),
            1200,
            "a count that lags behind never grants more than the budget"
        );
        assert_eq!(torrent_budget(u64::MAX, 2, 4), u64::MAX / 2, "no overflow");
    }

    #[test]
    fn no_readers_need_nothing() {
        assert_eq!(plan(&layout(), &[], 8 * PIECE, 0, 0), Plan::default());
    }
}
