// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Inferred progress, as the lifecycle's Profiles and progress section
//! describes it: how far a DLNA media renderer has watched a file, from the
//! ranges it streams, mapped to playback times through the file's seek
//! index and saved in the device profile.
//!
//! A *viewing* is the streams of one file with gaps shorter than
//! [`VIEWING_GAP_MAX`]. Its latest stream that starts inside the media data and
//! has delivered at least [`PLAYBACK_MIN_BYTES`] stands for playback; shorter
//! streams, and those outside the media data, are a renderer probing the
//! file's headers and index. Playback runs no faster than real time and no
//! further than what was delivered, so the position is the stream's start
//! time plus the lesser of its elapsed time and the media time it delivered.
//!
//! The device profile's viewings, which DLNA streams feed, save their
//! positions and end after the gap. An application's viewing, which it
//! creates for a player that reports nothing, only estimates; it lasts
//! [`APP_VIEWING_EXPIRY`] after its last activity, and the application reads
//! it and saves what it chooses.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use axum::body::{Body, Bytes, HttpBody};
use http_body::{Frame, SizeHint};
use tokio::{io::AsyncReadExt, sync::watch};
use torrplay_core::engine::{ByteRange, Engine, TransferOwner};
use torrplay_core::id::{FileId, TorrentId, ViewingId};
use torrplay_core::metadata::FileIndex;
use torrplay_media::{SeekIndex, Source};

use crate::app::Clock;

/// How often viewings are estimated, saved, and ended.
pub(crate) const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// The least time between two saves of a viewing's progress.
pub(crate) const SAVE_INTERVAL_MIN: Duration = Duration::from_secs(15);

/// How long a file goes without a stream before its viewing ends.
pub(crate) const VIEWING_GAP_MAX: Duration = Duration::from_secs(120);

/// The least a stream delivers to stand for playback rather than a probe.
pub(crate) const PLAYBACK_MIN_BYTES: u64 = 2 << 20;

/// How far before its estimate a viewing that ends unviewed is saved, so
/// resuming never skips what was not seen.
pub(crate) const RESUME_BACK_OFF: Duration = Duration::from_secs(10);

/// The longest reading one file's seek index may take.
pub(crate) const INDEX_TIMEOUT: Duration = Duration::from_secs(60);

/// The most files whose seek index, or its absence, is remembered.
pub(crate) const INDEX_LIMIT: usize = 64;

/// The most streams a viewing remembers, the latest.
const KEPT_STREAM_LIMIT: usize = 8;

/// How long an application's viewing lasts after its last activity.
pub(crate) const APP_VIEWING_EXPIRY: Duration = Duration::from_secs(24 * 3600);

/// The most application viewings kept; a new one past it drops the one
/// inactive longest.
pub(crate) const APP_VIEWING_LIMIT: usize = 256;

/// A file of a torrent.
pub(crate) type FileKey = (TorrentId, FileId);

/// The viewings in progress and the files' seek indexes.
#[derive(Clone, Default)]
pub(crate) struct Inference(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    viewings: HashMap<FileKey, Viewing>,
    apps: HashMap<ViewingId, AppViewing>,
    indexes: Indexes,
    next_stream: u64,
    // Keep cancellation reachable even if a pending index is evicted
    // while an internal reader is waiting for a piece.
    reading: HashMap<u64, watch::Sender<()>>,
}

/// Whose viewing a stream feeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The device profile's viewing of the file.
    Device,
    /// An application's viewing.
    App(ViewingId),
}

/// An application's viewing of a file.
struct AppViewing {
    file: FileKey,
    streams: VecDeque<Stream>,
    created_at: SystemTime,
    /// When its last stream ended, or `None` before any did.
    last_ended: Option<SystemTime>,
    /// The frozen estimate after the torrent was removed.
    final_status: Option<AppStatus>,
    admissions: usize,
}

/// Keeps a validated viewing present until a reader is published or refused.
pub(crate) struct ViewingAdmission {
    inference: Inference,
    id: ViewingId,
}

impl Drop for ViewingAdmission {
    fn drop(&mut self) {
        if let Some(viewing) = self.inference.lock().apps.get_mut(&self.id) {
            viewing.admissions -= 1;
        }
    }
}

impl AppViewing {
    fn streaming(&self) -> bool {
        self.streams.iter().any(|stream| stream.ended_at.is_none())
    }

    /// When a stream was last open: `now` while one is.
    fn last_active(&self, now: SystemTime) -> Option<SystemTime> {
        if self.streaming() {
            Some(now)
        } else {
            self.last_ended
        }
    }

    fn expires_at(&self, now: SystemTime) -> SystemTime {
        self.final_status.as_ref().map_or_else(
            || self.last_active(now).unwrap_or(self.created_at) + APP_VIEWING_EXPIRY,
            |status| status.expires_at,
        )
    }
}

/// What an application's viewing reports.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AppStatus {
    /// The estimated position and the file's duration, once its seek index
    /// is read and something played.
    pub(crate) position: Option<(Duration, Duration)>,
    pub(crate) streaming: bool,
    pub(crate) created_at: SystemTime,
    pub(crate) last_active_at: Option<SystemTime>,
    pub(crate) expires_at: SystemTime,
}

/// A file's seek index: being read, read, or absent.
#[derive(Clone)]
enum IndexState {
    Pending {
        // None represents independent private or standalone demand.
        owners: Vec<Option<TransferOwner>>,
        stream: u64,
        file: FileIndex,
        name: String,
        size: u64,
    },
    Ready(Arc<SeekIndex>),
    Missing,
}

/// The seek indexes of at most [`INDEX_LIMIT`] files, the oldest dropped
/// first.
#[derive(Default)]
struct Indexes {
    entries: HashMap<FileKey, IndexState>,
    order: VecDeque<FileKey>,
}

impl Indexes {
    fn insert(&mut self, key: FileKey, state: IndexState) {
        if self.entries.insert(key.clone(), state).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > INDEX_LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    fn forget_torrent(&mut self, torrent: &TorrentId) {
        self.entries.retain(|(id, _), _| id != torrent);
        self.order.retain(|(id, _)| id != torrent);
    }
}

struct Viewing {
    streams: VecDeque<Stream>,
    /// When its last stream ended, or it started.
    idle_since: SystemTime,
    last_saved: Option<SystemTime>,
    /// The position it last saved.
    last_position: Option<Duration>,
    /// Whether it marked the file viewed, after which it saves nothing.
    finished: bool,
    /// Whether it ended and its last position awaits saving.
    ended: bool,
}

struct Stream {
    number: u64,
    start: u64,
    started_at: SystemTime,
    ended_at: Option<SystemTime>,
    delivered: Arc<AtomicU64>,
}

/// A viewing's position to save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Due {
    pub(crate) key: FileKey,
    stream: u64,
    pub(crate) position: Duration,
    pub(crate) duration: Duration,
    /// Whether the viewing ended, so [`Inference::close`] follows the save.
    pub(crate) last: bool,
}

/// A file whose seek index is to be read.
pub(crate) struct PendingIndex {
    pub(crate) key: FileKey,
    stream: u64,
    pub(crate) file: FileIndex,
    pub(crate) name: String,
    pub(crate) size: u64,
}

impl Inference {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a stream of the file from byte `start` in `owner`'s viewing,
    /// its index to be read unless known, until the returned guard drops.
    /// `None` when the owner is an application viewing that is not one of
    /// this file.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin(
        &self,
        owner: Owner,
        key: FileKey,
        file: FileIndex,
        name: String,
        size: u64,
        start: u64,
        clock: &Clock,
    ) -> Option<Watched> {
        let now = clock();
        let delivered = Arc::new(AtomicU64::new(0));
        let mut guard = self.lock();
        let state = &mut *guard;
        let streams = match &owner {
            Owner::Device => {
                let viewing = state.viewings.entry(key.clone()).or_insert(Viewing {
                    streams: VecDeque::new(),
                    idle_since: now,
                    last_saved: None,
                    last_position: None,
                    finished: false,
                    ended: false,
                });
                // A stream before its last save continues the viewing.
                viewing.ended = false;
                &mut viewing.streams
            }
            Owner::App(id) => {
                let viewing = state
                    .apps
                    .get_mut(id)
                    .filter(|viewing| viewing.file == key && viewing.final_status.is_none())?;
                &mut viewing.streams
            }
        };
        state.next_stream += 1;
        let number = state.next_stream;
        streams.push_back(Stream {
            number,
            start,
            started_at: now,
            ended_at: None,
            delivered: Arc::clone(&delivered),
        });
        if streams.len() > KEPT_STREAM_LIMIT {
            streams.pop_front();
        }
        let transfer = TransferOwner::current();
        if transfer.as_ref().is_none_or(|owner| !owner.retired()) {
            if let Some(IndexState::Pending { owners, .. }) = state.indexes.entries.get_mut(&key) {
                if !owners.contains(&transfer) {
                    owners.push(transfer);
                }
            } else if !state.indexes.entries.contains_key(&key) {
                state.indexes.insert(
                    key.clone(),
                    IndexState::Pending {
                        owners: vec![transfer],
                        stream: number,
                        file,
                        name,
                        size,
                    },
                );
            }
        }
        Some(Watched {
            inference: self.clone(),
            owner,
            key,
            number,
            delivered,
            clock: Arc::clone(clock),
        })
    }

    fn end(&self, owner: &Owner, key: &FileKey, number: u64, now: SystemTime) {
        let mut state = self.lock();
        let end = |streams: &mut VecDeque<Stream>| {
            let Some(stream) = streams.iter_mut().find(|stream| stream.number == number) else {
                return false;
            };
            stream.ended_at = Some(now);
            true
        };
        match owner {
            Owner::Device => {
                if let Some(viewing) = state.viewings.get_mut(key)
                    && end(&mut viewing.streams)
                {
                    viewing.idle_since = viewing.idle_since.max(now);
                }
            }
            Owner::App(id) => {
                if let Some(viewing) = state.apps.get_mut(id)
                    && viewing.file == *key
                    && end(&mut viewing.streams)
                {
                    viewing.last_ended = Some(viewing.last_ended.map_or(now, |last| last.max(now)));
                }
            }
        }
    }

    /// Creates an application viewing of the file, dropping the oldest idle
    /// viewing at [`APP_VIEWING_LIMIT`]. Open streams and admissions keep
    /// their viewing.
    pub(crate) fn create(
        &self,
        id: ViewingId,
        key: FileKey,
        now: SystemTime,
    ) -> Result<AppStatus, crate::problem::Problem> {
        let mut state = self.lock();
        if state.apps.len() >= APP_VIEWING_LIMIT {
            let oldest = state
                .apps
                .iter()
                .filter(|(_, viewing)| viewing.admissions == 0 && !viewing.streaming())
                .min_by_key(|(_, viewing)| viewing.expires_at(now))
                .map(|(id, _)| id.clone())
                .ok_or_else(crate::app::lifecycle_busy)?;
            state.apps.remove(&oldest);
        }
        let viewing = AppViewing {
            file: key,
            streams: VecDeque::new(),
            created_at: now,
            last_ended: None,
            final_status: None,
            admissions: 0,
        };
        let status = app_status(&viewing, None, now);
        state.apps.insert(id, viewing);
        Ok(status)
    }

    /// Reports the file's application viewing, including its final estimate
    /// if the torrent has since been removed.
    pub(crate) fn read(&self, id: &str, key: &FileKey, now: SystemTime) -> Option<AppStatus> {
        let state = self.lock();
        let viewing = state
            .apps
            .get(id)
            .filter(|viewing| viewing.file == *key && viewing.expires_at(now) > now)?;
        if let Some(status) = &viewing.final_status {
            return Some(status.clone());
        }
        let index = match state.indexes.entries.get(key) {
            Some(IndexState::Ready(index)) => Some(index.as_ref()),
            _ => None,
        };
        Some(app_status(viewing, index, now))
    }

    /// The file's application viewing `id`, unless it expired.
    pub(crate) fn app_viewing(
        &self,
        id: &str,
        key: &FileKey,
        now: SystemTime,
    ) -> Option<ViewingId> {
        self.lock()
            .apps
            .get_key_value(id)
            .filter(|(_, viewing)| {
                viewing.file == *key
                    && viewing.final_status.is_none()
                    && viewing.expires_at(now) > now
            })
            .map(|(id, _)| id.clone())
    }

    /// Validates the viewing under the torrent lane and keeps it through
    /// admission. An expired viewing cannot claim a new reader.
    pub(crate) fn claim_app(
        &self,
        id: &ViewingId,
        key: &FileKey,
        now: SystemTime,
    ) -> Option<ViewingAdmission> {
        let mut state = self.lock();
        let viewing = state.apps.get_mut(id).filter(|viewing| {
            viewing.file == *key && viewing.final_status.is_none() && viewing.expires_at(now) > now
        })?;
        viewing.admissions += 1;
        Some(ViewingAdmission {
            inference: self.clone(),
            id: id.clone(),
        })
    }

    /// Removes the file's application viewing `id`. Returns whether there
    /// was one.
    pub(crate) fn remove(&self, id: &str, key: &FileKey, now: SystemTime) -> bool {
        let mut state = self.lock();
        if state
            .apps
            .get(id)
            .is_some_and(|viewing| viewing.file == *key && viewing.expires_at(now) > now)
        {
            state.apps.remove(id);
            true
        } else {
            false
        }
    }

    /// Ends a viewing without saving, as clearing its progress does.
    pub(crate) fn forget(&self, key: &FileKey) {
        self.lock().viewings.remove(key);
    }

    /// Whether the file has a viewing whose positions are still saved.
    #[cfg(test)]
    fn is_viewing(&self, key: &FileKey) -> bool {
        self.lock().viewings.contains_key(key)
    }

    pub(crate) fn current(&self, due: &Due) -> bool {
        self.lock()
            .viewings
            .get(&due.key)
            .and_then(|viewing| viewing.streams.back())
            .is_some_and(|stream| stream.number == due.stream)
    }

    /// Removes a viewing once its last position is saved, unless a stream
    /// continued it meanwhile.
    pub(crate) fn close(&self, key: &FileKey) {
        let mut state = self.lock();
        if state.viewings.get(key).is_some_and(|viewing| viewing.ended) {
            state.viewings.remove(key);
        }
    }

    /// Releases the torrent's inference state, keeping only final estimates
    /// for application viewings that streamed and have time left.
    pub(crate) fn retire_torrent(&self, torrent: &TorrentId, now: SystemTime) {
        let mut state = self.lock();
        let State {
            viewings,
            apps,
            indexes,
            ..
        } = &mut *state;
        viewings.retain(|(id, _), _| id != torrent);
        apps.retain(|_, viewing| {
            if viewing.file.0 != *torrent || viewing.final_status.is_some() {
                return true;
            }
            if viewing.streams.is_empty() || viewing.expires_at(now) <= now {
                return false;
            }
            let index = match indexes.entries.get(&viewing.file) {
                Some(IndexState::Ready(index)) => Some(index.as_ref()),
                _ => None,
            };
            let mut status = app_status(viewing, index, now);
            status.streaming = false;
            viewing.final_status = Some(status);
            viewing.streams = VecDeque::new();
            true
        });
        indexes.forget_torrent(torrent);
    }

    /// Restore replaces the catalog and invalidates its in-memory viewings.
    pub(crate) fn reset(&self) {
        let mut state = self.lock();
        state.viewings.clear();
        state.apps.clear();
        state.indexes = Indexes::default();
    }

    /// Marks a viewing finished once its save marked the file viewed.
    pub(crate) fn finish(&self, key: &FileKey) {
        if let Some(viewing) = self.lock().viewings.get_mut(key) {
            viewing.finished = true;
        }
    }

    /// The files whose seek index is still to be read.
    pub(crate) fn pending_indexes(&self) -> Vec<PendingIndex> {
        self.lock()
            .indexes
            .entries
            .iter()
            .filter_map(|(key, state)| match state {
                IndexState::Pending {
                    stream,
                    file,
                    name,
                    size,
                    ..
                } => Some(PendingIndex {
                    key: key.clone(),
                    stream: *stream,
                    file: *file,
                    name: name.clone(),
                    size: *size,
                }),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn start_index(&self, pending: &PendingIndex) -> Option<watch::Receiver<()>> {
        let mut state = self.lock();
        let IndexState::Pending { stream, owners, .. } = state.indexes.entries.get(&pending.key)?
        else {
            return None;
        };
        if *stream != pending.stream
            || owners
                .iter()
                .all(|owner| owner.as_ref().is_some_and(TransferOwner::retired))
        {
            return None;
        }
        state
            .reading
            .retain(|_, sender| sender.receiver_count() > 0);
        let sender = state
            .reading
            .entry(pending.stream)
            .or_insert_with(|| watch::channel(()).0);
        Some(sender.subscribe())
    }

    /// Only the last owner cancels a shared index. Wait for the sweep to
    /// drop its reader before the listener hands off network admission.
    pub(crate) async fn release_indexes(&self, owner: &TransferOwner) {
        let closing =
            {
                let mut state = self.lock();
                let State {
                    indexes, reading, ..
                } = &mut *state;
                indexes.entries.retain(|_, entry| {
                    let IndexState::Pending { owners, .. } = entry else {
                        return true;
                    };
                    owners.retain(|held| held.as_ref() != Some(owner));
                    !owners.is_empty()
                });
                indexes
                    .order
                    .retain(|key| indexes.entries.contains_key(key));
                let mut closing = Vec::new();
                reading.retain(|number, sender| {
                    if sender.receiver_count() == 0 {
                        return false;
                    }
                    if !indexes.entries.values().any(
                        |entry| matches!(entry,IndexState::Pending{stream,..} if stream==number),
                    ) {
                        sender.send_replace(());
                        closing.push(sender.clone());
                    }
                    true
                });
                closing
            };
        for sender in closing {
            sender.closed().await;
        }
    }

    /// Forgets unfinished reads before storage is paused. Completed indexes
    /// describe the original file and remain usable after eviction.
    pub(crate) fn discard_pending_indexes(&self, torrent: &TorrentId) {
        let mut state = self.lock();
        let indexes = &mut state.indexes;
        indexes
            .entries
            .retain(|(id, _), entry| id != torrent || !matches!(entry, IndexState::Pending { .. }));
        indexes
            .order
            .retain(|key| indexes.entries.contains_key(key));
    }

    fn index_pending(&self, pending: &PendingIndex) -> bool {
        matches!(self.lock().indexes.entries.get(&pending.key),
            Some(IndexState::Pending { stream, .. }) if *stream == pending.stream)
    }

    /// Publishes a read only while the activity that requested it still owns
    /// the pending entry.
    pub(crate) fn publish_index(&self, pending: PendingIndex, index: Option<SeekIndex>) {
        let mut state = self.lock();
        if matches!(state.indexes.entries.get(&pending.key),
            Some(IndexState::Pending { stream, .. }) if *stream == pending.stream)
        {
            state.indexes.insert(pending.key, index_state(index));
        }
    }

    #[cfg(test)]
    fn set_index(&self, key: FileKey, index: Option<SeekIndex>) {
        self.lock().indexes.insert(key, index_state(index));
    }

    /// The positions due to be saved at `now`, ending the viewings past the
    /// gap: each viewing's estimate when it changed, at most every
    /// [`SAVE_INTERVAL_MIN`], and its last one when it ends, backed off by
    /// [`RESUME_BACK_OFF`] unless it reached the viewed mark.
    pub(crate) fn due(&self, now: SystemTime) -> Vec<Due> {
        let mut state = self.lock();
        let State {
            viewings,
            apps,
            indexes,
            ..
        } = &mut *state;
        apps.retain(|_, viewing| viewing.admissions > 0 || viewing.expires_at(now) > now);
        let mut due = Vec::new();
        viewings.retain(|key, viewing| {
            if viewing.ended {
                // Its last save is under way; closing it removes it.
                return true;
            }
            let open = viewing
                .streams
                .iter()
                .any(|stream| stream.ended_at.is_none());
            let ended = !open
                && now
                    .duration_since(viewing.idle_since)
                    .is_ok_and(|idle| idle >= VIEWING_GAP_MAX);
            let Some(IndexState::Ready(index)) = indexes.entries.get(key) else {
                return !ended;
            };
            if viewing.finished {
                return !ended;
            }
            let save_now = ended
                || viewing.last_saved.is_none_or(|saved| {
                    now.duration_since(saved)
                        .is_ok_and(|since| since >= SAVE_INTERVAL_MIN)
                });
            let estimated = estimate(index, &viewing.streams, now)
                .filter(|position| ended || viewing.last_position != Some(*position));
            let Some((mut position, latest)) =
                estimated.filter(|_| save_now).zip(viewing.streams.back())
            else {
                return !ended;
            };
            viewing.last_position = Some(position);
            viewing.last_saved = Some(now);
            let duration = index.duration();
            if ended && position.as_millis() * 10 < duration.as_millis() * 9 {
                position = position.saturating_sub(RESUME_BACK_OFF);
            }
            viewing.ended = ended;
            due.push(Due {
                key: key.clone(),
                stream: latest.number,
                position,
                duration,
                last: ended,
            });
            true
        });
        due
    }
}

fn index_state(index: Option<SeekIndex>) -> IndexState {
    index.map_or(IndexState::Missing, |index| {
        IndexState::Ready(Arc::new(index))
    })
}

fn app_status(viewing: &AppViewing, index: Option<&SeekIndex>, now: SystemTime) -> AppStatus {
    AppStatus {
        position: index.and_then(|index| {
            estimate(index, &viewing.streams, now).map(|position| (position, index.duration()))
        }),
        streaming: viewing.streaming(),
        created_at: viewing.created_at,
        last_active_at: viewing.last_active(now),
        expires_at: viewing.expires_at(now),
    }
}

/// The playback position of the viewing's streams at `now`, from its latest
/// stream that starts inside the media data and has delivered at least
/// [`PLAYBACK_MIN_BYTES`].
fn estimate(index: &SeekIndex, streams: &VecDeque<Stream>, now: SystemTime) -> Option<Duration> {
    let media = index.media_range();
    let stream = streams
        .iter()
        .filter(|stream| {
            media.contains(&stream.start)
                && stream.delivered.load(Ordering::Relaxed) >= PLAYBACK_MIN_BYTES
        })
        .max_by_key(|stream| (stream.started_at, stream.number))?;
    let start = index.time_at(stream.start)?;
    let reached = stream
        .start
        .saturating_add(stream.delivered.load(Ordering::Relaxed));
    let delivered_to = match index.time_at(reached) {
        Some(time) => time,
        None if reached >= media.end => index.duration(),
        None => start,
    };
    let elapsed = stream
        .ended_at
        .unwrap_or(now)
        .duration_since(stream.started_at)
        .unwrap_or_default();
    let position = start + elapsed.min(delivered_to.saturating_sub(start));
    Some(position.min(index.duration()))
}

/// Keeps a stream in its viewing, counting what it delivers, until it ends.
pub(crate) struct Watched {
    inference: Inference,
    owner: Owner,
    key: FileKey,
    number: u64,
    delivered: Arc<AtomicU64>,
    clock: Clock,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.inference
            .end(&self.owner, &self.key, self.number, (self.clock)());
    }
}

/// A response body that counts what it delivers into its viewing, with the
/// inner body's size so lengths stay exact.
pub(crate) struct WatchedBody {
    body: Body,
    watched: Watched,
}

impl WatchedBody {
    pub(crate) fn new(body: Body, watched: Watched) -> Self {
        Self { body, watched }
    }
}

impl HttpBody for WatchedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref()
        {
            self.watched
                .delivered
                .fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The most bytes a read fetches whole into the block it caches, as the
/// headers a seek index starts from are.
const SMALL_READ_MAX_BYTES: usize = 4 << 10;

/// The block a small read fetches.
const BLOCK_BYTES: u64 = 64 << 10;

/// The most blocks kept.
const KEPT_BLOCK_LIMIT: usize = 4;

/// A file's bytes through engine readers, small reads served from a few
/// cached blocks, so walking headers opens few readers.
pub(crate) struct EngineSource<'a, E> {
    engine: &'a E,
    inference: &'a Inference,
    pending: &'a PendingIndex,
    blocks: VecDeque<(u64, Vec<u8>)>,
}

impl<'a, E: Engine> EngineSource<'a, E> {
    pub(crate) fn new(engine: &'a E, inference: &'a Inference, pending: &'a PendingIndex) -> Self {
        Self {
            engine,
            inference,
            pending,
            blocks: VecDeque::new(),
        }
    }

    async fn fetch(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let end = offset
            .checked_add(buffer.len() as u64)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        let range = ByteRange::new(offset, end)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if !self.inference.index_pending(self.pending) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut reader = self
            .engine
            .open_internal_reader(&self.pending.key.0, self.pending.file, range)
            .await
            .map_err(io::Error::other)?;
        reader.read_exact(buffer).await?;
        Ok(())
    }
}

impl<E: Engine> Source for EngineSource<'_, E> {
    fn size(&self) -> u64 {
        self.pending.size
    }

    async fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let length = buffer.len() as u64;
        if buffer.len() > SMALL_READ_MAX_BYTES {
            return self.fetch(offset, buffer).await;
        }
        let cached = self.blocks.iter().find(|(start, block)| {
            offset >= *start && offset + length <= *start + block.len() as u64
        });
        if let Some((start, block)) = cached {
            let at = (offset - start) as usize;
            buffer.copy_from_slice(&block[at..at + buffer.len()]);
            return Ok(());
        }
        let block_end = offset.saturating_add(BLOCK_BYTES).min(self.pending.size);
        if block_end < offset + length {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        let mut block = vec![0; (block_end - offset) as usize];
        self.fetch(offset, &mut block).await?;
        buffer.copy_from_slice(&block[..buffer.len()]);
        self.blocks.push_back((offset, block));
        if self.blocks.len() > KEPT_BLOCK_LIMIT {
            self.blocks.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use torrplay_media::SeekPoint;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    /// A 100-second file whose media data is bytes 1000 to 101,000, a
    /// megabyte a second, with a seek point every 10 seconds.
    fn index() -> SeekIndex {
        let points = (0..10)
            .map(|n| SeekPoint {
                time: Duration::from_secs(10 * n),
                offset: 1000 + 10_000_000 * n,
            })
            .collect();
        SeekIndex::new(Duration::from_secs(100), 1000..100_001_000, points).unwrap()
    }

    fn key() -> FileKey {
        (
            TorrentId::from_random_bytes([1; torrplay_core::id::TORRENT_ID_RANDOM_BYTES]),
            FileId::derive(&["Film.mkv"]),
        )
    }

    struct Harness {
        inference: Inference,
        now: Arc<AtomicU64>,
        clock: Clock,
    }

    impl Harness {
        fn new() -> Self {
            let now = Arc::new(AtomicU64::new(1000));
            let clock: Clock = {
                let now = Arc::clone(&now);
                Arc::new(move || at(now.load(Ordering::SeqCst)))
            };
            let inference = Inference::default();
            inference.set_index(key(), Some(index()));
            Self {
                inference,
                now,
                clock,
            }
        }

        fn now(&self) -> SystemTime {
            (self.clock)()
        }

        fn advance(&self, seconds: u64) {
            self.now.fetch_add(seconds, Ordering::SeqCst);
        }

        fn stream(&self, start: u64) -> Watched {
            self.inference
                .begin(
                    Owner::Device,
                    key(),
                    FileIndex(0),
                    "Film.mkv".into(),
                    100_001_000,
                    start,
                    &self.clock,
                )
                .unwrap()
        }

        fn positions(&self) -> Vec<u64> {
            self.inference
                .due(self.now())
                .into_iter()
                .map(|due| due.position.as_secs())
                .collect()
        }
    }

    fn deliver(watched: &Watched, bytes: u64) {
        watched.delivered.fetch_add(bytes, Ordering::Relaxed);
    }

    fn viewing(n: u8) -> ViewingId {
        ViewingId::from_random_bytes([n; torrplay_core::id::TORRENT_ID_RANDOM_BYTES])
    }

    impl Harness {
        fn app_stream(&self, id: &ViewingId, key: FileKey, start: u64) -> Option<Watched> {
            self.inference.begin(
                Owner::App(id.clone()),
                key,
                FileIndex(0),
                "Film.mkv".into(),
                100_001_000,
                start,
                &self.clock,
            )
        }
    }

    #[test]
    fn an_application_viewing_estimates_without_saving() {
        let harness = Harness::new();
        let id = viewing(1);
        let created = harness
            .inference
            .create(id.clone(), key(), harness.now())
            .unwrap();
        assert_eq!(created.position, None);
        assert_eq!(created.last_active_at, None);
        assert_eq!(created.expires_at, harness.now() + APP_VIEWING_EXPIRY);

        let stream = harness.app_stream(&id, key(), 1000).unwrap();
        deliver(&stream, 30_000_000);
        harness.advance(20);
        assert!(harness.positions().is_empty(), "nothing is saved");
        let read = harness
            .inference
            .read(id.as_str(), &key(), harness.now())
            .unwrap();
        assert_eq!(
            read.position,
            Some((Duration::from_secs(20), Duration::from_secs(100)))
        );
        assert!(read.streaming);
        assert_eq!(read.last_active_at, Some(harness.now()));
        drop(stream);
        harness.advance(600);
        let ended = harness
            .inference
            .read(id.as_str(), &key(), harness.now())
            .unwrap();
        assert_eq!(
            ended.position,
            Some((Duration::from_secs(20), Duration::from_secs(100))),
            "where the stream ended, not backed off"
        );
        assert!(!ended.streaming);
        assert_eq!(
            ended.expires_at,
            harness.now() - Duration::from_secs(600) + APP_VIEWING_EXPIRY
        );
        assert!(
            !harness.inference.is_viewing(&key()),
            "the device profile has no viewing"
        );
    }

    #[test]
    fn streams_join_only_their_files_application_viewings() {
        let harness = Harness::new();
        let id = viewing(1);
        harness
            .inference
            .create(id.clone(), key(), harness.now())
            .unwrap();
        let other = (key().0, FileId::derive(&["Other.mkv"]));
        assert!(harness.app_stream(&id, other.clone(), 0).is_none());
        assert!(harness.app_stream(&viewing(2), key(), 0).is_none());
        assert!(
            harness
                .inference
                .read(id.as_str(), &other, harness.now())
                .is_none()
        );
        assert!(!harness.inference.remove(id.as_str(), &other, harness.now()));
        assert!(harness.inference.remove(id.as_str(), &key(), harness.now()));
        assert!(
            harness
                .inference
                .read(id.as_str(), &key(), harness.now())
                .is_none()
        );
    }

    #[test]
    fn a_removed_torrent_leaves_its_final_estimate_until_the_original_expiry() {
        let harness = Harness::new();
        let id = viewing(1);
        harness
            .inference
            .create(id.clone(), key(), harness.now())
            .unwrap();
        let stream = harness.app_stream(&id, key(), 1000).unwrap();
        deliver(&stream, 30_000_000);
        harness.advance(20);
        drop(stream);

        let ended = harness
            .inference
            .read(id.as_str(), &key(), harness.now())
            .unwrap();
        assert_eq!(
            ended.position,
            Some((Duration::from_secs(20), Duration::from_secs(100)))
        );
        harness.advance(600);
        harness.inference.retire_torrent(&key().0, harness.now());
        assert_eq!(
            harness.inference.read(id.as_str(), &key(), harness.now()),
            Some(ended)
        );
        assert!(harness.app_stream(&id, key(), 1000).is_none());

        harness.advance(APP_VIEWING_EXPIRY.as_secs() - 600);
        assert!(
            harness
                .inference
                .read(id.as_str(), &key(), harness.now())
                .is_none()
        );
        harness.inference.due(harness.now());
        assert!(harness.inference.lock().apps.is_empty());
    }

    #[test]
    fn a_viewing_can_finish_admission_after_its_expiry() {
        let harness = Harness::new();
        let id = viewing(1);
        harness
            .inference
            .create(id.clone(), key(), harness.now())
            .unwrap();
        let admission = harness
            .inference
            .claim_app(&id, &key(), harness.now())
            .unwrap();

        harness.advance(APP_VIEWING_EXPIRY.as_secs());
        harness.inference.due(harness.now());
        assert!(
            harness
                .inference
                .claim_app(&id, &key(), harness.now())
                .is_none()
        );
        let stream = harness.app_stream(&id, key(), 0).unwrap();
        drop(admission);
        let status = harness
            .inference
            .read(id.as_str(), &key(), harness.now())
            .unwrap();
        assert!(status.streaming);
        drop(stream);
    }

    #[test]
    fn a_full_viewing_table_keeps_its_open_streams() {
        let harness = Harness::new();
        let streams: Vec<_> = (0..APP_VIEWING_LIMIT)
            .map(|number| {
                let mut bytes = [2; torrplay_core::id::TORRENT_ID_RANDOM_BYTES];
                bytes[..8].copy_from_slice(&(number as u64).to_be_bytes());
                let id = ViewingId::from_random_bytes(bytes);
                harness
                    .inference
                    .create(id.clone(), key(), harness.now())
                    .unwrap();
                harness.app_stream(&id, key(), 0).unwrap()
            })
            .collect();
        assert!(
            harness
                .inference
                .create(viewing(1), key(), harness.now())
                .is_err()
        );
        assert!(
            harness
                .inference
                .lock()
                .apps
                .values()
                .all(AppViewing::streaming)
        );
        drop(streams);
        assert!(
            harness
                .inference
                .create(viewing(1), key(), harness.now())
                .is_ok()
        );
        assert_eq!(harness.inference.lock().apps.len(), APP_VIEWING_LIMIT);
    }

    #[test]
    fn application_viewings_expire_and_are_bounded() {
        let harness = Harness::new();
        let first = viewing(1);
        harness
            .inference
            .create(first.clone(), key(), harness.now())
            .unwrap();
        harness.advance(1);
        drop(harness.app_stream(&first, key(), 1000));
        for n in 0..APP_VIEWING_LIMIT {
            let mut bytes = [2; torrplay_core::id::TORRENT_ID_RANDOM_BYTES];
            bytes[..8].copy_from_slice(&(n as u64).to_be_bytes());
            harness
                .inference
                .create(ViewingId::from_random_bytes(bytes), key(), at(1000))
                .unwrap();
        }
        assert!(
            harness
                .inference
                .app_viewing(first.as_str(), &key(), harness.now())
                .is_some(),
            "the limit drops the one inactive longest first"
        );
        assert_eq!(harness.inference.lock().apps.len(), APP_VIEWING_LIMIT);

        harness.advance(APP_VIEWING_EXPIRY.as_secs());
        assert!(
            !harness
                .inference
                .app_viewing(first.as_str(), &key(), harness.now())
                .is_some()
        );
        harness.inference.due(harness.now());
        assert!(
            harness.inference.lock().apps.is_empty(),
            "the sweep drops expired ones"
        );

        harness
            .inference
            .create(first.clone(), key(), harness.now())
            .unwrap();
        harness.inference.retire_torrent(&key().0, harness.now());
        assert!(
            !harness
                .inference
                .app_viewing(first.as_str(), &key(), harness.now())
                .is_some()
        );
    }

    #[test]
    fn playback_runs_at_real_time_up_to_what_was_delivered() {
        let harness = Harness::new();
        let stream = harness.stream(1000);
        deliver(&stream, 30_000_000);
        harness.advance(20);
        assert_eq!(harness.positions(), [20], "20 s played of 30 s delivered");
        harness.advance(5);
        assert!(harness.positions().is_empty(), "saved 5 s ago");
        harness.advance(15);
        assert_eq!(
            harness.positions(),
            [30],
            "a stall stops at what was delivered"
        );
    }

    #[test]
    fn a_seek_restarts_from_its_own_time() {
        let harness = Harness::new();
        let first = harness.stream(1000);
        deliver(&first, 5_000_000);
        harness.advance(5);
        drop(first);
        let seek = harness.stream(1000 + 50_000_000);
        deliver(&seek, 10_000_000);
        harness.advance(4);
        assert_eq!(harness.positions(), [54]);
    }

    #[test]
    fn probes_of_headers_indexes_and_small_ranges_are_ignored() {
        let harness = Harness::new();
        let playing = harness.stream(1000);
        deliver(&playing, 20_000_000);
        harness.advance(10);
        let header = harness.stream(0);
        deliver(&header, 1000);
        let tail = harness.stream(100_001_000);
        deliver(&tail, 50_000);
        let small = harness.stream(90_000_000);
        deliver(&small, PLAYBACK_MIN_BYTES - 1);
        assert_eq!(harness.positions(), [10], "the playing stream stands");
    }

    #[test]
    fn a_viewing_ends_after_the_gap_backed_off_unless_viewed() {
        let harness = Harness::new();
        let stream = harness.stream(1000);
        deliver(&stream, 40_000_000);
        harness.advance(40);
        drop(stream);
        assert_eq!(harness.positions(), [40]);
        harness.advance(VIEWING_GAP_MAX.as_secs() - 1);
        assert!(harness.positions().is_empty(), "within the gap, and saved");
        harness.advance(1);
        assert_eq!(harness.positions(), [30], "backed off at the end");
        harness.advance(100);
        assert!(harness.positions().is_empty(), "the last save is under way");
        harness.inference.close(&key());
        assert!(harness.positions().is_empty(), "the viewing is over");

        let credits = harness.stream(1000 + 90_000_000);
        deliver(&credits, 10_000_000);
        harness.advance(8);
        drop(credits);
        harness.advance(VIEWING_GAP_MAX.as_secs());
        assert_eq!(harness.positions(), [98], "past 90% it is not backed off");
    }

    #[test]
    fn a_finished_or_forgotten_viewing_saves_nothing() {
        let harness = Harness::new();
        let stream = harness.stream(1000);
        deliver(&stream, 10_000_000);
        harness.advance(5);
        harness.inference.finish(&key());
        assert!(harness.positions().is_empty());
        let harness = Harness::new();
        let stream = harness.stream(1000);
        deliver(&stream, 10_000_000);
        harness.advance(5);
        harness.inference.forget(&key());
        assert!(harness.positions().is_empty());
        drop(stream);
    }

    #[test]
    fn a_file_without_an_index_waits_for_it_or_saves_nothing() {
        let harness = Harness::new();
        let other = (key().0, FileId::derive(&["Other.mkv"]));
        let watched = harness
            .inference
            .begin(
                Owner::Device,
                other.clone(),
                FileIndex(1),
                "Other.mkv".into(),
                10,
                0,
                &harness.clock,
            )
            .unwrap();
        deliver(&watched, 10_000_000);
        let pending = harness.inference.pending_indexes();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].key, other);
        harness.advance(20);
        assert!(harness.positions().is_empty(), "the index is pending");
        harness.inference.set_index(other, None);
        assert!(harness.inference.pending_indexes().is_empty());
        assert!(harness.positions().is_empty(), "no index, no estimate");
    }

    #[tokio::test]
    async fn retired_index_demand_cancels_active_reads_and_prevents_new_ones() {
        let harness = Harness::new();
        harness.inference.reset();
        let owner = TransferOwner::default();
        owner.scope(async { drop(harness.stream(0)) }).await;
        let pending = harness.inference.pending_indexes().pop().unwrap();
        let mut read = harness.inference.start_index(&pending).unwrap();
        owner.retire();
        let mut release = std::pin::pin!(harness.inference.release_indexes(&owner));
        assert!(futures_util::poll!(&mut release).is_pending());
        assert!(read.has_changed().unwrap());
        assert!(harness.inference.start_index(&pending).is_none());
        read.changed().await.unwrap();
        drop(read);
        release.await;
        owner.scope(async { drop(harness.stream(0)) }).await;
        assert!(harness.inference.pending_indexes().is_empty());
    }

    #[tokio::test]
    async fn local_or_other_listener_demand_keeps_the_shared_index_alive() {
        for private in [true, false] {
            let harness = Harness::new();
            harness.inference.reset();
            let owner = TransferOwner::default();
            let other = TransferOwner::default();
            owner.scope(async { drop(harness.stream(0)) }).await;
            let pending = harness.inference.pending_indexes().pop().unwrap();
            let read = harness.inference.start_index(&pending).unwrap();
            if private {
                drop(harness.stream(0));
            } else {
                other.scope(async { drop(harness.stream(0)) }).await;
            }
            owner.retire();
            harness.inference.release_indexes(&owner).await;
            assert!(!read.has_changed().unwrap());
            assert!(harness.inference.index_pending(&pending));
            drop(read);
            other.retire();
            harness.inference.release_indexes(&other).await;
            assert_eq!(harness.inference.index_pending(&pending), private);
        }
    }

    #[test]
    fn grace_preserves_completed_indexes_and_rejects_late_reads() {
        let harness = Harness::new();
        let held = (key().0, FileId::derive(&["Other.mkv"]));
        let start = || {
            harness
                .inference
                .begin(
                    Owner::Device,
                    held.clone(),
                    FileIndex(1),
                    "Other.mkv".into(),
                    1000,
                    0,
                    &harness.clock,
                )
                .unwrap()
        };

        let playing = start();
        let old = harness.inference.pending_indexes().pop().unwrap();
        drop(playing);
        harness.inference.discard_pending_indexes(&held.0);
        let _resumed = start();
        harness.inference.publish_index(old, None);
        let current = harness.inference.pending_indexes().pop().unwrap();
        assert_eq!(current.key, held);
        harness.inference.publish_index(current, Some(index()));
        harness.inference.discard_pending_indexes(&held.0);

        let state = harness.inference.lock();
        assert!(matches!(
            state.indexes.entries.get(&held),
            Some(IndexState::Ready(_))
        ));
        assert!(matches!(
            state.indexes.entries.get(&key()),
            Some(IndexState::Ready(_))
        ));
    }

    #[test]
    fn a_restored_viewing_ignores_the_old_stream_end() {
        let harness = Harness::new();
        let id = viewing(1);
        harness
            .inference
            .create(id.clone(), key(), harness.now())
            .unwrap();
        let old = harness.app_stream(&id, key(), 1).unwrap();
        harness.inference.reset();
        harness
            .inference
            .create(id.clone(), key(), harness.now())
            .unwrap();
        drop(old);

        assert!(
            harness
                .inference
                .read(id.as_str(), &key(), harness.now())
                .unwrap()
                .last_active_at
                .is_none()
        );
    }

    #[test]
    fn indexes_past_the_most_drop_the_oldest() {
        let mut indexes = Indexes::default();
        let file = |n: usize| (key().0, FileId::derive(&[&format!("{n}.mkv")]));
        for n in 0..=INDEX_LIMIT {
            indexes.insert(file(n), IndexState::Missing);
        }
        assert_eq!(indexes.entries.len(), INDEX_LIMIT);
        assert!(!indexes.entries.contains_key(&file(0)));
        assert!(indexes.entries.contains_key(&file(INDEX_LIMIT)));
        indexes.forget_torrent(&key().0);
        assert!(indexes.entries.is_empty() && indexes.order.is_empty());
    }
}
