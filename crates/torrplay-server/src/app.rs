// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The application state the handlers share: the engine, the registry, the
//! store, and what the server last learned from the engine about each
//! torrent.
//!
//! The registry is the application's own record; the store makes it
//! durable. Every mutation takes the write lane, an async mutex, stores its
//! change, and only then changes the registry, so a failed write leaves the
//! records as they were and nothing registers in between. The lane is never
//! taken while a synchronous lock is held, and engine calls stay outside it
//! wherever their order allows.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::sync::MutexGuard as LaneGuard;
use tokio::sync::{OwnedMutexGuard, OwnedRwLockReadGuard, RwLock, watch};
use tokio::task::JoinHandle;
use torrplay_core::credentials::{AllowedHosts, AttemptLimiter, Credentials};
use torrplay_core::engine::{CacheStatistics, Engine, EngineError, Source};
use torrplay_core::id::{FileId, InfoHashV1, ProfileId, TorrentId, random_torrent_id_bytes};
use torrplay_core::lifecycle::{DesiredState, Failure, ObservedState, Readiness, StorageMode};
use torrplay_core::metadata::Metadata;
use torrplay_core::profiles::{
    self, DEVICE_PROFILE_NAME, DURATION_MAX_MS, PROFILE_NAME_DEFAULT, Profile, ProfileKind,
    ProgressUpdate, Viewing,
};
use torrplay_core::registry::{Registry, RestoreFailure, TorrentRecord};
use torrplay_core::settings::{LogLevel, Overrides, Settings};
use torrplay_dlna::description::Device;
use torrplay_media::SeekIndex;
use torrplay_store::{
    ImageReader, Replacement, Store, StoreError, StoredCredentials, StoredDismissal,
    StoredProgress, StoredSettings, StoredTemporaryProgress, StoredTitleProgress, StoredTorrent,
};
use tracing::Instrument;

use crate::inference::{Due, EngineSource, INDEX_TIMEOUT, Inference, PendingIndex};
use crate::problem::Problem;
use crate::retention::{Activity, Grace, Lanes};

/// Interval between retention sweeps and cleanup retries.
const RETENTION_INTERVAL: Duration = Duration::from_secs(10);
pub(crate) const LIFECYCLE_WAIT: Duration = Duration::from_secs(5);

pub(crate) fn lifecycle_busy() -> Problem {
    Problem::engine_unavailable("The torrent lifecycle operation is still settling.", None)
}

type GraceTask = JoinHandle<Result<(), EngineError>>;

struct Cleanup {
    temporary: bool,
}

/// Where tests take files' seek indexes from instead of reading them.
pub type SeekIndexes = Arc<dyn Fn(&TorrentId, &FileId) -> Option<SeekIndex> + Send + Sync>;

/// How long a request body may take to arrive by default, as the contract
/// documents.
const BODY_TIMEOUT_DEFAULT: Duration = Duration::from_secs(30);

/// Reports a directory's free space, which tests replace.
pub type FreeBytes = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The source of the current time for credentials' expiry, which tests
/// replace.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The state of a TorrPlay server over the engine `E`.
pub struct App<E> {
    engine: Arc<E>,
    registry: Registry,
    viewing: Viewing,
    store: Store,
    /// Serializes mutations; see the [module documentation](self).
    writes: Arc<tokio::sync::Mutex<()>>,
    /// Serializes writing backups, so one temporary archive exists at a
    /// time.
    backup_writes: tokio::sync::Mutex<()>,
    restore_gate: Arc<RwLock<()>>,
    restore_generation: AtomicU64,
    restore_restart_required: AtomicBool,
    torrent_lanes: Lanes<TorrentId>,
    pub(crate) add_lanes: Lanes<InfoHashV1>,
    pub(crate) temporary_adds: Arc<tokio::sync::Mutex<()>>,
    cleanup: Mutex<HashMap<InfoHashV1, Cleanup>>,
    /// Reports the data directory's free space instead of its filesystem,
    /// for tests.
    data_free_bytes: Mutex<Option<FreeBytes>>,
    body_timeout: Duration,
    observations: Mutex<Observations>,
    /// The stored settings, changed under the write lane after the store.
    settings: Mutex<StoredSettings>,
    /// Set until [`App::restore`] has registered the stored torrents.
    restoring: AtomicBool,
    shutting_down: AtomicBool,
    credentials: Credentials,
    pub(crate) native_playback: Mutex<crate::native_playback::Sessions>,
    /// Serializes changes to the credentials and password checks, so one
    /// password is hashed at a time.
    credential_writes: Arc<tokio::sync::Mutex<()>>,
    limiter: Mutex<AttemptLimiter>,
    allowed_hosts: AllowedHosts,
    clock: Clock,
    pub(crate) estimate_revisions: Mutex<crate::titles::EstimateRevisions>,
    media_server: Option<crate::dlna::MediaServer>,
    /// The address the API's listener is bound to, when the caller told it.
    listen_address: Option<std::net::SocketAddr>,
    /// Whether the DLNA media server is on and its name, for the task that
    /// announces it.
    media_server_setting: watch::Sender<MediaServerSetting>,
    /// The stored log level, for the task that sets the log filter.
    log_level: watch::Sender<LogLevel>,
    /// The settings the command line overrides in this run.
    overrides: Overrides,
    /// The temporary torrents and their activity.
    temporaries: crate::retention::Temporaries,
    /// The viewings whose progress is inferred, and the files' seek indexes.
    inference: Inference,
    seek_indexes: Option<SeekIndexes>,
    /// The web client's files, if it is served.
    client_files: Option<crate::client::ClientFiles>,
    /// The process run, for the system resource and log records.
    run: crate::telemetry::Run,
    /// The server's measurements of its responses and streams.
    telemetry: crate::telemetry::Telemetry,
    /// The log files the log records are read from, if they are written.
    log_files: Option<crate::log_files::LogFiles>,
}

/// The settings the DLNA media server's announcer follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaServerSetting {
    /// Whether it is announced.
    pub enabled: bool,
    /// The friendly name; announcing again under a new one makes
    /// televisions read it.
    pub name: String,
}

/// What the server last learned from the engine. Requests answered from
/// the application's own records fall back on it while the engine is
/// unavailable.
#[derive(Default)]
struct Observations {
    /// Memory registrations awaiting removal after an uncommitted switch.
    pending_rollbacks: HashSet<TorrentId>,
    torrents: HashMap<TorrentId, Observation>,
    cache_statistics: CacheStatistics,
}

#[derive(Clone, Debug, Default)]
struct Observation {
    /// The failure the engine last reported.
    engine_failure: Option<Failure>,
    /// Why retrieved metadata cannot be served. Pausing and starting the
    /// torrent clears it.
    metadata_failure: Option<Failure>,
    /// The desired state failed to apply after a promotion was committed.
    promotion_failure: Option<Failure>,
    /// The target of the storage mode transition in progress.
    transition: Option<StorageMode>,
    /// The target of the last failed transition and why it failed, until
    /// the next change of storage mode.
    storage_failure: Option<(StorageMode, String)>,
}

/// A torrent as the API presents it: its record and its effective failure.
#[derive(Clone, Debug)]
pub(crate) struct TorrentView {
    pub(crate) record: TorrentRecord,
    pub(crate) failure: Option<Failure>,
    pub(crate) in_grace: bool,
    pub(crate) transition: Option<StorageMode>,
    pub(crate) storage_failure: Option<(StorageMode, String)>,
}

impl TorrentView {
    pub(crate) fn observed_state(&self) -> ObservedState {
        if self.in_grace && self.failure.is_none() {
            return ObservedState::InGrace;
        }
        ObservedState::derive(
            self.record.configuration.desired_state(),
            self.record.metadata.is_some(),
            self.failure.as_ref(),
        )
    }
}

impl<E: Engine> App<E> {
    /// Creates a server over `engine` with an empty registry.
    pub fn new(engine: Arc<E>, store: Store) -> Self {
        Self::with_registry(engine, Registry::new(), store)
    }

    /// Creates a server over `engine` with `registry`, so tests can choose
    /// the torrent IDs it issues.
    pub fn with_registry(engine: Arc<E>, registry: Registry, store: Store) -> Self {
        Self {
            engine,
            registry,
            viewing: Viewing::default(),
            store,
            writes: Arc::new(tokio::sync::Mutex::new(())),
            backup_writes: tokio::sync::Mutex::new(()),
            restore_gate: Arc::default(),
            restore_generation: AtomicU64::new(0),
            restore_restart_required: AtomicBool::new(false),
            torrent_lanes: Lanes::default(),
            add_lanes: Lanes::default(),
            temporary_adds: Arc::default(),
            cleanup: Mutex::default(),
            data_free_bytes: Mutex::new(None),
            body_timeout: BODY_TIMEOUT_DEFAULT,
            observations: Mutex::new(Observations::default()),
            settings: Mutex::new(StoredSettings::default()),
            restoring: AtomicBool::new(true),
            shutting_down: AtomicBool::new(false),
            credentials: Credentials::empty(),
            native_playback: Mutex::default(),
            credential_writes: Arc::default(),
            limiter: Mutex::new(AttemptLimiter::default()),
            allowed_hosts: AllowedHosts::default(),
            clock: Arc::new(SystemTime::now),
            estimate_revisions: Mutex::default(),
            media_server: None,
            listen_address: None,
            media_server_setting: watch::Sender::new(MediaServerSetting {
                enabled: false,
                name: torrplay_core::settings::DLNA_NAME_DEFAULT.to_owned(),
            }),
            log_level: watch::Sender::new(LogLevel::default()),
            overrides: Overrides::default(),
            temporaries: crate::retention::Temporaries::default(),
            inference: Inference::default(),
            seek_indexes: None,
            client_files: None,
            run: crate::telemetry::Run::default(),
            telemetry: crate::telemetry::Telemetry::default(),
            log_files: None,
        }
    }

    /// Lists the log records `files` hold. Without them, the log records
    /// are an empty collection.
    pub fn with_log_files(mut self, files: Option<crate::log_files::LogFiles>) -> Self {
        self.log_files = files;
        self
    }

    pub(crate) fn log_files(&self) -> Option<&crate::log_files::LogFiles> {
        self.log_files.as_ref()
    }

    /// Belongs to `run`, whose ID log records carry. Without it, the server
    /// draws a run of its own.
    pub fn with_run(mut self, run: crate::telemetry::Run) -> Self {
        self.run = run;
        self
    }

    pub(crate) fn run(&self) -> &crate::telemetry::Run {
        &self.run
    }

    pub(crate) fn telemetry(&self) -> &crate::telemetry::Telemetry {
        &self.telemetry
    }

    /// Runs with the settings the command line overrides. Call it before
    /// [`with_settings`](Self::with_settings), which applies them.
    pub fn with_overrides(mut self, overrides: Overrides) -> Self {
        self.overrides = overrides;
        self
    }

    /// The settings the command line overrides in this run.
    pub fn overrides(&self) -> &Overrides {
        &self.overrides
    }

    /// Serves the DLNA media server's resources as `device`, while the
    /// `dlna_enabled` setting is on.
    pub fn with_media_server(mut self, device: Device) -> Self {
        self.media_server = Some(crate::dlna::MediaServer::new(device));
        self
    }

    pub(crate) fn media_server(&self) -> Option<&crate::dlna::MediaServer> {
        self.media_server.as_ref()
    }

    /// Sends the DLNA media server's due events: initial ones, and the
    /// system update ID when the content tree changed. The task that
    /// announces the media server calls it every 2 seconds while it is on.
    pub async fn notify_media_server_subscribers(&self) {
        crate::dlna::notify(self).await;
    }

    /// Follows the `dlna_enabled` and `dlna_name` settings, for the task
    /// that announces the media server.
    pub fn media_server_setting(&self) -> watch::Receiver<MediaServerSetting> {
        self.media_server_setting.subscribe()
    }

    /// Follows the stored `log_level` setting, for the task that sets the
    /// log filter while no command-line option overrides it.
    pub fn log_level(&self) -> watch::Receiver<LogLevel> {
        self.log_level.subscribe()
    }

    /// Runs with the password, signing key, and access tokens the store held
    /// at startup.
    pub fn with_credentials(mut self, stored: StoredCredentials) -> Self {
        self.credentials = Credentials::new(stored.password, stored.key, stored.tokens);
        self
    }

    /// Tells the application where its listener is bound, which the system
    /// resource's URLs are worked out from.
    pub fn with_listen_address(mut self, address: std::net::SocketAddr) -> Self {
        self.listen_address = Some(address);
        self
    }

    pub(crate) fn listen_address(&self) -> Option<std::net::SocketAddr> {
        self.listen_address
    }

    /// Allows requests to name `hosts` beyond those always allowed.
    pub fn with_allowed_hosts(mut self, hosts: AllowedHosts) -> Self {
        self.allowed_hosts = hosts;
        self
    }

    /// Reads the time for credentials' expiry from `clock`.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Takes files' seek indexes from `indexes` instead of reading them
    /// through the engine.
    pub fn with_seek_indexes(mut self, indexes: SeekIndexes) -> Self {
        self.seek_indexes = Some(indexes);
        self
    }

    /// Serves the web client's files from `files` at the paths no route
    /// takes.
    pub fn with_client_files(mut self, files: crate::client::ClientFiles) -> Self {
        self.client_files = Some(files);
        self
    }

    pub(crate) fn client_files(&self) -> Option<&crate::client::ClientFiles> {
        self.client_files.as_ref()
    }

    /// Whether a password is set, so requests need credentials.
    pub fn authentication_enabled(&self) -> bool {
        self.credentials.is_enabled()
    }

    pub(crate) fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// Takes the lane of credential changes and password checks.
    pub(crate) async fn credential_lane(&self) -> OwnedMutexGuard<()> {
        self.credential_writes.clone().lock_owned().await
    }

    pub(crate) fn limiter(&self) -> MutexGuard<'_, AttemptLimiter> {
        // The limiter's every update is a whole assignment.
        self.limiter.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn allowed_hosts(&self) -> &AllowedHosts {
        &self.allowed_hosts
    }

    /// The current time for credentials' expiry.
    pub(crate) fn temporaries(&self) -> &crate::retention::Temporaries {
        &self.temporaries
    }

    pub(crate) fn inference(&self) -> &Inference {
        &self.inference
    }

    pub(crate) fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Reads the seek indexes viewings wait for, then saves the inferred
    /// progress due in the device profile. The task
    /// [`spawn_inference`](Self::spawn_inference) starts calls it every 5
    /// seconds.
    pub async fn infer_progress(&self) {
        let Ok(_gate) = self.lifecycle() else {
            return;
        };
        for pending in self.inference.pending_indexes() {
            if !self.temporaries.in_grace(&pending.key.0)
                && let Ok(index) = self.read_seek_index(&pending).await
            {
                self.inference.publish_index(pending, index);
            }
        }
        let Some(device) = self.viewing().ok().and_then(Viewing::device) else {
            return;
        };
        for due in self.inference.due(self.now()) {
            if let Err(error) = self.save_inferred(&device.id, &due).await {
                tracing::warn!(?error, "inferred progress could not be saved");
            }
        }
    }

    /// Starts inferring progress until the application is dropped or the
    /// task is aborted.
    pub fn spawn_inference(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let app = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(crate::inference::SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let Some(app) = app.upgrade() else {
                    return;
                };
                if app.engine.readiness().is_ready() {
                    app.infer_progress().await;
                }
            }
        })
    }

    async fn read_seek_index(&self, pending: &PendingIndex) -> Result<Option<SeekIndex>, ()> {
        let (torrent, file) = &pending.key;
        if let Some(indexes) = &self.seek_indexes {
            return Ok(indexes(torrent, file));
        }
        let mut source =
            EngineSource::new(&*self.engine, torrent.clone(), pending.file, pending.size);
        let read = torrplay_media::read_index(&mut source, &pending.name);
        match tokio::time::timeout(INDEX_TIMEOUT, read).await {
            Ok(Ok(index)) => Ok(index),
            Ok(Err(error)) => {
                tracing::debug!(torrent_id = %torrent, file_id = %file, %error, "the file's seek index could not be read");
                if matches!(error, torrplay_media::IndexError::Read(_)) {
                    Err(())
                } else {
                    Ok(None)
                }
            }
            Err(_) => {
                tracing::debug!(torrent_id = %torrent, file_id = %file, "reading the file's seek index timed out");
                Err(())
            }
        }
    }

    /// Saves a viewing's position in the device profile under the progress
    /// rules a `PUT` follows, unless the viewing ended meanwhile.
    async fn save_inferred(&self, device: &ProfileId, due: &Due) -> Result<(), Problem> {
        let (torrent, file) = &due.key;
        let duration_ms = u64::try_from(due.duration.as_millis())
            .unwrap_or(u64::MAX)
            .clamp(1, DURATION_MAX_MS);
        let position_ms = u64::try_from(due.position.as_millis())
            .unwrap_or(u64::MAX)
            .min(duration_ms);
        let _torrent = self.torrent_lane(torrent).await?;
        let _lane = self.write_lane().await;
        // A deletion of the torrent or its progress may have come first.
        if !self.inference.current(due) {
            return Ok(());
        }
        if self.registry()?.get(torrent.as_str()).is_none() {
            self.inference.retire_torrent(torrent, self.now());
            return Ok(());
        }
        let viewing = self.viewing()?;
        let previous = viewing.torrent_progress(device, torrent).get(file).copied();
        let update = ProgressUpdate {
            position_ms,
            duration_ms,
            viewed: previous.is_some_and(|previous| previous.viewed()),
        };
        let now = self.now();
        let progress = profiles::apply_update(previous.as_ref(), update, now);
        let saved = self
            .store
            .set_progress(&StoredProgress {
                profile: device.clone(),
                torrent: torrent.clone(),
                file: file.clone(),
                progress,
            })
            .await;
        if due.last {
            self.inference.close(&due.key);
        }
        saved.map_err(store_failed)?;
        viewing.set_progress(device, torrent, file, progress);
        if progress.viewed_at == Some(now) {
            self.inference.finish(&due.key);
        }
        Ok(())
    }

    /// Claims work that must settle before the next backup restore.
    pub(crate) fn lifecycle(&self) -> Result<OwnedRwLockReadGuard<()>, Problem> {
        Arc::clone(&self.restore_gate)
            .try_read_owned()
            .map_err(|_| lifecycle_busy())
    }

    /// Identifies the records observed before reading a request body.
    pub(crate) fn restore_generation(&self) -> u64 {
        self.restore_generation.load(Ordering::SeqCst)
    }

    /// Claims a mutation after validating its input. A body prepared against
    /// the old records cannot target the records a restore installed.
    pub(crate) fn mutation(&self, generation: u64) -> Result<OwnedRwLockReadGuard<()>, Problem> {
        let guard = self.lifecycle()?;
        self.require_running()?;
        if self.restore_generation() != generation {
            return Err(lifecycle_busy());
        }
        Ok(guard)
    }

    pub(crate) async fn torrent_lane(
        &self,
        id: &TorrentId,
    ) -> Result<OwnedMutexGuard<()>, Problem> {
        tokio::time::timeout(LIFECYCLE_WAIT, self.torrent_lanes.lane(id).lock_owned())
            .await
            .map_err(|_| lifecycle_busy())
    }

    pub(crate) fn try_torrent_lane(&self, id: &TorrentId) -> Option<OwnedMutexGuard<()>> {
        self.torrent_lanes.try_claim(id)
    }

    fn cleanup(&self) -> MutexGuard<'_, HashMap<InfoHashV1, Cleanup>> {
        self.cleanup.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn cleaning(&self, hash: &InfoHashV1) -> bool {
        self.cleanup().contains_key(hash)
    }

    pub(crate) fn temporary_count(&self) -> usize {
        let cleanup = self.cleanup();
        self.temporaries.len() + cleanup.values().filter(|entry| entry.temporary).count()
    }

    /// Claims idle transitions and grace expirations. Active streams keep
    /// an idle transition from starting.
    pub async fn expire_temporaries(self: &Arc<Self>) {
        let Ok(gate) = self.lifecycle() else {
            return;
        };
        let settings = self.effective_settings();
        let now = self.now();
        self.expire_temporary_progress(now, settings.temporary_progress)
            .await;
        drop(gate);
        let mut candidates: HashSet<_> = self
            .temporaries
            .expired(now, settings.temporary_idle)
            .into_iter()
            .collect();
        candidates.extend(self.temporaries.grace_records());
        for id in candidates {
            let Ok(gate) = self.lifecycle() else {
                return;
            };
            let Some(lane) = self.try_torrent_lane(&id) else {
                continue;
            };
            let now = self.now();
            let settings = self.effective_settings();
            let expired = self
                .temporaries
                .is_expired(&id, now, settings.temporary_idle);
            if !expired && !self.temporaries.in_grace(&id) {
                continue;
            }
            let app = Arc::clone(self);
            let task = tokio::spawn(async move {
                let (_gate, _lane) = (gate, lane);
                app.settle_idle(&id, settings.temporary_grace, expired)
                    .await
            });
            if let Err(error) = task.await {
                tracing::error!(%error, "a temporary torrent lifecycle task stopped");
            }
        }
    }

    async fn settle_idle(self: &Arc<Self>, id: &TorrentId, duration: Duration, expired: bool) {
        if self.temporaries.in_grace(id) && !expired {
            let status = tokio::time::timeout(LIFECYCLE_WAIT, self.engine.status(id)).await;
            match status {
                Ok(Ok(status)) if status.failure.is_some() => {}
                Ok(Err(EngineError::UnknownTorrent)) => {}
                _ => return,
            }
        }
        let mut pending = None;
        if !self.temporaries.in_grace(id) && !duration.is_zero() {
            let prepared = async {
                let record = self
                    .registry()?
                    .get(id.as_str())
                    .ok_or_else(crate::torrents::not_found)?;
                let view = self.observe(record).await?;
                Ok::<_, Problem>(view.failure.is_none() && view.record.metadata.is_some())
            };
            if matches!(
                tokio::time::timeout(LIFECYCLE_WAIT, prepared).await,
                Ok(Ok(true))
            ) {
                let started = self.now();
                self.inference.discard_pending_indexes(id);
                let engine = Arc::clone(&self.engine);
                let torrent = id.clone();
                let mut pause = tokio::spawn(async move { engine.pause_for_grace(&torrent).await });
                match tokio::time::timeout(LIFECYCLE_WAIT, &mut pause).await {
                    Ok(Ok(Ok(()))) => {
                        if let Ok(Ok(statistics)) =
                            tokio::time::timeout(LIFECYCLE_WAIT, self.engine.torrent_statistics(id))
                                .await
                        {
                            self.temporaries.set_grace(
                                id,
                                Some(Grace {
                                    started,
                                    deadline: started + duration,
                                    statistics,
                                }),
                            );
                            return;
                        }
                    }
                    Err(_) => pending = Some(pause),
                    Ok(_) => {}
                }
            }
        }
        if let Err(problem) = self.remove_claimed(id, pending).await {
            tracing::warn!(torrent_id = %id, problem = problem.detail(), "temporary torrent removal has not settled");
        }
    }

    pub(crate) async fn begin_playback(
        self: &Arc<Self>,
        id: &TorrentId,
        gate: OwnedRwLockReadGuard<()>,
        validate: impl FnOnce() -> Result<(), Problem> + Send,
    ) -> Result<Playback<E>, Problem> {
        let lane = self.torrent_lane(id).await?;
        self.require_engine()?;
        let record = self
            .registry()?
            .get(id.as_str())
            .ok_or_else(crate::torrents::not_found)?;
        if record.configuration.desired_state() == DesiredState::Paused {
            return Err(EngineError::NotStarted.into());
        }
        validate()?;
        let grace = self.temporaries.in_grace(id);
        let mut playback = Playback {
            app: Arc::clone(self),
            id: id.clone(),
            guard: Some((gate, lane)),
            grace,
            pending: None,
            failed: false,
        };
        if grace {
            let engine = Arc::clone(&self.engine);
            let torrent = id.clone();
            let task = playback.pending.insert(tokio::spawn(async move {
                engine.resume_from_grace(&torrent).await
            }));
            let result = tokio::time::timeout(LIFECYCLE_WAIT, task)
                .await
                .map_err(|_| lifecycle_busy())?;
            playback.pending = None;
            if !matches!(result, Ok(Ok(()))) {
                playback.failed = true;
                return Err(lifecycle_busy());
            }
        }
        Ok(playback)
    }

    fn temporary_info_hashes(&self) -> HashSet<InfoHashV1> {
        self.temporaries
            .ids()
            .into_iter()
            .filter_map(|id| {
                self.registry
                    .get(id.as_str())
                    .map(|record| record.info_hash)
            })
            .collect()
    }

    /// Deletes the progress of temporary torrents' files last saved more
    /// than `retention` before `now`.
    async fn expire_temporary_progress(&self, now: SystemTime, retention: Duration) {
        let Some(cutoff) = now.checked_sub(retention) else {
            return;
        };
        if !self.viewing.has_temporary_progress_before(cutoff) {
            match self
                .store
                .has_prunable_progress_revisions(cutoff, self.temporary_info_hashes())
                .await
            {
                Ok(false) => return,
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(%error, "temporary progress revisions could not be checked");
                    return;
                }
            }
        }
        let _lane = self.write_lane().await;
        // The store goes first, so a failed write leaves both as they were,
        // to try again on the next sweep.
        match self
            .store
            .expire_temporary_progress(cutoff, now, self.temporary_info_hashes())
            .await
        {
            Ok(()) => {
                for (profile, hash, file) in self.viewing.expire_temporary_progress(cutoff) {
                    crate::titles::file_progress_changed(self, &profile, hash, &file);
                }
            }
            Err(error) => {
                tracing::warn!(%error, "expired temporary progress could not be deleted");
            }
        }
    }

    /// The caller holds the torrent lane. Mark the registration before
    /// removal so a failed attempt can be retried without another request.
    pub(crate) async fn undo_memory_switch(&self, id: &TorrentId) {
        self.observations().pending_rollbacks.insert(id.clone());
        if self.finish_memory_rollback(id).await.is_err()
            && let Err(error) = self
                .engine
                .set_desired_state(id, DesiredState::Paused)
                .await
        {
            tracing::warn!(%error, torrent_id = %id, "could not pause the uncommitted memory torrent");
        }
    }

    /// Recheck under the torrent lane. A new PATCH may already have
    /// completed cleanup and registered the replacement since the sweep.
    pub(crate) async fn finish_memory_rollback(&self, id: &TorrentId) -> Result<(), EngineError> {
        if !self.observations().pending_rollbacks.contains(id) {
            return Ok(());
        }
        match self.engine.remove(id).await {
            Ok(()) | Err(EngineError::UnknownTorrent) => {
                self.observations().pending_rollbacks.remove(id);
                Ok(())
            }
            Err(error) => {
                tracing::warn!(%error, torrent_id = %id, "memory torrent cleanup remains pending");
                Err(error)
            }
        }
    }

    async fn retry_memory_rollbacks(&self, pending: HashSet<TorrentId>) {
        for id in pending {
            if self.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            let Ok(_gate) = self.lifecycle() else { return };
            let Some(_lane) = self.try_torrent_lane(&id) else {
                continue;
            };
            let _ = self.finish_memory_rollback(&id).await;
        }
    }

    /// Starts the retention and rollback sweep. The caller keeps its
    /// handle and aborts it at shutdown.
    pub fn spawn_retention(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let app = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(RETENTION_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let Some(app) = app.upgrade() else {
                    return;
                };
                if app.engine.readiness().is_ready() {
                    let pending = app.observations().pending_rollbacks.clone();
                    app.retry_memory_rollbacks(pending).await;
                    app.expire_temporaries().await;
                }
            }
        })
    }

    /// Removes the public record and transfers teardown to the server.
    pub(crate) async fn remove_torrent(self: &Arc<Self>, id: &TorrentId) -> Result<(), Problem> {
        let gate = self.lifecycle()?;
        let lane = self.torrent_lane(id).await?;
        let app = Arc::clone(self);
        let id = id.clone();
        tokio::spawn(async move {
            let (_gate, _lane) = (gate, lane);
            app.remove_claimed(&id, None).await
        })
        .await
        .map_err(|_| Problem::internal())?
    }

    /// The caller owns the torrent lane. The cleanup reservation takes the
    /// public record's place before the registry releases its info hash.
    pub(crate) async fn remove_claimed(
        self: &Arc<Self>,
        id: &TorrentId,
        pending: Option<GraceTask>,
    ) -> Result<(), Problem> {
        let record = {
            let _lane = self.write_lane().await;
            let registry = self.registry()?;
            let record = registry
                .get(id.as_str())
                .ok_or_else(crate::torrents::not_found)?;
            let temporary = self.temporaries.contains(id);
            if !temporary {
                self.store.delete(id).await.map_err(store_failed)?;
            }
            {
                let mut cleanup = self.cleanup();
                cleanup.insert(record.info_hash, Cleanup { temporary });
                self.temporaries.remove(id);
            }
            registry.remove(id.as_str());
            self.inference.retire_torrent(id, self.now());
            self.viewing()?.forget_torrent(id);
            self.forget(id);
            record
        };

        let mut task = tokio::spawn({
            let app = Arc::clone(self);
            async move {
                if let Some(pending) = pending {
                    let _ = pending.await;
                }
                loop {
                    match app.engine.remove(&record.id).await {
                        Ok(()) | Err(EngineError::UnknownTorrent) => {
                            app.cleanup().remove(&record.info_hash);
                            return;
                        }
                        Err(error) => tracing::warn!(
                            error = %torrplay_core::redact::redact(&error.to_string()),
                            torrent_id = %record.id,
                            "torrent cleanup remains pending"
                        ),
                    }
                    if app.shutting_down.load(Ordering::SeqCst) {
                        return;
                    }
                    tokio::time::sleep(RETENTION_INTERVAL).await;
                    if !app.cleaning(&record.info_hash) {
                        return;
                    }
                }
            }
        });
        // DELETE has removed the public record even if private cleanup
        // continues. Capacity and same-hash adds still see the reservation.
        if let Ok(Err(error)) = tokio::time::timeout(LIFECYCLE_WAIT, &mut task).await {
            tracing::error!(%error, "a torrent cleanup task stopped");
        }
        Ok(())
    }

    pub(crate) fn now(&self) -> SystemTime {
        (self.clock)()
    }

    /// Runs with the settings the store held at startup, and gives them to
    /// the engine. Stored values outside the current bounds count as unset,
    /// with a warning, and stay stored until a change replaces them.
    pub fn with_settings(self, stored: StoredSettings) -> Self {
        let explicit = crate::settings::usable(stored.explicit.clone());
        if explicit != stored.explicit {
            tracing::warn!("stored settings outside the current bounds take their defaults");
        }
        let stored = StoredSettings { explicit, ..stored };
        // The engine holds no torrent yet, so it refuses nothing.
        if let Err(error) = self.engine.apply_settings(&stored.explicit.effective()) {
            tracing::error!(%error, "the engine did not apply the stored settings");
        }
        self.set_settings(stored);
        self.apply_additional_trackers();
        self
    }

    /// Runs with the profiles, progress, title progress, temporary torrents'
    /// progress, and dismissals the store held at startup.
    pub fn with_viewing(
        self,
        profiles: Vec<Profile>,
        progress: Vec<StoredProgress>,
        titles: Vec<StoredTitleProgress>,
        temporary_progress: Vec<StoredTemporaryProgress>,
        dismissals: Vec<StoredDismissal>,
    ) -> Self {
        self.load_viewing(profiles, progress, titles, temporary_progress, dismissals);
        self
    }

    fn load_viewing(
        &self,
        profiles: Vec<Profile>,
        progress: Vec<StoredProgress>,
        titles: Vec<StoredTitleProgress>,
        temporary_progress: Vec<StoredTemporaryProgress>,
        dismissals: Vec<StoredDismissal>,
    ) {
        for profile in profiles {
            self.viewing.set_profile(profile);
        }
        for stored in progress {
            self.viewing.set_progress(
                &stored.profile,
                &stored.torrent,
                &stored.file,
                stored.progress,
            );
        }
        for stored in temporary_progress {
            self.viewing.set_temporary_progress(
                &stored.profile,
                stored.info_hash,
                &stored.file,
                stored.progress,
            );
        }
        for stored in titles {
            self.viewing
                .set_title(&stored.profile, stored.key, stored.progress);
        }
        for stored in dismissals {
            self.viewing
                .set_dismissal(&stored.profile, &stored.entry, stored.at);
        }
    }

    /// The profiles, their progress, and their dismissals, once the stored
    /// torrents are restored, as [`registry`](Self::registry) waits for.
    pub(crate) fn viewing(&self) -> Result<&Viewing, Problem> {
        self.registry()?;
        Ok(&self.viewing)
    }

    /// Creates and stores the default profile if no person profile is
    /// stored, so clients that never choose a profile still have one, and
    /// the device profile if it is missing.
    async fn ensure_profiles(&self) {
        let _lane = self.writes.lock().await;
        if self.viewing.people() == 0 {
            self.create_profile(PROFILE_NAME_DEFAULT.to_owned(), ProfileKind::Person)
                .await;
        }
        if self.viewing.device().is_none() {
            // Names are unique, so a person profile may already have it.
            let name = std::iter::once(DEVICE_PROFILE_NAME.to_owned())
                .chain((2..).map(|n| format!("{DEVICE_PROFILE_NAME} {n}")))
                .find(|name| self.viewing.named(name, None).is_none());
            if let Some(name) = name {
                self.create_profile(name, ProfileKind::Device).await;
            }
        }
    }

    async fn create_profile(&self, name: String, kind: ProfileKind) {
        let id = match random_torrent_id_bytes() {
            Ok(bytes) => ProfileId::from_random_bytes(bytes),
            Err(error) => {
                tracing::error!(%error, kind = kind.as_str(), "no random bytes for a profile's ID");
                return;
            }
        };
        let profile = Profile {
            id,
            name,
            kind,
            created_at: std::time::SystemTime::now(),
            avatar: None,
        };
        match self.store.insert_profile(&profile).await {
            Ok(()) => self.viewing.set_profile(profile),
            Err(error) => {
                tracing::error!(%error, kind = kind.as_str(), "a profile could not be stored");
            }
        }
    }

    /// The stored settings.
    pub fn settings(&self) -> StoredSettings {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Gives the engine the DHT switch as the settings and the command line
    /// leave it. [`with_settings`](Self::with_settings) cannot, since it
    /// does not wait; call this before the engine starts.
    pub async fn apply_dht(&self) -> Result<(), EngineError> {
        self.engine
            .set_dht(self.effective_settings().dht_enabled)
            .await
    }

    /// The settings in effect: the stored ones, or their defaults, as the
    /// command line overrides them.
    pub fn effective_settings(&self) -> Settings {
        self.settings()
            .explicit
            .effective()
            .overridden(&self.overrides)
    }

    /// The effective drain period, for shutting down.
    pub fn drain_period(&self) -> Duration {
        self.settings().explicit.effective().drain_period
    }

    pub(crate) fn set_settings(&self, stored: StoredSettings) {
        let effective = stored.explicit.effective();
        let on = effective.dlna_enabled;
        let wanted = MediaServerSetting {
            enabled: on,
            name: stored.explicit.dlna_name().to_owned(),
        };
        *self.settings.lock().unwrap_or_else(PoisonError::into_inner) = stored;
        self.media_server_setting
            .send_if_modified(|setting| std::mem::replace(setting, wanted.clone()) != wanted);
        self.log_level.send_if_modified(|level| {
            std::mem::replace(level, effective.log_level) != effective.log_level
        });
        if !on && let Some(server) = &self.media_server {
            // Turned off, the media server forgets its control points.
            server.subscriptions.clear();
        }
    }

    pub(crate) fn apply_additional_trackers(&self) {
        self.engine
            .set_additional_trackers(&self.settings().explicit.additional_trackers);
    }

    /// Registers the torrents the store held at startup, in creation order,
    /// and adds them to the engine, which must be ready. Until this returns,
    /// `/readyz` answers `503` and torrent operations `engine-unavailable`,
    /// since the records are incomplete. A torrent the engine refuses stays
    /// registered as failed, with the refusal as its failure.
    pub async fn restore(&self, torrents: Vec<StoredTorrent>) -> Result<(), EngineError> {
        for stored in torrents {
            let source = match (&stored.metainfo, &stored.magnet_uri) {
                (Some(bytes), _) => Source::Metainfo(bytes.clone()),
                (None, Some(uri)) => Source::MagnetUri(uri.clone()),
                // The store returns no torrent without either.
                (None, None) => continue,
            };
            let mut refusal = None;
            let mut insufficient_storage = false;
            let metadata = match self.engine.inspect(&source).await {
                Ok(inspection) if inspection.info_hash != stored.info_hash => {
                    refusal = Some(
                        "The stored torrent file does not match the torrent's info hash."
                            .to_owned(),
                    );
                    None
                }
                Ok(inspection) => match inspection
                    .metadata
                    .map(|reported| Metadata::identify(&reported))
                {
                    Some(Ok(metadata)) => Some(Arc::new(metadata)),
                    Some(Err(error)) => {
                        refusal = Some(error.to_string());
                        None
                    }
                    None => None,
                },
                Err(EngineError::Rejected(rejection)) => {
                    refusal = Some(rejection.to_string());
                    None
                }
                Err(error) => return Err(error),
            };
            let desired_state = stored.configuration.desired_state();
            let record = TorrentRecord {
                id: stored.id.clone(),
                info_hash: stored.info_hash,
                created_at: stored.created_at,
                configuration: stored.configuration,
                storage_mode: stored.storage_mode,
                restore_failure: None,
                metadata,
                poster: stored.poster,
            };
            if self.registry.insert(record).is_err() {
                // The store's keys are unique; a second record is skipped.
                tracing::error!(torrent_id = %stored.id, "a stored torrent was registered twice");
                continue;
            }
            if refusal.is_none() {
                // The storage mode in effect: one that a crash kept a
                // transition from reaching is not in effect yet.
                match self
                    .engine
                    .add_in(&stored.id, &source, desired_state, stored.storage_mode)
                    .await
                {
                    Ok(()) => {}
                    Err(EngineError::Rejected(rejection)) => refusal = Some(rejection.to_string()),
                    Err(error @ EngineError::InsufficientStorage { .. }) => {
                        insufficient_storage = true;
                        refusal = Some(error.to_string());
                    }
                    Err(error) => return Err(error),
                }
            }
            if let Some(detail) = refusal {
                tracing::warn!(torrent_id = %stored.id, %detail, "a stored torrent could not be restored");
                let failure = RestoreFailure {
                    failure: Failure { detail },
                    insufficient_storage,
                };
                self.registry
                    .record_restore_failure(stored.id.as_str(), failure)
                    .map_err(|_| EngineError::UnknownTorrent)?;
            }
        }
        self.ensure_profiles().await;
        self.restoring.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Replaces the records with a backup's, as docs/lifecycle.md describes:
    /// the store first, in one transaction, then the records in memory, which
    /// wait for a restore as at startup. The engine's torrents are then
    /// removed, keeping the disk data of the backup's torrents in disk
    /// storage, and the backup's torrents restored, in the background.
    pub(crate) async fn restore_backup(
        self: &Arc<Self>,
        restored: crate::backup::Restored,
        images: ImageReader,
    ) -> Result<(), Problem> {
        let app = Arc::clone(self);
        tokio::spawn(async move { app.commit_restore(restored, images).await })
            .await
            .map_err(|_| Problem::internal())?
    }

    async fn commit_restore(
        self: &Arc<Self>,
        restored: crate::backup::Restored,
        images: ImageReader,
    ) -> Result<(), Problem> {
        let restore = tokio::time::timeout(LIFECYCLE_WAIT, self.restore_gate.clone().write_owned())
            .await
            .map_err(|_| lifecycle_busy())?;
        let _lane = self.write_lane().await;
        // Another restore, or shutdown, may have begun meanwhile.
        self.require_engine()?;
        // New versions differ from every ETag issued before.
        let version = self
            .registry
            .list()
            .iter()
            .map(|record| record.configuration.version())
            .max()
            .unwrap_or(0)
            + 1;
        let torrents = crate::backup::stored_torrents(restored.torrents, version)?;
        let settings = StoredSettings {
            explicit: restored.explicit,
            version: self.settings().version + 1,
        };
        self.store
            .replace(Replacement {
                torrents: torrents.clone(),
                settings: settings.clone(),
                profiles: restored.profiles.clone(),
                progress: restored.progress.clone(),
                titles: restored.titles.clone(),
                temporary_progress: restored.temporary_progress.clone(),
                dismissals: restored.dismissals.clone(),
                images,
            })
            .await
            .map_err(store_failed)?;
        self.restoring.store(true, Ordering::SeqCst);
        {
            // Admission checks the generation under this same registry lock.
            let mut native = self
                .native_playback
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.restore_generation.fetch_add(1, Ordering::SeqCst);
            native.clear();
        }
        self.inference.reset();
        for record in self.registry.list() {
            self.registry.remove(record.id.as_str());
            self.forget(&record.id);
        }
        self.temporaries.clear();
        self.viewing.clear();
        self.load_viewing(
            restored.profiles,
            restored.progress,
            restored.titles,
            restored.temporary_progress,
            restored.dismissals,
        );
        self.set_settings(settings);
        let keep: HashSet<TorrentId> = torrents
            .iter()
            .filter(|torrent| torrent.storage_mode == StorageMode::Disk)
            .map(|torrent| torrent.id.clone())
            .collect();
        let app = Arc::clone(self);
        tokio::spawn(async move {
            let _restore = restore;
            let mut cleanup = tokio::spawn({
                let app = Arc::clone(&app);
                async move {
                    let wait = async {
                        while !app.cleanup().is_empty() {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    };
                    if tokio::time::timeout(LIFECYCLE_WAIT, wait).await.is_err() {
                        return Err(EngineError::Unavailable { retry_after: None });
                    }
                    app.engine.remove_all(&keep).await
                }
            });
            if !matches!(
                tokio::time::timeout(LIFECYCLE_WAIT, &mut cleanup).await,
                Ok(Ok(Ok(())))
            ) {
                app.restore_restart_required.store(true, Ordering::SeqCst);
                tracing::error!("backup committed but torrent teardown did not finish");
                return;
            }
            // The engine holds no torrent now, so it refuses no capacity.
            if let Err(error) = app
                .engine
                .apply_settings(&app.settings().explicit.effective())
            {
                tracing::error!(%error, "the engine did not apply the restored settings");
            }
            if let Err(error) = app.apply_dht().await {
                tracing::error!(%error, "the DHT could not follow the restored settings");
            }
            // The restored trackers belong to the replacement library.
            app.apply_additional_trackers();
            let count = torrents.len();
            match app.restore(torrents).await {
                Ok(()) => {
                    tracing::info!(torrents = count, "a backup was restored");
                    app.resume_transitions();
                }
                Err(error) => {
                    tracing::error!(%error, "the restored torrents could not be added");
                }
            }
        });
        Ok(())
    }

    /// Closes the store after the server has stopped writing.
    pub async fn close_store(&self) -> Result<(), StoreError> {
        let _lane = self.writes.lock().await;
        self.store.close().await
    }

    /// Sets how long a request body may take to arrive, 30 seconds by
    /// default. Streamed responses have no such deadline.
    pub fn with_body_timeout(mut self, timeout: Duration) -> Self {
        self.body_timeout = timeout;
        self
    }

    pub(crate) fn body_timeout(&self) -> Duration {
        self.body_timeout
    }

    /// Starts shutting down: `/readyz` answers `503`, and requests that
    /// change state or start streams answer `engine-unavailable`, while
    /// other reads are still served. Draining streams and stopping the
    /// engine are the caller's.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub(crate) fn engine(&self) -> &E {
        &self.engine
    }

    /// The registry, once the stored torrents are restored: until then,
    /// `engine-unavailable`.
    pub(crate) fn registry(&self) -> Result<&Registry, Problem> {
        if self.restoring.load(Ordering::SeqCst) {
            let detail = if self.restore_restart_required.load(Ordering::SeqCst) {
                "The backup committed, but torrent cleanup could not be confirmed. Restart the application."
            } else {
                "The stored torrents are being restored."
            };
            return Err(Problem::engine_unavailable(detail, None));
        }
        Ok(&self.registry)
    }

    /// The store the server writes through to.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Takes the write lane; see the [module documentation](self).
    pub(crate) async fn write_lane(&self) -> LaneGuard<'_, ()> {
        self.writes.lock().await
    }

    /// Once admitted to the write lane, finish both the store and registry
    /// updates even if the request is canceled. Closing the store also takes
    /// this lane, so shutdown waits for the write.
    pub(crate) async fn complete_write<T, F>(
        self: &Arc<Self>,
        write: impl FnOnce(Arc<Self>, OwnedMutexGuard<()>) -> F + Send,
    ) -> Result<T, Problem>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, Problem>> + Send + 'static,
    {
        let lane = Arc::clone(&self.writes).lock_owned().await;
        self.require_running()?;
        tokio::spawn(write(Arc::clone(self), lane).in_current_span())
            .await
            .map_err(|error| {
                tracing::error!(%error, "a write task did not finish");
                Problem::internal()
            })?
    }

    /// Takes the lane of backups being written.
    pub(crate) async fn backup_lane(&self) -> LaneGuard<'_, ()> {
        self.backup_writes.lock().await
    }

    /// The data directory, which holds the database.
    pub(crate) fn data_directory(&self) -> PathBuf {
        self.store
            .path()
            .parent()
            .map_or_else(PathBuf::new, std::path::Path::to_path_buf)
    }

    /// The data directory's free space, if it can be learned.
    pub(crate) fn data_free_bytes(&self) -> Option<u64> {
        let free = self
            .data_free_bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match free {
            Some(free) => Some(free()),
            None => fs4::available_space(self.data_directory()).ok(),
        }
    }

    /// Reports the data directory's free space from `free` instead of its
    /// filesystem, or from the filesystem again, for tests.
    pub fn set_data_free_bytes(&self, free: Option<FreeBytes>) {
        *self
            .data_free_bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = free;
    }

    /// Fails with `engine-unavailable` once shutdown began, for changes that
    /// need only the application's own records and the store.
    pub(crate) fn require_running(&self) -> Result<(), Problem> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(Problem::engine_unavailable(
                "The application is shutting down.",
                None,
            ));
        }
        Ok(())
    }

    /// Fails with `engine-unavailable` unless the engine can serve requests
    /// that change its state or start streams.
    pub(crate) fn require_engine(&self) -> Result<(), Problem> {
        self.require_running()?;
        self.require_engine_ready()
    }

    /// Fails with `engine-unavailable` unless the engine can serve requests
    /// that read its state, which shutdown leaves served.
    pub(crate) fn require_engine_ready(&self) -> Result<(), Problem> {
        if self.restoring.load(Ordering::SeqCst) {
            let detail = if self.restore_restart_required.load(Ordering::SeqCst) {
                "The backup committed, but torrent cleanup could not be confirmed. Restart the application."
            } else {
                "The stored torrents are being restored."
            };
            return Err(Problem::engine_unavailable(detail, None));
        }
        match self.engine.readiness() {
            Readiness::Ready => Ok(()),
            Readiness::Unavailable { retry_after } => Err(Problem::engine_unavailable(
                "The torrent engine is not ready.",
                retry_after,
            )),
        }
    }

    /// Returns the registered torrent `id` with what the engine reports
    /// about it now. Metadata the engine retrieved is validated and recorded;
    /// metadata that cannot be served fails the torrent. While the engine is
    /// unavailable, or does not hold the torrent yet, the last observation
    /// stands.
    pub(crate) async fn observe(&self, record: TorrentRecord) -> Result<TorrentView, Problem> {
        let mut record = record;
        let generation = self.restore_generation.load(Ordering::SeqCst);
        if !self.temporaries.in_grace(&record.id)
            && self.lifecycle().is_ok()
            && !self.restoring.load(Ordering::SeqCst)
        {
            let status = self.engine.status(&record.id).await;
            if let Ok(_gate) = self.lifecycle()
                && generation == self.restore_generation.load(Ordering::SeqCst)
                && !self.temporaries.in_grace(&record.id)
                && self
                    .registry
                    .get(record.id.as_str())
                    .is_some_and(|current| {
                        current.created_at == record.created_at
                            && current.info_hash == record.info_hash
                            && current.configuration.version() == record.configuration.version()
                    })
            {
                match status {
                    Ok(status) => {
                        let mut metadata_failure = None;
                        if record.metadata.is_none()
                            && let Some(reported) = status.metadata
                        {
                            match Metadata::identify(&reported) {
                                Ok(metadata) => {
                                    let metadata = Arc::new(metadata);
                                    if self.record_metadata(&record.id, &metadata).await? {
                                        record.metadata = self
                                            .registry
                                            .get(record.id.as_str())
                                            .and_then(|current| current.metadata)
                                            .or(Some(metadata));
                                    }
                                }
                                Err(error) => {
                                    metadata_failure = Some(Failure {
                                        detail: error.to_string(),
                                    });
                                }
                            }
                        }
                        // A torrent deleted meanwhile must not be observed again.
                        // Deletion unregisters before it forgets, and this checks the
                        // registry under the observations lock, so either the check
                        // fails or the forgetting follows the update. The registry's
                        // lock is only ever taken inside this one, never around it.
                        let mut observations = self.observations();
                        if self.registry.get(record.id.as_str()).is_some() {
                            let observation =
                                observations.torrents.entry(record.id.clone()).or_default();
                            observation.engine_failure = status.failure;
                            if metadata_failure.is_some() {
                                observation.metadata_failure = metadata_failure;
                            }
                        }
                    }
                    Err(EngineError::Unavailable { .. } | EngineError::UnknownTorrent) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let observation = self
            .observations()
            .torrents
            .get(&record.id)
            .cloned()
            .unwrap_or_default();
        let failure = record
            .restore_failure
            .as_ref()
            .map(|refusal| refusal.failure.clone())
            .or(observation.promotion_failure)
            .or(observation.metadata_failure)
            .or(observation.engine_failure);
        Ok(TorrentView {
            in_grace: self.temporaries.in_grace(&record.id),
            record,
            failure,
            transition: observation.transition,
            storage_failure: observation.storage_failure,
        })
    }

    /// Stores the torrent file of metadata the engine retrieved, then records
    /// the metadata. Returns whether it was recorded: not while the engine
    /// has no torrent file to give, nor for a torrent deleted meanwhile, nor
    /// when the store fails, which a later observation retries rather than
    /// failing the read that observed it.
    async fn record_metadata(
        &self,
        id: &TorrentId,
        metadata: &Arc<Metadata>,
    ) -> Result<bool, Problem> {
        let metainfo = match self.engine.metainfo(id).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) | Err(EngineError::Unavailable { .. } | EngineError::UnknownTorrent) => {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        let _lane = self.write_lane().await;
        if self
            .registry
            .get(id.as_str())
            .is_none_or(|current| current.metadata.is_some())
        {
            return Ok(false);
        }
        // A temporary torrent keeps it in memory, to be stored if it is
        // persisted.
        if !self.temporaries.record_metainfo(id, metainfo.clone())
            && let Err(error) = self.store.set_metainfo(id, metainfo).await
        {
            tracing::error!(%error, torrent_id = %id, "retrieved metadata could not be stored");
            return Ok(false);
        }
        Ok(self
            .registry
            .record_metadata(id.as_str(), Arc::clone(metadata))
            .unwrap_or(false))
    }

    /// Clears server-recorded failures after a successful restart.
    pub(crate) fn clear_start_failure(&self, id: &TorrentId) {
        if let Some(observation) = self.observations().torrents.get_mut(id) {
            observation.metadata_failure = None;
            observation.promotion_failure = None;
        }
    }

    pub(crate) fn promotion_failed(&self, id: &TorrentId) -> bool {
        self.observations()
            .torrents
            .get(id)
            .is_some_and(|observation| observation.promotion_failure.is_some())
    }

    /// Whether torrent `id` has a storage mode transition in progress.
    pub(crate) fn in_transition(&self, id: &TorrentId) -> bool {
        self.observations()
            .torrents
            .get(id)
            .is_some_and(|observation| observation.transition.is_some())
    }

    /// Runs torrent `id`'s transition to `target` in the background, the
    /// configuration already stored, and records its outcome: the storage
    /// mode in effect when it completes; the configuration returned to the
    /// storage mode in effect, and `storage_failure`, when it fails.
    /// Shutdown leaves an interrupted target pending for the next start.
    pub(crate) fn start_transition(self: &Arc<Self>, id: TorrentId, target: StorageMode) {
        {
            let mut observations = self.observations();
            let observation = observations.torrents.entry(id.clone()).or_default();
            if observation.promotion_failure.is_some() {
                return;
            }
            observation.transition = Some(target);
            observation.storage_failure = None;
        }
        let app = Arc::clone(self);
        let generation = self.restore_generation.load(Ordering::SeqCst);
        tokio::spawn(async move {
            let _gate = app.restore_gate.clone().read_owned().await;
            if generation != app.restore_generation.load(Ordering::SeqCst)
                || app.require_engine().is_err()
            {
                return;
            }
            if app.registry.get(id.as_str()).is_none() {
                return;
            }
            let result = app.engine.change_storage_mode(&id, target).await;
            let _lane = app.write_lane().await;
            let failure = match result {
                Ok(()) => {
                    if let Err(error) = app.store.set_storage_mode(&id, target).await {
                        // The next start runs the transition again.
                        tracing::error!(%error, torrent_id = %id, "a completed transition could not be stored");
                    }
                    let _ = app.registry.set_storage_mode(id.as_str(), target);
                    None
                }
                // Shutting down fails a transition too, which is an
                // interruption the next start finishes, not a failure.
                Err(EngineError::TransitionFailed { detail })
                    if !app.shutting_down.load(Ordering::SeqCst) =>
                {
                    app.revert_storage_mode(&id).await;
                    Some((target, detail))
                }
                Err(error) => {
                    tracing::warn!(%error, torrent_id = %id, "a storage mode transition was interrupted");
                    None
                }
            };
            if let Some(observation) = app.observations().torrents.get_mut(&id) {
                observation.transition = None;
                observation.storage_failure = failure;
            }
        });
    }

    /// Runs again the transitions a crash or a shutdown interrupted: those of
    /// torrents whose configured storage mode is not the one in effect. Call
    /// it once the stored torrents are restored.
    pub fn resume_transitions(self: &Arc<Self>) {
        for record in self.registry.list() {
            let target = record.configuration.storage_mode();
            if target != record.storage_mode && record.restore_failure.is_none() {
                tracing::info!(torrent_id = %record.id, target = target.as_str(), "resuming a storage mode transition");
                self.start_transition(record.id, target);
            }
        }
    }

    /// Records that this run shut down cleanly, once the engine has stopped
    /// and flushed disk torrents' data.
    pub async fn record_clean_shutdown(&self) -> Result<(), StoreError> {
        let _lane = self.writes.lock().await;
        self.store.record_clean_shutdown().await
    }

    pub(crate) async fn failed_promotion(
        &self,
        id: &TorrentId,
        target: Option<StorageMode>,
        error: EngineError,
    ) {
        tracing::warn!(
            torrent_id = %id,
            error = %torrplay_core::redact::redact(&error.to_string()),
            "a promoted torrent could not apply its desired state"
        );
        let detail = "The engine could not start the promoted torrent.".to_owned();
        let _lane = self.write_lane().await;
        if target.is_some() {
            self.revert_storage_mode(id).await;
        }
        let mut observations = self.observations();
        let observation = observations.torrents.entry(id.clone()).or_default();
        observation.promotion_failure = Some(Failure {
            detail: detail.clone(),
        });
        observation.storage_failure = target.map(|target| (target, detail));
    }

    /// Returns torrent `id`'s configured storage mode to the one in effect,
    /// after a failed transition, under the write lane.
    async fn revert_storage_mode(&self, id: &TorrentId) {
        let Some(record) = self.registry.get(id.as_str()) else {
            return;
        };
        let mut configuration = record.configuration;
        if !configuration.set_storage_mode(record.storage_mode) {
            return;
        }
        if let Err(error) = self.store.set_configuration(id, &configuration).await {
            // The next start runs the transition again.
            tracing::error!(%error, torrent_id = %id, "a failed transition's configuration could not be reverted");
            return;
        }
        let _ = self.registry.set_configuration(id.as_str(), configuration);
    }

    /// Forgets a deleted torrent.
    pub(crate) fn forget(&self, id: &TorrentId) {
        let mut observations = self.observations();
        observations.torrents.remove(id);
        observations.pending_rollbacks.remove(id);
    }

    /// Returns the piece cache's statistics, or the last ones while the
    /// engine is unavailable.
    pub(crate) async fn cache_statistics(&self) -> Result<CacheStatistics, Problem> {
        match self.engine.cache_statistics().await {
            Ok(statistics) => {
                self.observations().cache_statistics = statistics;
                Ok(statistics)
            }
            Err(EngineError::Unavailable { .. }) => Ok(self.observations().cache_statistics),
            Err(error) => Err(error.into()),
        }
    }

    /// Locks the observations. Updates leave them consistent before any
    /// point that can panic, so a poisoned lock's state is still usable.
    fn observations(&self) -> MutexGuard<'_, Observations> {
        self.observations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Holds the lifecycle claim until the reader or preload is published. A
/// rejected or canceled request settles its provisional resume first.
pub(crate) struct Playback<E: Engine> {
    app: Arc<App<E>>,
    id: TorrentId,
    guard: Option<(OwnedRwLockReadGuard<()>, OwnedMutexGuard<()>)>,
    grace: bool,
    pending: Option<GraceTask>,
    failed: bool,
}

impl<E: Engine> Playback<E> {
    pub(crate) fn admit_stream(mut self) -> Option<Activity> {
        let activity = self.app.temporaries.activity(&self.id, &self.app.clock);
        self.admit();
        activity
    }

    pub(crate) fn admit_preload(mut self) {
        self.app.temporaries.touch(&self.id, self.app.now());
        self.admit();
    }

    fn admit(&mut self) {
        if self.grace {
            self.app.temporaries.set_grace(&self.id, None);
            self.grace = false;
        }
    }
}

impl<E: Engine> Drop for Playback<E> {
    fn drop(&mut self) {
        if !self.grace {
            return;
        }
        let claims = self.guard.take();
        let (app, id, failed, pending) = (
            Arc::clone(&self.app),
            self.id.clone(),
            self.failed,
            self.pending.take(),
        );
        tokio::spawn(async move {
            let _claims = claims;
            let mut unfinished = pending;
            let ready = if let Some(task) = unfinished.as_mut() {
                match tokio::time::timeout(LIFECYCLE_WAIT, task).await {
                    Ok(result) => {
                        unfinished = None;
                        matches!(result, Ok(Ok(())))
                    }
                    Err(_) => false,
                }
            } else {
                !failed
            };
            if ready {
                let engine = Arc::clone(&app.engine);
                let torrent = id.clone();
                let mut pause = tokio::spawn(async move { engine.pause_for_grace(&torrent).await });
                match tokio::time::timeout(LIFECYCLE_WAIT, &mut pause).await {
                    Ok(Ok(Ok(()))) => return,
                    Err(_) => unfinished = Some(pause),
                    Ok(_) => {}
                }
            }
            if let Err(problem) = app.remove_claimed(&id, unfinished).await {
                tracing::warn!(torrent_id = %id, problem = problem.detail(), "provisional playback could not be removed");
            }
        });
    }
}

/// Maps a failed store write to `internal-error`, logging its cause.
pub(crate) fn store_failed(error: StoreError) -> Problem {
    tracing::error!(%error, "a change could not be stored");
    Problem::internal()
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Waker};

    use axum::body::Body;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, HeaderValue, Method, header};
    use torrplay_core::fake::FakeEngine;

    use super::*;

    async fn unopened_disk_torrent() -> (tempfile::TempDir, Arc<App<FakeEngine>>, TorrentId) {
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let engine = Arc::new(FakeEngine::with_catalog());
        engine.set_disk_free_bytes(1);
        let fixture = torrplay_fixtures::catalog::single_small().metainfo();
        let id = TorrentId::from_random_bytes([7; 16]);
        let disk = torrplay_store::StoredTorrent {
            id: id.clone(),
            info_hash: InfoHashV1::from_bytes(fixture.info_hash),
            created_at: SystemTime::now(),
            configuration: torrplay_core::lifecycle::Configuration::new(DesiredState::Started)
                .with_storage_mode(StorageMode::Disk),
            storage_mode: StorageMode::Disk,
            metainfo: Some(fixture.bytes),
            magnet_uri: None,
            poster: None,
        };
        store.insert(disk.clone()).await.unwrap();
        let app = Arc::new(App::new(engine, store));
        app.restore(vec![disk]).await.unwrap();
        (directory, app, id)
    }

    async fn switch_to_memory(
        app: &Arc<App<FakeEngine>>,
        id: &TorrentId,
    ) -> Result<axum::response::Response, Problem> {
        let record = app.registry().unwrap().get(id.as_str()).unwrap();
        let tag = crate::representation::configuration_etag(&record.configuration);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/merge-patch+json"),
        );
        headers.insert(header::IF_MATCH, tag.to_string().parse().unwrap());
        crate::torrents::update_configuration(
            State(Arc::clone(app)),
            Path(id.as_str().to_owned()),
            headers,
            Body::from(r#"{"storage_mode":"memory"}"#),
        )
        .await
    }

    #[tokio::test]
    async fn a_stale_rollback_sweep_keeps_the_successful_replacement() {
        let (_directory, app, id) = unopened_disk_torrent().await;
        app.store().fail_writes(true);
        app.engine().fail_removal(true);
        assert!(switch_to_memory(&app, &id).await.is_err());

        // The sweep collected its candidates but has not claimed the torrent lane.
        let pending = app.observations().pending_rollbacks.clone();
        assert!(pending.contains(&id));
        app.store().fail_writes(false);
        app.engine().fail_removal(false);
        let response = switch_to_memory(&app, &id).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        app.retry_memory_rollbacks(pending).await;
        app.close_store().await.unwrap();

        assert_eq!(app.engine().storage_mode(&id), Some(StorageMode::Memory));
        assert_eq!(app.engine().desired_state(&id), Some(DesiredState::Started));
    }

    #[tokio::test]
    async fn a_read_spanning_recovery_keeps_the_disk_failure_with_its_snapshot() {
        let (_directory, app, id) = unopened_disk_torrent().await;
        let snapshot = app.registry().unwrap().get(id.as_str()).unwrap();
        let _response = switch_to_memory(&app, &id).await.unwrap();
        let before = app.observe(snapshot).await.unwrap();
        let after = app
            .observe(app.registry().unwrap().get(id.as_str()).unwrap())
            .await
            .unwrap();
        app.close_store().await.unwrap();
        assert_eq!(before.record.storage_mode, StorageMode::Disk);
        assert_eq!(before.observed_state(), ObservedState::Failed);
        assert_eq!(after.record.storage_mode, StorageMode::Memory);
        assert!(after.failure.is_none());
    }

    #[tokio::test]
    async fn an_idle_temporary_progress_sweep_does_not_acquire_the_write_lane() {
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let app = App::new(Arc::new(FakeEngine::with_catalog()), store);
        let lane = app.write_lane().await;
        let retention = Duration::from_secs(60);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(120);
        tokio::time::timeout(
            Duration::from_secs(2),
            app.expire_temporary_progress(now, retention),
        )
        .await
        .expect("an idle check must finish while the write lane is held");
        drop(lane);
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn canceled_queued_title_writes_release_the_restore_claim() {
        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::with_catalog()), store).with_viewing(
                contents.profiles,
                contents.progress,
                contents.titles,
                contents.temporary_progress,
                contents.dismissals,
            ),
        );
        app.restore(contents.torrents).await.unwrap();
        let profile = app
            .viewing()
            .unwrap()
            .profiles()
            .into_iter()
            .find(|profile| profile.kind == ProfileKind::Person)
            .unwrap()
            .id;
        let key = "tmdb-movie-603";
        let ids = || {
            (
                profile.to_string(),
                key.to_owned(),
                "a".repeat(40),
                "fil_aaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            )
        };
        let observed =
            crate::titles::get_estimate(State(Arc::clone(&app)), Path(ids()), HeaderMap::new())
                .await
                .unwrap();

        for method in [Method::PUT, Method::POST] {
            let lane = app.write_lane().await;
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            let body =
                Body::from(r#"{"position_seconds":20,"duration_seconds":100,"viewed":false}"#);
            let mut request = Box::pin(async {
                if method == Method::PUT {
                    crate::titles::set(
                        State(Arc::clone(&app)),
                        Path((profile.to_string(), key.to_owned())),
                        headers,
                        body,
                    )
                    .await
                } else {
                    headers.insert(header::IF_MATCH, observed.headers()[header::ETAG].clone());
                    crate::titles::save_estimate(
                        State(Arc::clone(&app)),
                        Path(ids()),
                        headers,
                        body,
                    )
                    .await
                }
            });

            assert!(
                request
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending(),
                "{method}"
            );
            assert!(
                app.restore_gate.try_write().is_err(),
                "{method} reached write admission"
            );
            drop(request);

            // A canceled request waiting for admission has no work left that
            // must finish before a backup restore.
            assert!(
                app.restore_gate.try_write().is_ok(),
                "{method} retained its restore claim after cancellation"
            );
            drop(lane);
            assert!(app.viewing().unwrap().title(&profile, key).is_none());
        }
        app.close_store().await.unwrap();
    }
}
