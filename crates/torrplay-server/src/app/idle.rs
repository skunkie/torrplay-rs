// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Persisted memory registrations. The library and store outlive the peer session.

use super::{
    App, DesiredState, Engine, LIFECYCLE_WAIT_MAX, Problem, Source, StorageMode, TorrentId,
    lifecycle_busy, store_failed,
};
use futures_util::{StreamExt, stream};
use std::sync::{Arc, Mutex, PoisonError, atomic::Ordering};
use std::time::Duration;
use tokio::sync::{OwnedMutexGuard, OwnedRwLockReadGuard, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

const IDLE_SWEEP_BATCH_SIZE: usize = 128;

pub(super) struct Admission {
    pub(super) waiting: Arc<Semaphore>,
    removals: Arc<Semaphore>,
    pub(super) deadline: Duration,
    pub(super) active: Semaphore,
    tasks: Mutex<JoinSet<()>>,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            waiting: Arc::new(Semaphore::new(64)),
            removals: Arc::new(Semaphore::new(32)),
            deadline: LIFECYCLE_WAIT_MAX,
            active: Semaphore::new(4),
            tasks: Mutex::default(),
        }
    }
}

impl Admission {
    // The waiter may go away while librqbit still owns the hash. Keep the
    // operation and its lifecycle guards until it publishes the final state.
    pub(super) fn spawn<T: Send + 'static>(
        &self,
        operation: impl Future<Output = T> + Send + 'static,
    ) -> tokio::sync::oneshot::Receiver<T> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                tracing::error!(%error, "idle lifecycle task stopped");
            }
        }
        tasks.spawn(async move {
            let _ = tx.send(operation.await);
        });
        rx
    }
}

impl<E: Engine> App<E> {
    /// Wait for release and activation tasks that outlived their callers.
    pub async fn settle_lifecycle(&self) {
        let _exclusive = self.restore_gate.write().await;
        let mut tasks = std::mem::take(
            &mut *self
                .idle
                .tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "idle lifecycle task stopped during shutdown");
            }
        }
    }

    pub(crate) fn reset_idle(&self, id: &TorrentId) {
        if !self.temporaries.contains(id) {
            self.observations()
                .torrents
                .entry(id.clone())
                .or_default()
                .idle_since = Some(Instant::now());
        }
    }

    fn memory_torrent_idle_timeout(&self) -> Duration {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .explicit
            .effective()
            .memory_torrent_idle_timeout
    }

    // A strong reference spans the entire index walk without holding the lane.
    pub(super) fn claim_index(&self, id: &TorrentId) -> Option<Arc<()>> {
        let _lane = self.try_torrent_lane(id)?;
        if self.temporaries.in_grace(id)
            || self.engine.is_deferred(id)
            || self.pending_stage_rollback(id).is_some()
        {
            return None;
        }
        let timeout = self.memory_torrent_idle_timeout();
        let record = self.registry.get(id.as_str())?;
        let eligible = record.storage_mode == StorageMode::Memory
            && record.configuration.storage_mode() == StorageMode::Memory
            && !self.temporaries.contains(id);
        let busy = self.engine.has_demand(id);
        let last_end = self.engine.last_demand_end(id);
        let mut observations = self.observations();
        let entry = observations.torrents.entry(id.clone()).or_default();
        if eligible
            && !busy
            && !timeout.is_zero()
            && entry
                .idle_since
                .max(last_end)
                .is_some_and(|start| start.elapsed() >= timeout)
        {
            return None;
        }
        Some(entry.index_claim.clone())
    }

    // Only a deferred registration needs a persistent wake failure.
    // During a sweep keep the existing live handle if its backup is bad.
    fn invalid_registration(&self, id: &TorrentId) -> Problem {
        let detail = "The saved torrent metadata is missing, invalid or unsupported.";
        if self.engine.is_deferred(id) {
            self.observations()
                .torrents
                .entry(id.clone())
                .or_default()
                .metadata_failure = Some(super::Failure {
                detail: detail.to_owned(),
            });
        }
        Problem::new(crate::problem::ProblemType::LifecycleConflict, detail)
    }

    pub(crate) fn metadata_failed(&self, id: &TorrentId) -> bool {
        self.observations()
            .torrents
            .get(id)
            .is_some_and(|entry| entry.metadata_failure.is_some())
    }

    fn activation_error(&self, id: &TorrentId, error: super::EngineError) -> Problem {
        use super::EngineError;
        tracing::warn!(torrent_id = %id, error = %torrplay_core::redact::redact(&error.to_string()), "idle torrent activation failed");
        match error {
            EngineError::Rejected(_) | EngineError::MetadataMismatch => {
                self.invalid_registration(id)
            }
            EngineError::Unavailable { .. } => error.into(),
            _ => lifecycle_busy(),
        }
    }

    async fn saved_bytes(&self, id: &TorrentId) -> Result<Vec<u8>, Problem> {
        let record = self
            .registry
            .get(id.as_str())
            .ok_or_else(crate::torrents::not_found)?;
        let bytes = self
            .store
            .metainfo(id)
            .await
            .map_err(|error| {
                if error.is_transient_read() {
                    tracing::warn!(%error, torrent_id = %id, "saved metadata temporarily unavailable");
                    Problem::engine_unavailable("The torrent metadata is temporarily unavailable.", None)
                } else if matches!(error, super::StoreError::Corrupt(_) | super::StoreError::UnknownTorrent) {
                    self.invalid_registration(id)
                } else {
                    store_failed(error)
                }
            })?
            .ok_or_else(|| self.invalid_registration(id))?;
        let source = Source::Metainfo(bytes);
        let inspection = self
            .engine
            .inspect(&source)
            .await
            .map_err(|error| self.activation_error(id, error))?;
        if inspection.info_hash != record.info_hash {
            return Err(self.invalid_registration(id));
        }
        let Source::Metainfo(bytes) = source else {
            return Err(Problem::internal());
        };
        Ok(bytes)
    }

    pub(crate) fn activation_slot(&self) -> Result<OwnedSemaphorePermit, Problem> {
        self.idle
            .waiting
            .clone()
            .try_acquire_owned()
            .map_err(|_| lifecycle_busy())
    }

    /// Contention itself requires a slot. During teardown the old handle
    /// can still look live until the lane owner publishes the idle view.
    pub(crate) async fn activation_lane(
        &self,
        id: &TorrentId,
    ) -> Result<(OwnedMutexGuard<()>, Option<OwnedSemaphorePermit>), Problem> {
        let last_failure = || {
            self.observations()
                .torrents
                .get(id)
                .and_then(|entry| entry.activation_failure)
        };
        let before = last_failure();
        let immediate = self.try_torrent_lane(id);
        let slot = if immediate.is_none() || self.engine.is_deferred(id) {
            Some(self.activation_slot()?)
        } else {
            None
        };
        let lane = match immediate {
            Some(lane) => lane,
            None => self.torrent_lane(id).await?,
        };
        // A failed generation belongs to every request already queued
        // behind it. Only transient failures invite another attempt.
        if let Some(failure) = last_failure()
            && Some(failure) != before
        {
            return Err(match failure.1 {
                crate::problem::ProblemType::LifecycleConflict => {
                    super::EngineError::NotStarted.into()
                }
                crate::problem::ProblemType::EngineUnavailable => lifecycle_busy(),
                kind => Problem::new(kind, "The shared torrent activation failed."),
            });
        }
        Ok((lane, slot))
    }

    pub(crate) async fn activate_claimed(
        self: &Arc<Self>,
        id: &TorrentId,
        desired: DesiredState,
        gate: OwnedRwLockReadGuard<()>,
        lane: OwnedMutexGuard<()>,
        slot: Option<OwnedSemaphorePermit>,
    ) -> Result<(OwnedRwLockReadGuard<()>, OwnedMutexGuard<()>), Problem> {
        let app = self.clone();
        let id = id.clone();
        let stage = self
            .observations()
            .torrents
            .get(&id)
            .and_then(|o| o.staging.upgrade());
        // A successful send can race the waiter's timeout. Keep both
        // guards in the worker until the waiter acknowledges the offer.
        let (offer, ready) = tokio::sync::oneshot::channel();
        let (accept, accepted) = tokio::sync::oneshot::channel();
        let worker = self.idle.spawn(crate::request_task::inherit(async move {
            let _slot = slot;
            let previous = app
                .registry
                .get(id.as_str())
                .map(|r| r.configuration.desired_state());
            if let Err(problem) = app.activate(&id, desired).await {
                let cleanup = stage.is_some() && app.engine.memory_cleanup_pending(&id);
                let mut observations = app.observations();
                let entry = observations.torrents.entry(id).or_default();
                let attempt = entry.activation_failure.map_or(1, |(count, _)| count + 1);
                entry.activation_failure = Some((attempt, problem.problem_type()));
                if cleanup {
                    entry.rollback = previous;
                }
                let _ = offer.send(Err(problem));
                return None;
            }
            // Shutdown may have canceled streams while registration was
            // still pending. Retire a late handle under the same lane.
            let running = app.require_running();
            let available = running.is_ok();
            if offer.send(running).is_ok()
                && available
                && accepted.await.is_ok()
                && app.require_running().is_ok()
            {
                return Some((gate, lane));
            }
            if (stage.is_some() || app.require_running().is_err())
                && let Some(previous) = previous
            {
                app.rollback_stage(&id, previous).await;
            }
            None
        }));
        tokio::time::timeout(self.idle.deadline, ready)
            .await
            .map_err(|_| lifecycle_busy())?
            .map_err(|_| Problem::internal())??;
        accept.send(()).map_err(|_| Problem::internal())?;
        worker
            .await
            .map_err(|_| Problem::internal())?
            .ok_or_else(|| {
                self.require_running()
                    .err()
                    .unwrap_or_else(Problem::internal)
            })
    }

    pub(super) async fn activate(
        &self,
        id: &TorrentId,
        desired: DesiredState,
    ) -> Result<(), Problem> {
        self.require_running()?;
        let deadline = Instant::now() + self.idle.deadline;
        let permit = tokio::time::timeout_at(deadline, self.idle.active.acquire())
            .await
            .map_err(|_| lifecycle_busy())?
            .map_err(|_| lifecycle_busy())?;
        let bytes = tokio::time::timeout_at(deadline, self.saved_bytes(id))
            .await
            .map_err(|_| lifecycle_busy())??;
        self.require_running()?;
        let mut operation = std::pin::pin!(self.engine.activate_memory(id, bytes, desired));
        let result = match tokio::time::timeout_at(deadline, &mut operation).await {
            Ok(result) => result,
            Err(_) => {
                // The owned admission slot bounds late operations. Release
                // foreground capacity but retain the lane until settlement.
                drop(permit);
                tracing::warn!(torrent_id = %id, "idle activation exceeded its deadline");
                operation.await
            }
        };
        result.map_err(|error| self.activation_error(id, error))?;
        self.reset_idle(id);
        Ok(())
    }

    pub(crate) fn stage_registration(&self, id: &TorrentId) -> Arc<()> {
        let guard = Arc::new(());
        self.observations()
            .torrents
            .entry(id.clone())
            .or_default()
            .staging = Arc::downgrade(&guard);
        guard
    }

    pub(crate) fn pending_stage_rollback(&self, id: &TorrentId) -> Option<DesiredState> {
        self.observations()
            .torrents
            .get(id)
            .and_then(|entry| entry.rollback)
    }

    pub(crate) async fn rollback_stage(&self, id: &TorrentId, previous: DesiredState) {
        self.observations()
            .torrents
            .entry(id.clone())
            .or_default()
            .rollback = Some(previous);
        if let Err(error) = self.discard_stage(id, previous).await {
            tracing::warn!(torrent_id = %id, error = %torrplay_core::redact::redact(&error.to_string()), "staged memory rollback still pending");
        }
    }

    // Never apply Started to a staged live handle. A failure before
    // extraction leaves that handle paused for the next cleanup pass.
    async fn discard_stage(
        &self,
        id: &TorrentId,
        previous: DesiredState,
    ) -> Result<(), super::EngineError> {
        if self.engine.memory_cleanup_pending(id) {
            self.engine.reconcile_memory(id).await?;
        } else if !self.engine.is_deferred(id) {
            self.engine.release_memory(id).await?;
        }
        if !self.engine.is_deferred(id) {
            return Err(super::EngineError::NotStarted);
        }
        self.engine.apply_persisted_state(id, previous).await?;
        if let Some(entry) = self.observations().torrents.get_mut(id) {
            entry.rollback = None;
            entry.engine_failure = None;
        }
        Ok(())
    }

    pub(super) async fn release_idle(self: &Arc<Self>, now: Instant) {
        if self.restoring.load(Ordering::SeqCst) || self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let ids = self
            .registry
            .scan_ids(&mut self.observations().cursor, IDLE_SWEEP_BATCH_SIZE);
        stream::iter(ids)
            .for_each_concurrent(8, |id| self.sweep_one(id, now))
            .await;
    }

    async fn sweep_one(self: &Arc<Self>, id: TorrentId, now: Instant) {
        let Ok(gate) = self.lifecycle() else { return };
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let Some(lane) = self.try_torrent_lane(&id) else {
            return;
        };
        let cleanup = self.engine.memory_cleanup_pending(&id);
        let rollback = self.pending_stage_rollback(&id);
        if !cleanup && rollback.is_none() {
            let Some(record) = self.registry.get(id.as_str()) else {
                return;
            };
            if self.temporaries.contains(&id)
                || record.restore_failure.is_some()
                || record.configuration.desired_state() != DesiredState::Started
                || self.engine.is_deferred(&id)
            {
                return;
            }
            if record.metadata.is_none() {
                if self
                    .observations()
                    .torrents
                    .get(&id)
                    .is_some_and(|o| o.metadata_poll.pending(now) || o.metadata_write.pending(now))
                {
                    return;
                }
                let ready = self
                    .observe(record)
                    .await
                    .is_ok_and(|view| view.record.metadata.is_some());
                let mut observations = self.observations();
                let entry = observations.torrents.entry(id.clone()).or_default();
                if ready {
                    // Saving metainfo may finish well after this batch began.
                    entry.idle_since = entry.idle_since.max(Some(now));
                } else if !entry.metadata_write.pending(now) {
                    entry.metadata_poll.defer(now);
                }
                return;
            }
            if record.storage_mode != StorageMode::Memory
                || record.configuration.storage_mode() != StorageMode::Memory
                || self.in_transition(&id)
            {
                self.observations()
                    .torrents
                    .entry(id.clone())
                    .or_default()
                    .idle_since = None;
                return;
            }
            if self.engine.has_demand(&id) {
                return;
            }
            let last_end = self.engine.last_demand_end(&id);
            {
                let timeout = self.memory_torrent_idle_timeout();
                let mut observations = self.observations();
                let entry = observations.torrents.entry(id.clone()).or_default();
                let since = *entry.idle_since.get_or_insert(last_end.unwrap_or(now));
                if entry.metadata_failure.is_some()
                    || entry.desired_state_failure.is_some()
                    || entry.engine_failure.is_some()
                    || now.saturating_duration_since(last_end.map_or(since, |end| end.max(since)))
                        < timeout
                    || timeout.is_zero()
                    || Arc::strong_count(&entry.index_claim) > 1
                {
                    return;
                }
            }
        }
        let Ok(slot) = self.idle.removals.clone().try_acquire_owned() else {
            return;
        };
        let app = self.clone();
        let task = self.idle.spawn(async move {
            let _claims = (gate, lane, slot);
            if let Some(previous) = rollback {
                app.discard_stage(&id, previous).await?;
                return Ok(());
            }
            if cleanup {
                app.engine.reconcile_memory(&id).await?;
                if let Some(entry) = app.observations().torrents.get_mut(&id) {
                    entry.engine_failure = None;
                }
                return Ok(());
            }
            app.saved_bytes(&id).await?;
            app.engine.release_memory(&id).await?;
            tracing::debug!(torrent_id = %id, "released idle memory torrent");
            Ok::<_, Problem>(())
        });
        match tokio::time::timeout(self.idle.deadline, task).await {
            Ok(Ok(Ok(()))) => (),
            Ok(Ok(Err(problem))) => {
                tracing::warn!(problem = problem.detail(), "idle release failed")
            }
            Ok(Err(error)) => tracing::error!(%error, "idle release task stopped"),
            Err(_) => tracing::warn!("idle release is still settling"),
        }
    }
}
