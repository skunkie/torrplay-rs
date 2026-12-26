// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Preloads across the torrents of one engine, as the lifecycle's Preloads
//! section defines them.
//!
//! [`Preloads`] holds every preload in creation order. Each torrent's
//! scheduler requests the pieces of its torrent's downloading and ready
//! preloads after its readers' pieces, and pins them in memory storage;
//! [`Preloads`] tells it which, admits queued preloads as the preloads'
//! share of the readahead budget allows, and moves preloads through their
//! states on a timer: as their pieces arrive, at their expiry, and when they
//! stall or their torrents stop. The newest queued preload starts first, and
//! reclaims older preloads' pins when they leave it no room, since a client
//! switching files wants the one it asked for last.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use torrplay_core::engine::{ByteRange, EngineError, TransferOwner};
use torrplay_core::id::{PreloadId, TorrentId};
use torrplay_core::lifecycle::Failure;
use torrplay_core::metadata::FileIndex;
use torrplay_core::preload::{
    self, PRELOAD_MAX_BYTES, PreloadRequest, PreloadState, PreloadStatus, TAIL_MIN_BYTES,
};

use crate::playback::Playback;
use crate::scheduler::{PreloadBinding, ScheduledPreload, TorrentScheduler};
use crate::storage::Layout;

/// How often downloading preloads check which of their pieces arrived.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// The failure of a preload whose torrent was paused.
const PAUSED: &str = "The torrent was paused.";

/// The failure of a preload whose torrent failed.
const TORRENT_FAILED: &str = "The torrent failed.";

/// The failure of a preload whose pieces stopped arriving.
const STALLED: &str = "No data of the preload arrived within the piece wait bound.";

/// The failure of a preload the cache's bounded fallback ended.
const CACHE_NEEDED_ROOM: &str = "The piece cache needed the preload's pins for active readers.";

/// The failure of a preload a newer one reclaimed.
const RECLAIMED: &str = "A newer preload needed the room this preload held.";

/// What a preload covers: its pieces, in ascending order, and the file's
/// byte ranges they hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub(crate) pieces: Vec<u32>,
    pub(crate) ranges: Vec<ByteRange>,
    // The file's offset in the torrent, which the ranges are relative to.
    file_start: u64,
}

/// Plans what a preload of file `file` covers, in whole pieces, within
/// `limit_bytes` and at least one piece: the whole file if it fits, its
/// head and tail without `offset`, and its first and last pieces with a
/// window at `offset` otherwise. `None` for an empty or unknown file.
pub(crate) fn coverage(
    layout: &Layout,
    file: usize,
    offset: Option<u64>,
    limit_bytes: u64,
) -> Option<Coverage> {
    let &(file_start, file_length) = layout.files.get(file)?;
    let file_end = file_start.checked_add(file_length.checked_sub(1)?)?;
    let piece_length = u64::from(layout.lengths.default_piece_length());
    let first = file_start / piece_length;
    let last = file_end / piece_length;
    let limit = (limit_bytes / piece_length).max(1);
    let span = last - first + 1;
    let mut pieces: Vec<u64> = if span <= limit {
        (first..=last).collect()
    } else if let Some(offset) = offset.filter(|_| limit >= 3) {
        // The first and last pieces hold the container's header and index;
        // the rest is a window that starts an eighth of itself before the
        // offset, so a player's first reads land inside it.
        let window = limit - 2;
        let lead = window * piece_length / 8;
        let start = (file_start + offset.saturating_sub(lead)) / piece_length;
        let start = start.min(last + 1 - window).max(first);
        let mut pieces = vec![first, last];
        pieces.extend(start..start + window);
        pieces
    } else {
        // At least one head piece; a single piece is the head alone.
        let tail = match limit {
            1 => 0,
            _ => TAIL_MIN_BYTES.div_ceil(piece_length).clamp(1, limit - 1),
        };
        let head = limit - tail;
        (first..first + head)
            .chain(last + 1 - tail..=last)
            .collect()
    };
    pieces.sort_unstable();
    pieces.dedup();
    let mut ranges: Vec<ByteRange> = Vec::new();
    for &piece in &pieces {
        let start = (piece * piece_length).max(file_start) - file_start;
        let end = ((piece + 1) * piece_length).min(file_end + 1) - file_start;
        match ranges.last_mut() {
            Some(range) if range.end() == start => {
                *range = ByteRange::new(range.start(), end)?;
            }
            _ => ranges.push(ByteRange::new(start, end)?),
        }
    }
    Some(Coverage {
        pieces: pieces
            .into_iter()
            .map(u32::try_from)
            .collect::<Result<_, _>>()
            .ok()?,
        ranges,
        file_start,
    })
}

/// One preload and what it needs to change state.
struct Entry {
    owner: Option<TransferOwner>,
    status: PreloadStatus,
    torrent: TorrentId,
    scheduler: Weak<TorrentScheduler>,
    coverage: Coverage,
    // The bytes its pieces take in the cache, whole pieces.
    pin_bytes: u64,
    // Whether its torrent is in memory storage, so it pins and queues.
    cached: bool,
    expires: Instant,
    // When a piece last arrived, or it last started downloading.
    progress_at: Instant,
    ended: Option<Instant>,
    // When it first became ready; falling back does not start this again.
    first_ready: Option<Instant>,
    // Whether a reader had its file open when last observed.
    read: bool,
    observation_revision: u64,
}

impl Entry {
    fn retired(&self) -> bool {
        self.owner.as_ref().is_some_and(TransferOwner::retired)
    }

    fn is_active(&self) -> bool {
        !self.status.state.is_ended()
    }

    /// Whether it requests and, in memory storage, pins its pieces.
    fn is_scheduled(&self) -> bool {
        !self.retired()
            && matches!(
                self.status.state,
                PreloadState::Downloading | PreloadState::Ready
            )
    }

    /// Whether a newer preload may reclaim its pins at `now`: it pins some,
    /// and its reader's own pins hold what it fetched, or it is not within
    /// its protection.
    fn is_reclaimable(&self, now: Instant) -> bool {
        self.cached
            && self.is_scheduled()
            && (self.read
                || self
                    .first_ready
                    .is_none_or(|at| now.duration_since(at) >= preload::READY_PROTECTION))
    }

    fn apply_observation(&mut self, observation: Observation, now: Instant) {
        match observation {
            Observation::Closed => self.end(PreloadState::Failed, Some(PAUSED), now),
            Observation::Failed { .. } => self.end(PreloadState::Failed, Some(TORRENT_FAILED), now),
            Observation::Swapping => {}
            Observation::Live {
                cached,
                received,
                verified,
                read,
                ..
            } => {
                self.read = read;
                if cached != self.cached {
                    // Memory storage queues for room. Disk storage pins nothing.
                    self.cached = cached;
                    if self.is_scheduled() {
                        self.status.state = if cached {
                            PreloadState::Queued
                        } else {
                            PreloadState::Downloading
                        };
                    }
                }
                self.observe_progress(received, verified, now);
            }
        }
    }

    /// Records what has arrived. Progress is counted by chunk, so a large piece
    /// arriving slowly does not count as a stall, and readiness by verified
    /// pieces, so a reader finds what it was promised.
    fn observe_progress(&mut self, received: u64, verified: u64, now: Instant) {
        if received > self.status.completed_bytes {
            self.progress_at = now;
        }
        self.status.completed_bytes = received;
        if self.is_scheduled() {
            self.status.state = if verified >= self.status.target_bytes {
                self.first_ready.get_or_insert(now);
                PreloadState::Ready
            } else {
                PreloadState::Downloading
            };
        }
    }

    fn record_demand_end(&self, now: Instant) {
        if self.is_active()
            && let Some(scheduler) = self.scheduler.upgrade()
        {
            scheduler.record_demand_end(now);
        }
    }

    fn end(&mut self, state: PreloadState, failure: Option<&str>, now: Instant) {
        // Retirement precedes the connection drain. Leave active entries
        // for release_owner rather than retaining them as terminal records.
        if self.retired() {
            return;
        }
        self.record_demand_end(now);
        self.observation_revision += 1;
        self.status.state = state;
        self.status.ended_at = Some(SystemTime::now());
        self.status.failure = failure.map(|detail| Failure {
            detail: detail.to_owned(),
        });
        self.ended = Some(now);
    }
}

pub(crate) struct Reservation {
    owner: Arc<Preloads>,
    id: PreloadId,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.owner.lock().pending.retain(|slot| slot.id != self.id);
    }
}

struct Pending {
    id: PreloadId,
    torrent: TorrentId,
    file: FileIndex,
    owner: Option<TransferOwner>,
}

struct State {
    pending: Vec<Pending>,
    entries: Vec<Entry>,
    piece_wait_timeout: Duration,
}

/// Every preload of one engine; see the [module documentation](self).
pub struct Preloads {
    playback: Arc<Playback>,
    plan_publication: Mutex<()>,
    state: Mutex<State>,
    // Wakes the timer when a preload was created or changed.
    changed: Arc<Notify>,
}

impl State {
    fn check_limit(&self, torrent: &TorrentId, file: FileIndex) -> Result<(), EngineError> {
        let active = self
            .entries
            .iter()
            .filter(|e| e.is_active())
            .map(|e| (&e.torrent, e.status.file));
        let pending = self.pending.iter().map(|slot| (&slot.torrent, slot.file));
        let (of_file, total) = active
            .chain(pending)
            .fold((0, 0), |(of_file, total), (t, f)| {
                (of_file + usize::from(t == torrent && f == file), total + 1)
            });
        if of_file >= preload::PER_FILE_LIMIT || total >= preload::TOTAL_LIMIT {
            return Err(EngineError::TooManyPreloads);
        }
        Ok(())
    }
}

impl Preloads {
    pub(crate) fn reserve(
        self: &Arc<Self>,
        torrent: &TorrentId,
        file: FileIndex,
        id: &PreloadId,
    ) -> Result<Reservation, EngineError> {
        let mut state = self.lock();
        let owner = TransferOwner::current();
        if owner.as_ref().is_some_and(TransferOwner::retired) {
            return Err(EngineError::Unavailable { retry_after: None });
        }
        state.check_limit(torrent, file)?;
        state.pending.push(Pending {
            id: id.clone(),
            torrent: torrent.clone(),
            file,
            owner,
        });
        Ok(Reservation {
            owner: self.clone(),
            id: id.clone(),
        })
    }

    pub(crate) fn has_demand(&self, torrent: &TorrentId) -> bool {
        self.lock()
            .entries
            .iter()
            .any(|e| e.torrent == *torrent && e.is_active())
    }

    /// Creates the preloads of an engine whose readers share `playback`'s
    /// readahead budget, failing stalled preloads after `piece_wait_timeout`.
    pub fn new(playback: &Arc<Playback>, piece_wait_timeout: Duration) -> Arc<Self> {
        let preloads = Arc::new(Self {
            playback: playback.clone(),
            plan_publication: Mutex::new(()),
            state: Mutex::new(State {
                pending: Vec::new(),
                entries: Vec::new(),
                piece_wait_timeout,
            }),
            changed: Arc::new(Notify::new()),
        });
        playback.set_preloads(Arc::downgrade(&preloads));
        preloads
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn observe_entry<T>(
        &self,
        id: &PreloadId,
        mut read: impl FnMut(&Weak<TorrentScheduler>, &PreloadId, &Coverage, FileIndex) -> Observation,
        mut apply: impl FnMut(&mut Entry, Observation, Duration) -> T,
    ) -> Option<T> {
        // Read without holding the collection lock. If another observation
        // or a lifecycle change wins, retry against the current entry once.
        for _ in 0..2 {
            let (revision, scheduler, coverage, file) = {
                let state = self.lock();
                let entry = state.entries.iter().find(|entry| entry.status.id == *id)?;
                (
                    entry.observation_revision,
                    entry.scheduler.clone(),
                    entry.coverage.clone(),
                    entry.status.file,
                )
            };
            let observation = read(&scheduler, id, &coverage, file);
            let mut state = self.lock();
            let piece_wait_timeout = state.piece_wait_timeout;
            let entry = state
                .entries
                .iter_mut()
                .find(|entry| entry.status.id == *id)?;
            if entry.retired() {
                return None;
            }
            if entry.observation_revision != revision {
                continue;
            }
            let epoch = observation.epoch();
            let commit = || {
                entry.observation_revision += 1;
                apply(entry, observation, piece_wait_timeout)
            };
            // Acquire the scheduler lock only to validate and commit the
            // sample. No torrent or cache operation runs under both locks.
            if let Some(epoch) = epoch {
                if let Some(result) = scheduler
                    .upgrade()
                    .and_then(|scheduler| scheduler.with_preload_epoch(epoch, commit))
                {
                    return Some(result);
                }
            } else {
                return Some(commit());
            }
        }
        None
    }

    /// Sets how long a downloading preload may go without a piece.
    pub fn set_piece_wait_timeout(&self, piece_wait_timeout: Duration) {
        self.lock().piece_wait_timeout = piece_wait_timeout;
    }

    /// The most a preload of a torrent in memory storage, if `cached`, or in
    /// disk storage may cover.
    fn limit_bytes(&self, cached: bool) -> u64 {
        if cached {
            PRELOAD_MAX_BYTES.min(self.playback.readahead_bytes() / 2)
        } else {
            PRELOAD_MAX_BYTES
        }
    }

    /// Creates a preload of `file` of the torrent `torrent`, scheduled by
    /// `scheduler` over `layout`. The caller checked that the torrent is
    /// started and that `offset` lies within the file.
    pub(crate) fn create(
        &self,
        torrent: &TorrentId,
        scheduler: &Arc<TorrentScheduler>,
        layout: &Layout,
        file: FileIndex,
        id: PreloadId,
        request: PreloadRequest,
    ) -> Result<PreloadStatus, EngineError> {
        let cached = scheduler.is_cached();
        let coverage = coverage(
            layout,
            file.0,
            request.offset_bytes,
            self.limit_bytes(cached),
        )
        .ok_or(EngineError::UnknownFile)?;
        let pin_bytes = coverage
            .pieces
            .iter()
            .filter_map(|&piece| layout.piece_length(piece))
            .map(|length| length as u64)
            .sum();
        let status = {
            let mut state = self.lock();
            // Consume the provisional slot under the same lock as insertion.
            state
                .pending
                .retain(|slot| slot.id != id || slot.torrent != *torrent || slot.file != file);
            state.check_limit(torrent, file)?;
            let now = Instant::now();
            let created_at = SystemTime::now();
            let status = PreloadStatus {
                id,
                file,
                state: if cached {
                    PreloadState::Queued
                } else {
                    PreloadState::Downloading
                },
                offset_bytes: request.offset_bytes,
                target_bytes: coverage.ranges.iter().map(|range| range.len_bytes()).sum(),
                ranges: coverage.ranges.clone(),
                completed_bytes: 0,
                torrent_statistics: Default::default(),
                created_at,
                expires_at: created_at + request.expires_in,
                ended_at: None,
                failure: None,
            };
            let owner = TransferOwner::current();
            if owner.as_ref().is_some_and(TransferOwner::retired) {
                return Err(EngineError::Unavailable { retry_after: None });
            }
            state.entries.push(Entry {
                owner,
                status,
                torrent: torrent.clone(),
                scheduler: Arc::downgrade(scheduler),
                coverage,
                pin_bytes,
                cached,
                expires: now + request.expires_in,
                progress_at: now,
                ended: None,
                first_ready: None,
                read: false,
                observation_revision: 0,
            });
            trim_ended(&mut state.entries, torrent, file);
            self.admit(&mut state, now);
            state.entries.last().map(|entry| entry.status.clone())
        }
        .ok_or_else(|| EngineError::Internal("the new preload is missing".into()))?;
        self.reschedule(None);
        if status.state == PreloadState::Queued {
            // A later admission publishes its own plan.
            self.changed.notify_one();
            return Ok(status);
        }
        // A warm preload can be ready in its first response. Observation
        // checks the cache's published pins, including on concurrent admission.
        let current = self.observe_entry(&status.id, observe, |entry, observation, _| {
            if entry.is_active()
                && matches!(observation, Observation::Live { cached, .. } if cached == entry.cached)
            {
                entry.apply_observation(observation, Instant::now());
            } else if entry.status.state == PreloadState::Ready {
                // A prior sample cannot promise readiness during a swap.
                return status.clone();
            }
            entry.status.clone()
        });
        self.changed.notify_one();
        Ok(current
            .or_else(|| {
                self.lock()
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.status.id == status.id && entry.status.state != PreloadState::Ready
                    })
                    .map(|entry| entry.status.clone())
            })
            .unwrap_or(status))
    }

    /// The file's preloads, in creation order.
    pub(crate) fn of_file(&self, torrent: &TorrentId, file: FileIndex) -> Vec<PreloadStatus> {
        self.lock()
            .entries
            .iter()
            .filter(|entry| entry.torrent == *torrent && entry.status.file == file)
            .map(|entry| entry.status.clone())
            .collect()
    }

    /// Cancels and removes one of the file's preloads.
    pub(crate) fn cancel(
        &self,
        torrent: &TorrentId,
        file: FileIndex,
        id: &PreloadId,
    ) -> Result<(), EngineError> {
        {
            let mut state = self.lock();
            let index = state
                .entries
                .iter()
                .position(|entry| {
                    entry.torrent == *torrent && entry.status.file == file && entry.status.id == *id
                })
                .ok_or(EngineError::UnknownPreload)?;
            let now = Instant::now();
            state.entries.remove(index).record_demand_end(now);
            self.admit(&mut state, now);
        }
        self.reschedule(None);
        Ok(())
    }

    pub(crate) fn release_owner(&self, owner: &TransferOwner) {
        {
            let mut state = self.lock();
            state
                .pending
                .retain(|slot| slot.owner.as_ref() != Some(owner));
            let now = Instant::now();
            state.entries.retain(|entry| {
                if entry.owner.as_ref() == Some(owner) && entry.is_active() {
                    entry.record_demand_end(now);
                    false
                } else {
                    true
                }
            });
            self.admit(&mut state, now);
        }
        self.reschedule(None);
    }

    pub(crate) fn clear_library(&self) {
        {
            let mut state = self.lock();
            state.pending.clear();
            state.entries.clear();
        }
        self.reschedule(None);
    }

    /// Removes a deleted torrent's preloads.
    pub(crate) fn remove_torrent(&self, torrent: &TorrentId) {
        {
            let mut state = self.lock();
            state.entries.retain(|entry| entry.torrent != *torrent);
            self.admit(&mut state, Instant::now());
        }
        self.reschedule(None);
    }

    /// Fails a torrent's active preloads with `detail`.
    pub(crate) fn fail_torrent(&self, torrent: &TorrentId, detail: &str) {
        {
            let mut state = self.lock();
            let now = Instant::now();
            for entry in &mut state.entries {
                if entry.torrent == *torrent && entry.is_active() {
                    entry.end(PreloadState::Failed, Some(detail), now);
                }
            }
            self.admit(&mut state, now);
        }
        self.reschedule(None);
    }

    /// Fails the newest preload that pins pieces in the cache, for the
    /// cache's bounded fallback, and returns whether there was one.
    pub(crate) fn end_newest_pinning(&self) -> bool {
        let ended = {
            let mut state = self.lock();
            let now = Instant::now();
            let newest = state
                .entries
                .iter_mut()
                .rev()
                .find(|entry| entry.cached && entry.is_scheduled());
            let Some(newest) = newest else {
                return false;
            };
            newest.end(PreloadState::Failed, Some(CACHE_NEEDED_ROOM), now);
            self.admit(&mut state, now);
            true
        };
        self.reschedule(None);
        ended
    }

    /// Starts queued preloads as [`admit_within`] does, within the preloads'
    /// share of the readahead budget. Returns the schedulers of the preloads
    /// it started or reclaimed, which need their plans again.
    fn admit(&self, state: &mut State, now: Instant) -> HashSet<*const TorrentScheduler> {
        admit_within(&mut state.entries, self.playback.readahead_bytes() / 2, now)
    }

    /// Publishes the bytes preloads pin, which readers' readahead leaves
    /// them, and gives every scheduler its scheduled preloads, or only the
    /// schedulers in `only`. Both replan torrents, which takes scheduler locks, so this
    /// runs outside the lock.
    fn reschedule(&self, only: Option<&HashSet<*const TorrentScheduler>>) {
        self.publish_schedule(only, |pinned, plans| {
            self.playback.set_preload_pinned_bytes(pinned);
            for scheduler in self.playback.schedulers() {
                if only.is_some_and(|only| !only.contains(&Arc::as_ptr(&scheduler))) {
                    continue;
                }
                let preloads = plans
                    .iter()
                    .find(|(other, _)| Arc::ptr_eq(other, &scheduler))
                    .map(|(_, preloads)| preloads.clone())
                    .unwrap_or_default();
                // A failure leaves the old plan in place; the next change tries
                // again.
                let _ = scheduler.set_preloads(preloads);
            }
        });
    }

    fn publish_schedule(
        &self,
        only: Option<&HashSet<*const TorrentScheduler>>,
        publish: impl FnOnce(u64, Vec<(Arc<TorrentScheduler>, Vec<ScheduledPreload>)>),
    ) {
        // Snapshot and publication must be ordered together. The snapshot
        // releases the preload state before publishing through the schedulers.
        let _publication = self
            .plan_publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut plans: Vec<(Arc<TorrentScheduler>, Vec<ScheduledPreload>)> = Vec::new();
        let pinned = {
            let state = self.lock();
            for entry in &state.entries {
                let Some(scheduler) = entry.scheduler.upgrade() else {
                    continue;
                };
                if only.is_some_and(|only| !only.contains(&Arc::as_ptr(&scheduler))) {
                    continue;
                }
                let index = match plans
                    .iter()
                    .position(|(other, _)| Arc::ptr_eq(other, &scheduler))
                {
                    Some(index) => index,
                    None => {
                        plans.push((scheduler, Vec::new()));
                        plans.len() - 1
                    }
                };
                if entry.is_scheduled() {
                    plans[index].1.push(ScheduledPreload {
                        id: entry.status.id.clone(),
                        pieces: entry.coverage.pieces.clone(),
                        pinned: entry.cached,
                    });
                }
            }
            state
                .entries
                .iter()
                .filter(|entry| entry.cached && entry.is_scheduled())
                .map(|entry| entry.pin_bytes)
                .sum()
        };
        publish(pinned, plans);
    }

    /// Moves every preload on as its torrent and pieces did, then returns
    /// when the next timer is due.
    fn tick(&self, now: Instant) -> Option<Instant> {
        // The torrents are read outside the lock: reading pieces takes the
        // torrent's lock. Preloads canceled meanwhile are no longer found.
        let ids: Vec<_> = self
            .lock()
            .entries
            .iter()
            .filter(|entry| entry.is_active() && !entry.retired())
            .map(|entry| entry.status.id.clone())
            .collect();
        let mut changed = HashSet::new();
        for id in ids {
            self.observe_entry(&id, observe, |entry, observation, piece_wait_timeout| {
                if !entry.is_active() {
                    return;
                }
                let before = (entry.status.state, entry.cached);
                entry.apply_observation(observation, now);
                if entry.is_active() && now >= entry.expires {
                    entry.end(PreloadState::Expired, None, now);
                } else if entry.status.state == PreloadState::Downloading
                    && now.duration_since(entry.progress_at) >= piece_wait_timeout
                {
                    entry.end(PreloadState::Failed, Some(STALLED), now);
                }
                if (entry.status.state, entry.cached) != before
                    && let Some(scheduler) = entry.scheduler.upgrade()
                {
                    changed.insert(Arc::as_ptr(&scheduler));
                }
            });
        }
        let next = {
            let mut state = self.lock();
            state.entries.retain(|entry| {
                entry
                    .ended
                    .is_none_or(|ended| now.duration_since(ended) < preload::ENDED_LIFETIME)
            });
            // An ending preload can start another torrent's queued one,
            // whose scheduler has not changed otherwise.
            changed.extend(self.admit(&mut state, now));
            next_due(&state, now)
        };
        self.reschedule(Some(&changed));
        next
    }

    /// Starts the timer that moves preloads on, which runs until
    /// [`PreloadTimer::shutdown`].
    pub fn spawn_timer(self: &Arc<Self>) -> PreloadTimer {
        let stop = Arc::new(Notify::new());
        let task = tokio::spawn(run(
            Arc::downgrade(self),
            self.changed.clone(),
            stop.clone(),
        ));
        PreloadTimer { stop, task }
    }
}

/// Removes the file's oldest ended preloads while it lists more than
/// [`preload::LISTED_LIMIT`].
fn trim_ended(entries: &mut Vec<Entry>, torrent: &TorrentId, file: FileIndex) {
    let of_file = |entry: &Entry| entry.torrent == *torrent && entry.status.file == file;
    let mut excess = entries
        .iter()
        .filter(|entry| of_file(entry))
        .count()
        .saturating_sub(preload::LISTED_LIMIT);
    entries.retain(|entry| {
        if excess > 0 && of_file(entry) && !entry.is_active() {
            excess -= 1;
            return false;
        }
        true
    });
}

/// What an observation found of a preload's torrent.
enum Observation {
    /// The scheduler closed: the torrent paused, or is being deleted.
    Closed,
    /// librqbit stopped the torrent with an error.
    Failed { epoch: u64 },
    /// The torrent is being added again with other storage.
    Swapping,
    /// The torrent runs, in memory storage if `cached`, having received
    /// `received` bytes of the preload's ranges, of which it holds `verified`
    /// in pieces that passed their hash checks.
    /// A reader has its file open if `read`.
    Live {
        epoch: u64,
        cached: bool,
        received: u64,
        verified: u64,
        read: bool,
    },
}

impl Observation {
    fn epoch(&self) -> Option<u64> {
        match self {
            Self::Failed { epoch } | Self::Live { epoch, .. } => Some(*epoch),
            Self::Closed | Self::Swapping => None,
        }
    }
}

fn observe(
    scheduler: &Weak<TorrentScheduler>,
    id: &PreloadId,
    coverage: &Coverage,
    file: FileIndex,
) -> Observation {
    let Some(scheduler) = scheduler.upgrade() else {
        return Observation::Closed;
    };
    if scheduler.is_closed() {
        return Observation::Closed;
    }
    let Some(PreloadBinding {
        epoch,
        torrent,
        layout,
        cached,
    }) = scheduler.preload_binding()
    else {
        return Observation::Swapping;
    };
    if matches!(torrent.stats().state, librqbit::TorrentStatsState::Error) {
        return Observation::Failed { epoch };
    }
    let Ok(have) = torrent.have_pieces() else {
        return Observation::Swapping;
    };
    let Ok(pieces) = torrent.received_piece_bytes(&coverage.pieces) else {
        return Observation::Swapping;
    };
    let verified = verified_bytes(&layout, coverage, &have);
    let received = received_bytes(&layout, coverage, &pieces).max(verified);
    // Admission and plan publication happen separately. This preload
    // must own the verified pins before it can promise them to a reader.
    let target: u64 = coverage.ranges.iter().map(|range| range.len_bytes()).sum();
    let verified = if cached && verified == target && !scheduler.has_verified_preload(&torrent, id)
    {
        0
    } else {
        verified
    };
    Observation::Live {
        epoch,
        cached,
        received,
        verified,
        read: scheduler.has_reader_of(file.0),
    }
}

/// The bytes of `coverage`'s ranges received, given the bytes received of
/// each of its pieces, in their order. A piece's received chunks count in
/// proportion, since they arrive in no particular order within it.
fn received_bytes(layout: &Layout, coverage: &Coverage, received: &[u64]) -> u64 {
    let piece_length = u64::from(layout.lengths.default_piece_length());
    coverage
        .pieces
        .iter()
        .zip(received)
        .map(|(&piece, &received)| {
            let covered = covered_bytes(layout, coverage, piece);
            (u128::from(covered) * u128::from(received) / u128::from(piece_length)) as u64
        })
        .sum()
}

/// The bytes of `coverage`'s ranges in the pieces `have` marks, a bitfield
/// in BEP 3's order.
fn verified_bytes(layout: &Layout, coverage: &Coverage, have: &[u8]) -> u64 {
    coverage
        .pieces
        .iter()
        .filter(|&&piece| {
            have.get((piece / 8) as usize)
                .is_some_and(|byte| byte & (0x80 >> (piece % 8)) != 0)
        })
        .map(|&piece| covered_bytes(layout, coverage, piece))
        .sum()
}

/// The bytes of `piece` within `coverage`'s ranges.
fn covered_bytes(layout: &Layout, coverage: &Coverage, piece: u32) -> u64 {
    let piece_length = u64::from(layout.lengths.default_piece_length());
    // The piece's span relative to the file, as the ranges are.
    let start = (u64::from(piece) * piece_length).saturating_sub(coverage.file_start);
    let end = ((u64::from(piece) + 1) * piece_length).saturating_sub(coverage.file_start);
    coverage
        .ranges
        .iter()
        .map(|range| overlap(start, end, range))
        .sum()
}

/// Starts queued preloads of torrents in memory storage, newest first, while
/// their pins fit in `share`, or while no preload pins anything. The newest
/// reclaims older preloads to fit; older ones wait behind it and only take
/// room that is free. Returns the schedulers of the preloads it changed.
fn admit_within(
    entries: &mut [Entry],
    share: u64,
    now: Instant,
) -> HashSet<*const TorrentScheduler> {
    let mut changed = HashSet::new();
    let mut pinned: u64 = entries
        .iter()
        .filter(|entry| entry.cached && entry.is_scheduled())
        .map(|entry| entry.pin_bytes)
        .sum();
    let queued: Vec<usize> = (0..entries.len())
        .rev()
        .filter(|&index| {
            entries[index].status.state == PreloadState::Queued && !entries[index].retired()
        })
        .collect();
    for (turn, index) in queued.into_iter().enumerate() {
        let pin = entries[index].pin_bytes;
        let fits = |pinned: u64| pinned == 0 || pinned + pin <= share;
        let reclaimed = if fits(pinned) {
            Vec::new()
        } else {
            let Some(reclaimed) = (turn == 0)
                .then(|| reclaimable(entries, index, pinned, now, fits))
                .flatten()
            else {
                break;
            };
            reclaimed
        };
        // Selection can race the listener fence. Commit admission and any
        // reclamation together only while the requester is still live.
        if entries[index].retired() {
            continue;
        }
        for older in reclaimed {
            let entry = &mut entries[older];
            pinned -= entry.pin_bytes;
            entry.end(PreloadState::Failed, Some(RECLAIMED), now);
            if let Some(scheduler) = entry.scheduler.upgrade() {
                changed.insert(Arc::as_ptr(&scheduler));
            }
        }
        let entry = &mut entries[index];
        pinned += pin;
        entry.status.state = PreloadState::Downloading;
        entry.observation_revision += 1;
        entry.progress_at = now;
        if let Some(scheduler) = entry.scheduler.upgrade() {
            changed.insert(Arc::as_ptr(&scheduler));
        }
    }
    changed
}

/// The preloads older than `newest` to reclaim for it to fit, those being read
/// first, then the oldest; `None` if reclaiming all it may would not be
/// enough, when it reclaims nothing and waits.
fn reclaimable(
    entries: &[Entry],
    newest: usize,
    pinned: u64,
    now: Instant,
    fits: impl Fn(u64) -> bool,
) -> Option<Vec<usize>> {
    let mut candidates: Vec<usize> = (0..newest)
        .filter(|&older| entries[older].is_reclaimable(now))
        .collect();
    candidates.sort_by_key(|&older| !entries[older].read);
    let mut left = pinned;
    let mut reclaimed = Vec::new();
    for older in candidates {
        if fits(left) {
            break;
        }
        left -= entries[older].pin_bytes;
        reclaimed.push(older);
    }
    fits(left).then_some(reclaimed)
}

fn overlap(start: u64, end: u64, range: &ByteRange) -> u64 {
    end.min(range.end())
        .saturating_sub(start.max(range.start()))
}

/// When the next tick is due: soon while a preload is active, since its
/// pieces and torrent change without notice, and otherwise at the end of
/// the next retention.
fn next_due(state: &State, now: Instant) -> Option<Instant> {
    let timers = state
        .entries
        .iter()
        .filter(|entry| !entry.retired() || !entry.is_active())
        .map(|entry| match entry.ended {
            Some(ended) => ended + preload::ENDED_LIFETIME,
            None => entry.expires,
        });
    let soon = state
        .entries
        .iter()
        .any(|entry| entry.is_active() && !entry.retired())
        .then_some(now + PROGRESS_INTERVAL);
    timers.chain(soon).min()
}

async fn run(preloads: Weak<Preloads>, changed: Arc<Notify>, stop: Arc<Notify>) {
    loop {
        let next = match preloads.upgrade() {
            Some(preloads) => preloads.tick(Instant::now()),
            None => return,
        };
        let wait = async {
            match next {
                Some(next) => tokio::time::sleep_until(next).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = stop.notified() => return,
            () = changed.notified() => {}
            () = wait => {}
        }
    }
}

/// The task that moves preloads on.
pub struct PreloadTimer {
    stop: Arc<Notify>,
    task: JoinHandle<()>,
}

impl PreloadTimer {
    /// Stops the timer and waits for its task.
    pub async fn shutdown(self) -> anyhow::Result<()> {
        // A stored permit stops the task even if it is not waiting yet.
        self.stop.notify_one();
        self.task
            .await
            .map_err(|error| anyhow::anyhow!("the preload timer panicked: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use librqbit_core::lengths::Lengths;

    use super::*;

    const PIECE: u64 = 1 << 20;

    fn layout(files: &[u64]) -> Layout {
        let total: u64 = files.iter().sum();
        let mut offset = 0;
        Layout {
            lengths: Lengths::new(total, PIECE as u32).unwrap(),
            files: files
                .iter()
                .map(|&length| {
                    let file = (offset, length);
                    offset += length;
                    file
                })
                .collect(),
        }
    }

    fn bytes(coverage: &Coverage) -> Vec<(u64, u64)> {
        coverage
            .ranges
            .iter()
            .map(|range| (range.start(), range.end()))
            .collect()
    }

    #[test]
    fn a_file_that_fits_is_covered_whole() {
        let layout = layout(&[PIECE / 2, 3 * PIECE]);
        let covered = coverage(&layout, 1, None, 32 * PIECE).unwrap();
        assert_eq!(covered.pieces, [0, 1, 2, 3]);
        assert_eq!(
            bytes(&covered),
            [(0, 3 * PIECE)],
            "clipped to the file, which starts mid-piece"
        );
    }

    #[test]
    fn a_larger_file_is_covered_at_its_head_and_tail() {
        let layout = layout(&[100 * PIECE]);
        let covered = coverage(&layout, 0, None, 32 * PIECE).unwrap();
        assert_eq!(covered.pieces.len(), 32);
        assert_eq!(
            bytes(&covered),
            [(0, 28 * PIECE), (96 * PIECE, 100 * PIECE)],
            "the last 4 MiB, and the rest of the size at the start"
        );
    }

    #[test]
    fn an_offset_takes_the_first_and_last_pieces_and_a_window() {
        let layout = layout(&[100 * PIECE]);
        let covered = coverage(&layout, 0, Some(50 * PIECE), 10 * PIECE).unwrap();
        assert_eq!(
            bytes(&covered),
            [
                (0, PIECE),
                (49 * PIECE, 57 * PIECE),
                (99 * PIECE, 100 * PIECE)
            ],
            "an eight-piece window starting an eighth of itself early"
        );
        let near_end = coverage(&layout, 0, Some(99 * PIECE), 10 * PIECE).unwrap();
        assert_eq!(
            bytes(&near_end),
            [(0, PIECE), (92 * PIECE, 100 * PIECE)],
            "a window near the end shifts back to stay in the file"
        );
    }

    #[test]
    fn a_limit_below_one_piece_still_covers_one() {
        let layout = layout(&[10 * PIECE]);
        let covered = coverage(&layout, 0, None, PIECE / 4).unwrap();
        assert_eq!(covered.pieces, [0]);
        assert_eq!(
            coverage(&layout, 0, Some(5 * PIECE), PIECE).unwrap().pieces,
            [0]
        );
    }

    fn entry(torrent: u8, file: usize, n: u8, state: PreloadState) -> Entry {
        let now = Instant::now();
        let at = SystemTime::now();
        Entry {
            owner: None,
            status: PreloadStatus {
                id: PreloadId::from_random_bytes([n; 16]),
                file: FileIndex(file),
                state,
                offset_bytes: None,
                ranges: Vec::new(),
                target_bytes: 0,
                completed_bytes: 0,
                torrent_statistics: Default::default(),
                created_at: at,
                expires_at: at,
                ended_at: None,
                failure: None,
            },
            torrent: TorrentId::from_random_bytes([torrent; 16]),
            scheduler: Weak::new(),
            coverage: Coverage {
                pieces: Vec::new(),
                ranges: Vec::new(),
                file_start: 0,
            },
            pin_bytes: 0,
            cached: true,
            expires: now,
            progress_at: now,
            ended: None,
            first_ready: None,
            read: false,
            observation_revision: 0,
        }
    }

    /// A preload pinning `pin_bytes` of a memory torrent.
    fn pinning(n: u8, state: PreloadState, pin_bytes: u64) -> Entry {
        let mut entry = entry(n, 0, n, state);
        entry.pin_bytes = pin_bytes;
        entry
    }

    fn states(entries: &[Entry]) -> Vec<PreloadState> {
        entries.iter().map(|entry| entry.status.state).collect()
    }

    use PreloadState::{Downloading, Failed, Queued, Ready};

    #[test]
    fn a_newer_preload_reclaims_one_still_downloading() {
        let now = Instant::now();
        let mut entries = [pinning(1, Downloading, 2), pinning(2, Queued, 2)];
        admit_within(&mut entries, 2, now);
        assert_eq!(states(&entries), [Failed, Downloading]);
        assert_eq!(
            entries[0]
                .status
                .failure
                .as_ref()
                .map(|f| f.detail.as_str()),
            Some(RECLAIMED)
        );
    }

    #[test]
    fn a_ready_preload_is_protected_from_when_it_first_became_ready() {
        let now = Instant::now();
        let mut entries = [pinning(1, Ready, 2), pinning(2, Queued, 2)];
        entries[0].first_ready = Some(now);

        let almost = now + preload::READY_PROTECTION - Duration::from_secs(1);
        admit_within(&mut entries, 2, almost);
        assert_eq!(states(&entries), [Ready, Queued], "still protected");

        admit_within(&mut entries, 2, now + preload::READY_PROTECTION);
        assert_eq!(states(&entries), [Failed, Downloading]);
    }

    #[tokio::test]
    async fn retirement_releases_pending_slots_before_activation_finishes() {
        let playback = Playback::new(crate::playback::PlaybackConfig::new(8 * PIECE));
        let preloads = Preloads::new(&playback, Duration::from_secs(30));
        let owner = TransferOwner::default();
        let torrent = TorrentId::from_random_bytes([1; 16]);
        let reserve = |n| {
            preloads.reserve(
                &torrent,
                FileIndex(0),
                &PreloadId::from_random_bytes([n; 16]),
            )
        };
        let private = reserve(0).unwrap();
        let held = owner
            .scope(async {
                (1..preload::PER_FILE_LIMIT)
                    .map(|n| reserve(n as u8).unwrap())
                    .collect::<Vec<_>>()
            })
            .await;
        assert!(matches!(reserve(50), Err(EngineError::TooManyPreloads)));
        owner.retire();
        preloads.release_owner(&owner);
        assert!(matches!(
            owner.scope(async { reserve(51) }).await,
            Err(EngineError::Unavailable { .. })
        ));
        let replacement = (1..preload::PER_FILE_LIMIT)
            .map(|n| reserve(60 + n as u8).unwrap())
            .collect::<Vec<_>>();
        assert!(matches!(reserve(80), Err(EngineError::TooManyPreloads)));
        preloads.clear_library();
        assert!(reserve(80).is_ok());
        drop((private, held, replacement));
    }

    #[test]
    fn retirement_prevents_queued_demand_from_reclaiming_private_pins() {
        let owner = TransferOwner::default();
        let now = Instant::now();
        let mut entries = [pinning(1, Ready, 2), pinning(2, Queued, 2)];
        entries[0].first_ready = Some(now);
        entries[1].owner = Some(owner.clone());
        admit_within(&mut entries, 2, now);
        assert_eq!(states(&entries), [Ready, Queued]);
        owner.retire();
        admit_within(&mut entries, 2, now + preload::READY_PROTECTION);
        assert_eq!(states(&entries), [Ready, Queued]);
    }

    #[test]
    fn retirement_during_observation_cancels_instead_of_retaining_failure() {
        let playback = Playback::new(crate::playback::PlaybackConfig::new(8 * PIECE));
        let preloads = Preloads::new(&playback, Duration::from_secs(30));
        let owner = TransferOwner::default();
        let mut remote = pinning(1, Downloading, PIECE);
        remote.owner = Some(owner.clone());
        let id = remote.status.id.clone();
        let torrent = remote.torrent.clone();
        preloads.lock().entries.push(remote);
        preloads.observe_entry(
            &id,
            |_, _, _, _| {
                owner.retire();
                Observation::Closed
            },
            |entry, observation, _| entry.apply_observation(observation, Instant::now()),
        );
        preloads.tick(Instant::now());
        preloads.publish_schedule(None, |pinned, _| assert_eq!(pinned, 0));
        preloads.release_owner(&owner);
        assert!(preloads.of_file(&torrent, FileIndex(0)).is_empty());
    }

    #[test]
    fn listener_retirement_preserves_private_and_terminal_preloads() {
        let playback = Playback::new(crate::playback::PlaybackConfig::new(8 * PIECE));
        let preloads = Preloads::new(&playback, Duration::from_secs(30));
        let owner = TransferOwner::default();
        for (index, state) in [Ready, Queued, Downloading, Failed].into_iter().enumerate() {
            let mut item = entry(1, 0, index as u8, state);
            item.owner = Some(owner.clone());
            preloads.lock().entries.push(item);
        }
        preloads.lock().entries.push(entry(1, 0, 5, Ready));
        owner.retire();
        preloads.release_owner(&owner);
        assert_eq!(states(&preloads.lock().entries), [Failed, Ready]);
    }

    #[test]
    fn a_new_preload_plan_publishes_after_the_previous_plan() {
        let playback = Playback::new(crate::playback::PlaybackConfig::new(8 * PIECE));
        let preloads = Preloads::new(&playback, Duration::from_secs(30));
        preloads.lock().entries.push(pinning(1, Ready, 1));

        let published = Mutex::new(Vec::new());
        let timeout = Duration::from_secs(5);
        std::thread::scope(|scope| {
            let preloads = &preloads;
            let published = &published;
            let (snapshot, snapshot_rx) = std::sync::mpsc::channel();
            let (release, release_rx) = std::sync::mpsc::channel();
            let first = scope.spawn(move || {
                preloads.publish_schedule(None, |pinned, _| {
                    snapshot.send(()).unwrap();
                    release_rx.recv_timeout(timeout).unwrap();
                    published.lock().unwrap().push(pinned);
                });
            });

            snapshot_rx.recv_timeout(timeout).unwrap();
            assert!(matches!(
                preloads.plan_publication.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            preloads.lock().entries.push(pinning(2, Downloading, 2));
            let second = scope.spawn(move || {
                preloads.publish_schedule(None, |pinned, _| {
                    published.lock().unwrap().push(pinned);
                });
            });
            release.send(()).unwrap();
            first.join().unwrap();
            second.join().unwrap();
        });

        assert_eq!(*published.lock().unwrap(), [1, 3]);
    }

    #[test]
    fn an_observation_retries_when_a_newer_sample_has_been_applied() {
        let playback = Playback::new(crate::playback::PlaybackConfig::new(4 * PIECE));
        let preloads = Preloads::new(&playback, Duration::from_secs(30));
        let scheduler = TorrentScheduler::new(&playback);
        let mut entry = pinning(1, Downloading, 2);
        entry.scheduler = Arc::downgrade(&scheduler);
        entry.status.target_bytes = 100;
        let id = entry.status.id.clone();
        preloads.lock().entries.push(entry);

        let observed = |bytes| Observation::Live {
            epoch: 0,
            cached: true,
            received: bytes,
            verified: bytes,
            read: false,
        };
        let apply = |entry: &mut Entry, observation, _| {
            entry.apply_observation(observation, Instant::now());
            entry.status.state
        };
        let mut reads = 0;
        let status = preloads.observe_entry(
            &id,
            |_, _, _, _| {
                reads += 1;
                if reads == 1 {
                    let partial = observed(40);
                    // Publish a newer sample after the partial read but
                    // before it can update the preload.
                    assert_eq!(
                        preloads.observe_entry(&id, |_, _, _, _| observed(100), apply),
                        Some(Ready)
                    );
                    partial
                } else {
                    observed(100)
                }
            },
            apply,
        );
        assert_eq!(reads, 2);
        assert_eq!(status, Some(Ready));
        assert_eq!(preloads.lock().entries[0].status.completed_bytes, 100);
    }

    #[test]
    fn a_disk_observation_cannot_make_a_preload_ready_after_a_swap() {
        let playback = Playback::new(crate::playback::PlaybackConfig::new(4 * PIECE));
        let preloads = Preloads::new(&playback, Duration::from_secs(30));
        let scheduler = TorrentScheduler::new(&playback);
        let mut entry = pinning(1, Downloading, 2);
        entry.cached = false;
        entry.scheduler = Arc::downgrade(&scheduler);
        entry.status.target_bytes = 100;
        let id = entry.status.id.clone();
        preloads.lock().entries.push(entry);

        let mut reads = 0;
        let status = preloads.observe_entry(
            &id,
            |_, _, _, _| {
                reads += 1;
                if reads == 1 {
                    let disk = Observation::Live {
                        epoch: 0,
                        cached: false,
                        received: 100,
                        verified: 100,
                        read: false,
                    };
                    // Replace storage after reading disk progress but
                    // before applying it to the preload.
                    scheduler.begin_swap().unwrap();
                    scheduler.end_swap().unwrap();
                    disk
                } else {
                    Observation::Live {
                        epoch: 1,
                        cached: true,
                        received: 40,
                        verified: 40,
                        read: false,
                    }
                }
            },
            |entry, observation, _| {
                // Create leaves a storage change for the timer to reconcile.
                if matches!(observation, Observation::Live { cached, .. } if cached == entry.cached)
                {
                    entry.apply_observation(observation, Instant::now());
                }
                entry.status.clone()
            },
        );
        assert_eq!(reads, 2);
        let status = status.unwrap();
        assert_eq!(status.state, Downloading);
        assert_eq!(status.completed_bytes, 0);
    }

    #[test]
    fn falling_back_from_ready_keeps_the_first_time_it_was_ready() {
        let now = Instant::now();
        let mut entry = pinning(1, Downloading, 2);
        entry.status.target_bytes = 100;
        entry.observe_progress(100, 100, now);
        let later = now + Duration::from_secs(5);
        entry.observe_progress(50, 50, later);
        assert_eq!(entry.status.state, Downloading);
        entry.observe_progress(100, 100, later);
        assert_eq!(entry.first_ready, Some(now));
    }

    #[test]
    fn a_preload_being_read_needs_no_protection_and_goes_first() {
        let now = Instant::now();
        let mut entries = [
            pinning(1, Downloading, 2),
            pinning(2, Ready, 2),
            pinning(3, Queued, 2),
        ];
        entries[1].first_ready = Some(now);
        entries[1].read = true;
        admit_within(&mut entries, 4, now);
        assert_eq!(states(&entries), [Downloading, Failed, Downloading]);
    }

    #[test]
    fn only_what_is_needed_is_reclaimed_oldest_first() {
        let now = Instant::now();
        let mut entries = [
            pinning(1, Downloading, 2),
            pinning(2, Downloading, 2),
            pinning(3, Queued, 2),
        ];
        admit_within(&mut entries, 4, now);
        assert_eq!(states(&entries), [Failed, Downloading, Downloading]);
    }

    #[test]
    fn nothing_is_reclaimed_when_it_would_not_make_enough_room() {
        let now = Instant::now();
        let mut entries = [
            pinning(1, Downloading, 2),
            pinning(2, Ready, 2),
            pinning(3, Queued, 2),
        ];
        entries[1].first_ready = Some(now);
        admit_within(&mut entries, 2, now);
        assert_eq!(states(&entries), [Downloading, Ready, Queued]);
    }

    #[test]
    fn a_disk_preload_is_never_reclaimed_and_a_newer_preload_is_safe_from_an_older() {
        let now = Instant::now();
        let mut disk = pinning(1, Downloading, 2);
        disk.cached = false;
        let mut entries = [disk, pinning(2, Queued, 2), pinning(3, Downloading, 2)];
        admit_within(&mut entries, 2, now);
        assert_eq!(states(&entries), [Downloading, Queued, Downloading]);
    }

    #[test]
    fn the_newest_starts_first_and_older_ones_take_only_free_room() {
        let now = Instant::now();
        let mut entries = [pinning(1, Queued, 2), pinning(2, Queued, 2)];
        admit_within(&mut entries, 2, now);
        assert_eq!(states(&entries), [Queued, Downloading], "the older waits");

        let mut entries = [pinning(1, Queued, 2), pinning(2, Queued, 2)];
        admit_within(&mut entries, 4, now);
        assert_eq!(states(&entries), [Downloading, Downloading]);
    }

    #[test]
    fn a_file_lists_at_most_its_limit_dropping_the_oldest_ended() {
        let mut entries: Vec<Entry> = (0..17)
            .map(|n| {
                let state = if n < 3 {
                    PreloadState::Expired
                } else {
                    PreloadState::Ready
                };
                entry(1, 0, n, state)
            })
            .collect();
        entries.push(entry(1, 1, 99, PreloadState::Failed));
        entries.push(entry(2, 0, 98, PreloadState::Failed));
        trim_ended(
            &mut entries,
            &TorrentId::from_random_bytes([1; 16]),
            FileIndex(0),
        );
        assert_eq!(entries.len(), 18, "one of the file's 17 goes");
        assert!(
            !entries
                .iter()
                .any(|entry| entry.status.id == PreloadId::from_random_bytes([0; 16])),
            "the oldest ended one"
        );
    }

    #[test]
    fn chunks_arriving_are_progress_but_only_verified_pieces_are_ready() {
        let mut entry = entry(1, 0, 1, PreloadState::Downloading);
        entry.status.target_bytes = 100;
        let start = entry.progress_at;
        let later = start + Duration::from_secs(30);

        entry.observe_progress(40, 0, later);
        assert_eq!(entry.progress_at, later, "a chunk is not a stall");
        assert_eq!(entry.status.completed_bytes, 40);

        let much_later = later + Duration::from_secs(30);
        entry.observe_progress(40, 0, much_later);
        assert_eq!(entry.progress_at, later, "nothing new arrived");

        entry.observe_progress(100, 0, much_later);
        assert_eq!(
            entry.status.state,
            PreloadState::Downloading,
            "every chunk arrived, but no piece has passed its check"
        );

        entry.observe_progress(100, 100, much_later);
        assert_eq!(entry.status.state, PreloadState::Ready);
    }

    #[test]
    fn received_bytes_count_chunks_in_proportion_within_the_ranges() {
        let layout = layout(&[PIECE / 2, 3 * PIECE]);
        let covered = coverage(&layout, 1, None, 32 * PIECE).unwrap();
        // Half of piece 0 lies in the file, and a quarter of it has arrived.
        let mut received = vec![0; covered.pieces.len()];
        received[0] = PIECE / 4;
        received[1] = PIECE / 2;
        assert_eq!(
            received_bytes(&layout, &covered, &received),
            PIECE / 8 + PIECE / 2
        );
    }

    #[test]
    fn verified_bytes_count_held_pieces_within_the_ranges() {
        let layout = layout(&[PIECE / 2, 3 * PIECE]);
        let covered = coverage(&layout, 1, None, 32 * PIECE).unwrap();
        // Pieces 0 and 2 held: half of piece 0 lies in the file.
        let have = [0b1010_0000];
        assert_eq!(verified_bytes(&layout, &covered, &have), PIECE / 2 + PIECE);
    }
}
