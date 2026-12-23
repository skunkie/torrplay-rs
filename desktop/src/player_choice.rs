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
    SessionRequest,
};
use crate::progress_recovery::{NativeMediaUrl, ProgressIdentity, ProgressKey, ProgressRecovery};

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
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
        // A different version can also change the shape of the other fields.
        #[derive(Deserialize)]
        struct Header {
            format_version: Option<u32>,
        }
        let header: Header = serde_json::from_slice(&bytes).context("reading player settings")?;
        ensure!(
            header.format_version == Some(PREFERENCES_FORMAT),
            UnsupportedPlayerSettings
        );
        serde_json::from_slice(&bytes).context("reading player settings")
    }
}

#[derive(Debug)]
struct UnsupportedPlayerSettings;

impl std::fmt::Display for UnsupportedPlayerSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "player.json requires format_version {PREFERENCES_FORMAT}"
        )
    }
}

fn startup_settings_warning(error: &anyhow::Error, locale: Option<&str>) -> Option<String> {
    error.downcast_ref::<UnsupportedPlayerSettings>()?;
    let required = PREFERENCES_FORMAT;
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

fn settings_version_error(error: &anyhow::Error) -> Option<serde_json::Value> {
    error.downcast_ref::<UnsupportedPlayerSettings>()?;
    Some(serde_json::json!({"required_player_settings_version": PREFERENCES_FORMAT}))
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
    unconfirmed: bool,
    saving_stopped: bool,
}

#[derive(Deserialize)]
pub(crate) struct ViewedSample {
    sequence: u64,
    position_seconds: f64,
    duration_seconds: f64,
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
    CloseReady,
    Promoted {
        torrent_id: String,
        info_hash: String,
    },
    Recover {
        profile_id: String,
        credential: Option<String>,
    },
    ResumeBuiltIn {
        target: PlayTarget,
    },
    SaveBuiltIn {
        writer: u64,
        sequence: u64,
        preceding: Option<ViewedSample>,
        target: PlayTarget,
        sample: ProgressUpdate,
        terminal: bool,
    },
}

const RESERVATION_TTL: Duration = Duration::from_secs(20);
const SESSION_WRITE_WAIT_MAX: Duration = Duration::from_millis(100);
// Allow the client's 10-second creation wait and 120-second preload lifetime.
const PRELOAD_TTL: Duration = Duration::from_secs(130);
const LAUNCH_FOLLOWER_LIMIT: usize = 32;

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ChoiceResponse {
    Options(Options),
    Recovered {
        recovery: crate::progress_recovery::RecoveryReport,
    },
    Resume {
        progress: Option<Box<torrplay_api::Progress>>,
        writer: Option<u64>,
    },
    Reserved(Reservation),
    LaunchFailed {
        launch_error: String,
        unconfirmed: bool,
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
            follower_slots: Arc::new(Semaphore::new(LAUNCH_FOLLOWER_LIMIT)),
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
    saving_stopped: Arc<AtomicBool>,
    target: PlayTarget,
    file: watch::Receiver<String>,
    action: watch::Sender<SessionAction>,
    requests: mpsc::Sender<SessionRequest>,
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
    settings: PathBuf,
    preferences: Mutex<Preferences>,
    // Launches read the saved preset at dispatch without waiting on settings I/O.
    torrplayer_buffer: watch::Sender<TorrPlayerBuffer>,
    recovery: Arc<AsyncMutex<ProgressRecovery>>,
    foreground: watch::Sender<()>,
    final_sample: watch::Sender<()>,
    shutdown_finals: watch::Sender<()>,
    closing_window: AtomicBool,
    close_ready: Arc<tokio::sync::Notify>,
    // A different watch can start before the next recovery poll.
    recovery_pending: Arc<AtomicBool>,
    session: RwLock<Option<LiveSession>>,
    reservations: Mutex<LaunchReservations>,
    installed_active: AtomicBool,
    #[cfg(target_os = "macos")]
    installed_playlist: Mutex<Option<tempfile::NamedTempFile>>,
    #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
    installed_playback: Mutex<Option<InstalledPlayback>>,
    launch_identity: Arc<LaunchIdentity>,
    progress_identity: ProgressIdentity,
    unconfirmed: Arc<AtomicBool>,
}

#[cfg(windows)]
type InstalledPlayback = (tempfile::TempPath, NativeMediaUrl);
#[cfg(all(target_os = "linux", feature = "service-player"))]
type InstalledPlayback = NativeMediaUrl;

impl NativePlayers {
    pub fn attach(app: &AppHandle, origin: Url, data_dir: &Path) -> Result<()> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|error| anyhow::anyhow!("{error}"))?;
        let capability_key = URL_SAFE_NO_PAD.encode(secret);
        let settings = app.path().app_config_dir()?.join("player.json");
        let preferences = Preferences::load(&settings).inspect_err(|error| {
            use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

            // The Settings UI cannot report a failure before the bridge exists.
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
        if recovery.unreadable_journal() {
            use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
            let message = if crate::window::locale().is_some_and(|tag| tag.starts_with("ru")) {
                "Не удалось прочитать player-progress.json. Нужна версия формата 1. Закройте TorrPlay и переименуйте или удалите файл. Несинхронизированные позиции просмотра могут быть потеряны."
            } else {
                "Could not read player-progress.json. TorrPlay requires format version 1. Quit TorrPlay and rename or delete the file. Unsynced playback positions may be lost."
            };
            app.dialog()
                .message(message)
                .kind(MessageDialogKind::Warning)
                .show(|_| {});
        }
        #[cfg(feature = "service-player")]
        let recovery = {
            let mut recovery = recovery;
            recovery.require_local_service()?;
            recovery
        };
        let recovery = Arc::new(AsyncMutex::new(recovery));
        ensure!(
            app.manage(Self {
                origin,
                capability_key,
                settings,
                torrplayer_buffer: watch::Sender::new(preferences.torrplayer_buffer),
                preferences: Mutex::new(preferences),
                recovery,
                foreground: watch::Sender::new(()),
                final_sample: watch::Sender::new(()),
                shutdown_finals: watch::Sender::new(()),
                closing_window: AtomicBool::new(false),
                close_ready: Arc::default(),
                recovery_pending: Arc::default(),
                session: RwLock::new(None),
                reservations: Mutex::new(LaunchReservations::default()),
                installed_active: AtomicBool::new(false),
                #[cfg(target_os = "macos")]
                installed_playlist: Mutex::new(None),
                #[cfg(any(windows, all(target_os = "linux", feature = "service-player")))]
                installed_playback: Mutex::new(None),
                launch_identity: Arc::default(),
                progress_identity: ProgressIdentity::default(),
                unconfirmed: Arc::new(AtomicBool::new(false)),
            }),
            "native player choices were already initialized",
        );
        Ok(())
    }

    pub fn initialization_script(&self) -> String {
        format!(
            "if (window === window.top && location.origin === {} &&
                location.pathname !== '/demo' && !location.pathname.startsWith('/demo/')) {{
                const key = {};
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
                        case 'promoted':
                            return {{ action, torrent_id: choice.torrent_id, info_hash: choice.info_hash }};
                        case 'recover':
                            return {{ action, profile_id: choice.profile_id, credential: choice.credential }};
                        case 'resume_built_in':
                            return {{ action, target: playTarget(choice.target) }};
                        case 'save_built_in': {{
                            const {{ position_seconds, duration_seconds, viewed }} = choice.sample;
                            return {{ action, target: playTarget(choice.target), writer:choice.writer, sequence:choice.sequence, terminal: choice.terminal,
                                preceding: choice.preceding && {{ sequence: choice.preceding.sequence,
                                    position_seconds: choice.preceding.position_seconds, duration_seconds: choice.preceding.duration_seconds }},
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
                const saving = new Set();
                const bridge = async (request, before) => {{
                    const choice = snapshot(request);
                    if (['launch', 'pick_application', 'clear_application'].includes(choice.action) &&
                        !navigator.userActivation?.isActive) {{
                        throw new Error('Player choice requires user activation');
                    }}
                    const result = invoke(choice, before);
                    if (choice.action !== 'save_built_in' && choice.action !== 'promoted') return result;
                    saving.add(result);
                    try {{ return await result; }} finally {{ saving.delete(result); }}
                }};
                Object.defineProperty(bridge, 'finish', {{ value: async () => {{
                    window.dispatchEvent(new Event('torrplay-close'));
                    await Promise.allSettled([...saving]);
                    await send({{ action: 'close_ready' }});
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

    fn change(
        &self,
        preferences: &Preferences,
        #[cfg(unix)] sync_directory: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<()> {
        let directory = self.settings.parent().context("locating player settings")?;
        fs::create_dir_all(directory)?;
        #[cfg(unix)]
        let directory_handle =
            File::open(directory).context("opening the player settings directory")?;
        let file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file(), preferences)?;
        file.as_file().sync_all()?;
        // Another process may have replaced this file since startup.
        Preferences::load(&self.settings)?;
        file.persist(&self.settings)?;
        // The new file is already visible. Publish the same preferences in
        // memory even if the rename cannot be confirmed durable.
        #[cfg(unix)]
        if let Err(error) = sync_directory(&directory_handle) {
            tracing::warn!(%error, "player settings were updated but their directory could not be synced");
        }
        Ok(())
    }

    fn preferences(&self) -> Result<MutexGuard<'_, Preferences>> {
        self.preferences
            .lock()
            .map_err(|_| anyhow::anyhow!("player settings are unavailable"))
    }

    /// Called on a blocking worker. Inspect external bundles without
    /// holding the settings lock, then recheck the ID before saving.
    fn preference_options(&self, choice: Choice, picked: Option<String>) -> Result<Options> {
        let checked_application = match choice {
            Choice::Set {
                player: Player::Installed,
            } => {
                let id = self.preferences()?.application_id.clone();
                ensure!(
                    id.as_deref().and_then(installed_player_name).is_some(),
                    "the selected player is unavailable"
                );
                id
            }
            Choice::Set {
                player: Player::Torrplay,
            } => {
                ensure!(
                    configured_player().is_some(),
                    "the selected player is unavailable"
                );
                None
            }
            _ => None,
        };

        let snapshot = {
            let mut preferences = self.preferences()?;
            let mut next = preferences.clone();
            match choice {
                Choice::Set { player } => {
                    if matches!(player, Player::Installed) {
                        ensure!(
                            preferences.application_id == checked_application,
                            "the selected application changed"
                        );
                    }
                    next.player = player;
                }
                Choice::SetTorrplayerBuffer { preset } => next.torrplayer_buffer = preset,
                Choice::PickApplication if picked.is_some() => next.application_id = picked,
                Choice::ClearApplication => {
                    next.application_id = None;
                    if matches!(next.player, Player::Installed) {
                        next.player = Player::BuiltIn;
                    }
                }
                _ => {
                    drop(preferences);
                    return Ok(self.options(&next));
                }
            }
            #[cfg(unix)]
            self.change(&next, File::sync_all)?;
            #[cfg(windows)]
            self.change(&next)?;
            if *preferences != next {
                next.revision += 1;
            }
            if preferences.torrplayer_buffer != next.torrplayer_buffer {
                self.torrplayer_buffer.send_replace(next.torrplayer_buffer);
            }
            *preferences = next.clone();
            next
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
            saving_stopped,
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
            let live = session
                .as_ref()
                .ok()
                .and_then(|guard| guard.as_ref())
                .filter(|session| !session.task.is_finished());
            let torrplay_starting = live.is_some_and(LiveSession::starting);
            let torrplay_active = live.is_some();
            let saving_stopped =
                live.is_some_and(|session| session.saving_stopped.load(Ordering::Acquire));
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
                saving_stopped,
            )
        };
        Options {
            player: preferences.player,
            generation: self.launch_identity.generation(),
            preferences_revision: preferences.revision,
            torrplay,
            torrplayer_buffer: preferences.torrplayer_buffer,
            installed,
            installed_configured: preferences.application_id.is_some(),
            installed_active,
            saving_stopped,
            unconfirmed: self.unconfirmed.load(Ordering::Acquire)
                || self.recovery_pending.load(Ordering::Acquire),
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
            self.preferences()?.application_id.clone()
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

    // The companion owns the recovery lock for its session. Route promotion
    // through that owner or acquire the lock directly after the session exits.
    async fn promoted(&self, id: String, hash: String) -> Result<()> {
        ensure!(valid_id(&id, "trr_"), "invalid torrent ID");
        ensure!(
            hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid info hash"
        );
        // Never wait for a companion's reply under the session lock.
        // A stopped companion drops its reply, so locate the new owner.
        loop {
            let active = self.session.read().await;
            let Some(session) = active.as_ref().filter(|s| !s.requests.is_closed()) else {
                self.foreground.send_replace(());
                self.final_sample.send_replace(());
                let mut recovery = self.recovery.lock().await;
                drop(active);
                return recovery.promoted(&id, &hash).await;
            };
            let requests = session.requests.clone();
            drop(active);
            let (reply, result) = oneshot::channel();
            if requests
                .send(SessionRequest::Promoted(id.clone(), hash.clone(), reply))
                .await
                .is_ok()
                && let Ok(saved) = result.await
            {
                return saved;
            }
        }
    }

    pub fn closing_window(&self) -> bool {
        self.closing_window.load(Ordering::Acquire)
    }

    // ExitRequested arrives after webview teardown. Let the live page submit
    // its last sample first, but never strand a window on a hung renderer.
    pub fn finish_window(&self, window: WebviewWindow) {
        if self.closing_window.swap(true, Ordering::AcqRel) {
            return;
        }
        let ready = self.close_ready.clone();
        tauri::async_runtime::spawn(async move {
            if window
                .eval("window.__TORRPLAY_PLAYER_CHOICE__?.finish()")
                .is_ok()
                && tokio::time::timeout(Duration::from_secs(5), ready.notified())
                    .await
                    .is_err()
            {
                tracing::warn!("timed out waiting for the built-in player to finish");
            }
            if let Err(error) = window.destroy() {
                if let Some(players) = window.try_state::<NativePlayers>() {
                    players.closing_window.store(false, Ordering::Release);
                }
                tracing::warn!(%error,"could not close the main window");
            }
        });
    }

    async fn save_built_in(
        &self,
        target: &PlayTarget,
        writer: u64,
        sequence: u64,
        preceding: Option<ViewedSample>,
        sample: ProgressUpdate,
        terminal: bool,
    ) -> Result<ChoiceResponse> {
        let authority = self.progress_identity.authority();
        // Subscribe before checking admission so shutdown cannot miss a queued final.
        let interrupt = if terminal {
            self.shutdown_finals.subscribe()
        } else {
            self.final_sample.subscribe()
        };
        ensure!(!self.launch_identity.is_stopping(), "playback is stopping");
        self.foreground.send_replace(());
        let mut recovery = if terminal {
            self.final_sample.send_replace(());
            self.recovery.lock().await
        } else {
            tokio::time::timeout(Duration::from_secs(5), self.recovery.lock())
                .await
                .context("a player handoff is in progress")?
        };
        let may_submit =
            || authority.admits_write() && (terminal || !self.launch_identity.is_stopping());
        ensure!(may_submit(), "playback identity changed");
        let Some(key) = recovery.visit_key(
            writer,
            &target.profile_id,
            &target.torrent_id,
            &target.file_id,
        ) else {
            return Ok(ChoiceResponse::Resume {
                progress: None,
                writer: None,
            });
        };
        // A later seek can reach the bridge first. Retain its predecessor
        // exactly once, without waiting for the original IPC call.
        if let Some(mark) = &preceding {
            ensure!(mark.sequence < sequence, "invalid viewed sample sequence");
            if recovery.is_new_sequence(mark.sequence) {
                if let Err(error) = recovery
                    .retain_viewed(
                        &key,
                        ProgressUpdate {
                            position_seconds: mark.position_seconds,
                            duration_seconds: mark.duration_seconds,
                            viewed: false,
                        },
                        &may_submit,
                    )
                    .await
                {
                    if recovery.has_failure(&key.profile_id) {
                        self.recovery_pending.store(true, Ordering::Release);
                    }
                    return Err(error);
                }
                recovery.record_sequence(mark.sequence, true);
            }
        }
        if !recovery.is_new_sequence(sequence) {
            return Ok(ChoiceResponse::Acknowledged);
        }
        if preceding.is_some_and(|mark| mark.position_seconds >= mark.duration_seconds) {
            recovery.replay_started();
        }
        recovery.interrupt_on(Some(interrupt));
        let saved = recovery
            .save_at_sequence(
                &key,
                target.credential.as_deref(),
                sample,
                terminal,
                Some(sequence),
                may_submit,
            )
            .await;
        recovery.interrupt_on(None);
        if saved.is_err() {
            self.recovery_pending.store(true, Ordering::Release);
        }
        if !recovery.can_save(&key) {
            recovery.take_suspended_writer(&key.profile_id);
            return Ok(ChoiceResponse::Resume {
                progress: None,
                writer: None,
            });
        }
        saved?;
        Ok(ChoiceResponse::Acknowledged)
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
        // Interrupt HTTP waits, then drain admitted terminal saves through journal sync.
        self.foreground.send_replace(());
        self.final_sample.send_replace(());
        self.shutdown_finals.send_replace(());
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
        if let Some(session) = active.take() {
            session.stop(SessionAction::Finish).await?;
        }
        drop(active);
        tokio::select! {
            biased;
            () = self.shutdown_finals.closed() => Ok(()),
            () = &mut hurry => anyhow::bail!("a final progress save did not settle before forced shutdown"),
        }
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
        let mut active = tokio::time::timeout(SESSION_WRITE_WAIT_MAX, self.session.write())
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

    fn companion_status(&self) -> Arc<AtomicBool> {
        // The previous task has joined. Preserve its last status before the
        // new companion starts reporting on its own file.
        if self.unconfirmed.load(Ordering::Acquire) {
            self.recovery_pending.store(true, Ordering::Release);
        }
        self.unconfirmed.clone()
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
                let _ = session.requests.try_send(SessionRequest::Focus);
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
                let (requests, incoming) = mpsc::channel(1);
                let (send, ready) = watch::channel(None);
                let (current_file, file) = watch::channel(target.file_id.clone());
                let origin = self.origin.clone();
                let identity = self.launch_identity.clone();
                let unconfirmed = self.companion_status();
                let saving_stopped = Arc::new(AtomicBool::new(false));
                let stopped = saving_stopped.clone();
                let recovery_pending = self.recovery_pending.clone();
                let recovery = self.recovery.clone();
                let torrplayer_buffer = self.torrplayer_buffer.subscribe();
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
                    // Recovery may be writing the journal on a blocking worker.
                    // Keep its lock until that operation has settled.
                    let outgoing = recovery.watch_revision(&playback.key).map(str::to_owned);
                    let recovered = recovery
                        .begin_watch(&playback.key, &playback.torrent_id, credential, || {
                            authority.admits_write() && *stop.borrow() == SessionAction::Play
                        })
                        .await;
                    let profile_id = playback.key.profile_id.clone();
                    if recovery.has_failure(&profile_id) {
                        recovery_pending.store(true, Ordering::Release);
                    }
                    unconfirmed.store(!recovery.can_save(&playback.key), Ordering::Release);
                    // A competing save during handoff invalidates the outgoing position.
                    let start_at = playback
                        .start_at
                        .filter(|_| {
                            outgoing.is_some()
                                && outgoing.as_deref() == recovery.watch_revision(&playback.key)
                        })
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
                            let buffer = torrplayer_buffer.borrow();
                            command.env("TORRPLAY_BUFFER_PRESET", buffer.as_str());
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
                                requests: incoming,
                                ready: report,
                                unconfirmed,
                                stopped,
                                authority,
                            },
                        ),
                        events,
                    );
                    if recovery.has_failure(&profile_id) {
                        recovery_pending.store(true, Ordering::Release);
                    }
                    if result.is_err() {
                        tracing::warn!(
                            "TorrPlayer stopped with an unconfirmed save or playback error"
                        );
                    }
                });
                *active = Some(LiveSession {
                    saving_stopped,
                    target,
                    file,
                    action,
                    requests,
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

fn valid_id(id: &str, prefix: &str) -> bool {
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
fn configured_player() -> Option<PathBuf> {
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
fn configured_player() -> Option<PathBuf> {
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
fn configured_player() -> Option<PathBuf> {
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
fn windows_player_lease(player: &Path) -> std::io::Result<(fs::File, Option<fs::File>)> {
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

#[tauri::command]
pub(crate) async fn player_choice(
    window: WebviewWindow,
    key: String,
    choice: Choice,
) -> std::result::Result<ChoiceResponse, serde_json::Value> {
    async {
        let state = window
            .try_state::<NativePlayers>()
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
            Choice::CloseReady => {
                ensure!(state.closing_window(), "no window close pending");
                state.close_ready.notify_one();
                return Ok(ChoiceResponse::Acknowledged);
            }
            Choice::Promoted {
                torrent_id,
                info_hash,
            } => {
                state.promoted(torrent_id, info_hash).await?;
                return Ok(ChoiceResponse::Acknowledged);
            }
            Choice::Recover {
                ref profile_id,
                ref credential,
            } => {
                let authority = state.progress_identity.authority();
                let interrupt = state.foreground.subscribe();
                let mut recovery = state
                    .recovery
                    .try_lock()
                    .context("progress recovery is busy")?;
                recovery.interrupt_on(Some(interrupt));
                let report = recovery
                    .recover_pending(profile_id, credential.as_deref(), || {
                        authority.admits_write() && !state.launch_identity.is_stopping()
                    })
                    .await;
                recovery.interrupt_on(None);
                if !authority.admits_write() {
                    if let Ok(report) = report {
                        recovery.retain_undelivered_report(profile_id, report);
                    }
                    anyhow::bail!("playback identity changed");
                }
                state.unconfirmed.store(false, Ordering::Release);
                state.recovery_pending.store(
                    report.as_ref().map_or(true, |report| report.pending),
                    Ordering::Release,
                );
                return Ok(ChoiceResponse::Recovered { recovery: report? });
            }
            Choice::SaveBuiltIn {
                writer,
                sequence,
                preceding,
                ref target,
                sample,
                terminal,
            } => {
                return state
                    .save_built_in(target, writer, sequence, preceding, sample, terminal)
                    .await;
            }
            Choice::ResumeBuiltIn { ref target } => {
                let authority = state.progress_identity.authority();
                let may_submit =
                    || authority.admits_write() && !state.launch_identity.is_stopping();
                state.foreground.send_replace(());
                let mut recovery =
                    tokio::time::timeout(Duration::from_secs(5), state.recovery.lock())
                        .await
                        .context("a player handoff is in progress")?;
                ensure!(may_submit(), "playback identity changed");
                let playback = file_playback(&recovery, target.clone()).await?;
                let credential = playback.credential.as_deref();
                let progress = recovery
                    .begin_watch(&playback.key, &playback.torrent_id, credential, may_submit)
                    .await?;
                ensure!(may_submit(), "playback identity changed");
                if recovery.has_failure(&playback.key.profile_id) {
                    state.recovery_pending.store(true, Ordering::Release);
                }
                let writer = recovery.built_in_visit(&playback.key, authority);
                return Ok(ChoiceResponse::Resume {
                    progress: progress.map(Box::new),
                    writer,
                });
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
        let app = window.app_handle().clone();
        tokio::task::spawn_blocking(move || {
            app.state::<NativePlayers>()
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
            let players = test_players(directory.path())?;
            let mut preferences = players.preferences()?;
            preferences.player = player;
            preferences.application_id = Some("no-longer-installed.desktop".into());
            assert!(players.options(&preferences).installed_configured);
            drop(preferences);

            let options = players.preference_options(Choice::ClearApplication, None)?;
            assert_eq!(options.preferences_revision, 1);
            assert!(!options.installed_configured);
            assert!(options.installed.is_none());
            assert_eq!(serde_json::to_value(options.player)?, expected);
            let saved: serde_json::Value = serde_json::from_slice(&fs::read(&players.settings)?)?;
            assert_eq!(saved["player"], expected);
            assert!(saved["application_id"].is_null());
        }
        Ok(())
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
        let error = Preferences::load(&path).err().expect("unsupported version");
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
    fn incompatible_replacement_survives_a_settings_edit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        let contents = r#"{"format_version":2,"future_setting":true}"#;
        fs::write(&players.settings, contents)?;
        let error = players
            .preference_options(
                Choice::SetTorrplayerBuffer {
                    preset: TorrPlayerBuffer::Larger,
                },
                None,
            )
            .err()
            .expect("unsupported version");
        assert_eq!(
            settings_version_error(&error),
            Some(serde_json::json!({"required_player_settings_version":1}))
        );
        assert_eq!(fs::read_to_string(&players.settings)?, contents);
        assert_eq!(
            players.preferences()?.torrplayer_buffer,
            TorrPlayerBuffer::Standard
        );
        Ok(())
    }

    #[test]
    fn defaults_the_buffer_for_version_one_preferences_and_saves_the_selected_preset() -> Result<()>
    {
        let old: Preferences = serde_json::from_str(
            r#"{"format_version":1,"player":"installed","application_id":"test.desktop"}"#,
        )?;
        assert_eq!(old.torrplayer_buffer, TorrPlayerBuffer::Standard);
        let directory = tempfile::tempdir()?;
        let players = test_players(directory.path())?;
        *players.preferences()? = old;
        let launch_buffer = players.torrplayer_buffer.subscribe();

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
            assert_eq!(*launch_buffer.borrow(), preset);
            let saved: Preferences = serde_json::from_slice(&fs::read(&players.settings)?)?;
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
            *players.torrplayer_buffer.borrow(),
            TorrPlayerBuffer::Larger
        );
        let saved: Preferences = serde_json::from_slice(&fs::read(&players.settings)?)?;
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

        let result = players.change(&preferences, |_| {
            Err(std::io::Error::other("synthetic directory sync failure"))
        });
        let saved: Preferences = serde_json::from_slice(&fs::read(&players.settings)?)?;
        assert_eq!(saved.torrplayer_buffer, TorrPlayerBuffer::Largest);
        assert!(
            result.is_ok(),
            "the preset was already replaced: {result:?}"
        );
        Ok(())
    }

    #[test]
    fn a_clean_companion_launch_does_not_hide_an_earlier_unconfirmed_exit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let players = test_players(dir.path())?;
        let first = players.companion_status();
        first.store(true, Ordering::Release);
        let second = players.companion_status();
        second.store(false, Ordering::Release);
        assert!(players.options(&Preferences::default()).unconfirmed);
        Ok(())
    }

    #[tokio::test]
    async fn promotion_interrupts_a_stalled_periodic_save_before_waiting_for_recovery() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let players = test_players(dir.path())?;
        let held = players.recovery.lock().await;
        let mut interrupt = players.final_sample.subscribe();
        let (promoted, ()) = tokio::join!(
            players.promoted(format!("trr_{}", "a".repeat(26)), "b".repeat(40)),
            async {
                tokio::time::timeout(Duration::from_secs(1), interrupt.changed())
                    .await
                    .unwrap()
                    .unwrap();
                drop(held);
            }
        );
        promoted
    }

    #[tokio::test]
    async fn a_new_writer_does_not_hide_the_previous_files_pending_final() -> Result<()> {
        queued_final(false).await
    }

    #[tokio::test]
    async fn shutdown_drains_a_built_in_final_queued_behind_a_periodic_save() -> Result<()> {
        queued_final(true).await
    }

    #[tokio::test]
    async fn closing_after_a_seek_journals_the_overtaken_viewed_sample_once() -> Result<()> {
        close_after_seek(false).await
    }

    #[tokio::test]
    async fn closing_retries_a_viewed_sample_that_failed_before_journaling() -> Result<()> {
        close_after_seek(true).await
    }

    async fn close_after_seek(fail_first: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let players = test_players(dir.path())?;
        let target = launch_request(0).target;
        let key = ProgressKey {
            profile_id: target.profile_id.clone(),
            info_hash: "a".repeat(40),
            file_id: target.file_id.clone(),
        };
        let mut recovery = players.recovery.lock().await;
        recovery.seed_watch(&key, &target.torrent_id);
        let writer = recovery
            .built_in_visit(&key, players.progress_identity.authority())
            .unwrap();
        let sample = |position_seconds| ProgressUpdate {
            position_seconds,
            duration_seconds: 100.,
            viewed: false,
        };
        if fail_first {
            drop(recovery);
            let journal = dir.path().join("player-progress.json");
            std::fs::create_dir(&journal)?;
            assert!(
                players
                    .save_built_in(&target, writer, 1, None, sample(95.), false)
                    .await
                    .is_err()
            );
            std::fs::remove_dir(&journal)?;
            recovery = players.recovery.lock().await;
        }
        let mut queued = players.final_sample.subscribe();
        let close = players.save_built_in(
            &target,
            writer,
            2,
            Some(ViewedSample {
                sequence: 1,
                position_seconds: 95.,
                duration_seconds: 100.,
            }),
            sample(15.),
            true,
        );
        let (saved, interrupted) = tokio::join!(close, async {
            queued.changed().await?;
            players.shutdown_finals.send_replace(());
            drop(recovery);
            Ok::<_, anyhow::Error>(())
        });
        interrupted?;
        assert!(saved.is_err());
        players
            .save_built_in(&target, writer, 1, None, sample(95.), false)
            .await?;
        let journal: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("player-progress.json"))?)?;
        let entries = journal["pending"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["checkpoint"]["progress"]["position_seconds"],
            95.
        );
        assert_eq!(entries[0]["following"]["position_seconds"], 15.);
        Ok(())
    }

    #[tokio::test]
    async fn failed_predecessor_is_reported_even_after_the_journal_recovers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let players = test_players(dir.path())?;
        let target = launch_request(0).target;
        let key = ProgressKey {
            profile_id: target.profile_id.clone(),
            info_hash: "a".repeat(40),
            file_id: target.file_id.clone(),
        };
        let mut recovery = players.recovery.lock().await;
        recovery.seed_watch(&key, &target.torrent_id);
        let writer = recovery
            .built_in_visit(&key, players.progress_identity.authority())
            .unwrap();
        drop(recovery);
        let path = dir.path().join("player-progress.json");
        std::fs::create_dir(&path)?;
        let viewed = ViewedSample {
            sequence: 1,
            position_seconds: 95.,
            duration_seconds: 100.,
        };
        let final_sample = ProgressUpdate {
            position_seconds: 15.,
            duration_seconds: 100.,
            viewed: false,
        };
        assert!(
            players
                .save_built_in(&target, writer, 2, Some(viewed), final_sample, true)
                .await
                .is_err()
        );
        std::fs::remove_dir(path)?;
        assert!(players.options(&Preferences::default()).unconfirmed);
        let mut recovery = players.recovery.lock().await;
        let report = recovery
            .recover_pending(&key.profile_id, None, || true)
            .await?;
        assert!(report.previous_failed && !report.pending);
        assert!(
            !recovery
                .recover_pending(&key.profile_id, None, || true)
                .await?
                .previous_failed
        );
        Ok(())
    }

    async fn queued_final(shutdown: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let players = test_players(dir.path())?;
        let key = ProgressKey {
            profile_id: "person".into(),
            info_hash: "a".repeat(40),
            file_id: "episode".into(),
        };
        let target = PlayTarget {
            profile_id: key.profile_id.clone(),
            torrent_id: "torrent".into(),
            file_id: key.file_id.clone(),
            credential: None,
            start_at: None,
        };
        let mut recovery = players.recovery.lock().await;
        recovery.seed_watch(&key, &target.torrent_id);
        let writer = recovery
            .built_in_visit(&key, players.progress_identity.authority())
            .unwrap();
        let mut queued = players.final_sample.subscribe();
        let save = || {
            players.save_built_in(
                &target,
                writer,
                1,
                None,
                ProgressUpdate {
                    position_seconds: 82.,
                    duration_seconds: 100.,
                    viewed: false,
                },
                true,
            )
        };
        if !shutdown {
            let (saved, interrupted) = tokio::join!(save(), async {
                queued.changed().await?;
                players.shutdown_finals.send_replace(());
                drop(recovery);
                Ok::<_, anyhow::Error>(())
            });
            interrupted?;
            assert!(saved.is_err());
            let mut recovery = players.recovery.lock().await;
            let other = ProgressKey {
                file_id: "next".into(),
                ..key.clone()
            };
            recovery.seed_watch(&other, &target.torrent_id);
            assert!(
                recovery
                    .built_in_visit(&other, players.progress_identity.authority())
                    .is_some()
            );
            assert!(recovery.has_pending(&key).await?);
            assert!(players.options(&Preferences::default()).unconfirmed);
            return Ok(());
        }
        let (saved, stopped) = tokio::join!(save(), async {
            queued.changed().await?;
            let shutdown = players.shutdown(std::future::pending());
            tokio::pin!(shutdown);
            tokio::select! {
                biased;
                _ = &mut shutdown => panic!("shutdown skipped the queued final"),
                () = tokio::task::yield_now() => {}
            }
            assert!(players.launch_identity.is_stopping());
            drop(recovery);
            shutdown.await
        });
        stopped?;
        assert!(saved.is_err(), "network submission should be deferred");
        assert!(players.recovery.lock().await.has_pending(&key).await?);
        assert!(save().await.is_err());
        Ok(())
    }

    fn test_players(directory: &Path) -> Result<NativePlayers> {
        let origin = Url::parse("http://127.0.0.1:12345/")?;
        Ok(NativePlayers {
            capability_key: String::new(),
            settings: directory.join("player.json"),
            preferences: Mutex::new(Preferences::default()),
            torrplayer_buffer: watch::Sender::new(TorrPlayerBuffer::Standard),
            foreground: watch::Sender::new(()),
            final_sample: watch::Sender::new(()),
            shutdown_finals: watch::Sender::new(()),
            closing_window: AtomicBool::new(false),
            close_ready: Arc::default(),
            recovery_pending: Arc::default(),
            recovery: Arc::new(AsyncMutex::new(ProgressRecovery::new(
                origin.clone(),
                directory,
            )?)),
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
            unconfirmed: Arc::new(AtomicBool::new(false)),
        })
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
        players.preferences()?.application_id = Some("invented.desktop".into());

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
        players.preferences()?.application_id = Some("invented.desktop".into());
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
            players.preferences()?.application_id = Some("invented.desktop".into());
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
        players.preferences()?.application_id = Some("invented.desktop".into());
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
        players.preferences()?.application_id = Some("replacement.desktop".into());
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
        players.preferences()?.application_id = Some("invented.desktop".into());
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
        for _ in 0..LAUNCH_FOLLOWER_LIMIT {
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
        let (requests, mut incoming) = mpsc::channel(1);
        let (report_ready, ready) = watch::channel(None);
        let task = tokio::spawn(async move {
            let _ = stop.changed().await;
        });
        *players.session.write().await = Some(LiveSession {
            saving_stopped: Arc::default(),
            target,
            file,
            action,
            requests,
            ready,
            task,
        });

        let first = reserve(&players, launch_request(0))?.id;
        let (started, next) = tokio::join!(
            players.launch_reserved(first, None, None, Arc::default()),
            async {
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(2), incoming.recv()).await?,
                    Some(SessionRequest::Focus)
                ));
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
