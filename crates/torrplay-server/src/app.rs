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

use crate::inference::{Due, EngineSource, INDEX_TIMEOUT, Inference, PendingIndex};
use crate::problem::Problem;
use crate::retention::{Activity, Grace, Lanes};

/// Interval between retention sweeps and cleanup retries.
const RETENTION_INTERVAL: Duration = Duration::from_secs(10);
pub(crate) const LIFECYCLE_WAIT_MAX: Duration = Duration::from_secs(5);

pub(crate) fn lifecycle_busy() -> Problem {
    Problem::engine_unavailable("The torrent lifecycle operation is still settling.", None)
}

/// Detached archive requests retain their listener identity across waits.
/// Only a live listener can start disruptive work on the shared library.
pub(crate) fn require_active_archive_owner() -> Result<(), Problem> {
    if torrplay_core::engine::TransferOwner::current().is_some_and(|owner| owner.retired()) {
        return Err(lifecycle_busy());
    }
    Ok(())
}

mod idle;
#[cfg(test)]
mod idle_preload_tests;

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
    backup_writes: Arc<tokio::sync::Mutex<()>>,
    torrent_upload: Arc<tokio::sync::Mutex<()>>,
    restore_gate: Arc<RwLock<()>>,
    restore_generation: AtomicU64,
    pub(crate) library_streams: Mutex<tokio_util::sync::CancellationToken>,
    disk_changes: tokio::sync::Notify,
    // Subscribers own internal reads, never a restore lock. The writer
    // cancels and drains them before replacing the library.
    cancel_indexes: watch::Sender<()>,
    restore_restart_required: AtomicBool,
    torrent_lanes: Lanes<TorrentId>,
    pub(crate) add_lanes: Lanes<InfoHashV1>,
    pub(crate) temporary_adds: Arc<tokio::sync::Mutex<()>>,
    pub(crate) mobile_label_growth: tokio::sync::Mutex<()>,
    cleanup: Mutex<HashMap<InfoHashV1, Cleanup>>,
    /// Reports the data directory's free space instead of its filesystem,
    /// for tests.
    data_free_bytes: Mutex<Option<FreeBytes>>,
    body_timeout: Duration,
    observations: Mutex<Observations>,
    idle: idle::Admission,
    /// The stored settings, changed under the write lane after the store.
    settings: Mutex<StoredSettings>,
    /// Set until [`App::restore`] has registered the stored torrents.
    restoring: AtomicBool,
    shutting_down: AtomicBool,
    credentials: Credentials,
    /// Serializes changes to the credentials and password checks, so one
    /// password is hashed at a time.
    credential_writes: tokio::sync::Mutex<()>,
    limiter: Mutex<AttemptLimiter>,
    allowed_hosts: AllowedHosts,
    clock: Clock,
    pub(crate) estimate_revisions: Mutex<crate::titles::EstimateRevisions>,
    pub(crate) platform: crate::Platform,
    pub(crate) discovery: crate::discovery::Supervisor,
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
    cursor: u64,
    /// Memory registrations awaiting removal after an uncommitted switch.
    pending_rollbacks: HashSet<TorrentId>,
    torrents: HashMap<TorrentId, Observation>,
    cache_statistics: CacheStatistics,
}

#[derive(Debug, Default)]
struct Observation {
    idle_since: Option<tokio::time::Instant>,
    // A previous metadata failure can remain visible through a transient
    // resume error. Waiters need the outcome of the attempt they joined.
    activation_failure: Option<(u64, crate::problem::ProblemType)>,
    index_claim: Arc<()>,
    staging: std::sync::Weak<()>,
    rollback: Option<DesiredState>,
    metadata_poll: MetadataBackoff,
    metadata_write: MetadataBackoff,
    writing_metainfo: std::sync::Weak<()>,
    /// The failure the engine last reported.
    engine_failure: Option<Failure>,
    /// Why retrieved metadata cannot be served. Pausing and starting the
    /// torrent clears it.
    metadata_failure: Option<Failure>,
    /// The engine could not apply the committed desired state.
    desired_state_failure: Option<Failure>,
    /// The target of the storage mode transition in progress.
    transition: Option<StorageMode>,
    /// The target of the last failed transition and why it failed, until
    /// the next change of storage mode.
    storage_failure: Option<(StorageMode, String)>,
}

// A read must not clone the index claim or participate in admission.
#[derive(Default)]
struct RegistrationView {
    failure: Option<Failure>,
    transition: Option<StorageMode>,
    storage_failure: Option<(StorageMode, String)>,
}

#[derive(Debug, Default)]
struct MetadataBackoff {
    next: Option<tokio::time::Instant>,
    retry_count: u32,
}

impl MetadataBackoff {
    fn pending(&self, now: tokio::time::Instant) -> bool {
        self.next.is_some_and(|due| due > now)
    }

    fn defer(&mut self, now: tokio::time::Instant) {
        self.retry_count = (self.retry_count + 1).min(4);
        self.next = Some(now + Duration::from_secs(5 << self.retry_count));
    }
}

impl Observation {
    fn view(&self) -> RegistrationView {
        RegistrationView {
            failure: self
                .desired_state_failure
                .as_ref()
                .or(self.metadata_failure.as_ref())
                .or(self.engine_failure.as_ref())
                .cloned(),
            transition: self.transition,
            storage_failure: self.storage_failure.clone(),
        }
    }
}

/// A torrent as the API presents it: its record and its effective failure.
#[derive(Clone, Debug)]
pub(crate) struct TorrentView {
    pub(crate) record: TorrentRecord,
    pub(crate) failure: Option<Failure>,
    pub(crate) in_grace: bool,
    pub(crate) idle: bool,
    pub(crate) transition: Option<StorageMode>,
    pub(crate) storage_failure: Option<(StorageMode, String)>,
}

impl TorrentView {
    pub(crate) fn observed_state(&self) -> ObservedState {
        if self.in_grace && self.failure.is_none() {
            return ObservedState::InGrace;
        }
        if self.idle
            && self.failure.is_none()
            && self.record.configuration.desired_state() == DesiredState::Started
        {
            return ObservedState::Idle;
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
            idle: idle::Admission::default(),
            registry,
            viewing: Viewing::default(),
            store,
            writes: Arc::new(tokio::sync::Mutex::new(())),
            backup_writes: Arc::default(),
            torrent_upload: Arc::default(),
            restore_gate: Arc::default(),
            restore_generation: AtomicU64::new(0),
            library_streams: Mutex::default(),
            disk_changes: Default::default(),
            cancel_indexes: watch::Sender::new(()),
            restore_restart_required: AtomicBool::new(false),
            torrent_lanes: Lanes::default(),
            add_lanes: Lanes::default(),
            temporary_adds: Arc::default(),
            mobile_label_growth: Default::default(),
            cleanup: Mutex::default(),
            data_free_bytes: Mutex::new(None),
            body_timeout: BODY_TIMEOUT_DEFAULT,
            observations: Mutex::new(Observations::default()),
            settings: Mutex::new(StoredSettings::default()),
            restoring: AtomicBool::new(true),
            shutting_down: AtomicBool::new(false),
            credentials: Credentials::empty(),
            credential_writes: tokio::sync::Mutex::new(()),
            limiter: Mutex::new(AttemptLimiter::default()),
            allowed_hosts: AllowedHosts::default(),
            clock: Arc::new(SystemTime::now),
            estimate_revisions: Mutex::default(),
            platform: Default::default(),
            discovery: Default::default(),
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
        &self.run.telemetry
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

    /// Match the sign-in state shown during local listener confirmation.
    pub fn permits_listener_setup(&self, bearer: Option<&str>) -> bool {
        if !self.authentication_enabled() {
            return bearer.is_none();
        }
        bearer.is_some_and(|secret| {
            self.credentials.access_token_scope(secret, self.now())
                == Some(torrplay_core::credentials::Scope::Api)
        })
    }

    /// Revalidate existing private media grants after credential revocation.
    pub fn media_credential_valid(&self, bearer: Option<&str>) -> bool {
        if !self.authentication_enabled() {
            return bearer.is_none();
        }
        bearer.is_some_and(|secret| self.credentials.has_access_token(secret, self.now()))
    }

    pub(crate) fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// Takes the lane of credential changes and password checks.
    pub(crate) async fn credential_lane(&self) -> LaneGuard<'_, ()> {
        self.credential_writes.lock().await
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
        let generation = self.restore_generation();
        let pending_indexes = {
            let Ok(_gate) = self.mutation(generation) else {
                return;
            };
            self.inference.pending_indexes()
        };
        for pending in pending_indexes {
            let (_claim, mut cancel) = {
                let Ok(_gate) = self.mutation(generation) else {
                    return;
                };
                let Some(claim) = self.claim_index(&pending.key.0) else {
                    continue;
                };
                (claim, self.cancel_indexes.subscribe())
            };
            let Some(mut retired) = self.inference.start_index(&pending) else {
                continue;
            };
            let result = tokio::select! {
                biased;
                _ = cancel.changed() => return,
                _ = retired.changed() => continue,
                result = self.read_seek_index(&pending) => result,
            };
            drop(retired);
            let Ok(_gate) = self.mutation(generation) else {
                return;
            };
            if let Ok(index) = result {
                self.inference.publish_index(pending, index);
            }
        }
        let Ok(_gate) = self.mutation(generation) else {
            return;
        };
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
        let mut source = EngineSource::new(&*self.engine, &self.inference, pending);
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
        tokio::time::timeout(LIFECYCLE_WAIT_MAX, self.torrent_lanes.lane(id).lock_owned())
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
        self.expire_temporary_progress(now, settings.temporary_torrent_progress_retention)
            .await;
        drop(gate);
        let mut candidates: HashSet<_> = self
            .temporaries
            .expired(now, settings.temporary_torrent_idle_timeout)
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
            let expired =
                self.temporaries
                    .is_expired(&id, now, settings.temporary_torrent_idle_timeout);
            if !expired && !self.temporaries.in_grace(&id) {
                continue;
            }
            let app = Arc::clone(self);
            let task = tokio::spawn(async move {
                let (_gate, _lane) = (gate, lane);
                app.settle_idle(&id, settings.temporary_torrent_grace, expired)
                    .await
            });
            if let Err(error) = task.await {
                tracing::error!(%error, "a temporary torrent lifecycle task stopped");
            }
        }
    }

    async fn settle_idle(self: &Arc<Self>, id: &TorrentId, duration: Duration, expired: bool) {
        if self.temporaries.in_grace(id) && !expired {
            let status = tokio::time::timeout(LIFECYCLE_WAIT_MAX, self.engine.status(id)).await;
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
                tokio::time::timeout(LIFECYCLE_WAIT_MAX, prepared).await,
                Ok(Ok(true))
            ) {
                let started = self.now();
                self.inference.discard_pending_indexes(id);
                let engine = Arc::clone(&self.engine);
                let torrent = id.clone();
                let mut pause = tokio::spawn(async move { engine.pause_for_grace(&torrent).await });
                match tokio::time::timeout(LIFECYCLE_WAIT_MAX, &mut pause).await {
                    Ok(Ok(Ok(()))) => {
                        if let Ok(Ok(statistics)) = tokio::time::timeout(
                            LIFECYCLE_WAIT_MAX,
                            self.engine.torrent_statistics(id),
                        )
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
        let (lane, slot) = self.activation_lane(id).await?;
        self.require_engine()?;
        let record = self
            .registry()?
            .get(id.as_str())
            .ok_or_else(crate::torrents::not_found)?;
        if record.configuration.desired_state() == DesiredState::Paused {
            return Err(EngineError::NotStarted.into());
        }
        if self.pending_stage_rollback(id).is_some() {
            return Err(lifecycle_busy());
        }
        let deferred = self.engine.is_deferred(id);
        if deferred
            && (self.engine.memory_cleanup_pending(id)
                || self.observe(record).await?.failure.is_some())
        {
            return Err(EngineError::NotStarted.into());
        }
        validate()?;
        let (gate, lane) = if deferred {
            self.activate_claimed(id, DesiredState::Started, gate, lane, slot)
                .await?
        } else {
            (gate, lane)
        };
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
            let task = playback
                .pending
                .insert(crate::request_task::spawn(async move {
                    engine.resume_from_grace(&torrent).await
                }));
            let result = tokio::time::timeout(LIFECYCLE_WAIT_MAX, task)
                .await
                .map_err(|_| lifecycle_busy())?;
            playback.pending = None;
            if !matches!(result, Ok(Ok(()))) {
                playback.failed = true;
                return Err(lifecycle_busy());
            }
        }
        self.require_engine()?;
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
            let mut idle_sweep = tokio::task::JoinSet::new();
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
                    // A slow session removal must not delay temporary expiry.
                    if let Some(Err(error)) = idle_sweep.try_join_next() {
                        tracing::error!(%error, "idle sweep stopped");
                    }
                    if idle_sweep.is_empty() {
                        idle_sweep.spawn(async move {
                            app.release_idle(tokio::time::Instant::now()).await;
                        });
                    }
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
        crate::request_task::spawn(async move {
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
        if let Ok(Err(error)) = tokio::time::timeout(LIFECYCLE_WAIT_MAX, &mut task).await {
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
    pub fn shutdown_drain(&self) -> Duration {
        self.settings().explicit.effective().shutdown_drain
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
        if !on
            && !self.platform.is_android()
            && let Some(server) = &self.media_server
        {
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
            let configured_storage = stored.configuration.storage_mode();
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
                let restored = if stored.storage_mode == StorageMode::Memory
                    && configured_storage == StorageMode::Memory
                    && desired_state == DesiredState::Started
                    && stored.metainfo.is_some()
                {
                    self.engine.defer_memory(&stored.id, &source).await
                } else {
                    self.engine
                        .restore_in(&stored.id, &source, desired_state, stored.storage_mode)
                        .await
                };
                match restored {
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
        admission: Option<crate::backup::RestoreAdmission>,
    ) -> Result<(), Problem> {
        let app = Arc::clone(self);
        crate::request_task::spawn(
            async move { app.commit_restore(restored, images, admission).await },
        )
        .await
        .map_err(|_| Problem::internal())?
    }

    pub(crate) fn restore_versions(&self) -> (u64, u64) {
        // New versions differ from every ETag issued before.
        let version = self
            .registry
            .list()
            .iter()
            .map(|record| record.configuration.version())
            .max()
            .unwrap_or(0)
            + 1;
        (version, self.settings().version + 1)
    }

    async fn commit_restore(
        self: &Arc<Self>,
        restored: crate::backup::Restored,
        images: ImageReader,
        admission: Option<crate::backup::RestoreAdmission>,
    ) -> Result<(), Problem> {
        require_active_archive_owner()?;
        let restore =
            tokio::time::timeout(LIFECYCLE_WAIT_MAX, self.restore_gate.clone().write_owned())
                .await
                .map_err(|_| lifecycle_busy())?;
        require_active_archive_owner()?;
        // No new index can subscribe under the exclusive restore guard.
        // An in-flight range must drop its reader before IDs can be reused.
        self.cancel_indexes.send_replace(());
        tokio::time::timeout(LIFECYCLE_WAIT_MAX, self.cancel_indexes.closed())
            .await
            .map_err(|_| lifecycle_busy())?;
        let _lane = self.write_lane().await;
        // Another restore, or shutdown, may have begun meanwhile.
        self.require_engine()?;
        let (version, settings_version) = self.restore_versions();
        let torrents = crate::backup::stored_torrents(restored.torrents, version)?;
        let settings = StoredSettings {
            explicit: restored.explicit,
            version: settings_version,
        };
        require_active_archive_owner()?;
        self.store
            .replace_checked(
                Replacement {
                    torrents: torrents.clone(),
                    settings: settings.clone(),
                    profiles: restored.profiles.clone(),
                    progress: restored.progress.clone(),
                    titles: restored.titles.clone(),
                    temporary_progress: restored.temporary_progress.clone(),
                    dismissals: restored.dismissals.clone(),
                    images,
                },
                admission
                    .as_ref()
                    .map(|admission| admission.limits.replacement_check()),
            )
            .await
            .map_err(crate::backup::store_failed)?;
        self.restoring.store(true, Ordering::SeqCst);
        self.restore_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(mobile) = self.mobile_services() {
            // A stalled response may never poll its reader again. Wake the
            // connection driver and retire engine demand before returning
            // success, even if later disk cleanup needs a restart.
            let previous = std::mem::take(
                &mut *self
                    .library_streams
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            previous.cancel();
            self.engine().retire_library_transfers();
            mobile.revoke_media_grants();
            // The journal syncs its file and parent directory. Keep this
            // off the runtime and finish cleanup even after a worker failure.
            let mobile = Arc::clone(mobile);
            let mut session = self.discovery.session.lock().await;
            let withdrawal = async move { session.close(self, crate::Discovery::Disabled).await };
            let reset =
                async { tokio::task::spawn_blocking(move || mobile.reset_checkpoints()).await };
            // Close admission first, then drain outstanding DLNA responses
            // alongside checkpoint cleanup. Publish only once both finish.
            let ((), result) = tokio::join!(biased; withdrawal, reset);
            if let Err(error) = result {
                tracing::error!(%error, "checkpoint reset worker failed after restore");
            }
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
        if let Some(mobile) = self.mobile_services() {
            // A WebView reload may read settings immediately. Capture the
            // request origin before crossing the blocking JNI boundary.
            let remote = torrplay_core::engine::TransferOwner::current().is_some();
            let mobile = Arc::clone(mobile);
            if let Err(error) =
                tokio::task::spawn_blocking(move || mobile.library_replaced(remote)).await
            {
                tracing::error!(%error, "could not notify the shell of the restored library");
            }
        }
        let keep: HashSet<TorrentId> = torrents
            .iter()
            .filter(|torrent| torrent.storage_mode == StorageMode::Disk)
            .map(|torrent| torrent.id.clone())
            .collect();
        let app = Arc::clone(self);
        tokio::spawn(async move {
            let _restore = restore;
            let _admission = admission;
            let mut cleanup = tokio::spawn({
                let app = Arc::clone(&app);
                async move {
                    let wait = async {
                        while !app.cleanup().is_empty() {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    };
                    if tokio::time::timeout(LIFECYCLE_WAIT_MAX, wait)
                        .await
                        .is_err()
                    {
                        return Err(EngineError::Unavailable { retry_after: None });
                    }
                    app.engine.remove_all(&keep).await
                }
            });
            let outcome = tokio::time::timeout(LIFECYCLE_WAIT_MAX, &mut cleanup).await;
            if !matches!(outcome, Ok(Ok(Ok(())))) {
                app.restore_restart_required.store(true, Ordering::SeqCst);
                tracing::error!("backup committed but torrent teardown did not finish");
                // A deadline changes readiness, not ownership. Keep the
                // restore gate and archive permit until the disk sweep exits.
                if outcome.is_err()
                    && let Err(error) = cleanup.await
                {
                    tracing::error!(%error, "delayed torrent teardown task failed");
                }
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
                    app.restore_restart_required.store(true, Ordering::SeqCst);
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
        self.cancel_indexes.send_replace(());
    }

    pub(crate) fn engine(&self) -> &E {
        &self.engine
    }

    fn require_restored(&self) -> Result<(), Problem> {
        if self.restoring.load(Ordering::SeqCst) {
            let detail = if self.restore_restart_required.load(Ordering::SeqCst) {
                "The backup committed, but torrent recovery could not finish. Restart the application."
            } else {
                "The stored torrents are being restored."
            };
            return Err(Problem::engine_unavailable(detail, None));
        }
        Ok(())
    }

    /// The registry, once the stored torrents are restored: until then,
    /// `engine-unavailable`.
    pub(crate) fn registry(&self) -> Result<&Registry, Problem> {
        self.require_restored()?;
        Ok(&self.registry)
    }

    /// Serialize only the final synchronous decision with saved changes.
    /// Engine drains and registration work must finish before taking this lane.
    pub async fn confirm_disk_downloads(
        &self,
        confirm: impl FnOnce(Option<Vec<(String, bool)>>) -> bool,
    ) -> bool {
        let _lane = self.write_lane().await;
        confirm(self.disk_download_candidates())
    }

    pub async fn disk_transition_changed(&self) {
        self.disk_changes.notified().await;
    }

    /// Snapshot of saved intent for a private mobile service. Engine pauses
    /// during playback do not change these records. A pending switch away
    /// from disk may retain a member but cannot admit a new one.
    pub fn disk_download_candidates(&self) -> Option<Vec<(String, bool)>> {
        if !self.effective_settings().background_downloads_enabled {
            return None;
        }
        let registry = self.registry().ok()?;
        Some(
            registry
                .list()
                .into_iter()
                .filter_map(|record| {
                    let config = &record.configuration;
                    if config.desired_state() != DesiredState::Started
                        || config.retention() != torrplay_core::lifecycle::Retention::Persisted
                        || record.storage_mode != StorageMode::Disk
                        || record.restore_failure.is_some()
                        || self.desired_state_failed(&record.id)
                    {
                        return None;
                    }
                    let pending = self.in_transition(&record.id);
                    (pending || config.storage_mode() == StorageMode::Disk)
                        .then(|| (record.id.as_str().to_owned(), pending))
                })
                .collect(),
        )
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
        crate::request_task::spawn(write(Arc::clone(self), lane))
            .await
            .map_err(|error| {
                tracing::error!(%error, "a write task did not finish");
                Problem::internal()
            })?
    }

    /// A multipart body and its expanded metadata can each occupy tens of
    /// MiB. Both Android listeners draw from the same device memory.
    pub(crate) fn admit_torrent_upload(&self) -> Result<Option<OwnedMutexGuard<()>>, Problem> {
        if !self.platform.is_android() {
            return Ok(None);
        }
        self.torrent_upload
            .clone()
            .try_lock_owned()
            .map(Some)
            .map_err(|_| {
                Problem::new(
                    crate::problem::ProblemType::TorrentUploadBusy,
                    "Another torrent upload is in progress.",
                )
            })
    }

    /// Transfer ownership to the archive worker so disconnect cannot
    /// release memory admission while blocking validation is still running.
    pub(crate) async fn backup_lane(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.backup_writes.clone().lock_owned().await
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
        self.require_restored()?;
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
        // Configuration staging is private. A cleanup failure belongs
        // to the rejected transaction, not to the persisted torrent.
        let (stage, rolling_back) = self
            .observations()
            .torrents
            .get(&record.id)
            .map(|o| (o.staging.clone(), o.rollback.is_some()))
            .unwrap_or_default();
        if !rolling_back
            && stage.strong_count() == 0
            && !self.temporaries.in_grace(&record.id)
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
                            && let Some(_claim) = self.claim_metadata_write(&record.id)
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
                            // Discard a sample that crossed a staging boundary.
                            if observation.staging.ptr_eq(&stage) && observation.rollback.is_none()
                            {
                                observation.engine_failure = status.failure;
                            }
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
        let (observation, idle) =
            self.registration_view(&record.id, || self.engine.is_deferred(&record.id));
        let failure = record
            .restore_failure
            .as_ref()
            .map(|refusal| refusal.failure.clone())
            .or(observation.failure);
        Ok(TorrentView {
            in_grace: self.temporaries.in_grace(&record.id),
            idle,
            record,
            failure,
            transition: observation.transition,
            storage_failure: observation.storage_failure,
        })
    }

    // A paused stage must never look like a live started registration.
    // Keep the weak identity across the engine read so even a complete
    // stage and rollback within that read invalidates the sample.
    fn registration_view(
        &self,
        id: &TorrentId,
        mut deferred: impl FnMut() -> bool,
    ) -> (RegistrationView, bool) {
        let mut stage = {
            let observations = self.observations();
            let entry = observations.torrents.get(id);
            if let Some(o) = entry
                && (o.rollback.is_some() || o.staging.strong_count() != 0)
            {
                return (o.view(), true);
            }
            entry.map(|o| o.staging.clone()).unwrap_or_default()
        };
        loop {
            let idle = deferred();
            let observations = self.observations();
            let Some(entry) = observations.torrents.get(id) else {
                return (RegistrationView::default(), idle);
            };
            if entry.rollback.is_some() || entry.staging.strong_count() != 0 {
                return (entry.view(), true);
            }
            if entry.staging.ptr_eq(&stage) {
                return (entry.view(), idle);
            }
            stage = entry.staging.clone();
        }
    }

    // Claim before deriving file IDs and copying the metainfo. Cancellation
    // releases the claim without holding the observations lock across I/O.
    fn claim_metadata_write(&self, id: &TorrentId) -> Option<Arc<()>> {
        let mut observations = self.observations();
        if self.registry.get(id.as_str())?.metadata.is_some() {
            return None;
        }
        let entry = observations.torrents.entry(id.clone()).or_default();
        if entry.metadata_write.pending(tokio::time::Instant::now())
            || entry.writing_metainfo.strong_count() != 0
        {
            return None;
        }
        let claim = Arc::new(());
        entry.writing_metainfo = Arc::downgrade(&claim);
        Some(claim)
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
            if let Some(entry) = self.observations().torrents.get_mut(id) {
                entry.metadata_write.defer(tokio::time::Instant::now());
            }
            tracing::error!(%error, torrent_id = %id, "retrieved metadata could not be stored");
            return Ok(false);
        }
        let saved = self
            .registry
            .record_metadata(id.as_str(), Arc::clone(metadata))
            .unwrap_or(false);
        if saved {
            self.reset_idle(id);
        }
        Ok(saved)
    }

    /// Discards failures from the previous registration after a successful restart.
    pub(crate) fn clear_start_failure(&self, id: &TorrentId) {
        if let Some(observation) = self.observations().torrents.get_mut(id) {
            observation.engine_failure = None;
            observation.metadata_failure = None;
            observation.desired_state_failure = None;
        }
    }

    pub(crate) fn desired_state_failed(&self, id: &TorrentId) -> bool {
        self.observations()
            .torrents
            .get(id)
            .is_some_and(|observation| observation.desired_state_failure.is_some())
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
            if observation.desired_state_failure.is_some() {
                return;
            }
            observation.transition = Some(target);
            self.disk_changes.notify_one();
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
                observation.idle_since = Some(tokio::time::Instant::now());
                observation.storage_failure = failure;
                app.disk_changes.notify_one();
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

    pub(crate) async fn record_desired_state_failure(
        &self,
        id: &TorrentId,
        target: Option<StorageMode>,
        error: EngineError,
    ) {
        tracing::warn!(
            torrent_id = %id,
            error = %torrplay_core::redact::redact(&error.to_string()),
            "a torrent could not apply its desired state"
        );
        let detail = "The engine could not apply the requested torrent state.".to_owned();
        let _lane = self.write_lane().await;
        if target.is_some() {
            self.revert_storage_mode(id).await;
        }
        let mut observations = self.observations();
        let observation = observations.torrents.entry(id.clone()).or_default();
        observation.desired_state_failure = Some(Failure {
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
        self.app.reset_idle(&self.id);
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
                match tokio::time::timeout(LIFECYCLE_WAIT_MAX, task).await {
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
                match tokio::time::timeout(LIFECYCLE_WAIT_MAX, &mut pause).await {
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

    #[tokio::test]
    async fn retired_restore_leaves_private_indexes_and_library_alone() {
        use axum::response::IntoResponse;
        use torrplay_core::engine::TransferOwner;

        struct Device(std::sync::Mutex<Option<TransferOwner>>);
        impl crate::MobileServices for Device {
            fn backup_headroom_mib(&self) -> Option<usize> {
                if let Some(owner) = self.0.lock().unwrap().take() {
                    owner.retire();
                }
                Some(64)
            }
            fn multicast(&self, _: bool) -> bool {
                false
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let device = Arc::new(Device(Default::default()));
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device.clone())),
        );
        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
        app.restore(vec![]).await.unwrap();
        let export = crate::backup::get(State(app.clone()), Method::GET, HeaderMap::new())
            .await
            .unwrap();
        let archive = axum::body::to_bytes(export.into_body(), 1 << 20)
            .await
            .unwrap();
        let versions = app.restore_versions();
        for during_inspection in [true, false] {
            let owner = TransferOwner::default();
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            let inspection = device.clone();
            let retiring = owner.clone();
            let bytes = archive.clone();
            let body = Body::from_stream(futures_util::stream::once(async move {
                if during_inspection {
                    *inspection.0.lock().unwrap() = Some(retiring);
                }
                Ok::<_, std::io::Error>(bytes)
            }));
            let mut restore =
                std::pin::pin!(owner.scope(crate::backup::set(State(app.clone()), headers, body)));
            let mut index = app.cancel_indexes.subscribe();
            let reader = app.lifecycle().unwrap();
            if !during_inspection {
                // A queued writer prevents new readers while this one is active.
                tokio::time::timeout(Duration::from_secs(2), async {
                    while app.lifecycle().is_ok() {
                        tokio::select! {
                            _ = &mut restore => panic!("restore finished before admission"),
                            _ = tokio::task::yield_now() => {}
                        }
                    }
                })
                .await
                .unwrap();
                owner.retire();
            }
            drop(reader);
            let response = tokio::select! {
                result = &mut restore => result.into_response(),
                _ = index.changed() => panic!("retired restore canceled a private index"),
            };
            assert!(owner.retired());
            assert_eq!(
                response.status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
            assert!(!index.has_changed().unwrap());
            assert_eq!(app.restore_versions(), versions);
        }
        app.close_store().await.unwrap();
    }

    async fn unopened_disk_torrent() -> (tempfile::TempDir, Arc<App<FakeEngine>>, TorrentId) {
        restored_torrent(StorageMode::Disk).await
    }

    async fn restored_torrent(
        mode: StorageMode,
    ) -> (tempfile::TempDir, Arc<App<FakeEngine>>, TorrentId) {
        restored_library(mode, None, crate::Platform::Standard).await
    }

    async fn restored_library(
        mode: StorageMode,
        second: Option<TorrentId>,
        platform: crate::Platform,
    ) -> (tempfile::TempDir, Arc<App<FakeEngine>>, TorrentId) {
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let engine = Arc::new(FakeEngine::with_catalog());
        engine.set_disk_free_bytes(1);
        let fixture = torrplay_fixtures::catalog::single_small().metainfo();
        let id = TorrentId::from_random_bytes([7; 16]);
        let saved = torrplay_store::StoredTorrent {
            id: id.clone(),
            info_hash: InfoHashV1::from_bytes(fixture.info_hash),
            created_at: SystemTime::now(),
            configuration: torrplay_core::lifecycle::Configuration::new(DesiredState::Started)
                .with_storage_mode(mode),
            storage_mode: mode,
            metainfo: Some(fixture.bytes),
            magnet_uri: None,
            poster: None,
        };
        store.insert(saved.clone()).await.unwrap();
        let mut records = vec![saved];
        if let Some(other_id) = second {
            let fixture = torrplay_fixtures::catalog::multi_boundary().metainfo();
            let other = StoredTorrent {
                id: other_id,
                info_hash: InfoHashV1::from_bytes(fixture.info_hash),
                metainfo: Some(fixture.bytes),
                ..records[0].clone()
            };
            store.insert(other.clone()).await.unwrap();
            records.push(other);
        }
        let app = Arc::new(App::new(engine, store).with_platform(platform));
        app.restore(records).await.unwrap();
        (directory, app, id)
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_restore_keeps_shutdown_and_archives_behind_teardown() {
        let (_dir, app, _) = unopened_disk_torrent().await;
        let (entered, release) = app.engine().hold_next_teardown();
        let lane = Arc::new(tokio::sync::Mutex::new(()));
        let replacement = crate::backup::Restored {
            torrents: vec![],
            explicit: Default::default(),
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
        };
        app.restore_backup(
            replacement,
            Box::new(|_| unreachable!()),
            Some(crate::backup::RestoreAdmission {
                _permit: lane.clone().lock_owned().await,
                limits: crate::backup::AndroidLimits::BASE,
            }),
        )
        .await
        .unwrap();
        entered.await.unwrap();
        tokio::time::advance(LIFECYCLE_WAIT_MAX + Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert!(
            app.require_engine_ready()
                .unwrap_err()
                .detail()
                .contains("Restart the application")
        );
        assert!(lane.try_lock().is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(1), app.settle_lifecycle())
                .await
                .is_err()
        );
        release.send(()).unwrap();
        app.settle_lifecycle().await;
        assert!(lane.try_lock().is_ok());
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn committed_restore_reports_restart_when_registration_fails() {
        let (_dir, app, _) = unopened_disk_torrent().await;
        app.set_data_free_bytes(Some(Arc::new(|| 1 << 30)));
        let export = crate::backup::get(State(app.clone()), Method::GET, HeaderMap::new())
            .await
            .unwrap();
        let archive = axum::body::to_bytes(export.into_body(), 1 << 20)
            .await
            .unwrap();
        let (entered, release) = app.engine().hold_next_add();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/zip"),
        );
        let response = crate::backup::set(State(app.clone()), headers, Body::from(archive))
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .unwrap()
            .unwrap();
        app.engine().inject_fault(Some("registration failed"));
        release.send(()).unwrap();
        app.settle_lifecycle().await;
        app.engine().inject_fault(None);
        let readiness = app.require_engine_ready().unwrap_err();
        assert!(readiness.detail().contains("Restart the application"));
        assert_eq!(app.registry().err().unwrap().detail(), readiness.detail());
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn committed_restore_interrupts_lan_media_without_stopping_http() {
        use axum::{
            extract::ConnectInfo,
            http::{Request, StatusCode},
        };
        use tokio_util::sync::CancellationToken;
        use tower::ServiceExt;

        let (_dir, app, id) = restored_library(
            StorageMode::Memory,
            None,
            crate::Platform::Android(Arc::new(crate::discovery::tests::Blocked)),
        )
        .await;
        app.activate(&id, DesiredState::Started).await.unwrap();
        let record = app.registry().unwrap().get(id.as_str()).unwrap();
        let file = record.metadata.as_ref().unwrap().files()[0].id();
        let address = "192.168.0.12:8642".parse::<std::net::SocketAddr>().unwrap();
        let api = crate::lan_router(
            app.clone(),
            crate::LanBinding {
                address,
                owner: Default::default(),
                hosts: Default::default(),
            },
        );
        let (driver, monitor) = watch::channel::<Option<CancellationToken>>(None);
        let read = |path: String| {
            api.clone().oneshot(
                Request::builder()
                    .uri(path)
                    .header("host", address.to_string())
                    .extension(ConnectInfo(address))
                    .extension(driver.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let response = read(format!("/api/v1/torrents/{id}/files/{file}/content"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let old = monitor.borrow().clone().unwrap();
        assert!(!old.is_cancelled());
        let replacement = crate::backup::Restored {
            torrents: vec![],
            explicit: Default::default(),
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
        };
        app.restore_backup(replacement, Box::new(|_| unreachable!()), None)
            .await
            .unwrap();
        assert!(old.is_cancelled());
        drop(response);
        assert_eq!(
            read("/livez".into()).await.unwrap().status(),
            StatusCode::OK
        );
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn blocked_index_does_not_exclude_restore() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        app.activate(&id, DesiredState::Started).await.unwrap();
        let record = app.registry().unwrap().get(id.as_str()).unwrap();
        let file = &record.metadata.as_ref().unwrap().files()[0];
        let _view = app
            .inference
            .begin(
                crate::inference::Owner::Device,
                (id.clone(), file.id().clone()),
                file.index(),
                "River.mp4".into(),
                file.size_bytes(),
                0,
                app.clock(),
            )
            .unwrap();
        let (entered, release) = app.engine().hold_next_index();
        let mut work = std::pin::pin!(app.infer_progress());
        tokio::select! {
            result = entered => result.unwrap(),
            () = &mut work => panic!("the seek index was not read"),
        }
        let replacement = crate::backup::Restored {
            torrents: vec![],
            explicit: Default::default(),
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
        };
        let restore = app.restore_backup(replacement, Box::new(|_| unreachable!()), None);
        let (result, ()) = tokio::join!(restore, work);
        result.unwrap();
        assert!(release.is_closed());
        app.settle_lifecycle().await;
        assert!(app.registry().unwrap().get(id.as_str()).is_none());
        assert!(app.inference.pending_indexes().is_empty());
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn polling_a_registration_does_not_postpone_release() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        app.activate(&id, DesiredState::Started).await.unwrap();
        let view = app.registration_view(&id, || false);
        app.release_idle(tokio::time::Instant::now() + Duration::from_secs(1800))
            .await;
        assert!(!view.1);
        assert!(app.engine().is_deferred(&id));
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn disk_recovery_counts_idle_time_before_the_first_sweep() {
        let (_dir, app, id) = unopened_disk_torrent().await;
        switch_to_memory(&app, &id).await.unwrap();
        app.release_idle(tokio::time::Instant::now() + Duration::from_secs(1800))
            .await;
        assert!(app.engine().is_deferred(&id));
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_saved_metadata_fails_until_explicit_recovery() {
        for bytes in [
            None,
            Some(vec![0]),
            Some(
                torrplay_fixtures::catalog::multi_boundary()
                    .metainfo()
                    .bytes,
            ),
        ] {
            let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
            let original = app.store.metainfo(&id).await.unwrap().unwrap();
            let record = app.registry().unwrap().get(id.as_str()).unwrap();
            app.store.delete(&id).await.unwrap();
            let mut stored = StoredTorrent {
                id: id.clone(),
                info_hash: record.info_hash,
                created_at: record.created_at,
                configuration: record.configuration.clone(),
                storage_mode: StorageMode::Memory,
                magnet_uri: bytes.is_none().then(|| {
                    torrplay_fixtures::catalog::single_small()
                        .magnet_uri(record.info_hash.as_bytes())
                }),
                metainfo: bytes,
                poster: None,
            };
            app.store.insert(stored.clone()).await.unwrap();
            let play = || app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(()));
            assert!(play().await.is_err());
            assert_eq!(
                app.observe(record).await.unwrap().observed_state(),
                ObservedState::Failed
            );
            app.store.delete(&id).await.unwrap();
            stored.magnet_uri = None;
            stored.metainfo = Some(original);
            app.store.insert(stored).await.unwrap();
            assert!(play().await.is_err());
            app.engine().set_disk_free_bytes(u64::MAX);
            let disk = patch_configuration(&app, &id, r#"{"storage_mode":"disk"}"#).await;
            assert_eq!(
                disk.unwrap_err().problem_type(),
                crate::problem::ProblemType::LifecycleConflict
            );
            assert!(app.engine().is_deferred(&id));
            patch_configuration(&app, &id, r#"{"desired_state":"paused"}"#)
                .await
                .unwrap();
            patch_configuration(&app, &id, r#"{"desired_state":"started"}"#)
                .await
                .unwrap();
            play().await.unwrap().admit_preload();
            app.settle_lifecycle().await;
            app.close_store().await.unwrap();
        }
    }

    #[tokio::test]
    async fn recovered_torrent_expires_without_another_status_read() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        app.activate(&id, DesiredState::Started).await.unwrap();
        app.engine().inject_failure(&id, "Storage failed").unwrap();
        let record = app.registry().unwrap().get(id.as_str()).unwrap();
        assert!(app.observe(record).await.unwrap().failure.is_some());
        patch_configuration(&app, &id, r#"{"desired_state":"paused"}"#)
            .await
            .unwrap();
        patch_configuration(&app, &id, r#"{"desired_state":"started"}"#)
            .await
            .unwrap();
        let due = tokio::time::Instant::now() + Duration::from_secs(1800);
        app.release_idle(due).await;
        app.settle_lifecycle().await;
        assert!(app.engine().is_deferred(&id));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn index_retries_before_the_first_sweep_cannot_postpone_idle_release() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let playback = app
            .begin_playback(&id, app.lifecycle().unwrap(), || Ok(()))
            .await
            .unwrap();
        playback.admit_preload();
        let now = tokio::time::Instant::now();
        for seconds in (0..=1800).step_by(10) {
            let claim = app.claim_index(&id).unwrap();
            app.release_idle(now + Duration::from_secs(seconds)).await;
            assert!(!app.engine().is_deferred(&id));
            drop(claim);
        }
        app.release_idle(now + Duration::from_secs(1810)).await;
        assert!(app.engine().is_deferred(&id));
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn queued_resume_uses_the_latest_failure_after_a_permanent_rejection() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        app.engine().reject_next_activation();
        assert!(
            app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(()))
                .await
                .is_err()
        );
        patch_configuration(&app, &id, r#"{"desired_state":"paused"}"#)
            .await
            .unwrap();
        let (entered, release) = app.engine().hold_next_add();
        let resume = || patch_configuration(&app, &id, r#"{"desired_state":"started"}"#);
        let mut first = std::pin::pin!(resume());
        tokio::select! { result = entered => result.unwrap(), _ = &mut first => panic!("resume must be pending") }
        let mut second = std::pin::pin!(resume());
        assert!(
            second
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        app.engine().inject_fault(Some("temporarily unavailable"));
        release.send(()).unwrap();
        let leader = first.await.unwrap_err();
        app.engine().inject_fault(None);
        let waiter = second.await.unwrap_err();
        assert_eq!(
            leader.problem_type(),
            crate::problem::ProblemType::EngineUnavailable
        );
        assert_eq!(waiter.problem_type(), leader.problem_type());
        resume().await.unwrap();
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn queued_permanent_activation_failure_is_a_conflict_for_both_requests() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let (entered, release) = app.engine().hold_next_add();
        app.engine().reject_next_activation();
        let play = || app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(()));
        let mut first = std::pin::pin!(play());
        tokio::select! { result = entered => result.unwrap(), _ = &mut first => panic!("registration must be pending") }
        let mut second = std::pin::pin!(play());
        assert!(
            second
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        release.send(()).unwrap();
        for response in [first.await, second.await] {
            let error = response.err().expect("permanent rejection");
            assert_eq!(
                error.problem_type(),
                crate::problem::ProblemType::LifecycleConflict
            );
        }
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_activation_is_shared_by_the_queued_waiters() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let (entered, release) = app.engine().hold_next_add();
        let play = || app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(()));
        let mut first = std::pin::pin!(play());
        tokio::select! { _ = entered => (), _ = &mut first => panic!("the first activation should be pending") }
        let mut second = std::pin::pin!(play());
        assert!(
            second
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        app.engine().inject_fault(Some("cannot register"));
        release.send(()).unwrap();
        assert!(first.await.is_err());
        app.engine().inject_fault(None);
        assert!(second.await.is_err());
        assert!(app.engine().is_deferred(&id));
        drop(play().await.unwrap());
        assert!(!app.engine().is_deferred(&id));
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_stalled_release_bounds_waiters_and_preserves_ownership_after_the_deadline() {
        let other = TorrentId::from_random_bytes([8; 16]);
        let (_dir, mut app, id) = restored_library(
            StorageMode::Memory,
            Some(other.clone()),
            crate::Platform::Standard,
        )
        .await;
        Arc::get_mut(&mut app).unwrap().idle.deadline = Duration::from_millis(100);
        app.activate(&id, DesiredState::Started).await.unwrap();
        app.activate(&other, DesiredState::Started).await.unwrap();
        let (entered, release) = app.engine().hold_next_release();
        let due = tokio::time::Instant::now() + Duration::from_secs(1810);
        let mut sweep = std::pin::pin!(app.release_idle(due));
        tokio::select! { _ = entered => (), _ = &mut sweep => panic!("release should be pending") }
        tokio::time::timeout(Duration::from_secs(2), sweep)
            .await
            .unwrap();
        let (blocked, released) = if app.engine().is_deferred(&id) {
            (&other, &id)
        } else {
            (&id, &other)
        };
        assert!(app.engine().is_deferred(released));
        assert!(app.try_torrent_lane(blocked).is_none());
        let slots = app.idle.waiting.try_acquire_many(64).unwrap();
        assert!(app.activation_lane(blocked).await.is_err());
        drop(slots);
        release.send(()).unwrap();
        app.settle_lifecycle().await;
        assert!(app.engine().is_deferred(&id));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_read_crossing_a_private_registration_never_publishes_downloading() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let mut during = None;
        let (_, idle) = app.registration_view(&id, || {
            during = Some(app.stage_registration(&id));
            false
        });
        assert!(idle, "the registration belongs to an uncommitted write");
        drop(during);
        let mut raced = false;
        let (_, idle) = app.registration_view(&id, || {
            if raced {
                return app.engine().is_deferred(&id);
            }
            raced = true;
            let _stage = app.stage_registration(&id);
            false
        });
        assert!(idle, "a rolled-back stage invalidates the engine sample");
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn losing_the_waiter_after_the_offer_discards_the_unaccepted_stage() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let (lane, slot) = app.activation_lane(&id).await.unwrap();
        let staged = app.stage_registration(&id);
        {
            let mut handoff = std::pin::pin!(app.activate_claimed(
                &id,
                DesiredState::Paused,
                app.lifecycle().unwrap(),
                lane,
                slot
            ));
            assert!(
                handoff
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            // Do not poll the receiver again. The single-threaded runtime
            // lets the worker queue its offer before this waiter disappears.
            tokio::time::timeout(Duration::from_secs(2), async {
                while app.engine().is_deferred(&id) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        drop(staged);
        app.settle_lifecycle().await;
        assert!(app.engine().is_deferred(&id));
        assert_eq!(app.engine().desired_state(&id), Some(DesiredState::Started));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_stage_discard_keeps_peers_paused_until_the_next_sweep() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        app.activate(&id, DesiredState::Paused).await.unwrap();
        app.engine().fail_removal(true);
        app.rollback_stage(&id, DesiredState::Started).await;
        assert_eq!(app.engine().desired_state(&id), Some(DesiredState::Paused));
        assert!(!app.engine().is_deferred(&id));
        let record = app.registry.get(id.as_str()).unwrap();
        assert_eq!(
            app.observe(record).await.unwrap().observed_state(),
            ObservedState::Idle
        );
        assert!(
            app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(()))
                .await
                .is_err()
        );
        app.engine().fail_removal(false);
        app.release_idle(tokio::time::Instant::now()).await;
        assert!(app.engine().is_deferred(&id));
        assert_eq!(app.engine().desired_state(&id), Some(DesiredState::Started));
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_deferred_torrent_cannot_be_activated_by_preload_admission() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        app.engine().inject_failure(&id, "cleanup pending").unwrap();
        assert!(
            app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(()))
                .await
                .is_err()
        );
        assert!(app.engine().is_deferred(&id));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_late_configuration_stage_is_rolled_back_before_releasing_its_lane() {
        let (_dir, mut app, id) = restored_torrent(StorageMode::Memory).await;
        Arc::get_mut(&mut app).unwrap().idle.deadline = Duration::from_millis(100);
        let (entered, release) = app.engine().hold_next_add();
        let (lane, slot) = app.activation_lane(&id).await.unwrap();
        let staged = app.stage_registration(&id);
        let mut stage = std::pin::pin!(app.activate_claimed(
            &id,
            DesiredState::Paused,
            app.lifecycle().unwrap(),
            lane,
            slot
        ));
        tokio::select! { _ = entered => (), _ = &mut stage => panic!("stage should be pending") }
        assert!(stage.await.is_err());
        drop(staged);
        release.send(()).unwrap();
        app.settle_lifecycle().await;
        assert!(app.engine().is_deferred(&id));
        assert_eq!(app.engine().desired_state(&id), Some(DesiredState::Started));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_late_activation_releases_foreground_capacity_but_keeps_the_lane() {
        let (_dir, mut app, id) = restored_torrent(StorageMode::Memory).await;
        Arc::get_mut(&mut app).unwrap().idle.deadline = Duration::from_millis(100);
        let (entered, release) = app.engine().hold_next_add();
        let mut play = std::pin::pin!(app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(())));
        tokio::select! { _ = entered => (), _ = &mut play => panic!("activation should be pending") }
        assert!(play.await.is_err());
        let permits = tokio::time::timeout(Duration::from_secs(2), app.idle.active.acquire_many(4))
            .await
            .unwrap()
            .unwrap();
        assert!(app.try_torrent_lane(&id).is_none());
        assert_eq!(app.idle.waiting.available_permits(), 63);
        drop(permits);
        release.send(()).unwrap();
        app.settle_lifecycle().await;
        assert_eq!(app.idle.waiting.available_permits(), 64);
        app.close_store().await.unwrap();
    }

    async fn restored_magnet() -> (tempfile::TempDir, Arc<App<FakeEngine>>, TorrentId) {
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let spec = torrplay_fixtures::catalog::single_small();
        let fixture = spec.metainfo();
        let id = TorrentId::from_random_bytes([3; 16]);
        let hash = InfoHashV1::from_bytes(fixture.info_hash);
        let magnet = StoredTorrent {
            id: id.clone(),
            info_hash: hash,
            created_at: SystemTime::now(),
            configuration: torrplay_core::lifecycle::Configuration::new(DesiredState::Started),
            storage_mode: StorageMode::Memory,
            metainfo: None,
            magnet_uri: Some(spec.magnet_uri(&fixture.info_hash)),
            poster: None,
        };
        store.insert(magnet.clone()).await.unwrap();
        let app = Arc::new(App::new(Arc::new(FakeEngine::with_catalog()), store));
        app.restore(vec![magnet]).await.unwrap();
        (directory, app, id)
    }

    #[tokio::test]
    async fn a_duplicate_upload_starts_the_idle_clock_when_metadata_becomes_available() {
        let (_dir, app, id) = restored_magnet().await;
        app.observations()
            .torrents
            .entry(id.clone())
            .or_default()
            .idle_since = Some(tokio::time::Instant::now() - Duration::from_secs(3600));
        let bytes = torrplay_fixtures::catalog::single_small().metainfo().bytes;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data; boundary=b"),
        );
        let mut body = b"--b\r\nContent-Disposition: form-data; name=\"metainfo\"\r\n\r\n".to_vec();
        body.extend_from_slice(&bytes);
        body.extend_from_slice(b"\r\n--b--\r\n");
        let result = crate::torrents::create(State(app.clone()), headers, Body::from(body))
            .await
            .unwrap_err();
        assert_eq!(
            result.problem_type(),
            crate::problem::ProblemType::DuplicateTorrent
        );
        assert_eq!(app.store().metainfo(&id).await.unwrap(), Some(bytes));
        let saved = tokio::time::Instant::now();
        app.release_idle(saved).await;
        assert!(!app.engine().is_deferred(&id));
        app.release_idle(saved + Duration::from_secs(1800)).await;
        assert!(app.engine().is_deferred(&id));
        app.close_store().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn polling_and_sweeps_share_the_metadata_write_backoff() {
        let (_dir, app, id) = restored_magnet().await;
        let fixture = torrplay_fixtures::catalog::single_small().metainfo();
        app.engine()
            .set_metadata_retrievable(InfoHashV1::from_bytes(fixture.info_hash), true);
        let poll = || app.observe(app.registry.get(id.as_str()).unwrap());
        app.store().fail_writes(true);
        poll().await.unwrap();
        app.store().fail_writes(false);
        tokio::time::advance(Duration::from_secs(9)).await;
        let (a, b, ()) = tokio::join!(
            poll(),
            poll(),
            app.release_idle(tokio::time::Instant::now())
        );
        a.unwrap();
        b.unwrap();
        let early = app.store().metainfo(&id).await.unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        poll().await.unwrap();
        let saved = app.store().metainfo(&id).await.unwrap();
        app.close_store().await.unwrap();
        assert!(early.is_none());
        assert_eq!(saved, Some(fixture.bytes));
    }

    #[tokio::test(start_paused = true)]
    async fn a_magnet_retries_persistence_without_a_client_and_releases_only_after_saving() {
        let (_dir, app, id) = restored_magnet().await;
        let fixture = torrplay_fixtures::catalog::single_small().metainfo();
        app.engine()
            .set_metadata_retrievable(InfoHashV1::from_bytes(fixture.info_hash), true);
        // The batch began before this magnet reached the front of the queue.
        let now = tokio::time::Instant::now() - Duration::from_secs(15);
        app.store().fail_writes(true);
        app.release_idle(now).await;
        assert!(app.store().metainfo(&id).await.unwrap().is_none());
        app.store().fail_writes(false);
        tokio::time::advance(Duration::from_secs(10)).await;
        app.release_idle(tokio::time::Instant::now()).await;
        assert_eq!(
            app.store().metainfo(&id).await.unwrap(),
            Some(fixture.bytes)
        );
        app.release_idle(now + Duration::from_secs(1810)).await;
        assert!(
            !app.engine().is_deferred(&id),
            "time before saving metadata does not count"
        );
        app.release_idle(tokio::time::Instant::now() + Duration::from_secs(1800))
            .await;
        app.settle_lifecycle().await;
        assert!(app.engine().is_deferred(&id));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn an_activation_finishing_during_shutdown_cannot_admit_playback() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let (entered, release) = app.engine().hold_next_add();
        let mut playback =
            std::pin::pin!(app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(())));
        tokio::select! {
            () = async { entered.await.unwrap() } => (),
            _ = &mut playback => panic!("activation must wait for registration"),
        }
        app.begin_shutdown();
        release.send(()).unwrap();
        let refused = playback
            .await
            .err()
            .expect("shutdown must prevent admission");
        assert_eq!(
            refused.problem_type(),
            crate::problem::ProblemType::EngineUnavailable
        );
        app.settle_lifecycle().await;
        assert!(app.engine().is_deferred(&id));
        assert!(app.try_torrent_lane(&id).is_some());
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_canceled_activation_waiter_cannot_abandon_a_registration_at_shutdown() {
        let (_directory, app, id) = restored_torrent(StorageMode::Memory).await;
        let gate = app.lifecycle().unwrap();
        let lane = app.torrent_lane(&id).await.unwrap();
        let (start, pending) = tokio::sync::oneshot::channel();
        let task_app = app.clone();
        let torrent = id.clone();
        let (result, refused) = tokio::sync::oneshot::channel();
        let waiter = app.idle.spawn(async move {
            let _claims = (gate, lane);
            pending.await.unwrap();
            result
                .send(task_app.activate(&torrent, DesiredState::Started).await)
                .unwrap();
        });
        drop(waiter);
        app.begin_shutdown();
        let mut settling = std::pin::pin!(app.settle_lifecycle());
        assert!(
            settling
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        start.send(()).unwrap();
        settling.await;
        assert_eq!(
            refused.await.unwrap().unwrap_err().problem_type(),
            crate::problem::ProblemType::EngineUnavailable
        );
        assert!(app.engine().is_deferred(&id));
        assert!(app.try_torrent_lane(&id).is_some());
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn shortening_the_timeout_counts_time_since_cancellation_between_sweeps() {
        check_preload_cancellation(false).await;
        check_preload_cancellation(true).await;
    }

    async fn check_preload_cancellation(sweep_immediately: bool) {
        use torrplay_core::{id::PreloadId, metadata::FileIndex, preload::PreloadRequest};

        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let playback = app
            .begin_playback(&id, app.lifecycle().unwrap(), || Ok(()))
            .await
            .unwrap();
        let preload = PreloadId::from_random_bytes([3; 16]);
        app.engine()
            .create_preload(
                &id,
                FileIndex(0),
                preload.clone(),
                PreloadRequest {
                    offset_bytes: None,
                    expires_in: Duration::from_secs(120),
                },
            )
            .await
            .unwrap();
        playback.admit_preload();
        // The preload has already outlived the new timeout when canceled.
        app.observations().torrents.get_mut(&id).unwrap().idle_since =
            Some(tokio::time::Instant::now() - Duration::from_secs(60));
        app.release_idle(tokio::time::Instant::now()).await;
        app.engine()
            .cancel_preload(&id, FileIndex(0), &preload)
            .await
            .unwrap();
        let canceled = tokio::time::Instant::now();
        let mut settings = app.settings();
        settings.explicit.memory_torrent_idle_timeout_seconds = Some(5);
        app.set_settings(settings);
        if sweep_immediately {
            app.release_idle(canceled).await;
            assert!(
                !app.engine().is_deferred(&id),
                "the clock starts at cancellation, not admission"
            );
        }
        app.release_idle(canceled + Duration::from_secs(9)).await;
        assert!(app.engine().is_deferred(&id));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn changing_the_idle_timeout_counts_inactivity_while_release_was_disabled() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let mut settings = app.settings();
        settings.explicit.memory_torrent_idle_timeout_seconds = Some(0);
        app.set_settings(settings.clone());
        assert!(app.engine().is_deferred(&id));
        app.activate(&id, DesiredState::Started).await.unwrap();
        let now = tokio::time::Instant::now();
        app.release_idle(now).await;
        app.release_idle(now + Duration::from_secs(2000)).await;
        assert!(app.claim_index(&id).is_some());
        settings.explicit.memory_torrent_idle_timeout_seconds = Some(2002);
        app.set_settings(settings);
        app.release_idle(now + Duration::from_secs(2001)).await;
        assert!(!app.engine().is_deferred(&id));
        app.release_idle(now + Duration::from_secs(2002)).await;
        assert!(app.engine().is_deferred(&id));
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn an_index_claim_protects_the_reader_without_renewing_idle_time() {
        let (_directory, app, id) = restored_torrent(StorageMode::Memory).await;
        assert!(app.engine().is_deferred(&id));
        app.activate(&id, DesiredState::Started).await.unwrap();
        let now = tokio::time::Instant::now();
        app.release_idle(now + Duration::from_secs(1799)).await;
        assert!(!app.engine().is_deferred(&id));
        let claim = app.claim_index(&id).unwrap();
        let due = now + Duration::from_secs(1800);
        app.release_idle(due).await;
        assert!(!app.engine().is_deferred(&id));
        drop(claim);
        app.store().fail_reads(true);
        app.release_idle(due).await;
        assert!(!app.engine().is_deferred(&id));
        app.store().fail_reads(false);
        app.release_idle(due).await;
        assert!(app.engine().is_deferred(&id));
        assert!(app.claim_index(&id).is_none());
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn repeating_started_does_not_need_an_activation_slot() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let slots = app.idle.waiting.try_acquire_many(64).unwrap();
        patch_configuration(&app, &id, r#"{"desired_state":"started","title":"River"}"#)
            .await
            .unwrap();
        let record = app.registry().unwrap().get(id.as_str()).unwrap();
        assert_eq!(
            record.configuration.library().title.as_deref(),
            Some("River")
        );
        assert!(app.engine().is_deferred(&id));
        drop(slots);
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn repeating_started_does_not_inherit_a_failed_playback_activation() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let (entered, release) = app.engine().hold_next_add();
        let mut play = std::pin::pin!(app.begin_playback(&id, app.lifecycle().unwrap(), || Ok(())));
        tokio::select! {
            result = entered => result.unwrap(),
            _ = &mut play => panic!("activation should be pending"),
        }
        let mut edit = std::pin::pin!(patch_configuration(
            &app,
            &id,
            r#"{"desired_state":"started","title":"River"}"#
        ));
        assert!(
            edit.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        app.engine().inject_fault(Some("temporarily unavailable"));
        release.send(()).unwrap();
        assert!(play.await.is_err());
        app.engine().inject_fault(None);
        edit.await.unwrap();
        assert!(app.engine().is_deferred(&id));
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn a_wildcard_edit_that_becomes_a_resume_must_acquire_activation_capacity() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        let lane = app.torrent_lane(&id).await.unwrap();
        let mut pause = std::pin::pin!(patch_configuration(
            &app,
            &id,
            r#"{"desired_state":"paused"}"#
        ));
        let mut edit = std::pin::pin!(patch_with_tag(
            &app,
            &id,
            r#"{"desired_state":"started","title":"River"}"#,
            HeaderValue::from_static("*")
        ));
        // Queue both behind the lane while the saved configuration is
        // Started. Pause wins the lane first, turning the edit into a resume.
        let mut context = Context::from_waker(Waker::noop());
        assert!(pause.as_mut().poll(&mut context).is_pending());
        assert!(edit.as_mut().poll(&mut context).is_pending());
        let slots = app.idle.waiting.try_acquire_many(64).unwrap();
        drop(lane);
        pause.await.unwrap();
        assert_eq!(
            edit.await.unwrap_err().problem_type(),
            crate::problem::ProblemType::EngineUnavailable
        );
        let record = app.registry().unwrap().get(id.as_str()).unwrap();
        assert_eq!(record.configuration.desired_state(), DesiredState::Paused);
        assert!(record.configuration.library().title.is_none());
        assert!(app.engine().is_deferred(&id));
        drop(slots);
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn only_the_last_preload_slot_winner_can_wake_and_its_reservation_is_reusable() {
        use crate::problem::ProblemType;
        use torrplay_core::{id::PreloadId, metadata::FileIndex, preload};

        for cancel in [true, false] {
            let second = TorrentId::from_random_bytes([8; 16]);
            let (_dir, app, first) = restored_library(
                StorageMode::Memory,
                Some(second.clone()),
                crate::Platform::Standard,
            )
            .await;
            // Hold 15 reservations on the other four files of multi_boundary.
            let pending: Vec<_> = (0..preload::TOTAL_LIMIT - 1)
                .map(|n| PreloadId::from_random_bytes([n as u8; 16]))
                .collect();
            let slots: Vec<_> = pending
                .iter()
                .enumerate()
                .map(|(n, id)| {
                    app.engine()
                        .reserve_preload(&second, FileIndex(1 + n / preload::PER_FILE_LIMIT), id)
                        .unwrap()
                })
                .collect();
            let create = |id: &TorrentId| {
                let record = app.registry().unwrap().get(id.as_str()).unwrap();
                let file = record.metadata.as_ref().unwrap().files()[0].id();
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                crate::preloads::create(
                    State(app.clone()),
                    Path((id.to_string(), file.to_string())),
                    headers,
                    Body::from("{}"),
                )
            };
            let (entered, release) = app.engine().hold_next_add();
            let mut a = Box::pin(create(&first));
            let mut b = Box::pin(create(&second));
            let (winner, loser, request, rejected) = tokio::select! {
                result = &mut a => (&second, &first, b, result),
                result = &mut b => (&first, &second, a, result),
            };
            assert_eq!(
                rejected.unwrap_err().problem_type(),
                ProblemType::TooManyPreloads
            );
            tokio::select! {
                result = entered => result.unwrap(),
                _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("winner did not activate"),
            }
            assert!(app.engine().is_deferred(loser));
            if cancel {
                drop(request);
                release.send(()).unwrap();
            } else {
                app.engine().inject_fault(Some("temporarily unavailable"));
                release.send(()).unwrap();
                assert_eq!(
                    request.await.unwrap_err().problem_type(),
                    ProblemType::EngineUnavailable
                );
                app.engine().inject_fault(None);
            }
            app.settle_lifecycle().await;
            assert!(!app.engine().has_demand(winner));
            assert!(app.engine().is_deferred(loser));
            create(loser).await.unwrap();
            assert!(!app.engine().is_deferred(loser));
            assert_eq!(
                app.engine()
                    .preloads(loser, FileIndex(0))
                    .await
                    .unwrap()
                    .len(),
                1
            );
            drop(slots);
            app.settle_lifecycle().await;
            app.close_store().await.unwrap();
        }
    }

    async fn switch_to_memory(
        app: &Arc<App<FakeEngine>>,
        id: &TorrentId,
    ) -> Result<axum::response::Response, Problem> {
        patch_configuration(app, id, r#"{"storage_mode":"memory"}"#).await
    }

    #[tokio::test]
    async fn shutdown_before_write_admission_discards_the_paused_stage() {
        let (_dir, app, id) = restored_torrent(StorageMode::Memory).await;
        app.engine().set_disk_free_bytes(u64::MAX);
        let lane = app.write_lane().await;
        let mut request =
            std::pin::pin!(patch_configuration(&app, &id, r#"{"storage_mode":"disk"}"#));
        tokio::select! {
            result = &mut request => panic!("write admitted too early: {result:?}"),
            () = async {
                while app.engine().is_deferred(&id) {
                    tokio::task::yield_now().await;
                }
            } => (),
            () = tokio::time::sleep(Duration::from_secs(3)) => panic!("registration never staged"),
        }
        app.begin_shutdown();
        drop(lane);
        assert_eq!(
            request.await.unwrap_err().problem_type(),
            crate::problem::ProblemType::EngineUnavailable
        );
        app.settle_lifecycle().await;
        assert!(app.engine().is_deferred(&id));
        assert_eq!(
            app.registry()
                .unwrap()
                .get(id.as_str())
                .unwrap()
                .configuration
                .storage_mode(),
            StorageMode::Memory
        );
        app.close_store().await.unwrap();
    }

    pub(super) async fn patch_configuration<E: Engine>(
        app: &Arc<App<E>>,
        id: &TorrentId,
        patch: &'static str,
    ) -> Result<axum::response::Response, Problem> {
        let record = app.registry().unwrap().get(id.as_str()).unwrap();
        let tag = crate::representation::configuration_etag(&record.configuration);
        patch_with_tag(app, id, patch, tag.to_string().parse().unwrap()).await
    }

    async fn patch_with_tag<E: Engine>(
        app: &Arc<App<E>>,
        id: &TorrentId,
        patch: &'static str,
        tag: HeaderValue,
    ) -> Result<axum::response::Response, Problem> {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/merge-patch+json"),
        );
        headers.insert(header::IF_MATCH, tag);
        crate::torrents::update_configuration(
            State(Arc::clone(app)),
            Path(id.as_str().to_owned()),
            headers,
            Body::from(patch),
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
    async fn stream_totals_follow_the_process_across_server_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let run = crate::telemetry::Run::draw();
        for expected in [0, 123] {
            let (store, _) = Store::open(directory.path()).unwrap();
            let app = App::new(Arc::new(FakeEngine::new()), store).with_run(run.clone());
            assert_eq!(app.telemetry().streamed_bytes(), expected);
            app.telemetry()
                .streamed()
                .fetch_add(123, std::sync::atomic::Ordering::Relaxed);
            app.close_store().await.unwrap();
        }
        assert_eq!(crate::telemetry::Run::draw().telemetry.streamed_bytes(), 0);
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
