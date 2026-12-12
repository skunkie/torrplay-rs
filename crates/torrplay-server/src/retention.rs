// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Temporary torrents, as the lifecycle's Retention section describes:
//! their sources, kept so persisting one can store it, and their activity,
//! from which they expire.
//!
//! A temporary torrent is active while a response streams its content, and
//! its idle time counts from when the last such response ended, from its
//! last preload's creation, or from its own creation.

use std::collections::HashMap;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use axum::body::{Body, Bytes, HttpBody};
use http_body::{Frame, SizeHint};
use torrplay_core::engine::{Source, TorrentStatistics};
use torrplay_core::id::TorrentId;
use torrplay_core::image::ImageInfo;

use crate::app::Clock;

/// Lock table for lifecycle operations. Weak entries never keep a lock alive.
pub(crate) struct Lanes<K>(Mutex<HashMap<K, Weak<AsyncMutex<()>>>>);

impl<K> Default for Lanes<K> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl<K: Clone + Eq + Hash> Lanes<K> {
    pub(crate) fn lane(&self, key: &K) -> Arc<AsyncMutex<()>> {
        let mut lanes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = lanes.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        if lanes.len() >= 128 {
            lanes.retain(|_, lane| lane.strong_count() != 0);
        }
        let lane = Arc::new(AsyncMutex::new(()));
        lanes.insert(key.clone(), Arc::downgrade(&lane));
        lane
    }

    pub(crate) fn try_claim(&self, key: &K) -> Option<OwnedMutexGuard<()>> {
        self.lane(key).try_lock_owned().ok()
    }
}

pub(crate) struct Grace {
    pub(crate) started: SystemTime,
    pub(crate) deadline: SystemTime,
    pub(crate) statistics: TorrentStatistics,
}

/// The temporary torrents and what each is doing.
#[derive(Clone, Default)]
pub(crate) struct Temporaries(Arc<Mutex<HashMap<TorrentId, Temporary>>>);

struct Temporary {
    /// What the torrent was created from, with metadata once recorded.
    source: Source,
    poster: Option<(ImageInfo, Bytes)>,
    /// Responses streaming its content.
    active: usize,
    /// When it last stopped being active, or was created.
    idle_since: SystemTime,
    grace: Option<Grace>,
}

impl Temporaries {
    fn lock(&self) -> MutexGuard<'_, HashMap<TorrentId, Temporary>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a new temporary torrent, idle from `now`.
    pub(crate) fn insert(&self, id: TorrentId, source: Source, now: SystemTime) {
        self.lock().insert(
            id,
            Temporary {
                source,
                poster: None,
                active: 0,
                idle_since: now,
                grace: None,
            },
        );
    }

    /// Forgets a torrent that was deleted or persisted, returning its
    /// source if it was temporary.
    pub(crate) fn remove(&self, id: &TorrentId) -> Option<Source> {
        self.lock().remove(id).map(|temporary| temporary.source)
    }

    /// Forgets every temporary torrent, for a restore.
    pub(crate) fn clear(&self) {
        self.lock().clear();
    }

    /// Whether torrent `id` is temporary.
    pub(crate) fn contains(&self, id: &TorrentId) -> bool {
        self.lock().contains_key(id)
    }

    /// The source a temporary torrent would be stored with.
    pub(crate) fn source(&self, id: &TorrentId) -> Option<Source> {
        self.lock()
            .get(id)
            .map(|temporary| temporary.source.clone())
    }

    pub(crate) fn poster(&self, id: &TorrentId) -> Option<(ImageInfo, Bytes)> {
        self.lock().get(id)?.poster.clone()
    }

    pub(crate) fn set_poster(&self, id: &TorrentId, poster: Option<(ImageInfo, Bytes)>) -> bool {
        let mut entries = self.lock();
        let Some(temporary) = entries.get_mut(id) else {
            return false;
        };
        temporary.poster = poster;
        true
    }

    /// Replaces a temporary torrent's source with its torrent file, once its
    /// metadata is known; returns whether it is temporary.
    pub(crate) fn record_metainfo(&self, id: &TorrentId, metainfo: Vec<u8>) -> bool {
        match self.lock().get_mut(id) {
            Some(temporary) => {
                temporary.source = Source::Metainfo(metainfo);
                true
            }
            None => false,
        }
    }

    /// The number of temporary torrents.
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }

    /// Returns the IDs that still own their file progress revisions.
    pub(crate) fn ids(&self) -> Vec<TorrentId> {
        self.lock().keys().cloned().collect()
    }

    /// Restarts a temporary torrent's idle time at `now`, as a preload does.
    pub(crate) fn touch(&self, id: &TorrentId, now: SystemTime) {
        if let Some(temporary) = self.lock().get_mut(id) {
            temporary.idle_since = temporary.idle_since.max(now);
        }
    }

    /// Marks torrent `id` active until the guard drops, if it is temporary.
    pub(crate) fn activity(&self, id: &TorrentId, clock: &Clock) -> Option<Activity> {
        self.lock().get_mut(id)?.active += 1;
        Some(Activity {
            temporaries: self.clone(),
            id: id.clone(),
            clock: Arc::clone(clock),
        })
    }

    pub(crate) fn in_grace(&self, id: &TorrentId) -> bool {
        self.lock()
            .get(id)
            .is_some_and(|entry| entry.grace.is_some())
    }

    pub(crate) fn grace_statistics(&self, id: &TorrentId) -> Option<TorrentStatistics> {
        Some(self.lock().get(id)?.grace.as_ref()?.statistics.clone())
    }

    pub(crate) fn grace_records(&self) -> Vec<TorrentId> {
        self.lock()
            .iter()
            .filter(|(_, entry)| entry.grace.is_some())
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(crate) fn set_grace(&self, id: &TorrentId, grace: Option<Grace>) {
        if let Some(temporary) = self.lock().get_mut(id) {
            temporary.grace = grace;
        }
    }

    pub(crate) fn is_expired(&self, id: &TorrentId, now: SystemTime, limit: Duration) -> bool {
        self.lock()
            .get(id)
            .is_some_and(|entry| entry.is_expired(now, limit))
    }

    /// Idle transitions and grace expirations due at this sweep.
    pub(crate) fn expired(&self, now: SystemTime, limit: Duration) -> Vec<TorrentId> {
        self.lock()
            .iter()
            .filter(|(_, temporary)| temporary.is_expired(now, limit))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Idle victims, oldest grace record first, then longest idle.
    pub(crate) fn eviction_order(&self) -> Vec<TorrentId> {
        let mut candidates: Vec<_> = self
            .lock()
            .iter()
            .filter(|(_, entry)| entry.active == 0)
            .map(|(id, entry)| {
                let order = (
                    entry.grace.is_none(),
                    entry
                        .grace
                        .as_ref()
                        .map_or(entry.idle_since, |grace| grace.started),
                );
                (order, id.clone())
            })
            .collect();
        candidates.sort_unstable_by(|(a, a_id), (b, b_id)| {
            a.cmp(b).then_with(|| a_id.as_str().cmp(b_id.as_str()))
        });
        candidates.into_iter().map(|(_, id)| id).collect()
    }

    pub(crate) fn is_idle(&self, id: &TorrentId) -> bool {
        self.lock().get(id).is_some_and(|entry| entry.active == 0)
    }
}

impl Temporary {
    fn is_expired(&self, now: SystemTime, limit: Duration) -> bool {
        self.active == 0
            && self.grace.as_ref().map_or_else(
                || {
                    now.duration_since(self.idle_since)
                        .is_ok_and(|idle| idle >= limit)
                },
                |grace| now >= grace.deadline,
            )
    }
}

/// Keeps a temporary torrent active; dropping it starts its idle time.
pub(crate) struct Activity {
    temporaries: Temporaries,
    id: TorrentId,
    clock: Clock,
}

impl Drop for Activity {
    fn drop(&mut self) {
        let now = (self.clock)();
        if let Some(temporary) = self.temporaries.lock().get_mut(&self.id) {
            temporary.active = temporary.active.saturating_sub(1);
            temporary.idle_since = temporary.idle_since.max(now);
        }
    }
}

/// A response body that keeps its torrent active until it ends or is
/// dropped, with the inner body's size so lengths stay exact.
pub(crate) struct ActiveBody {
    body: Body,
    _activity: Activity,
}

impl ActiveBody {
    pub(crate) fn new(body: Body, activity: Activity) -> Self {
        Self {
            body,
            _activity: activity,
        }
    }
}

impl HttpBody for ActiveBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> TorrentId {
        TorrentId::from_random_bytes([n; torrplay_core::id::TORRENT_ID_RANDOM_BYTES])
    }

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn idle_time_counts_from_the_last_activity() {
        let temporaries = Temporaries::default();
        let now = Arc::new(std::sync::atomic::AtomicU64::new(100));
        let clock: Clock = {
            let now = Arc::clone(&now);
            Arc::new(move || at(now.load(std::sync::atomic::Ordering::SeqCst)))
        };
        temporaries.insert(id(1), Source::MagnetUri("magnet:".into()), at(100));
        let limit = Duration::from_secs(60);
        assert!(temporaries.expired(at(159), limit).is_empty());
        assert_eq!(temporaries.expired(at(160), limit), [id(1)]);

        let activity = temporaries.activity(&id(1), &clock).unwrap();
        assert!(
            temporaries.expired(at(10_000), limit).is_empty(),
            "an active torrent never expires"
        );
        assert_eq!(temporaries.eviction_order().into_iter().next(), None);
        now.store(500, std::sync::atomic::Ordering::SeqCst);
        drop(activity);
        assert!(temporaries.expired(at(559), limit).is_empty());
        assert_eq!(temporaries.expired(at(560), limit), [id(1)]);
        temporaries.touch(&id(1), at(600));
        assert!(temporaries.expired(at(620), limit).is_empty());
    }

    #[test]
    fn a_grace_torrent_makes_room_before_an_older_idle_torrent() {
        let temporaries = Temporaries::default();
        temporaries.insert(id(1), Source::MagnetUri("magnet:".into()), at(100));
        temporaries.insert(id(2), Source::MagnetUri("magnet:".into()), at(200));
        temporaries.set_grace(
            &id(2),
            Some(Grace {
                started: at(800),
                deadline: at(2600),
                statistics: TorrentStatistics::default(),
            }),
        );
        assert_eq!(temporaries.eviction_order(), [id(2), id(1)]);
    }

    #[test]
    fn the_torrent_idle_longest_makes_room() {
        let temporaries = Temporaries::default();
        let clock: Clock = Arc::new(|| at(0));
        for (n, since) in [(1, 30), (2, 10), (3, 20)] {
            temporaries.insert(id(n), Source::MagnetUri("magnet:".into()), at(since));
        }
        assert_eq!(temporaries.eviction_order().into_iter().next(), Some(id(2)));
        let _streaming = temporaries.activity(&id(2), &clock);
        assert_eq!(temporaries.eviction_order().into_iter().next(), Some(id(3)));
        assert!(
            temporaries.activity(&id(9), &clock).is_none(),
            "not temporary"
        );
        assert_eq!(
            temporaries.remove(&id(3)),
            Some(Source::MagnetUri("magnet:".into()))
        );
        assert_eq!(temporaries.eviction_order().into_iter().next(), Some(id(1)));
        assert_eq!(temporaries.len(), 2);
    }
}
