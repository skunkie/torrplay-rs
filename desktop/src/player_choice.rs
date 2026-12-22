// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Playback preferences and native application selection in desktop windows.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::fs::File;
#[cfg(windows)]
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
#[cfg(target_os = "linux")]
use gtk::{gio, prelude::*};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Url, WebviewWindow};
use tokio::sync::{
    Mutex as AsyncMutex, OwnedSemaphorePermit, RwLock, Semaphore, mpsc, oneshot, watch,
};
use torrplay_api::{PlaybackToken, PlaybackTokenCreation, ProgressUpdate, Torrent, TorrentKind};

use crate::player_session::{
    Companion, EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
};
use crate::progress_recovery::{
    BuiltInVisit, JournalVersion, NativeMediaUrl, ProgressIdentity, ProgressKey, ProgressRecovery,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Player {
    #[default]
    BuiltIn,
    Torrplay,
    Installed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TorrPlayerBuffer {
    #[default]
    Standard,
    Larger,
    Largest,
}

impl TorrPlayerBuffer {
    fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Larger => "larger",
            Self::Largest => "largest",
        }
    }
}

const PREFERENCES_FORMAT: u32 = 1;

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Preferences {
    format_version: u32,
    player: Player,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    remote_players: HashMap<String, Player>,
    application_id: Option<String>,
    #[serde(default)]
    torrplayer_buffer: TorrPlayerBuffer,
    #[serde(skip)]
    revision: u64,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            format_version: PREFERENCES_FORMAT,
            player: Player::default(),
            remote_players: HashMap::new(),
            application_id: None,
            torrplayer_buffer: TorrPlayerBuffer::default(),
            revision: 0,
        }
    }
}

impl Preferences {
    fn load(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).context("opening player settings"),
        };
        crate::preferences::check_version(&bytes, "player.json", PREFERENCES_FORMAT)?;
        serde_json::from_slice(&bytes).context("reading player settings")
    }
}

/// One publisher per desktop app, including when a remote window opens first.
/// Readers never wait on the writer's filesystem work.
pub(crate) struct PreferenceStore {
    path: PathBuf,
    writer: Mutex<()>,
    published: watch::Sender<Arc<Preferences>>,
}

impl PreferenceStore {
    fn open(path: PathBuf) -> Result<Self> {
        let initial = Preferences::load(&path)?;
        Ok(Self {
            path,
            writer: Mutex::new(()),
            published: watch::Sender::new(Arc::new(initial)),
        })
    }

    pub(crate) fn shared(app: &AppHandle) -> Result<Arc<Self>> {
        if let Some(store) = app.try_state::<Arc<Self>>() {
            return Ok(store.inner().clone());
        }
        let store = Self::open(app.path().app_config_dir()?.join("player.json"))?;
        // Concurrent window initialization keeps the first registered store.
        app.manage(Arc::new(store));
        Ok(app.state::<Arc<Self>>().inner().clone())
    }

    fn snapshot(&self) -> Arc<Preferences> {
        self.published.borrow().clone()
    }

    fn update(
        &self,
        edit: impl FnOnce(&mut Preferences) -> Result<()>,
    ) -> Result<Arc<Preferences>> {
        self.commit(
            edit,
            #[cfg(unix)]
            File::sync_all,
        )
    }

    fn commit(
        &self,
        edit: impl FnOnce(&mut Preferences) -> Result<()>,
        #[cfg(unix)] sync: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<Arc<Preferences>> {
        let _writer = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("player settings are unavailable"))?;
        let previous = self.snapshot();
        // Base each edit on the last complete file. Preserve unrelated fields
        // changed since startup and never overwrite a damaged file.
        let mut next = Preferences::load(&self.path)?;
        next.revision = previous.revision;
        edit(&mut next)?;
        write_preferences(
            &self.path,
            &next,
            #[cfg(unix)]
            sync,
        )?;
        if next == *previous {
            return Ok(previous);
        }
        next.revision += 1;
        let next = Arc::new(next);
        self.published.send_replace(next.clone());
        Ok(next)
    }

    #[cfg(any(feature = "service-player", target_os = "macos"))]
    pub(crate) fn remote(&self, origin: &str, available: bool) -> (Player, u64) {
        let snapshot = self.snapshot();
        let selected = snapshot
            .remote_players
            .get(origin)
            .copied()
            .unwrap_or(snapshot.player);
        let player = if available && selected == Player::Torrplay {
            Player::Torrplay
        } else {
            Player::BuiltIn
        };
        (player, snapshot.revision)
    }

    #[cfg(any(feature = "service-player", target_os = "macos"))]
    pub(crate) fn set_remote(
        &self,
        origin: String,
        player: Player,
        admit: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        ensure!(
            player != Player::Installed,
            "installed players are unavailable remotely"
        );
        self.update(|next| {
            admit()?;
            next.remote_players.insert(origin, player);
            Ok(())
        })?;
        Ok(())
    }
}

fn write_preferences(
    path: &Path,
    preferences: &Preferences,
    #[cfg(unix)] sync_directory: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<()> {
    let directory = path.parent().context("locating player settings")?;
    fs::create_dir_all(directory)?;
    #[cfg(unix)]
    let directory_handle =
        File::open(directory).context("opening the player settings directory")?;
    let file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(file.as_file(), preferences)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    #[cfg(unix)]
    if let Err(error) = sync_directory(&directory_handle) {
        tracing::warn!(%error, "player settings were updated but their directory could not be synced");
    }
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct Options {
    player: Player,
    generation: u64,
    preferences_revision: u64,
    torrplay: bool,
    torrplayer_buffer: TorrPlayerBuffer,
    installed: Option<String>,
    installed_configured: bool,
    external: bool,
    torrplay_active: bool,
    launch_pending: bool,
    torrplay_starting: bool,
    installed_starting: bool,
    installed_active: bool,
    recovery_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    required_progress_version: Option<u32>,
    unconfirmed: bool,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Choice {
    Options,
    Set {
        player: Player,
    },
    SetTorrplayerBuffer {
        preset: TorrPlayerBuffer,
    },
    PickApplication,
    ClearApplication,
    Launch {
        player: Player,
        generation: u64,
        stopped_installed: bool,
    },
    ReserveLaunch {
        player: Player,
        generation: u64,
        target: PlayTarget,
        stopped_installed: bool,
    },
    BeginPreload {
        reservation: u64,
    },
    FinishPreload {
        reservation: u64,
    },
    LaunchReserved {
        reservation: u64,
        start_at: Option<f64>,
    },
    JoinLaunch {
        reservation: u64,
    },
    CancelLaunch {
        reservation: u64,
    },
    Stop {
        stopped_installed: bool,
    },
    Invalidate,
    Recover {
        profile_id: String,
        credential: Option<String>,
    },
    SaveBuiltIn {
        target: PlayTarget,
        visit: BuiltInVisit,
        expected_revision: String,
        sample: ProgressUpdate,
        terminal: bool,
    },
}

const RESERVATION_TTL: Duration = Duration::from_secs(20);
const SESSION_WRITE_WAIT: Duration = Duration::from_millis(100);
// Allow the client's 10-second creation wait and 120-second preload lifetime.
const PRELOAD_TTL: Duration = Duration::from_secs(130);
const MAX_LAUNCH_FOLLOWERS: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryStatus {
    Deferred,
    Drained,
    Unretained,
    Remaining,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ChoiceResponse {
    Options(Options),
    Reserved(Reservation),
    LaunchFailed {
        launch_error: String,
        unconfirmed: bool,
    },
    SavingSuspended {
        suspended_writer: u64,
    },
    Acknowledged,
}

struct LaunchRequest {
    player: Player,
    generation: u64,
    target: PlayTarget,
    stopped_installed: bool,
}

#[derive(Serialize)]
pub(crate) struct Reservation {
    id: u64,
    joined: bool,
    focus_only: bool,
}

enum ReserveOutcome {
    Reserved(Reservation),
    Busy,
}

#[derive(Clone)]
enum InstalledLaunchStatus {
    Prepared(Instant),
    Dispatching,
    Finished(Result<(), String>),
}

struct InstalledLaunch {
    owner: u64,
    application_id: String,
    generation: u64,
    target: PlayTarget,
    status: watch::Sender<InstalledLaunchStatus>,
}

impl InstalledLaunch {
    fn matches(&self, application_id: &str, request: &LaunchRequest) -> bool {
        matches!(request.player, Player::Installed)
            && self.application_id == application_id
            && self.generation == request.generation
            && self.target.same_file(&request.target)
    }
}

struct LaunchFollower {
    owner: u64,
    _slot: OwnedSemaphorePermit,
    until: Instant,
    status: watch::Receiver<InstalledLaunchStatus>,
}

struct LaunchReservations {
    next: u64,
    pending: Option<PendingLaunch>,
    installed: Option<InstalledLaunch>,
    followers: HashMap<u64, LaunchFollower>,
    follower_slots: Arc<Semaphore>,
}

impl Default for LaunchReservations {
    fn default() -> Self {
        Self {
            next: 0,
            pending: None,
            installed: None,
            followers: HashMap::new(),
            follower_slots: Arc::new(Semaphore::new(MAX_LAUNCH_FOLLOWERS)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchPhase {
    Handoff,
    Preloading,
    Dispatch,
}

enum PendingLaunch {
    Prepared {
        id: u64,
        until: Instant,
        request: LaunchRequest,
        phase: LaunchPhase,
    },
    Dispatching(u64),
}

impl LaunchReservations {
    fn expire(&mut self, now: Instant) {
        if matches!(self.pending, Some(PendingLaunch::Prepared { until, .. }) if now >= until) {
            self.pending = None;
            self.installed = None;
        }
        self.followers.retain(|_, follower| follower.until > now);
    }

    fn next_id(&mut self) -> Result<u64> {
        self.next = self.next.checked_add(1).context("reserving playback")?;
        Ok(self.next)
    }

    fn join_installed(
        &mut self,
        application_id: Option<&str>,
        request: &LaunchRequest,
        now: Instant,
    ) -> Result<Option<ReserveOutcome>> {
        self.expire(now);
        let Some(installed) = &self.installed else {
            return Ok(None);
        };
        if !application_id.is_some_and(|id| installed.matches(id, request)) {
            return Ok(Some(ReserveOutcome::Busy));
        }
        let slot = self
            .follower_slots
            .clone()
            .try_acquire_owned()
            .context("too many requests are awaiting the player launch")?;
        let status = installed.status.subscribe();
        let owner = installed.owner;
        let until = match *status.borrow() {
            InstalledLaunchStatus::Prepared(until) => until,
            _ => now + RESERVATION_TTL,
        };
        let id = self.next_id()?;
        self.followers.insert(
            id,
            LaunchFollower {
                _slot: slot,
                owner,
                until,
                status,
            },
        );
        Ok(Some(ReserveOutcome::Reserved(Reservation {
            id,
            joined: true,
            focus_only: false,
        })))
    }

    fn reserve(
        &mut self,
        request: LaunchRequest,
        application_id: Option<String>,
        now: Instant,
    ) -> Result<Reservation> {
        self.expire(now);
        ensure!(self.pending.is_none(), "another player is starting");
        let id = self.next_id()?;
        let until = now + RESERVATION_TTL;
        self.installed = application_id.map(|application_id| InstalledLaunch {
            owner: id,
            application_id,
            generation: request.generation,
            target: request.target.clone(),
            status: watch::Sender::new(InstalledLaunchStatus::Prepared(until)),
        });
        self.pending = Some(PendingLaunch::Prepared {
            id,
            until,
            request,
            phase: LaunchPhase::Handoff,
        });
        Ok(Reservation {
            id,
            joined: false,
            focus_only: false,
        })
    }

    fn advance_preload(&mut self, id: u64, now: Instant, begin: bool) -> Result<()> {
        self.expire(now);
        let (from, to, ttl) = if begin {
            (
                LaunchPhase::Handoff,
                LaunchPhase::Preloading,
                PRELOAD_TTL + RESERVATION_TTL,
            )
        } else {
            (
                LaunchPhase::Preloading,
                LaunchPhase::Dispatch,
                RESERVATION_TTL,
            )
        };
        let Some(PendingLaunch::Prepared {
            id: owner,
            phase,
            until,
            ..
        }) = &mut self.pending
        else {
            anyhow::bail!("the player launch reservation is no longer available");
        };
        ensure!(
            *owner == id && *phase == from,
            "the player launch preparation changed"
        );
        *phase = to;
        *until = if begin {
            now + ttl
        } else {
            (*until).min(now + ttl)
        };
        if let Some(installed) = &self.installed {
            installed
                .status
                .send_replace(InstalledLaunchStatus::Prepared(*until));
        }
        for follower in self
            .followers
            .values_mut()
            .filter(|follower| follower.owner == id)
        {
            follower.until = *until;
        }
        Ok(())
    }

    fn take(
        &mut self,
        id: u64,
        now: Instant,
    ) -> Result<(LaunchRequest, Option<String>, Instant, LaunchPhase)> {
        self.expire(now);
        ensure!(
            matches!(&self.pending, Some(PendingLaunch::Prepared { id: current, .. }) if *current == id),
            "the player launch reservation is no longer available"
        );
        match self.pending.replace(PendingLaunch::Dispatching(id)) {
            Some(PendingLaunch::Prepared {
                request,
                until,
                phase,
                ..
            }) => {
                let application_id = self.installed.as_ref().map(|installed| {
                    installed
                        .status
                        .send_replace(InstalledLaunchStatus::Dispatching);
                    installed.application_id.clone()
                });
                Ok((request, application_id, until, phase))
            }
            _ => anyhow::bail!("the player launch reservation is no longer available"),
        }
    }

    fn take_follower(&mut self, id: u64, now: Instant) -> Result<LaunchFollower> {
        self.expire(now);
        self.followers
            .remove(&id)
            .context("the player launch reservation is no longer available")
    }

    fn cancel(&mut self, id: Option<u64>) {
        if let Some(id) = id {
            self.followers.remove(&id);
        }
        if matches!(&self.pending, Some(PendingLaunch::Prepared { id: current, .. }) if id.is_none_or(|id| id == *current))
        {
            self.pending = None;
            self.installed = None;
        }
    }

    fn is_pending(&mut self, now: Instant) -> bool {
        self.expire(now);
        self.pending.is_some()
    }
}

impl LaunchFollower {
    async fn result(mut self) -> Result<()> {
        loop {
            let status = self.status.borrow_and_update().clone();
            match status {
                InstalledLaunchStatus::Prepared(until) => {
                    match tokio::time::timeout_at(until.into(), self.status.changed()).await {
                        Ok(result) => {
                            result.context("the player launch reservation was canceled")?
                        }
                        Err(_) => ensure!(
                            !matches!(*self.status.borrow(), InstalledLaunchStatus::Prepared(current) if current <= until),
                            "the player launch reservation expired"
                        ),
                    }
                }
                InstalledLaunchStatus::Dispatching => self
                    .status
                    .changed()
                    .await
                    .context("the player launch was interrupted")?,
                InstalledLaunchStatus::Finished(result) => {
                    return result.map_err(anyhow::Error::msg);
                }
            }
        }
    }
}

struct LaunchDispatch<'a> {
    players: &'a NativePlayers,
    id: u64,
}

struct LaunchSubmission {
    until: Instant,
    unconfirmed: Arc<AtomicBool>,
    prepared: bool,
}

impl LaunchSubmission {
    fn check_deadline(&self) -> Result<()> {
        ensure!(
            Instant::now() < self.until,
            "the player launch reservation expired"
        );
        Ok(())
    }
}

impl LaunchDispatch<'_> {
    fn report_installed(&self, result: &Result<()>) {
        let mut reservations = self.players.launch_reservations();
        if matches!(reservations.pending, Some(PendingLaunch::Dispatching(id)) if id == self.id)
            && let Some(installed) = reservations.installed.take()
        {
            reservations.pending = None;
            installed
                .status
                .send_replace(InstalledLaunchStatus::Finished(
                    result.as_ref().map(|_| ()).map_err(ToString::to_string),
                ));
        }
    }
}

impl Drop for LaunchDispatch<'_> {
    fn drop(&mut self) {
        let mut reservations = self.players.launch_reservations();
        if matches!(reservations.pending, Some(PendingLaunch::Dispatching(id)) if id == self.id) {
            reservations.pending = None;
            reservations.installed = None;
        }
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct PlayTarget {
    profile_id: String,
    torrent_id: String,
    file_id: String,
    credential: Option<String>,
    start_at: Option<f64>,
}

impl PlayTarget {
    fn same_file(&self, other: &Self) -> bool {
        self.profile_id == other.profile_id
            && self.torrent_id == other.torrent_id
            && self.file_id == other.file_id
            && self.credential == other.credential
    }
}

struct LiveSession {
    target: PlayTarget,
    file: watch::Receiver<String>,
    action: watch::Sender<SessionAction>,
    focus: mpsc::Sender<()>,
    ready: watch::Receiver<Option<bool>>,
    task: tokio::task::JoinHandle<()>,
}

impl LiveSession {
    fn matches(&self, target: &PlayTarget) -> bool {
        self.file.borrow().as_str() == target.file_id
            && self.target.profile_id == target.profile_id
            && self.target.torrent_id == target.torrent_id
            && self.target.credential == target.credential
    }

    fn starting(&self) -> bool {
        !self.task.is_finished() && self.ready.borrow().is_none()
    }

    async fn stop(self, action: SessionAction) -> Result<()> {
        let _ = self.action.send(action);
        self.task.await?;
        Ok(())
    }
}

#[derive(Default)]
struct LaunchIdentity {
    #[cfg(any(target_os = "linux", windows))]
    installed_dispatch: AsyncMutex<()>,
    #[cfg(target_os = "macos")]
    installed_dispatch: Mutex<()>,
    stopping: AtomicBool,
    generation: AtomicU64,
}

impl LaunchIdentity {
    #[cfg(target_os = "macos")]
    fn dispatch_lock(&self) -> MutexGuard<'_, ()> {
        self.installed_dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn admits(&self, generation: u64) -> bool {
        !self.is_stopping() && self.generation() == generation
    }

    fn submit<T>(&self, generation: u64, submit: impl FnOnce() -> T) -> Result<T> {
        // Order OS submission against invalidation without holding the lock
        // while waiting for the selected player to acknowledge the handoff.
        #[cfg(any(target_os = "linux", windows))]
        let _dispatch = self.installed_dispatch.blocking_lock();
        #[cfg(target_os = "macos")]
        let _dispatch = self.dispatch_lock();
        ensure!(self.admits(generation), "playback identity changed");
        Ok(submit())
    }

    #[cfg(any(target_os = "linux", windows))]
    fn prepare_and_submit<T, R>(
        &self,
        generation: u64,
        prepare: impl FnOnce() -> Result<T>,
        submit: impl FnOnce(T) -> R,
    ) -> Result<R> {
        ensure!(self.admits(generation), "playback identity changed");
        let prepared = prepare()?;
        self.submit(generation, || submit(prepared))
    }
}

pub(crate) struct NativePlayers {
    origin: Url,
    capability_key: String,
    preferences: Arc<PreferenceStore>,
    background_recovery: AsyncMutex<()>,
    recovery_status: Mutex<RecoveryStatus>,
    journal_version: JournalVersion,
    journal_warning_shown: AtomicBool,
    recovery: Arc<AsyncMutex<ProgressRecovery>>,
    session: RwLock<Option<LiveSession>>,
    reservations: Mutex<LaunchReservations>,
    installed_active: AtomicBool,
    #[cfg(target_os = "macos")]
    installed_playlist: Mutex<Option<tempfile::NamedTempFile>>,
    #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
    installed_playback: Mutex<Option<InstalledPlayback>>,
    launch_identity: Arc<LaunchIdentity>,
    progress_identity: ProgressIdentity,
    watch_document: AtomicU64,
    native_unconfirmed: Arc<AtomicBool>,
}

#[cfg(windows)]
type InstalledPlayback = (tempfile::TempPath, NativeMediaUrl);
#[cfg(all(target_os = "linux", feature = "service-player"))]
type InstalledPlayback = NativeMediaUrl;

#[derive(Default)]
struct NativePlayersSlot(Mutex<Option<Arc<NativePlayers>>>);

impl NativePlayers {
    pub(crate) fn current(app: &AppHandle) -> Option<Arc<Self>> {
        app.try_state::<NativePlayersSlot>()?.0.lock().ok()?.clone()
    }

    pub(crate) fn for_window(app: &AppHandle, origin: &Url) -> Option<Arc<Self>> {
        Self::current(app)
            .filter(|players| players.origin == *origin && !players.launch_identity.is_stopping())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn clear(app: &AppHandle) {
        if let Some(slot) = app.try_state::<NativePlayersSlot>()
            && let Ok(mut players) = slot.0.lock()
        {
            players.take();
        }
    }

    #[cfg(feature = "service-player")]
    pub(crate) async fn retire_service_origin(app: &AppHandle, origin: &Url) -> Result<bool> {
        let Some(players) = Self::current(app)
            .filter(|players| players.origin != *origin || players.launch_identity.is_stopping())
        else {
            return Ok(false);
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        players.shutdown(tokio::time::sleep_until(deadline)).await?;
        // A final command from the closed page can still own this journal.
        // Do not let a new local state write until the old writer has left.
        drop(
            tokio::time::timeout_at(deadline, players.recovery.lock())
                .await
                .context("waiting for progress from the previous local service")?,
        );
        let slot = app.state::<NativePlayersSlot>();
        let mut active = slot
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("native player choices state"))?;
        if active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &players))
        {
            active.take();
        }
        Ok(true)
    }

    pub fn attach(app: &AppHandle, origin: Url, data_dir: &Path) -> Result<()> {
        if Self::current(app).is_some_and(|players| players.origin == origin) {
            return Ok(());
        }
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|error| anyhow::anyhow!("{error}"))?;
        let capability_key = URL_SAFE_NO_PAD.encode(secret);
        let preferences = PreferenceStore::shared(app).inspect_err(|error| {
            use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

            // No local bridge is installed on failure, so Settings cannot report it.
            if let Some(message) =
                startup_settings_warning(error, crate::window::locale().as_deref())
            {
                app.dialog()
                    .message(message)
                    .kind(MessageDialogKind::Warning)
                    .show(|_| {});
            }
        })?;
        app.add_capability(
            serde_json::json!({
                "identifier": "local-native-player",
                "local": false,
                "remote": { "urls": [format!("{}/*", origin.origin().ascii_serialization())] },
                "windows": [crate::window::MAIN_WINDOW],
                "permissions": ["allow-player-choice"]
            })
            .to_string()
            .as_str(),
        )?;
        let recovery = ProgressRecovery::new(origin.clone(), data_dir)?;
        #[cfg(feature = "service-player")]
        let recovery = {
            let mut recovery = recovery;
            recovery.require_local_service()?;
            recovery
        };
        let journal_version = recovery.journal_version();
        let recovery = Arc::new(AsyncMutex::new(recovery));
        app.manage(NativePlayersSlot::default());
        let slot = app.state::<NativePlayersSlot>();
        let mut players = slot
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("native player choices state"))?;
        ensure!(
            players.is_none(),
            "native player choices were already initialized"
        );
        *players = Some(Arc::new(Self {
            origin,
            capability_key,
            preferences,
            background_recovery: AsyncMutex::new(()),
            recovery_status: Mutex::new(RecoveryStatus::Deferred),
            journal_version,
            journal_warning_shown: AtomicBool::new(false),
            recovery,
            session: RwLock::new(None),
            reservations: Mutex::new(LaunchReservations::default()),
            installed_active: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            installed_playlist: Mutex::new(None),
            #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
            installed_playback: Mutex::new(None),
            launch_identity: Arc::default(),
            progress_identity: ProgressIdentity::default(),
            watch_document: AtomicU64::new(0),
            native_unconfirmed: Arc::new(AtomicBool::new(false)),
        }));
        Ok(())
    }

    fn take_journal_warning(&self) -> Option<u32> {
        let required = self.journal_version.required();
        if self
            .journal_warning_shown
            .swap(required.is_some(), Ordering::AcqRel)
        {
            return None;
        }
        required
    }

    fn recovery_status(&self) -> MutexGuard<'_, RecoveryStatus> {
        self.recovery_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn recover_background(
        &self,
        profile_id: &str,
        credential: Option<&str>,
    ) -> Result<Option<u64>> {
        let authority = self.progress_identity.authority();
        // A skipped poll still needs a retry. Keep any known backlog visible.
        {
            let mut status = self.recovery_status();
            if *status == RecoveryStatus::Drained {
                *status = RecoveryStatus::Deferred;
            }
        }
        let Ok(_background) = self.background_recovery.try_lock() else {
            return Ok(None);
        };
        let Ok(mut recovery) = self.recovery.try_lock() else {
            return Ok(None);
        };
        let remaining = recovery
            .recover_pending(profile_id, credential, || {
                authority.admits_write() && !self.launch_identity.is_stopping()
            })
            .await;
        {
            let mut status = self.recovery_status();
            ensure!(authority.admits_write(), "playback identity changed");
            *status = match remaining {
                Ok(0) if recovery.has_unretained_final(profile_id) => RecoveryStatus::Unretained,
                Ok(0) => RecoveryStatus::Drained,
                _ => RecoveryStatus::Remaining,
            };
            // The next options poll carries the actionable warning. A generic
            // rejection here would briefly show the wrong message first.
            if self.journal_version.required().is_some() {
                return Ok(None);
            }
            remaining?;
            self.native_unconfirmed.store(false, Ordering::Release);
        }
        Ok(recovery
            .suspended_built_in_writer(profile_id, self.watch_document.load(Ordering::Acquire)))
    }

    // Wait for a background retry, but never queue behind a native player
    // that owns recovery for the entire playback session.
    async fn built_in_recovery(&self) -> Result<tokio::sync::MutexGuard<'_, ProgressRecovery>> {
        let _background = self.background_recovery.lock().await;
        self.recovery
            .try_lock()
            .context("a player handoff is in progress")
    }

    pub(crate) fn prepare_watch_document(&self, window: &WebviewWindow) {
        let document = self.watch_document.fetch_add(1, Ordering::AcqRel) + 1;
        if let Err(error) = window.eval(format!(
            "window.__TORRPLAY_PLAYER_CHOICE__?.setWatchDocument({document})"
        )) {
            tracing::warn!(%error, "could not bind the local player to the loaded page");
        }
    }

    pub fn initialization_script(&self) -> String {
        format!(
            "if (window === window.top && location.origin === {} &&
                location.pathname !== '/demo' && !location.pathname.startsWith('/demo/')) {{
                const key = {};
                let documentId = 0;
                let documentLoaded;
                // A stalled page load or failed binding must not block the save queue.
                let documentReady;
                async function waitForDocument() {{
                    documentReady ??= new Promise(resolve => {{
                        const timer = setTimeout(resolve, 2000);
                        documentLoaded = () => {{ clearTimeout(timer); resolve(); }};
                    }});
                    await documentReady;
                    if (!documentId) throw new DOMException('Playback document unavailable', 'TimeoutError');
                }}
                const send = (choice) => window.__TAURI_INTERNALS__.invoke('player_choice', {{ key, choice }});
                const playTarget = ({{ profile_id, torrent_id, file_id, credential }}) =>
                    ({{ profile_id, torrent_id, file_id, credential }});
                const snapshot = (choice) => {{
                    const {{ action }} = choice;
                    switch (action) {{
                        case 'options':
                        case 'pick_application':
                        case 'clear_application':
                        case 'invalidate':
                            return {{ action }};
                        case 'set':
                            return {{ action, player: choice.player }};
                        case 'set_torrplayer_buffer':
                            return {{ action, preset: choice.preset }};
                        case 'stop':
                            return {{ action, stopped_installed: choice.stopped_installed }};
                        case 'recover':
                            return {{ action, profile_id: choice.profile_id, credential: choice.credential }};
                        case 'save_built_in': {{
                            const {{ position_seconds, duration_seconds, viewed }} = choice.sample;
                            return {{ action, target: playTarget(choice.target), terminal: choice.terminal,
                                visit: {{ document: documentId, number: choice.visit }}, expected_revision: choice.expected_revision,
                                sample: {{ position_seconds, duration_seconds, viewed }} }};
                        }}
                        case 'launch':
                            return {{ action, player: choice.player, generation: choice.generation,
                                stopped_installed: choice.stopped_installed, target: playTarget(choice.target) }};
                        default:
                            throw new Error('Unknown player choice');
                    }}
                }};
                const invoke = async (choice, before) => {{
                    if (choice.action !== 'launch' || choice.player === 'built_in') {{
                        if (before) await before();
                        return send(choice);
                    }}
                    const reserved = await send({{ ...choice, action: 'reserve_launch' }});
                    if (!reserved) return null;
                    const {{ id: reservation, joined, focus_only }} = reserved;
                    try {{
                        const preparation = joined || focus_only ? undefined : {{
                            begin: () => send({{ action: 'begin_preload', reservation }}),
                            finish: () => send({{ action: 'finish_preload', reservation }}),
                        }};
                        const start_at = before ? await before(joined, preparation) : undefined;
                        if (joined) return await send({{ action: 'join_launch', reservation }});
                        const result = await send({{ action: 'launch_reserved', reservation, start_at }});
                        if (result?.launch_error) {{
                            const error = new Error(result.launch_error);
                            if (!result.unconfirmed) error.name = 'LaunchRejected';
                            throw error;
                        }}
                        return result;
                    }} catch (error) {{
                        await send({{ action: 'cancel_launch', reservation }}).catch(() => {{}});
                        throw error;
                    }}
                }};
                const bridge = async (request, before) => {{
                    if (request.action === 'save_built_in' && !documentId) await waitForDocument();
                    const choice = snapshot(request);
                    if (['launch', 'pick_application', 'clear_application'].includes(choice.action) &&
                        !navigator.userActivation?.isActive) {{
                        throw new Error('Player choice requires user activation');
                    }}
                    return invoke(choice, before);
                }};
                Object.defineProperty(bridge, 'setWatchDocument', {{ value: (id) => {{
                    documentId = Math.max(documentId, id);
                    documentLoaded?.();
                }} }});
                Object.defineProperty(bridge, 'playbackAction', {{ value: () => {{
                    if (!navigator.userActivation?.isActive) return;
                    let used = false;
                    return async (request, before) => {{
                        if (used) throw new Error('Playback action already used');
                        used = true;
                        const choice = snapshot(request);
                        if (choice.action !== 'launch') throw new Error('Expected a playback launch');
                        return invoke(choice, before);
                    }};
                }} }});
                Object.defineProperty(window, '__TORRPLAY_PLAYER_CHOICE__', {{ value: bridge }});
            }}",
            serde_json::json!(self.origin.origin().ascii_serialization()),
            serde_json::json!(self.capability_key),
        )
    }

    /// Called on a blocking worker. Inspect external bundles without
    /// holding the settings lock, then recheck the ID before saving.
    fn preference_options(&self, choice: Choice, picked: Option<String>) -> Result<Options> {
        let snapshot = match choice {
            Choice::Set { player } => {
                let application = self.preferences.snapshot().application_id.clone();
                match player {
                    Player::Installed => ensure!(
                        application
                            .as_deref()
                            .and_then(installed_player_name)
                            .is_some(),
                        "the selected player is unavailable"
                    ),
                    Player::Torrplay => ensure!(
                        configured_player().is_some(),
                        "the selected player is unavailable"
                    ),
                    Player::BuiltIn => {}
                }
                self.preferences.update(|next| {
                    ensure!(
                        player != Player::Installed || next.application_id == application,
                        "the selected application changed"
                    );
                    next.player = player;
                    Ok(())
                })?
            }
            Choice::SetTorrplayerBuffer { preset } => self.preferences.update(|next| {
                next.torrplayer_buffer = preset;
                Ok(())
            })?,
            Choice::PickApplication if picked.is_some() => self.preferences.update(|next| {
                next.application_id = picked;
                Ok(())
            })?,
            Choice::ClearApplication => self.preferences.update(|next| {
                next.application_id = None;
                if next.player == Player::Installed {
                    next.player = Player::BuiltIn;
                }
                Ok(())
            })?,
            _ => self.preferences.snapshot(),
        };
        Ok(self.options(&snapshot))
    }

    fn options(&self, preferences: &Preferences) -> Options {
        let torrplay = configured_player().is_some();
        let installed = preferences
            .application_id
            .as_deref()
            .and_then(installed_player_name);
        let (
            installed_active,
            external,
            torrplay_active,
            launch_pending,
            torrplay_starting,
            installed_starting,
        ) = {
            let session = self.session.try_read();
            let installed_active = self.installed_active.load(Ordering::Acquire);
            let (launch_pending, installed_starting) = {
                let mut reservations = self.launch_reservations();
                (
                    reservations.is_pending(Instant::now()),
                    reservations.installed.is_some(),
                )
            };
            let torrplay_starting = session
                .as_ref()
                .is_ok_and(|session| session.as_ref().is_some_and(LiveSession::starting));
            let torrplay_active = session.as_ref().is_ok_and(|session| {
                session
                    .as_ref()
                    .is_some_and(|session| !session.task.is_finished())
            });
            // Installed playback can require stop confirmation even after the
            // app has closed. A reservation or a busy session can also block playback.
            let external =
                installed_active || torrplay_active || launch_pending || session.is_err();
            (
                installed_active,
                external,
                torrplay_active,
                launch_pending,
                torrplay_starting,
                installed_starting,
            )
        };
        let recovery = *self.recovery_status();
        let native_unconfirmed = self.native_unconfirmed.load(Ordering::Acquire);
        let required_progress_version = self.journal_version.required();
        Options {
            player: preferences.player,
            generation: self.launch_identity.generation(),
            preferences_revision: preferences.revision,
            torrplay,
            torrplayer_buffer: preferences.torrplayer_buffer,
            installed,
            installed_configured: preferences.application_id.is_some(),
            installed_active,
            recovery_pending: required_progress_version.is_none()
                && (native_unconfirmed
                    || matches!(
                        recovery,
                        RecoveryStatus::Deferred | RecoveryStatus::Remaining
                    )),
            required_progress_version,
            unconfirmed: required_progress_version.is_some()
                || native_unconfirmed
                || matches!(
                    recovery,
                    RecoveryStatus::Unretained | RecoveryStatus::Remaining
                ),
            external,
            torrplay_active,
            launch_pending,
            torrplay_starting,
            installed_starting,
        }
    }

    fn launch_reservations(&self) -> MutexGuard<'_, LaunchReservations> {
        self.reservations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn reserve_launch(&self, request: LaunchRequest) -> Result<ReserveOutcome> {
        ensure!(
            matches!(request.player, Player::Torrplay | Player::Installed),
            "only external playback can be reserved"
        );
        let application_id = if matches!(request.player, Player::Installed) {
            self.preferences.snapshot().application_id.clone()
        } else {
            None
        };
        // Share session access with options polling while still detecting an active handoff.
        let session = self.session.try_read();
        let mut reservations = self.launch_reservations();
        let now = Instant::now();
        ensure!(
            self.launch_identity.admits(request.generation),
            "playback identity changed"
        );
        if let Some(outcome) =
            reservations.join_installed(application_id.as_deref(), &request, now)?
        {
            return Ok(outcome);
        }
        ensure!(
            !matches!(request.player, Player::Installed) || application_id.is_some(),
            "choose an installed player in Settings"
        );
        let session = session.context("another player is starting")?;
        ensure!(
            session.as_ref().is_none_or(|active| {
                !active.starting()
                    || (matches!(request.player, Player::Torrplay)
                        && active.matches(&request.target))
            }),
            "another player is starting"
        );
        ensure!(
            request.stopped_installed || !self.installed_active.load(Ordering::Acquire),
            "close the installed player before starting playback"
        );
        let focus_only = matches!(request.player, Player::Torrplay)
            && session.as_ref().is_some_and(|active| {
                !active.task.is_finished() && active.matches(&request.target)
            });
        let mut reservation = reservations.reserve(request, application_id, now)?;
        reservation.focus_only = focus_only;
        Ok(ReserveOutcome::Reserved(reservation))
    }

    async fn join_launch(&self, id: u64) -> Result<()> {
        let follower = self
            .launch_reservations()
            .take_follower(id, Instant::now())?;
        follower.result().await
    }

    async fn launch_reserved(
        &self,
        id: u64,
        start_at: Option<f64>,
        window: Option<WebviewWindow>,
        unconfirmed: Arc<AtomicBool>,
    ) -> Result<()> {
        let (mut request, application_id, until, phase) =
            self.launch_reservations().take(id, Instant::now())?;
        let submission = LaunchSubmission {
            until,
            unconfirmed,
            prepared: phase == LaunchPhase::Dispatch,
        };
        request.target.start_at = start_at;
        let dispatch = LaunchDispatch { players: self, id };
        match request.player {
            Player::Torrplay => {
                self.launch(
                    request.target,
                    request.stopped_installed,
                    request.generation,
                    dispatch,
                    window,
                    submission,
                )
                .await
            }
            Player::Installed => {
                ensure!(
                    submission.prepared,
                    "the installed player launch was not prepared"
                );
                let result = self
                    .launch_installed(
                        application_id
                            .context("the installed player reservation has no application")?,
                        request.target,
                        request.stopped_installed,
                        request.generation,
                        submission,
                    )
                    .await;
                dispatch.report_installed(&result);
                result
            }
            Player::BuiltIn => anyhow::bail!("only external playback can be reserved"),
        }
    }

    /// Called with the session lock held so the launch result cannot change
    /// between checking for an outstanding handoff and starting playback.
    fn confirm_handoff(&self, stopped: bool) -> Result<()> {
        ensure!(
            !self.launch_identity.is_stopping(),
            "the application is shutting down"
        );
        ensure!(
            stopped || !self.installed_active.load(Ordering::Acquire),
            "close the installed player before starting playback"
        );
        if stopped {
            #[cfg(target_os = "macos")]
            self.remove_installed_playlist();
            #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
            self.withdraw_installed_playback();
            self.installed_active.store(false, Ordering::Release);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn remove_installed_playlist(&self) {
        let playlist = self
            .installed_playlist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(playlist);
    }

    /// Tauri can stop the event loop before the server thread finishes.
    #[cfg(target_os = "macos")]
    pub fn withdraw_installed_playlist_on_exit(&self) {
        {
            let _dispatch = self.launch_identity.dispatch_lock();
            self.invalidate_pending_launches(|| {
                self.launch_identity.stopping.store(true, Ordering::Release)
            });
        }
        self.remove_installed_playlist();
    }

    // Order invalidation with installed dispatch unless shutdown was forced.
    fn invalidate_pending_launches(&self, invalidate: impl FnOnce()) {
        let mut reservations = self.launch_reservations();
        invalidate();
        self.launch_identity
            .generation
            .fetch_add(1, Ordering::AcqRel);
        reservations.cancel(None);
    }

    #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
    fn withdraw_installed_playback(&self) {
        let playback = self
            .installed_playback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(playback);
    }

    async fn launch_installed(
        &self,
        id: String,
        target: PlayTarget,
        stopped_installed: bool,
        generation: u64,
        submission: LaunchSubmission,
    ) -> Result<()> {
        let mut active = self.session.write().await;
        ensure!(
            !active.as_ref().is_some_and(LiveSession::starting),
            "another player is starting"
        );
        ensure!(
            self.launch_identity.generation() == generation,
            "playback identity changed"
        );
        self.confirm_handoff(stopped_installed)?;
        if let Some(previous) = active.take() {
            previous.stop(SessionAction::Finish).await?;
        }
        let recovery = self.recovery.lock().await;
        let (_, url) = prepare(&recovery, &self.origin, target).await?;
        #[cfg(any(target_os = "linux", windows))]
        drop(recovery);
        #[cfg(target_os = "macos")]
        let url = url.into_url();
        #[cfg(windows)]
        {
            let identity = self.launch_identity.clone();
            let playback = tokio::task::spawn_blocking(move || {
                identity.prepare_and_submit(
                    generation,
                    || {
                        let executable = windows_player_executable(&id)
                            .context("the installed player is unavailable")?;
                        let playlist = windows_playlist(url.as_str())?;
                        Ok((executable, playlist, url))
                    },
                    |(executable, playlist, url)| {
                        submission.check_deadline()?;
                        // The user's chosen executable gets one file argument.
                        // Keep the playback token or relay URL out of its command line.
                        std::process::Command::new(executable)
                            .arg(&playlist)
                            .spawn()
                            .context("the installed player could not open the playlist")?;
                        Ok::<_, anyhow::Error>((playlist, url))
                    },
                )?
            })
            .await??;
            *self
                .installed_playback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(playback);
        }
        #[cfg(target_os = "linux")]
        {
            let identity = self.launch_identity.clone();
            let playback = tokio::task::spawn_blocking(move || {
                launch_linux_application(&identity, generation, &id, url.url(), &submission)?;
                Ok::<_, anyhow::Error>(url)
            })
            .await??;
            #[cfg(feature = "service-player")]
            {
                *self
                    .installed_playback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(playback);
            }
            #[cfg(not(feature = "service-player"))]
            drop(playback);
        }
        #[cfg(target_os = "macos")]
        {
            use crate::macos_installed_player::{self, LaunchOutcome};

            let playlist = macos_installed_player::prepare_playlist(id.clone(), url).await?;
            let path = playlist.path().to_owned();
            {
                let mut slot = self
                    .installed_playlist
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                ensure!(
                    self.launch_identity.admits(generation),
                    "playback identity changed"
                );
                *slot = Some(playlist);
            }
            let outcome = macos_installed_player::launch(&id, &path, |submit| {
                self.launch_identity.submit(generation, || {
                    submission.check_deadline()?;
                    submit();
                    Ok(())
                })?
            })
            .await;
            match outcome {
                Ok(LaunchOutcome::Accepted) => {}
                Ok(LaunchOutcome::Unconfirmed) => {
                    submission.unconfirmed.store(true, Ordering::Release);
                    // Prevent a delayed open from reading the credential. If
                    // the player already read it, require stop confirmation.
                    self.installed_active.store(true, Ordering::Release);
                    self.remove_installed_playlist();
                    anyhow::bail!("the installed player launch could not be confirmed");
                }
                Err(error) => {
                    self.remove_installed_playlist();
                    return Err(error);
                }
            }
        }
        self.installed_active.store(true, Ordering::Release);
        Ok(())
    }

    pub async fn stop(&self, action: SessionAction) -> Result<()> {
        {
            #[cfg(any(target_os = "linux", windows))]
            let _dispatch = self.launch_identity.installed_dispatch.lock().await;
            #[cfg(target_os = "macos")]
            let _dispatch = self.launch_identity.dispatch_lock();
            self.invalidate_pending_launches(|| {
                if action == SessionAction::Cancel {
                    self.progress_identity.invalidate();
                    *self.recovery_status() = RecoveryStatus::Deferred;
                }
            });
        }
        let mut active = self.session.write().await;
        #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
        if action == SessionAction::Cancel {
            self.withdraw_installed_playback();
        }
        if let Some(session) = active.take() {
            session.stop(action).await?;
        }
        Ok(())
    }

    pub async fn shutdown(&self, hurry: impl Future<Output = ()>) -> Result<()> {
        tokio::pin!(hurry);
        {
            #[cfg(any(target_os = "linux", windows))]
            let dispatch = tokio::select! {
                biased;
                dispatch = self.launch_identity.installed_dispatch.lock() => Some(dispatch),
                () = &mut hurry => None,
            };
            #[cfg(target_os = "macos")]
            let _dispatch = self.launch_identity.dispatch_lock();
            self.invalidate_pending_launches(|| {
                self.launch_identity.stopping.store(true, Ordering::Release)
            });
            #[cfg(any(target_os = "linux", windows))]
            ensure!(
                dispatch.is_some(),
                "a pending player launch did not settle before forced shutdown"
            );
        }
        let active = tokio::select! {
            biased;
            active = self.session.write() => Some(active),
            () = &mut hurry => None,
        };
        #[cfg(target_os = "macos")]
        self.remove_installed_playlist();
        let mut active =
            active.context("a pending player launch did not settle before forced shutdown")?;
        #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
        self.withdraw_installed_playback();
        if let Some(session) = active.as_mut() {
            let _ = session.action.send(SessionAction::Finish);
            let result = tokio::select! {
                biased;
                result = &mut session.task => result,
                () = &mut hurry => anyhow::bail!("TorrPlayer did not finish before forced shutdown"),
            };
            active.take();
            result?;
        }
        Ok(())
    }

    async fn switch_to_built_in(
        &self,
        stopped_installed: bool,
        generation: Option<u64>,
    ) -> Result<()> {
        let launch_sequence = {
            let mut reservations = self.launch_reservations();
            ensure!(
                !reservations.is_pending(Instant::now()),
                "another player is starting"
            );
            reservations.next
        };
        // Options reads only take a snapshot. Give them time to release the
        // lock without queuing behind a long-running handoff indefinitely.
        let mut active = tokio::time::timeout(SESSION_WRITE_WAIT, self.session.write())
            .await
            .context("another player is starting")?;
        {
            let mut reservations = self.launch_reservations();
            // A launch can start and finish before the session writer wakes.
            ensure!(
                reservations.next == launch_sequence && !reservations.is_pending(Instant::now()),
                "another player is starting"
            );
        }
        ensure!(
            !active.as_ref().is_some_and(LiveSession::starting),
            "another player is starting"
        );
        ensure!(
            generation.is_none_or(|generation| self.launch_identity.generation() == generation),
            "playback identity changed"
        );
        self.confirm_handoff(stopped_installed)?;
        if let Some(session) = active.take() {
            session.stop(SessionAction::Finish).await?;
        }
        Ok(())
    }

    async fn launch(
        &self,
        target: PlayTarget,
        stopped_installed: bool,
        generation: u64,
        dispatch: LaunchDispatch<'_>,
        window: Option<WebviewWindow>,
        submission: LaunchSubmission,
    ) -> Result<()> {
        let authority = self.progress_identity.authority();
        let mut ready = {
            let mut active = self.session.write().await;
            ensure!(
                self.launch_identity.generation() == generation,
                "playback identity changed"
            );
            if let Some(session) = active.as_ref() {
                ensure!(
                    !session.starting() || session.matches(&target),
                    "another player is starting"
                );
            }
            self.confirm_handoff(stopped_installed)?;
            if let Some(session) = active
                .as_ref()
                .filter(|session| !session.task.is_finished() && session.matches(&target))
            {
                // Coalesce repeated requests while the player is busy.
                submission.check_deadline()?;
                let _ = session.focus.try_send(());
                session.ready.clone()
            } else {
                ensure!(
                    submission.prepared,
                    "the TorrPlayer launch was not prepared"
                );
                if let Some(previous) = active.take() {
                    previous.stop(SessionAction::Finish).await?;
                }
                ensure!(
                    self.launch_identity.generation() == generation,
                    "playback identity changed"
                );
                let path = configured_player().context("TorrPlayer is unavailable")?;
                let (action, mut stop) = watch::channel(SessionAction::Play);
                let (focus, focus_requests) = mpsc::channel(1);
                let (send, ready) = watch::channel(None);
                let (current_file, file) = watch::channel(target.file_id.clone());
                let origin = self.origin.clone();
                let identity = self.launch_identity.clone();
                {
                    let mut status = self.recovery_status();
                    if *status == RecoveryStatus::Unretained {
                        *status = RecoveryStatus::Deferred;
                    }
                }
                let unconfirmed = self.native_unconfirmed.clone();
                let recovery = self.recovery.clone();
                let preferences = self.preferences.clone();
                let requested = target.clone();
                let task = tokio::spawn(async move {
                    let mut recovery = tokio::select! {
                        biased;
                        _ = stop.changed() => return,
                        recovery = recovery.lock() => recovery,
                    };
                    let prepared = tokio::select! {
                        biased;
                        _ = stop.changed() => return,
                        prepared = prepare(&recovery, &origin, requested) => prepared,
                    };
                    let (mut playback, url) = match prepared {
                        Ok(prepared) => prepared,
                        Err(_) => {
                            let _ = send.send(Some(false));
                            return;
                        }
                    };
                    let credential = playback.credential.as_deref();
                    let episodes = if playback.series {
                        tokio::select! {
                            biased;
                            _ = stop.changed() => return,
                            episodes = EpisodeOrder::read(&recovery, &playback) => episodes.unwrap_or_default(),
                        }
                    } else {
                        EpisodeOrder::default()
                    };
                    if *stop.borrow() != SessionAction::Play || !identity.admits(generation) {
                        return;
                    }
                    recovery.begin_local_playback();
                    // Recovery may be writing the journal on a blocking worker.
                    // Keep its lock until that operation has settled.
                    let recovered = recovery
                        .resume(&playback.key, &playback.torrent_id, credential, || {
                            authority.admits_write() && *stop.borrow() == SessionAction::Play
                        })
                        .await;
                    unconfirmed.store(
                        recovered.is_err() || recovery.resume_unconfirmed(&playback.key),
                        Ordering::Release,
                    );
                    let start_at = playback
                        .start_at
                        .or(recovered
                            .ok()
                            .flatten()
                            .map(|progress| progress.position_seconds))
                        .unwrap_or_default();
                    if *stop.borrow() != SessionAction::Play || !identity.admits(generation) {
                        return;
                    }
                    playback.start_at = Some(start_at);
                    #[cfg(windows)]
                    let _setup_lease = match windows_player_lease(&path) {
                        Ok(lease) => lease,
                        Err(error) => {
                            tracing::warn!(%error, "could not lease the TorrPlayer executable");
                            let _ = send.send(Some(false));
                            return;
                        }
                    };
                    #[cfg(target_os = "linux")]
                    let dispatch_guard = identity.installed_dispatch.lock().await;
                    if let Err(error) = recovery.verify_local_service().await {
                        tracing::warn!(%error, "could not verify the local service for TorrPlayer");
                        let _ = send.send(Some(false));
                        return;
                    }
                    #[cfg(windows)]
                    let dispatch_guard = identity.installed_dispatch.lock().await;
                    let companion = match Companion::start(
                        &path,
                        url.as_str(),
                        start_at,
                        playback.title.as_deref(),
                        |command| {
                            #[cfg(any(target_os = "linux", windows))]
                            let _dispatch = dispatch_guard;
                            #[cfg(target_os = "macos")]
                            let _dispatch = identity.dispatch_lock();
                            ensure!(identity.admits(generation), "playback identity changed");
                            submission.check_deadline()?;
                            let buffer = preferences.published.borrow();
                            command
                                .env("TORRPLAY_BUFFER_PRESET", buffer.torrplayer_buffer.as_str());
                            let child = command.spawn().context("starting TorrPlayer")?;
                            drop(buffer);
                            submission.unconfirmed.store(true, Ordering::Release);
                            Ok(child)
                        },
                    )
                    .await
                    {
                        Ok(companion) => companion,
                        Err(_) => {
                            let _ = send.send(Some(false));
                            return;
                        }
                    };
                    let (report, receive) = oneshot::channel::<Result<()>>();
                    let events = async {
                        let result = receive.await;
                        if matches!(result, Ok(Err(_))) {
                            // The companion reports an explicit startup failure only after reaping.
                            submission.unconfirmed.store(false, Ordering::Release);
                        }
                        let _ = send.send(Some(result.is_ok_and(|result| result.is_ok())));
                    };
                    let (result, ()) = tokio::join!(
                        companion.run(
                            &mut recovery,
                            playback,
                            url,
                            EpisodeNavigation::new(episodes, origin, current_file)
                                .with_window(window),
                            SessionControl {
                                action: stop,
                                focus: focus_requests,
                                ready: report,
                                allow_startup_recovery: true,
                                unconfirmed,
                                authority,
                            },
                        ),
                        events,
                    );
                    if result.is_err() {
                        tracing::warn!(
                            "TorrPlayer stopped with an unconfirmed save or playback error"
                        );
                    }
                });
                *active = Some(LiveSession {
                    target,
                    file,
                    action,
                    focus,
                    ready: ready.clone(),
                    task,
                });
                ready
            }
        };
        // The session now keeps built-in playback blocked and can share its
        // startup result with another request for the same target.
        drop(dispatch);
        loop {
            if let Some(started) = *ready.borrow_and_update() {
                ensure!(started, "TorrPlayer did not start");
                return Ok(());
            }
            ready
                .changed()
                .await
                .context("TorrPlayer launch was canceled")?;
        }
    }
}

pub(crate) fn valid_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|value| {
        value.len() == 26
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || (b'2'..=b'7').contains(&byte))
    })
}

async fn prepare(
    recovery: &ProgressRecovery,
    origin: &Url,
    target: PlayTarget,
) -> Result<(FilePlayback, NativeMediaUrl)> {
    let playback = file_playback(recovery, target).await?;
    let url = playback_url(recovery, origin, &playback).await?;
    Ok((playback, url))
}

pub(crate) async fn playback_url(
    recovery: &ProgressRecovery,
    origin: &Url,
    playback: &FilePlayback,
) -> Result<NativeMediaUrl> {
    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    if recovery.is_remote() {
        return crate::remote::playback::retry_media(recovery, origin, playback).await;
    }
    let credential = playback.credential.as_deref();
    let mut url = origin.join(&format!(
        "/api/v1/torrents/{}/files/{}/content",
        playback.torrent_id, playback.key.file_id,
    ))?;
    let response = recovery
        .server_request(Method::POST, "/api/v1/playback-tokens", credential)
        .await?
        .json(&PlaybackTokenCreation {
            torrent_id: Some(Some(playback.torrent_id.clone())),
            expires_in_seconds: Some(86_400),
        })
        .send()
        .await?
        .error_for_status()?;
    if response.status() != reqwest::StatusCode::NO_CONTENT {
        let token = response.json::<PlaybackToken>().await?;
        url.query_pairs_mut().append_pair("token", &token.token);
    }
    recovery.native_media_url(url)
}

async fn file_playback(recovery: &ProgressRecovery, target: PlayTarget) -> Result<FilePlayback> {
    ensure!(
        valid_id(&target.profile_id, "prf_")
            && valid_id(&target.torrent_id, "trr_")
            && valid_id(&target.file_id, "fil_"),
        "invalid playback target"
    );
    ensure!(
        target
            .start_at
            .is_none_or(|seconds| (0.0..=1_000_000.0).contains(&seconds)),
        "invalid starting position"
    );
    let credential = target.credential.as_deref();
    let path = format!("/api/v1/torrents/{}", target.torrent_id);
    let torrent: Torrent = recovery
        .server_request(Method::GET, &path, credential)
        .await?
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hash = torrent
        .info_hashes
        .into_iter()
        .next()
        .context("torrent has no info hash")?;
    Ok(FilePlayback {
        series: torrent.kind == Some(TorrentKind::Series),
        title: torrent.title.or(torrent.name).map(|title| {
            title
                .chars()
                .filter(|character| !character.is_control())
                .take(512)
                .collect()
        }),
        key: ProgressKey {
            profile_id: target.profile_id,
            info_hash: hash.value,
            file_id: target.file_id,
        },
        torrent_id: target.torrent_id,
        credential: target.credential,
        start_at: target.start_at,
    })
}

#[cfg(unix)]
pub(super) fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_absolute()
        && path
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(target_os = "linux")]
pub(crate) fn configured_player() -> Option<PathBuf> {
    if std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty()) {
        return None;
    }
    let path = match std::env::var_os("TORRPLAY_GPUI_PLAYER") {
        Some(path) => PathBuf::from(path),
        None => {
            let launcher = std::env::current_exe().ok()?;
            #[cfg(feature = "service-player")]
            return bundled_linux_client_player(&launcher);
            #[cfg(not(feature = "service-player"))]
            launcher.with_file_name("torrplayer")
        }
    };
    executable(&path).then_some(path)
}

#[cfg(all(target_os = "linux", feature = "service-player"))]
fn bundled_linux_client_player(launcher: &Path) -> Option<PathBuf> {
    let bin = launcher.parent()?;
    if bin.file_name()? != "bin" {
        return None;
    }
    let directory = bin.parent()?.join("libexec/torrplay-client");
    let player = directory.join("torrplayer");
    (executable(&player) && executable(&directory.join("torrplay-mpv-surface"))).then_some(player)
}

#[cfg(target_os = "macos")]
pub(crate) fn configured_player() -> Option<PathBuf> {
    bundled_player(&std::env::current_exe().ok()?)
}

#[cfg(any(all(test, unix), target_os = "macos"))]
fn bundled_player(launcher: &Path) -> Option<PathBuf> {
    let macos = launcher.parent()?;
    let contents = macos.parent()?;
    if macos.file_name()? != "MacOS"
        || contents.file_name()? != "Contents"
        || contents.parent()?.extension()? != "app"
    {
        return None;
    }
    let player = contents.join("Helpers/TorrPlayer.app/Contents");
    let companion = player.join("MacOS/torrplayer");
    let renderer =
        player.join("Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface");
    (executable(&companion) && executable(&renderer)).then_some(companion)
}

#[cfg(windows)]
pub(crate) fn configured_player() -> Option<PathBuf> {
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return None;
    }
    bundled_windows_player(&std::env::current_exe().ok()?)
}

#[cfg(any(windows, test))]
fn bundled_windows_player(launcher: &Path) -> Option<PathBuf> {
    let directory = launcher.parent()?.join("TorrPlayer");
    let player = directory.join("torrplayer.exe");
    (directory.is_absolute()
        && player.is_file()
        && directory.join("torrplay-mpv-surface.exe").is_file()
        && directory.join("libmpv-2.dll").is_file())
    .then_some(player)
}

#[cfg(windows)]
pub(crate) fn windows_player_lease(player: &Path) -> std::io::Result<(fs::File, Option<fs::File>)> {
    use std::io::ErrorKind::WouldBlock;
    use std::os::windows::fs::OpenOptionsExt as _;

    // Setup creates the gate before probing the player files. Either it sees
    // this lease or we see the gate and decline to launch.
    let launcher = std::env::current_exe()?;
    // Hold the MSI playback lease through the handoff and managed session.
    let client_lease = if cfg!(feature = "service-player") {
        Some(torrplay_help_install::viewer_lease(player)?)
    } else {
        None
    };
    if torrplay_help_install::updating(&launcher)? {
        return Err(WouldBlock.into());
    }
    const FILE_SHARE_READ: u32 = 1;
    let lease = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(player)?;
    if torrplay_help_install::updating(&launcher)? {
        return Err(WouldBlock.into());
    }
    Ok((lease, client_lease))
}

#[cfg(windows)]
fn windows_player_executable(id: &str) -> Option<&Path> {
    let path = Path::new(id);
    (path.is_absolute()
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && path.is_file())
    .then_some(path)
}

#[cfg(windows)]
fn installed_player_name(id: &str) -> Option<String> {
    Some(
        windows_player_executable(id)?
            .file_stem()?
            .to_str()?
            .to_owned(),
    )
}

#[cfg(windows)]
pub(super) fn windows_playlist(url: &str) -> Result<tempfile::TempPath> {
    let mut playlist = tempfile::Builder::new()
        .prefix("TorrPlay-")
        .suffix(".m3u")
        .tempfile()?;
    writeln!(playlist, "#EXTM3U\n{url}")?;
    playlist.flush()?;
    // Some players share reads only. Close the writer before handing over
    // the path and retain the path's cleanup ownership.
    Ok(playlist.into_temp_path())
}

#[cfg(windows)]
async fn pick_application(window: &WebviewWindow) -> Result<Option<String>> {
    use tauri_plugin_dialog::DialogExt as _;

    let window = window.clone();
    tokio::task::spawn_blocking(move || {
        let Some(file) = window
            .dialog()
            .file()
            .set_parent(&window)
            .add_filter("*.exe", &["exe"])
            .blocking_pick_file()
        else {
            return Ok(None);
        };
        let id = file
            .into_path()?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("the application path is not valid Unicode"))?;
        ensure!(
            windows_player_executable(&id).is_some(),
            "select a Windows player executable"
        );
        Ok(Some(id))
    })
    .await?
}

#[cfg(unix)]
fn installed_player_name(id: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        installed_player(id).map(|app| app.display_name().to_string())
    }

    #[cfg(target_os = "macos")]
    {
        crate::macos_installed_player::application_name(id)
    }
}

#[cfg(target_os = "linux")]
fn launch_linux_application(
    identity: &LaunchIdentity,
    generation: u64,
    id: &str,
    url: &Url,
    submission: &LaunchSubmission,
) -> Result<()> {
    identity.prepare_and_submit(
        generation,
        || {
            let application =
                installed_player(id).context("the installed player is unavailable")?;
            Ok((application, linux_launch_context()?))
        },
        |(application, context)| {
            submission.check_deadline()?;
            // The synchronous GIO call spawns the process or submits the D-Bus
            // request here. The async API would defer even submission.
            application
                .launch_uris(&[url.as_str()], Some(&context))
                .map_err(|_| anyhow::anyhow!("the installed player could not open the file"))
        },
    )?
}

#[cfg(target_os = "linux")]
fn linux_launch_context() -> Result<gio::AppLaunchContext> {
    let context = gio::AppLaunchContext::new();
    if let Some(appdir) = std::env::var_os("APPDIR").map(PathBuf::from) {
        // The application picker launches a host application. Do not
        // let it inherit the bundle's private executables or libraries.
        for variable in ["PATH", "LD_LIBRARY_PATH", "XDG_DATA_DIRS"] {
            if let Some(value) = std::env::var_os(variable) {
                let paths = std::env::split_paths(&value).filter(|path| !path.starts_with(&appdir));
                let value = std::env::join_paths(paths)?;
                if value.is_empty() {
                    context.unsetenv(variable);
                } else {
                    context.setenv(variable, value);
                }
            }
        }
        context.unsetenv("APPDIR");
        context.unsetenv("APPIMAGE");
    }
    Ok(context)
}

#[cfg(target_os = "linux")]
fn installed_player(id: &str) -> Option<gio::DesktopAppInfo> {
    gio::DesktopAppInfo::new(id).filter(|application| application.supports_uris())
}

#[cfg(target_os = "linux")]
async fn pick_application(window: &WebviewWindow) -> Result<Option<String>> {
    let parent = window.clone();
    let (send, receive) = oneshot::channel();
    window.run_on_main_thread(move || {
        let Ok(parent) = parent.gtk_window() else {
            return;
        };
        let dialog = gtk::AppChooserDialog::for_content_type(
            Some(&parent),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            "video/mp4",
        );
        let send = std::cell::RefCell::new(Some(send));
        dialog.connect_response(move |dialog, response| {
            let selected = (response == gtk::ResponseType::Ok)
                .then(|| {
                    dialog
                        .app_info()
                        .filter(|app| app.supports_uris())
                        .and_then(|app| app.id())
                        .map(|id| id.to_string())
                })
                .flatten();
            if let Some(send) = send.borrow_mut().take() {
                let _ = send.send(selected);
            }
            dialog.close();
        });
        dialog.show_all();
    })?;
    receive.await.context("opening the application chooser")
}

fn startup_settings_warning(error: &anyhow::Error, locale: Option<&str>) -> Option<String> {
    let required = error
        .downcast_ref::<crate::preferences::UnsupportedVersion>()?
        .required;
    Some(if locale.is_some_and(|locale| locale.starts_with("ru")) {
        format!(
            "Для player.json нужна версия формата {required}. Чтобы сбросить настройки плеера, закройте TorrPlay и переименуйте или удалите файл."
        )
    } else {
        format!(
            "TorrPlay requires format version {required} for player.json. Quit TorrPlay and rename or delete the file to reset your player settings."
        )
    })
}

pub(crate) fn required_player_settings_version(error: &anyhow::Error) -> Option<u32> {
    let version = error.downcast_ref::<crate::preferences::UnsupportedVersion>()?;
    (version.file == "player.json").then_some(version.required)
}

pub(crate) fn settings_version_error(error: &anyhow::Error) -> Option<serde_json::Value> {
    required_player_settings_version(error)
        .map(|required| serde_json::json!({"required_player_settings_version": required}))
}

#[tauri::command]
pub(crate) async fn player_choice(
    window: WebviewWindow,
    key: String,
    choice: Choice,
) -> std::result::Result<ChoiceResponse, serde_json::Value> {
    async {
        let state = NativePlayers::current(window.app_handle())
            .context("player choices are unavailable")?;
        ensure!(
            window.label() == crate::window::MAIN_WINDOW
                && state.capability_key == key
                && window.url()?.origin() == state.origin.origin(),
            "player choices require the trusted local window"
        );
        #[cfg(feature = "service-player")]
        if matches!(&choice, Choice::ReserveLaunch { .. }) {
            let address = state
                .origin
                .socket_addrs(|| None)?
                .into_iter()
                .next()
                .context("the local service has no address")?;
            ensure!(
                tokio::task::spawn_blocking(move || crate::owner::trusted(address)).await??,
                "the TorrPlay service no longer owns its listen address"
            );
        }
        if matches!(choice, Choice::Options)
            && let Some(required) = state.take_journal_warning()
        {
            use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
            let message = crate::progress_recovery::journal_warning(
                required,
                None,
                crate::window::locale().as_deref(),
            );
            window
                .dialog()
                .message(message)
                .parent(&window)
                .kind(MessageDialogKind::Warning)
                .show(|_| {});
        }
        let picked: Option<String> = match choice {
            #[cfg(any(target_os = "linux", windows))]
            Choice::PickApplication => pick_application(&window).await?,
            #[cfg(target_os = "macos")]
            Choice::PickApplication => {
                crate::macos_installed_player::pick_application(&window).await?
            }
            Choice::Stop { stopped_installed } => {
                state.switch_to_built_in(stopped_installed, None).await?;
                None
            }
            Choice::Invalidate => {
                state.stop(SessionAction::Cancel).await?;
                None
            }
            Choice::Recover {
                ref profile_id,
                ref credential,
            } => {
                return Ok(
                    match state
                        .recover_background(profile_id, credential.as_deref())
                        .await?
                    {
                        Some(suspended_writer) => {
                            ChoiceResponse::SavingSuspended { suspended_writer }
                        }
                        None => ChoiceResponse::Acknowledged,
                    },
                );
            }
            Choice::SaveBuiltIn {
                ref target,
                visit,
                ref expected_revision,
                ref sample,
                terminal,
            } => {
                let authority = state.progress_identity.authority();
                let may_submit = || {
                    visit.document != 0
                        && state.watch_document.load(Ordering::Acquire) == visit.document
                        && authority.admits_write()
                        && !state.launch_identity.is_stopping()
                };
                let mut recovery = state.built_in_recovery().await?;
                ensure!(may_submit(), "playback identity changed");
                recovery.begin_built_in_visit(visit)?;
                let playback = file_playback(&recovery, target.clone()).await?;
                let result: Result<()> = async {
                    recovery
                        .pin_built_in_baseline(
                            &playback.key,
                            &playback.torrent_id,
                            playback.credential.as_deref(),
                            expected_revision,
                            may_submit,
                        )
                        .await?;
                    let settled = recovery
                        .recover_if_pending(
                            &playback.key,
                            &playback.torrent_id,
                            playback.credential.as_deref(),
                            may_submit,
                        )
                        .await;
                    if !terminal {
                        settled?;
                    }
                    ensure!(may_submit(), "playback identity changed");
                    recovery
                        .save(
                            &playback.key,
                            &playback.torrent_id,
                            playback.credential.as_deref(),
                            sample.clone(),
                            terminal,
                            may_submit,
                        )
                        .await
                        .result?;
                    Ok(())
                }
                .await;
                if result.is_err() && may_submit() {
                    *state.recovery_status() = RecoveryStatus::Remaining;
                }
                if recovery.saving_suspended(&playback.key) {
                    return Ok(ChoiceResponse::SavingSuspended {
                        suspended_writer: visit.number,
                    });
                }
                result?;
                return Ok(ChoiceResponse::Acknowledged);
            }
            Choice::ReserveLaunch {
                player,
                generation,
                target,
                stopped_installed,
            } => {
                let outcome = state.reserve_launch(LaunchRequest {
                    player,
                    generation,
                    target,
                    stopped_installed,
                })?;
                return Ok(match outcome {
                    ReserveOutcome::Reserved(reserved) => ChoiceResponse::Reserved(reserved),
                    ReserveOutcome::Busy => ChoiceResponse::Acknowledged,
                });
            }
            Choice::BeginPreload { reservation } | Choice::FinishPreload { reservation } => {
                state.launch_reservations().advance_preload(
                    reservation,
                    Instant::now(),
                    matches!(choice, Choice::BeginPreload { .. }),
                )?;
                return Ok(ChoiceResponse::Acknowledged);
            }
            Choice::LaunchReserved {
                reservation,
                start_at,
            } => {
                let unconfirmed = Arc::new(AtomicBool::new(false));
                if let Err(error) = state
                    .launch_reserved(
                        reservation,
                        start_at,
                        Some(window.clone()),
                        unconfirmed.clone(),
                    )
                    .await
                {
                    return Ok(ChoiceResponse::LaunchFailed {
                        launch_error: error.to_string(),
                        unconfirmed: unconfirmed.load(Ordering::Acquire),
                    });
                }
                None
            }
            Choice::JoinLaunch { reservation } => {
                state.join_launch(reservation).await?;
                None
            }
            Choice::CancelLaunch { reservation } => {
                state.launch_reservations().cancel(Some(reservation));
                return Ok(ChoiceResponse::Acknowledged);
            }
            Choice::Launch {
                player,
                generation,
                stopped_installed,
            } => {
                ensure!(
                    matches!(player, Player::BuiltIn),
                    "reserve external playback first"
                );
                state
                    .switch_to_built_in(stopped_installed, Some(generation))
                    .await?;
                None
            }
            _ => None,
        };
        tokio::task::spawn_blocking(move || {
            state
                .preference_options(choice, picked)
                .map(ChoiceResponse::Options)
        })
        .await
        .context("reading player preferences")?
    }
    .await
    .map_err(|error: anyhow::Error| {
        settings_version_error(&error).unwrap_or_else(|| error.to_string().into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", feature = "service-player"))]
    #[test]
    fn linux_service_client_discovery_uses_its_private_player_and_renderer() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir()?;
        let bin = root.path().join("usr/bin");
        let directory = root.path().join("usr/libexec/torrplay-client");
        fs::create_dir_all(&bin)?;
        fs::create_dir_all(&directory)?;
        let launcher = bin.join("torrplay-client");
        let standalone = bin.join("torrplayer");
        fs::write(&standalone, [])?;
        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o755))?;
        assert_eq!(bundled_linux_client_player(&launcher), None);

        let player = directory.join("torrplayer");
        fs::write(&player, [])?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o755))?;
        assert_eq!(bundled_linux_client_player(&launcher), None);

        let renderer = directory.join("torrplay-mpv-surface");
        fs::write(&renderer, [])?;
        fs::set_permissions(&renderer, fs::Permissions::from_mode(0o755))?;
        assert_eq!(bundled_linux_client_player(&launcher), Some(player));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn finds_only_the_complete_executable_companion_in_the_app_bundle() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let contents = directory.path().join("Moved TorrPlay.app/Contents");
        let launcher = contents.join("MacOS/torrplay-desktop");
        let helper_directory = contents.join("Helpers/TorrPlayer.app/Contents");
        let companion = helper_directory.join("MacOS/torrplayer");
        let renderer = helper_directory
            .join("Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface");
        for binary in [&companion, &renderer] {
            fs::create_dir_all(
                binary
                    .parent()
                    .context("locating the executable directory")?,
            )?;
        }

        fs::write(&companion, [])?;
        fs::set_permissions(&companion, fs::Permissions::from_mode(0o755))?;
        assert_eq!(bundled_player(&launcher), None);

        fs::write(&renderer, [])?;
        fs::set_permissions(&renderer, fs::Permissions::from_mode(0o644))?;
        assert_eq!(bundled_player(&launcher), None);

        fs::set_permissions(&renderer, fs::Permissions::from_mode(0o755))?;
        assert_eq!(bundled_player(&launcher), Some(companion));
        assert_eq!(
            bundled_player(&directory.path().join("torrplay-desktop")),
            None
        );
        Ok(())
    }

    #[test]
    fn windows_requires_the_companion_renderer_and_private_runtime() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let launcher = temp.path().join("torrplay-desktop.exe");
        let directory = temp.path().join("TorrPlayer");
        fs::create_dir(&directory)?;
        for file in ["torrplayer.exe", "torrplay-mpv-surface.exe", "libmpv-2.dll"] {
            assert_eq!(bundled_windows_player(&launcher), None);
            fs::write(directory.join(file), [])?;
        }
        assert_eq!(
            bundled_windows_player(&launcher),
            Some(directory.join("torrplayer.exe"))
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_installed_player_accepts_only_an_existing_absolute_executable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let player = temp.path().join("Media Player 雪.EXE");
        let shortcut = player.with_extension("lnk");
        let directory = temp.path().join("Directory.exe");
        fs::write(&player, [])?;
        fs::write(&shortcut, [])?;
        fs::create_dir(&directory)?;

        let name = |path: &Path| installed_player_name(path.to_str().unwrap_or_default());
        assert_eq!(name(&player).as_deref(), Some("Media Player 雪"));
        assert_eq!(name(&shortcut), None);
        assert_eq!(name(&directory), None);
        assert_eq!(name(Path::new("Media Player 雪.EXE")), None);
        fs::remove_file(&player)?;
        assert_eq!(name(&player), None);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_playlist_contains_the_media_url_and_is_removed_with_its_owner() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let url = Url::parse("http://127.0.0.1:8642/media?token=synthetic")?;
        let recovery = ProgressRecovery::new(url.clone(), temp.path())?;
        let media = recovery.native_media_url(url.clone())?;
        let playlist = windows_playlist(media.as_str())?;
        let path = playlist.to_path_buf();
        assert_eq!(path.extension(), Some(std::ffi::OsStr::new("m3u")));
        assert_eq!(fs::read_to_string(&path)?, format!("#EXTM3U\n{url}\n"));
        drop(playlist);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn clearing_the_installed_player_falls_back_only_when_it_was_the_default() -> Result<()> {
        for (player, expected) in [
            (Player::Installed, "built_in"),
            (Player::Torrplay, "torrplay"),
        ] {
            let directory = tempfile::tempdir()?;
            let preferences = Preferences {
                player,
                application_id: Some("no-longer-installed.desktop".into()),
                ..Preferences::default()
            };
            fs::write(
                directory.path().join("player.json"),
                serde_json::to_vec(&preferences)?,
            )?;
            let players = test_players(directory.path())?;
            assert!(
                players
                    .preference_options(Choice::Options, None)?
                    .installed_configured
            );

            let options = players.preference_options(Choice::ClearApplication, None)?;
            assert_eq!(options.preferences_revision, 1);
            assert!(!options.installed_configured);
            assert!(options.installed.is_none());
            assert_eq!(serde_json::to_value(options.player)?, expected);
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&players.preferences.path)?)?;
            assert_eq!(saved["player"], expected);
            assert!(saved["application_id"].is_null());
        }
        Ok(())
    }

    #[cfg(any(feature = "service-player", target_os = "macos"))]
    #[test]
    fn local_and_remote_preference_edits_publish_one_snapshot() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let store = &players.preferences;
        let initial = store.snapshot();
        store.set_remote("one".into(), Player::BuiltIn, || Ok(()))?;
        store.update(|next| {
            next.player = Player::Torrplay;
            Ok(())
        })?;
        assert_eq!(initial.player, Player::BuiltIn);
        assert_eq!(store.remote("one", true), (Player::BuiltIn, 2));
        assert_eq!(store.remote("two", true), (Player::Torrplay, 2));
        assert_eq!(store.remote("two", false), (Player::BuiltIn, 2));
        assert!(
            store
                .set_remote("two".into(), Player::BuiltIn, || anyhow::bail!("stale"))
                .is_err()
        );
        assert_eq!(store.remote("two", true), (Player::Torrplay, 2));
        let reopened = PreferenceStore::open(store.path.clone())?;
        assert_eq!(reopened.remote("one", true).0, Player::BuiltIn);
        assert_eq!(reopened.remote("two", true).0, Player::Torrplay);
        reopened.set_remote("three".into(), Player::BuiltIn, || Ok(()))?;
        let updated = players.preference_options(
            Choice::SetTorrplayerBuffer {
                preset: TorrPlayerBuffer::Larger,
            },
            None,
        )?;
        assert_eq!(updated.preferences_revision, 3);
        assert_eq!(store.remote("three", true), (Player::BuiltIn, 3));
        fs::write(&store.path, b"invalid")?;
        assert!(PreferenceStore::open(store.path.clone()).is_err());
        assert!(
            store
                .set_remote("two".into(), Player::BuiltIn, || Ok(()))
                .is_err()
        );
        assert_eq!(store.remote("two", true), (Player::Torrplay, 3));
        assert_eq!(fs::read(&store.path)?, b"invalid");
        Ok(())
    }

    #[cfg(any(feature = "service-player", target_os = "macos"))]
    #[test]
    fn a_blocked_writer_leaves_both_windows_on_the_last_snapshot() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let store = &players.preferences;
        std::thread::scope(|scope| -> Result<()> {
            let (started, ready) = std::sync::mpsc::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let writer = scope.spawn(move || {
                store.set_remote("one".into(), Player::Torrplay, || {
                    started.send(())?;
                    wait.recv_timeout(Duration::from_secs(3))?;
                    Ok(())
                })
            });
            ready.recv_timeout(Duration::from_secs(3))?;
            assert_eq!(store.remote("one", true), (Player::BuiltIn, 0));
            assert_eq!(
                players
                    .preference_options(Choice::Options, None)?
                    .preferences_revision,
                0
            );
            release.send(())?;
            writer.join().unwrap()?;
            assert_eq!(store.remote("one", true), (Player::Torrplay, 1));
            Ok(())
        })
    }

    #[test]
    fn player_preferences_require_version_one() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("player.json");
        assert_eq!(Preferences::load(&path)?.format_version, 1);
        for unsupported in [
            r#"{"player":"built_in"}"#,
            r#"{"format_version":0,"player":"built_in"}"#,
            r#"{"format_version":2,"player":"built_in"}"#,
        ] {
            fs::write(&path, unsupported)?;
            let error = Preferences::load(&path).err().expect("unsupported format");
            assert_eq!(
                settings_version_error(&error),
                Some(serde_json::json!({"required_player_settings_version": 1}))
            );
            assert_eq!(fs::read_to_string(&path)?, unsupported);
        }
        Ok(())
    }

    #[test]
    fn unsupported_settings_on_cold_start_explain_recovery_without_rewriting() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("player.json");
        let contents = r#"{"format_version":2}"#;
        fs::write(&path, contents)?;
        let error = PreferenceStore::open(path.clone())
            .err()
            .expect("unsupported version");
        let warning = startup_settings_warning(&error, None).unwrap();
        assert!(warning.contains("format version 1 for player.json"));
        assert!(warning.contains("Quit TorrPlay and rename or delete"));
        assert!(
            startup_settings_warning(&error, Some("ru-RU"))
                .unwrap()
                .contains("версия формата 1")
        );
        assert_eq!(fs::read_to_string(path)?, contents);
        Ok(())
    }

    #[test]
    fn invalid_player_data_is_not_a_version_error() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("player.json");
        for invalid in ["invalid", r#"{"format_version":1,"player":"unknown"}"#] {
            fs::write(&path, invalid)?;
            let error = Preferences::load(&path).err().expect("invalid settings");
            assert!(settings_version_error(&error).is_none());
            assert!(startup_settings_warning(&error, None).is_none());
            assert_eq!(fs::read_to_string(&path)?, invalid);
        }
        Ok(())
    }

    #[test]
    fn defaults_the_buffer_for_version_one_preferences_and_saves_the_selected_preset() -> Result<()>
    {
        let initial =
            r#"{"format_version":1,"player":"installed","application_id":"test.desktop"}"#;
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("player.json"), initial)?;
        let players = test_players(directory.path())?;
        assert_eq!(
            players.preferences.snapshot().torrplayer_buffer,
            TorrPlayerBuffer::Standard
        );
        let launch_buffer = players.preferences.published.subscribe();

        for (preset, name, revision) in [
            (TorrPlayerBuffer::Larger, "larger", 1),
            (TorrPlayerBuffer::Largest, "largest", 2),
            (TorrPlayerBuffer::Standard, "standard", 3),
            (TorrPlayerBuffer::Standard, "standard", 3),
        ] {
            let options =
                players.preference_options(Choice::SetTorrplayerBuffer { preset }, None)?;
            assert_eq!(options.torrplayer_buffer, preset);
            assert_eq!(options.preferences_revision, revision);
            assert_eq!(launch_buffer.borrow().torrplayer_buffer, preset);
            let saved: Preferences = serde_json::from_slice(&fs::read(&players.preferences.path)?)?;
            assert_eq!(saved.format_version, 1);
            assert_eq!(saved.torrplayer_buffer, preset);
            assert_eq!(saved.revision, 0);
            assert_eq!(saved.torrplayer_buffer.as_str(), name);
            assert!(matches!(saved.player, Player::Installed));
            assert_eq!(saved.application_id.as_deref(), Some("test.desktop"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_that_cannot_open_the_settings_directory_preserves_the_preset() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let save =
            |preset| players.preference_options(Choice::SetTorrplayerBuffer { preset }, None);
        save(TorrPlayerBuffer::Larger)?;

        // Search and write permissions permit a rename, but a directory
        // opened for syncing also needs read permission.
        let original_permissions = fs::metadata(directory.path())?.permissions();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o300))?;
        let result = if File::open(directory.path()).is_err() {
            Some(save(TorrPlayerBuffer::Largest))
        } else {
            None
        };
        fs::set_permissions(directory.path(), original_permissions)?;
        let Some(result) = result else {
            // A privileged test process bypasses directory permissions.
            return Ok(());
        };

        assert!(result.is_err());
        assert_eq!(
            players.preferences.snapshot().torrplayer_buffer,
            TorrPlayerBuffer::Larger
        );
        let saved: Preferences = serde_json::from_slice(&fs::read(&players.preferences.path)?)?;
        assert_eq!(saved.torrplayer_buffer, TorrPlayerBuffer::Larger);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_directory_sync_does_not_report_the_replaced_preferences_as_rejected() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let preferences = Preferences {
            torrplayer_buffer: TorrPlayerBuffer::Largest,
            ..Preferences::default()
        };

        let result = players.preferences.commit(
            |next| {
                *next = preferences;
                Ok(())
            },
            |_| Err(std::io::Error::other("synthetic directory sync failure")),
        );
        let saved: Preferences = serde_json::from_slice(&fs::read(&players.preferences.path)?)?;
        assert_eq!(saved.torrplayer_buffer, TorrPlayerBuffer::Largest);
        assert!(result.is_ok(), "the preset was already replaced");
        Ok(())
    }

    fn test_players(directory: &Path) -> Result<NativePlayers> {
        let origin = Url::parse("http://127.0.0.1:12345/")?;
        let recovery = ProgressRecovery::new(origin.clone(), directory)?;
        Ok(NativePlayers {
            capability_key: String::new(),
            preferences: Arc::new(PreferenceStore::open(directory.join("player.json"))?),
            background_recovery: AsyncMutex::new(()),
            recovery_status: Mutex::new(RecoveryStatus::Deferred),
            journal_version: recovery.journal_version(),
            journal_warning_shown: AtomicBool::new(false),
            recovery: Arc::new(AsyncMutex::new(recovery)),
            origin,
            session: RwLock::new(None),
            reservations: Mutex::new(LaunchReservations::default()),
            installed_active: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            installed_playlist: Mutex::new(None),
            #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
            installed_playback: Mutex::new(None),
            launch_identity: Arc::default(),
            progress_identity: ProgressIdentity::default(),
            watch_document: AtomicU64::new(0),
            native_unconfirmed: Arc::new(AtomicBool::new(false)),
        })
    }

    #[tokio::test]
    async fn incompatible_journals_report_the_version_and_preserve_the_file() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let path = directory.path().join("player-progress.json");
        for original in [
            r#"{"pending":[]}"#,
            r#"{"format_version":0}"#,
            r#"{"format_version":2,"future_field":true}"#,
        ] {
            fs::write(&path, original)?;
            players.native_unconfirmed.store(true, Ordering::Release);
            players.recover_background("person", None).await?;
            let options = players.preference_options(Choice::Options, None)?;
            assert!(options.unconfirmed);
            assert!(!options.recovery_pending);
            assert_eq!(
                serde_json::to_value(options)?["required_progress_version"],
                1
            );
            assert_eq!(fs::read_to_string(&path)?, original);
        }
        fs::remove_file(path)?;
        players.recover_background("person", None).await?;
        let options = players.preference_options(Choice::Options, None)?;
        assert!(!options.unconfirmed);
        assert!(
            serde_json::to_value(options)?
                .get("required_progress_version")
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_native_journal_read_reports_the_version_while_holding_recovery() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        fs::write(directory.path().join("player-progress.json"), b"{}")?;
        let session = players.recovery.lock().await;
        let key = ProgressKey {
            profile_id: "person".into(),
            info_hash: "a".repeat(40),
            file_id: "file".into(),
        };
        let error = session.has_pending_final_save(&key).await.unwrap_err();
        assert!(settings_version_error(&error).is_none());
        let options = players.preference_options(Choice::Options, None)?;
        let version = players.take_journal_warning().unwrap();
        assert_eq!(version, 1);
        let warning = crate::progress_recovery::journal_warning(version, None, None);
        assert!(warning.contains("format version 1 for player-progress.json"));
        assert!(warning.contains("Unsynced playback positions may be lost"));
        assert!(!warning.contains("remote-player-progress"));
        assert_eq!(players.take_journal_warning(), None);
        assert_eq!(options.required_progress_version, Some(1));
        assert!(options.unconfirmed && !options.recovery_pending);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_journal_read_keeps_recovery_scheduled_until_it_drains() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let path = directory.path().join("player-progress.json");
        fs::write(&path, b"broken")?;
        assert!(players.recover_background("person", None).await.is_err());
        let failed = players.preference_options(Choice::Options, None)?;
        assert!(failed.recovery_pending && failed.unconfirmed);
        assert_eq!(failed.required_progress_version, None);
        assert_eq!(fs::read(&path)?, b"broken");
        fs::write(&path, br#"{"format_version":1,"pending":[]}"#)?;
        players.recover_background("person", None).await?;
        let drained = players.preference_options(Choice::Options, None)?;
        assert!(!drained.recovery_pending && !drained.unconfirmed);
        Ok(())
    }

    #[tokio::test]
    async fn a_busy_poll_defers_the_new_profile_without_warning() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        players.recover_background("previous", None).await?;
        assert!(
            !players
                .preference_options(Choice::Options, None)?
                .recovery_pending
        );
        let (recovery, server) =
            crate::progress_recovery::two_pending_files(directory.path(), false).await?;
        *players.recovery.lock().await = recovery;
        let old_poll = players.background_recovery.lock().await;
        players.progress_identity.invalidate();
        players.recover_background("person", None).await?;
        drop(old_poll);
        let status = || {
            let options = players.options(&Preferences::default());
            (options.recovery_pending, options.unconfirmed)
        };
        assert_eq!(status(), (true, false));
        players.recover_background("person", None).await?;
        assert_eq!(status(), (true, true));
        players.recover_background("person", None).await?;
        assert_eq!(status(), (false, false));
        server.await??;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn draining_an_empty_journal_cannot_confirm_a_lost_native_close() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let journal = directory.path().join("player-progress.json");
        fs::create_dir(&journal)?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            r#"#!/bin/sh
read -r url
printf '%s\n' '{"event":"position","position":17,"duration":100}' '{"event":"closed","position":31,"duration":100,"completed":false}'
"#,
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let origin = players.origin.clone();
        let companion = crate::progress_recovery::start_test_companion(&player, &origin).await?;
        let (_action, action) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let mut recovery = players.recovery.lock().await;
        let media = recovery.native_media_url(origin.clone())?;
        let result = companion
            .run(
                &mut recovery,
                FilePlayback {
                    key: ProgressKey {
                        profile_id: "person".into(),
                        info_hash: "a".repeat(40),
                        file_id: "episode".into(),
                    },
                    torrent_id: "torrent".into(),
                    credential: None,
                    start_at: Some(17.0),
                    series: false,
                    title: None,
                },
                media,
                EpisodeNavigation::new(
                    EpisodeOrder::default(),
                    origin,
                    watch::channel("episode".into()).0,
                ),
                SessionControl {
                    action,
                    focus,
                    ready,
                    allow_startup_recovery: true,
                    unconfirmed: players.native_unconfirmed.clone(),
                    authority: players.progress_identity.authority(),
                },
            )
            .await;
        started.await??;
        assert!(
            result.is_err_and(|error| error.is::<crate::player_session::UnconfirmedProgress>())
        );
        drop(recovery);
        fs::remove_dir(journal)?;
        for profile in ["person", "person", "other", "person"] {
            players.recover_background(profile, None).await?;
            let options = players.options(&Preferences::default());
            assert_eq!(options.unconfirmed, profile == "person");
            assert!(!options.recovery_pending);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_clean_native_exit_does_not_cancel_outstanding_background_recovery() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let preferences = Preferences::default();
        let session = players.recovery.lock().await;
        players.recover_background("person", None).await?;
        assert!(
            !players.options(&preferences).unconfirmed,
            "a busy player alone is not a failed save"
        );
        drop(session);

        let (recovery, server) =
            crate::progress_recovery::two_pending_files(directory.path(), false).await?;
        *players.recovery.lock().await = recovery;
        players.recover_background("person", None).await?;
        let session = players.recovery.lock().await;
        players.native_unconfirmed.store(false, Ordering::Release);
        drop(session);
        assert!(players.options(&preferences).unconfirmed);
        players.recover_background("person", None).await?;
        server.await??;
        assert!(!players.options(&preferences).unconfirmed);
        Ok(())
    }

    #[tokio::test]
    async fn built_in_save_waits_only_for_background_recovery() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let background = players.background_recovery.lock().await;
        let recovery = players.recovery.lock().await;
        let save = players.built_in_recovery();
        tokio::pin!(save);
        tokio::select! {
            biased;
            _ = &mut save => panic!("the save must wait for background recovery"),
            () = tokio::task::yield_now() => {}
        }
        drop(recovery);
        drop(background);
        let writer = tokio::time::timeout(Duration::from_secs(1), save).await??;
        assert!(players.recovery.try_lock().is_err());
        drop(writer);

        let _native = players.recovery.lock().await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), players.built_in_recovery())
                .await?
                .is_err()
        );
        Ok(())
    }

    fn reserve(players: &NativePlayers, request: LaunchRequest) -> Result<Reservation> {
        match players.reserve_launch(request)? {
            ReserveOutcome::Reserved(reserved) => Ok(reserved),
            ReserveOutcome::Busy => anyhow::bail!("another player is starting"),
        }
    }

    fn launch_request(generation: u64) -> LaunchRequest {
        LaunchRequest {
            player: Player::Torrplay,
            generation,
            target: PlayTarget {
                profile_id: "profile".into(),
                torrent_id: "torrent".into(),
                file_id: "file".into(),
                credential: None,
                start_at: None,
            },
            stopped_installed: false,
        }
    }

    fn installed_request(generation: u64) -> LaunchRequest {
        LaunchRequest {
            player: Player::Installed,
            ..launch_request(generation)
        }
    }

    #[tokio::test]
    async fn an_options_read_does_not_block_an_installed_player_reservation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        players.preferences.update(|next| {
            next.application_id = Some("invented.desktop".into());
            Ok(())
        })?;

        // Hold the same session access as an overlapping options poll.
        let options_session = players.session.try_read()?;
        let options = players.preference_options(Choice::Options, None)?;
        assert!(!options.external);
        let reservation = reserve(&players, installed_request(0))?;
        assert!(!reservation.joined);
        assert!(options_session.is_none());
        drop(options_session);
        players.launch_reservations().cancel(Some(reservation.id));

        let handoff_session = players.session.write().await;
        assert!(reserve(&players, installed_request(0)).is_err());
        drop(handoff_session);
        Ok(())
    }

    #[tokio::test]
    async fn switching_from_an_installed_player_waits_for_an_options_read() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        players.installed_active.store(true, Ordering::Release);
        let options_session = players.session.try_read()?;
        let switch = players.switch_to_built_in(true, Some(0));
        tokio::pin!(switch);
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut switch)
                .await
                .is_err()
        );
        assert!(players.installed_active.load(Ordering::Acquire));

        drop(options_session);
        switch.await?;
        assert!(!players.options(&Preferences::default()).external);
        Ok(())
    }

    #[tokio::test]
    async fn switching_to_built_in_does_not_clear_an_overlapping_installed_launch() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        players.preferences.update(|next| {
            next.application_id = Some("invented.desktop".into());
            Ok(())
        })?;
        players.installed_active.store(true, Ordering::Release);
        let leader = reserve(
            &players,
            LaunchRequest {
                stopped_installed: true,
                ..installed_request(0)
            },
        )?;
        players
            .launch_reservations()
            .take(leader.id, Instant::now())?;
        let dispatch = LaunchDispatch {
            players: &players,
            id: leader.id,
        };
        let active = players.session.write().await;
        players.installed_active.store(false, Ordering::Release);
        let switch = players.switch_to_built_in(true, None);
        tokio::pin!(switch);
        let early = tokio::select! {
            biased;
            result = &mut switch => Some(result),
            () = tokio::task::yield_now() => None,
        };

        // Finish the replacement before a queued switch can acquire the lock.
        players.installed_active.store(true, Ordering::Release);
        dispatch.report_installed(&Ok(()));
        drop(active);
        let result = match early {
            Some(result) => result,
            None => switch.await,
        };
        assert!(result.is_err());
        assert!(players.options(&Preferences::default()).installed_active);
        Ok(())
    }

    #[tokio::test]
    async fn matching_installed_requests_share_one_success_or_failure() -> Result<()> {
        for succeeds in [true, false] {
            let directory = tempfile::tempdir()?;
            let players = test_players(directory.path())?;
            players.preferences.update(|next| {
                next.application_id = Some("invented.desktop".into());
                Ok(())
            })?;
            let leader = reserve(&players, installed_request(0))?;
            let prepared = reserve(&players, installed_request(0))?;
            assert!(!leader.joined);
            assert!(prepared.joined);
            assert_ne!(leader.id, prepared.id);
            let (request, application, ..) = players
                .launch_reservations()
                .take(leader.id, Instant::now())?;
            assert!(matches!(request.player, Player::Installed));
            assert_eq!(application.as_deref(), Some("invented.desktop"));
            for id in [leader.id, prepared.id] {
                assert!(
                    players
                        .launch_reservations()
                        .take(id, Instant::now())
                        .is_err(),
                    "neither retrying the original reservation nor joining can start another handoff"
                );
            }

            // Native dispatch holds the session lock until the OS result.
            let session = players.session.write().await;
            let active = reserve(&players, installed_request(0))?;
            assert!(active.joined);
            let dispatch = LaunchDispatch {
                players: &players,
                id: leader.id,
            };
            let wait = players.join_launch(prepared.id);
            tokio::pin!(wait);
            assert!(
                tokio::time::timeout(Duration::ZERO, &mut wait)
                    .await
                    .is_err()
            );
            let expected = if succeeds {
                Ok(())
            } else {
                Err(anyhow::anyhow!("invented launch failure"))
            };
            dispatch.report_installed(&expected);
            assert!(!players.options(&Preferences::default()).launch_pending);
            drop(dispatch);
            drop(session);
            players.stop(SessionAction::Cancel).await?;
            let first = wait.await;
            // A follower can claim the already-published result after invalidation.
            let second = players.join_launch(active.id).await;
            let expected = expected.map_err(|error| error.to_string());
            assert_eq!(first.map_err(|error| error.to_string()), expected);
            assert_eq!(second.map_err(|error| error.to_string()), expected);
            assert!(!players.options(&Preferences::default()).launch_pending);
        }
        Ok(())
    }

    #[tokio::test]
    async fn other_players_files_identities_and_applications_cannot_join() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        players.preferences.update(|next| {
            next.application_id = Some("invented.desktop".into());
            Ok(())
        })?;
        let leader = reserve(&players, installed_request(0))?;

        let mut other_profile = installed_request(0);
        other_profile.target.profile_id = "other".into();
        let mut other_file = installed_request(0);
        other_file.target.file_id = "other".into();
        let mut other_torrent = installed_request(0);
        other_torrent.target.torrent_id = "other".into();
        let mut other_credential = installed_request(0);
        other_credential.target.credential = Some("invented".into());
        for request in [
            launch_request(0),
            installed_request(1),
            other_profile,
            other_file,
            other_torrent,
            other_credential,
        ] {
            assert!(reserve(&players, request).is_err());
        }

        let follower = reserve(&players, installed_request(0))?;
        players.preferences.update(|next| {
            next.application_id = Some("replacement.desktop".into());
            Ok(())
        })?;
        assert!(matches!(
            players.reserve_launch(installed_request(0))?,
            ReserveOutcome::Busy
        ));
        players.stop(SessionAction::Cancel).await?;
        assert!(
            players
                .launch_reserved(leader.id, None, None, Arc::default())
                .await
                .is_err()
        );
        assert!(players.join_launch(follower.id).await.is_err());
        assert!(!reserve(&players, installed_request(1))?.joined);
        Ok(())
    }

    #[tokio::test]
    async fn canceling_one_follower_does_not_cancel_the_installed_launch() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        players.preferences.update(|next| {
            next.application_id = Some("invented.desktop".into());
            Ok(())
        })?;
        let leader = reserve(&players, installed_request(0))?;
        let follower = reserve(&players, installed_request(0))?;
        players.launch_reservations().cancel(Some(follower.id));
        assert!(players.join_launch(follower.id).await.is_err());
        assert!(
            players
                .launch_reservations()
                .take(leader.id, Instant::now())
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn claimed_and_unclaimed_followers_share_the_same_capacity() -> Result<()> {
        let mut reservations = LaunchReservations::default();
        let now = Instant::now();
        let app = "invented.desktop";
        reservations.reserve(installed_request(0), Some(app.into()), now)?;
        let mut claimed = Vec::new();
        for _ in 0..MAX_LAUNCH_FOLLOWERS {
            let Some(ReserveOutcome::Reserved(follower)) =
                reservations.join_installed(Some(app), &installed_request(0), now)?
            else {
                anyhow::bail!("the matching request should join");
            };
            claimed.push(reservations.take_follower(follower.id, now)?);
        }
        assert!(
            reservations
                .join_installed(Some(app), &installed_request(0), now)
                .is_err()
        );
        drop(claimed);
        assert!(matches!(
            reservations.join_installed(Some(app), &installed_request(0), now)?,
            Some(ReserveOutcome::Reserved(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn installed_followers_share_preparation_and_the_dispatch_window_at_preload_expiry()
    -> Result<()> {
        let mut reservations = LaunchReservations::default();
        let now = Instant::now();
        let app = "invented.desktop";
        let leader = reservations.reserve(installed_request(0), Some(app.into()), now)?;
        let Some(ReserveOutcome::Reserved(early)) =
            reservations.join_installed(Some(app), &installed_request(0), now)?
        else {
            anyhow::bail!("the matching request should join");
        };
        let waiting = reservations.take_follower(early.id, now)?;
        let began = now + Duration::from_secs(1);
        reservations.advance_preload(leader.id, began, true)?;
        let near_expiry = began + PRELOAD_TTL;
        assert!(
            reservations
                .advance_preload(leader.id, near_expiry, true)
                .is_err()
        );
        let Some(ReserveOutcome::Reserved(late)) =
            reservations.join_installed(Some(app), &installed_request(0), near_expiry)?
        else {
            anyhow::bail!("the matching request should join after the old deadline");
        };
        reservations.advance_preload(leader.id, near_expiry, false)?;
        let submitting = near_expiry + RESERVATION_TTL - Duration::from_millis(1);
        assert!(
            reservations
                .advance_preload(leader.id, submitting, false)
                .is_err()
        );
        let (_, _, until, phase) = reservations.take(leader.id, submitting)?;
        assert!(phase == LaunchPhase::Dispatch);
        assert_eq!(until, near_expiry + RESERVATION_TTL);
        let late = reservations.take_follower(late.id, submitting)?;
        let installed = reservations.installed.context("the leader has followers")?;
        installed
            .status
            .send_replace(InstalledLaunchStatus::Finished(Ok(())));
        waiting.result().await?;
        late.result().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_follower_stops_waiting_when_the_leader_never_dispatches() -> Result<()> {
        let mut reservations = LaunchReservations::default();
        let now = Instant::now()
            .checked_sub(RESERVATION_TTL)
            .context("test clock")?;
        let app = "invented.desktop";
        reservations.reserve(installed_request(0), Some(app.into()), now)?;
        let follower = reservations.join_installed(Some(app), &installed_request(0), now)?;
        let Some(ReserveOutcome::Reserved(follower)) = follower else {
            anyhow::bail!("the matching request should join");
        };
        let following = reservations.take_follower(follower.id, now)?;
        let result = tokio::time::timeout(Duration::from_secs(1), following.result()).await?;
        assert_eq!(
            result
                .expect_err("an expired leader never dispatches")
                .to_string(),
            "the player launch reservation expired"
        );
        assert!(!reservations.is_pending(Instant::now()));
        Ok(())
    }

    #[tokio::test]
    async fn a_reserved_launch_blocks_built_in_playback_and_is_invalidated_on_identity_change()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let preferences = Preferences::default();

        let first = reserve(&players, launch_request(0))?.id;
        let options = players.options(&preferences);
        assert!(options.external);
        assert!(options.launch_pending);
        assert!(!options.torrplay_active);
        assert!(players.switch_to_built_in(false, None).await.is_err());
        assert!(reserve(&players, launch_request(0)).is_err());

        players.stop(SessionAction::Cancel).await?;
        assert!(!players.options(&preferences).external);
        assert!(
            players
                .launch_reserved(first, None, None, Arc::default())
                .await
                .is_err()
        );
        assert!(reserve(&players, launch_request(0)).is_err());

        let next = reserve(&players, launch_request(1))?.id;
        players.launch_reservations().cancel(Some(first));
        assert!(players.options(&preferences).external);
        players.launch_reservations().cancel(Some(next));
        assert!(!players.options(&preferences).external);
        players.switch_to_built_in(false, None).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_live_session_accepts_a_repeated_launch_while_starting() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let target = launch_request(0).target;
        let (_, file) = watch::channel(target.file_id.clone());
        let (action, mut stop) = watch::channel(SessionAction::Play);
        let (focus, mut focus_requests) = mpsc::channel(1);
        let (report_ready, ready) = watch::channel(None);
        let task = tokio::spawn(async move {
            let _ = stop.changed().await;
        });
        *players.session.write().await = Some(LiveSession {
            target,
            file,
            action,
            focus,
            ready,
            task,
        });

        let first = reserve(&players, launch_request(0))?.id;
        let (started, next) = tokio::join!(
            players.launch_reserved(first, None, None, Arc::default()),
            async {
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(2), focus_requests.recv()).await?,
                    Some(())
                );
                let mut different = launch_request(0);
                different.target.file_id = "different".into();
                assert!(reserve(&players, different).is_err());
                let next = reserve(&players, launch_request(0));
                report_ready.send(Some(true))?;
                next
            }
        );
        started?;
        let session = players.session.write().await;
        let (repeated, ()) = tokio::join!(
            players.launch_reserved(next?.id, None, None, Arc::default()),
            async {
                tokio::task::yield_now().await;
                drop(session);
            }
        );
        repeated?;
        players.stop(SessionAction::Finish).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_shutdown_deadline_keeps_the_finishing_session_available_to_join() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let target = launch_request(0).target;
        let (_, file) = watch::channel(target.file_id.clone());
        let (action, finish_requested) = watch::channel(SessionAction::Play);
        let (focus, _focus_requests) = mpsc::channel(1);
        let (_report_ready, ready) = watch::channel(Some(true));
        let (allow_finish, finished) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = finished.await;
        });
        *players.session.write().await = Some(LiveSession {
            target,
            file,
            action,
            focus,
            ready,
            task,
        });

        let forced = tokio::time::timeout(
            Duration::from_secs(1),
            players.shutdown(std::future::ready(())),
        )
        .await?;
        assert!(forced.is_err());
        assert!(*finish_requested.borrow() == SessionAction::Finish);
        assert!(players.session.read().await.is_some());

        allow_finish
            .send(())
            .map_err(|_| anyhow::anyhow!("finishing session was lost"))?;
        players.shutdown(std::future::pending()).await?;
        assert!(players.session.read().await.is_none());
        Ok(())
    }

    #[test]
    fn only_uncommitted_launches_expire_and_their_ids_cannot_be_reused() -> Result<()> {
        let mut reservations = LaunchReservations::default();
        let now = Instant::now();
        let expired = reservations.reserve(launch_request(0), None, now)?.id;
        assert!(reservations.is_pending(now));
        assert!(reservations.take(expired, now + RESERVATION_TTL).is_err());
        assert!(!reservations.is_pending(now + RESERVATION_TTL));

        let now = now + RESERVATION_TTL;
        let current = reservations.reserve(launch_request(0), None, now)?.id;
        assert_ne!(expired, current);
        let (request, _, _, _) = reservations.take(current, now)?;
        assert_eq!(request.target.file_id, "file");
        reservations.cancel(Some(current));
        assert!(reservations.is_pending(now + RESERVATION_TTL));
        assert!(reservations.take(current, now).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_queued_installed_launch_cannot_adopt_the_next_generation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let outgoing = players.options(&Preferences::default()).generation;
        players.stop(SessionAction::Cancel).await?;
        let target = PlayTarget {
            profile_id: "old-profile".into(),
            torrent_id: "torrent".into(),
            file_id: "file".into(),
            credential: None,
            start_at: None,
        };
        let error = players
            .launch_installed(
                "invented.desktop".into(),
                target,
                false,
                outgoing,
                LaunchSubmission {
                    until: Instant::now() + RESERVATION_TTL,
                    unconfirmed: Arc::default(),
                    prepared: true,
                },
            )
            .await
            .expect_err("a queued launch should be rejected before looking up its target");
        assert_eq!(error.to_string(), "playback identity changed");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn invalidation_during_linux_application_lookup_prevents_submission() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let identity = players.launch_identity.clone();
        let generation = identity.generation();
        let (lookup_started, looking_up) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        let (submitted, submission) = oneshot::channel();

        let launch = tokio::task::spawn_blocking(move || {
            identity.prepare_and_submit(
                generation,
                || {
                    lookup_started
                        .send(())
                        .map_err(|_| anyhow::anyhow!("the test stopped waiting for lookup"))?;
                    resumed.blocking_recv()?;
                    Ok(())
                },
                |()| submitted.send(()),
            )
        });
        let lookup = tokio::time::timeout(Duration::from_secs(2), looking_up).await;
        let invalidated =
            tokio::time::timeout(Duration::from_secs(2), players.stop(SessionAction::Cancel)).await;

        // Always release the worker, including when invalidation times out.
        let resumed = resume.send(());
        let result = launch.await?;
        invalidated.context("identity invalidation blocked on application lookup")??;
        lookup??;
        assert!(resumed.is_ok());
        assert_eq!(
            result
                .expect_err("the old launch must be rejected")
                .to_string(),
            "playback identity changed"
        );
        assert!(submission.await.is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_second_stop_can_hurry_shutdown_during_gio_submission() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let dispatch = players.launch_identity.installed_dispatch.lock().await;
        let outgoing = players.launch_identity.generation();
        let (force, forced) = oneshot::channel();
        let shutdown = players.shutdown(async {
            let _ = forced.await;
        });
        tokio::pin!(shutdown);
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut shutdown)
                .await
                .is_err()
        );
        assert!(force.send(()).is_ok());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), shutdown)
                .await?
                .is_err()
        );
        assert!(players.launch_identity.is_stopping());
        assert!(!players.launch_identity.admits(outgoing));
        drop(dispatch);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn identity_change_waits_for_an_in_flight_gio_submission() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let identity = players.launch_identity.clone();
        let outgoing = identity.generation();
        let (entered, submitting) = oneshot::channel();
        let (finish, finished) = oneshot::channel();
        let launch = tokio::task::spawn_blocking(move || {
            identity.submit(outgoing, || {
                entered.send(()).ok();
                finished.blocking_recv().ok();
            })
        });
        let entered = tokio::time::timeout(Duration::from_secs(2), submitting).await;
        let stop = players.stop(SessionAction::Cancel);
        tokio::pin!(stop);
        let stopped = tokio::time::timeout(Duration::ZERO, &mut stop).await;
        let still_current = players.launch_identity.admits(outgoing);
        let _ = finish.send(());
        launch.await??;
        entered??;
        assert!(stopped.is_err(), "invalidation must wait for GIO to submit");
        assert!(still_current, "invalidation must follow the submission");
        tokio::time::timeout(Duration::from_secs(2), stop).await??;
        assert!(!players.launch_identity.admits(outgoing));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn installed_dispatch_rejects_an_invalidated_identity_or_shutdown() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let outgoing = players.launch_identity.generation();
        let mut submissions = 0;
        players.launch_identity.submit(outgoing, || {
            assert!(matches!(
                players.launch_identity.installed_dispatch.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            submissions += 1;
        })?;
        players.stop(SessionAction::Cancel).await?;
        assert!(
            players
                .launch_identity
                .submit(outgoing, || submissions += 1)
                .is_err()
        );
        players.shutdown(std::future::pending()).await?;
        let stopped = players.launch_identity.generation();
        assert!(
            players
                .launch_identity
                .submit(stopped, || submissions += 1)
                .is_err()
        );
        assert_eq!(submissions, 1);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn shutdown_removes_the_playlist_even_while_launch_is_pending() -> Result<()> {
        for forced in [false, true] {
            let directory = tempfile::tempdir()?;
            let players = test_players(directory.path())?;
            let launch = if forced {
                Some(players.session.write().await)
            } else {
                None
            };
            let playlist = crate::macos_installed_player::playlist(&players.origin)?;
            let path = playlist.path().to_owned();
            *players
                .installed_playlist
                .lock()
                .map_err(|_| anyhow::anyhow!("locking the test playlist"))? = Some(playlist);
            let shutdown = players.shutdown(async {}).await;
            assert_eq!(shutdown.is_err(), forced);
            assert!(!path.exists(), "forced shutdown: {forced}");
            drop(launch);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_second_stop_can_hurry_shutdown_while_an_installed_launch_is_pending() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let dispatch = players.session.write().await;
        let (force, forced) = oneshot::channel();
        let shutdown = players.shutdown(async {
            let _ = forced.await;
        });
        tokio::pin!(shutdown);
        assert!(
            tokio::time::timeout(std::time::Duration::ZERO, &mut shutdown)
                .await
                .is_err()
        );
        assert!(players.launch_identity.is_stopping());
        assert!(force.send(()).is_ok());
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), shutdown)
                .await?
                .is_err()
        );
        drop(dispatch);
        Ok(())
    }
}
