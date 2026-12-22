// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Remote TorrPlayer playback authorized by a service-issued session.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, StatusCode, Url};
use serde::{Serialize, de::DeserializeOwned};
use tauri::{Manager, Window};
#[cfg(not(target_os = "linux"))]
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout_at};
use torrplay_api::{
    DesiredState, NativePlaybackSession, ObservedState, Preload, PreloadCreation, PreloadState,
    Torrent, TorrentConfiguration, TorrentFile, TorrentKind,
};

use super::{ApprovalLease, approval_lease, language};
use crate::player_choice::{configured_player, valid_id};
use crate::player_session::{
    Companion, EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
    StartupCanceled, UnconfirmedProgress,
};
use crate::progress_recovery::{NativeMediaUrl, ProgressIdentity, ProgressKey, ProgressRecovery};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const FINISH_TIMEOUT: Duration = Duration::from_secs(15);
const REVOCATION_GRACE: Duration = REQUEST_TIMEOUT.saturating_add(Duration::from_secs(1));
#[cfg(target_os = "macos")]
const QUIT_TIMEOUT: Duration = FINISH_TIMEOUT
    .saturating_add(REVOCATION_GRACE)
    .saturating_add(Duration::from_secs(1));
const JSON_LIMIT: usize = 1024 * 1024;

pub(super) struct Player {
    own: Url,
    window: Window,
    tasks: Mutex<PlayerTasks>,
    closing: AtomicBool,
}

#[derive(Default)]
struct PlayerTasks {
    active: Option<Active>,
    #[cfg(target_os = "macos")]
    draining: Option<std::sync::mpsc::Receiver<()>>,
}

struct Active {
    reservation: u64,
    action: watch::Sender<SessionAction>,
    focus: mpsc::Sender<()>,
    current_file: watch::Receiver<String>,
    torrent_id: String,
    profile_id: String,
    issuer_access_token_id: Option<String>,
    started: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    settled: watch::Receiver<bool>,
    stopped: watch::Receiver<bool>,
    notice: watch::Receiver<NoticeState>,
    task: tauri::async_runtime::JoinHandle<Option<PlaybackWarning>>,
    revoked: watch::Receiver<()>,
    skip_preload: watch::Sender<bool>,
    preload_progress: watch::Receiver<Option<PreloadProgress>>,
}

struct PlaybackLaunch {
    session: NativePlaybackSession,
    authorization: PlaybackAuthorization,
    focus: mpsc::Receiver<()>,
    current_file: watch::Sender<String>,
    revocation: CredentialRevocation,
    preparation: PreloadPreparation,
    stopped: watch::Sender<bool>,
    ready: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
}

#[derive(Clone, Serialize)]
pub(super) struct PreloadProgress {
    state: PreloadState,
    completed_bytes: i64,
    target_bytes: i64,
}

pub(crate) struct PreloadPreparation {
    skip: watch::Receiver<bool>,
    progress: watch::Sender<Option<PreloadProgress>>,
}

const AUTHORIZATION_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct PlaybackAuthorization {
    deadline: watch::Receiver<Instant>,
    monitor: tauri::async_runtime::JoinHandle<()>,
}

impl PlaybackAuthorization {
    pub(super) fn start(
        approval: ApprovalLease,
        own: &Url,
        session: &NativePlaybackSession,
        exchanged_at: Instant,
    ) -> Result<Self> {
        let endpoint = own.join(super::ipc::CURRENT)?;
        let client = api_client()?;
        let token = session.token.clone();
        let remaining = std::time::SystemTime::from(session.expires_at)
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default();
        let expires = Instant::now() + remaining;
        let (update, deadline) = watch::channel(expires.min(exchanged_at + AUTHORIZATION_TIMEOUT));
        let monitor = tauri::async_runtime::spawn(async move {
            tokio::select! {
                biased;
                () = approval.revoked() => {},
                () = monitor_authorization(exchanged_at, expires, update, || {
                    let request = client.get(endpoint.clone()).bearer_auth(&token);
                    async move {
                        match request.send().await {
                            Ok(response) if response.status() == StatusCode::NO_CONTENT => Some(true),
                            Ok(response) if response.status().is_client_error() => Some(false),
                            _ => None,
                        }
                    }
                }) => {},
            }
        });
        Ok(Self { deadline, monitor })
    }

    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            self.deadline.has_changed().is_ok() && Instant::now() < *self.deadline.borrow(),
            "remote playback authorization expired"
        );
        Ok(())
    }

    pub(super) fn observer(&self) -> watch::Receiver<Instant> {
        self.deadline.clone()
    }

    pub(super) async fn revoked(mut observer: watch::Receiver<Instant>) {
        loop {
            let deadline = *observer.borrow_and_update();
            if !matches!(timeout_at(deadline, observer.changed()).await, Ok(Ok(()))) {
                return;
            }
        }
    }
}

impl Drop for PlaybackAuthorization {
    fn drop(&mut self) {
        self.monitor.inner().abort();
    }
}

async fn monitor_authorization<Check: Future<Output = Option<bool>>>(
    exchanged_at: Instant,
    expires: Instant,
    update: watch::Sender<Instant>,
    mut check: impl FnMut() -> Check,
) {
    let mut next = exchanged_at + AUTHORIZATION_CHECK_INTERVAL;
    loop {
        let deadline = *update.borrow();
        sleep_until(next.min(deadline)).await;
        let started = Instant::now();
        if started >= deadline {
            return;
        }
        match timeout_at(deadline, check()).await {
            Ok(Some(true)) if Instant::now() < deadline => {
                update.send_replace(expires.min(started + AUTHORIZATION_TIMEOUT));
            }
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {}
        }
        next = started + AUTHORIZATION_CHECK_INTERVAL;
    }
}

// Closing or aborting playback drops the release sender. The revocation task
// then owns the request even if media cleanup or a final save never returned.
struct CredentialRevocation {
    request: oneshot::Sender<(reqwest::RequestBuilder, ApprovalLease)>,
    release: oneshot::Sender<()>,
    finished: watch::Receiver<()>,
}

impl CredentialRevocation {
    fn new() -> Self {
        let (request, registered) = oneshot::channel::<(reqwest::RequestBuilder, ApprovalLease)>();
        let (release, released) = oneshot::channel();
        let (done, finished) = watch::channel(());
        tauri::async_runtime::spawn(async move {
            if let Ok((request, approval)) = registered.await {
                let _ = released.await;
                if approval.check().is_ok() {
                    tokio::select! {
                        biased;
                        () = approval.revoked() => {},
                        _ = request.send() => {},
                    }
                }
            }
            drop(done);
        });
        Self {
            request,
            release,
            finished,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoticeState {
    Pending,
    Showing,
    Dismissed,
}

// A sign-out must drop the child and relay even during a stalled save.
// Finish, in contrast, drains the final sample through the companion loop.
async fn until_canceled(
    mut action: watch::Receiver<SessionAction>,
    playback: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::select! {
        biased;
        _ = action.wait_for(|state| *state == SessionAction::Cancel) => Ok(()),
        result = playback => result,
    }
}

fn request_finish(action: &watch::Sender<SessionAction>) {
    action.send_modify(|action| {
        if *action == SessionAction::Play {
            *action = SessionAction::Finish;
        }
    });
}

impl Active {
    fn focus_if_matching(&self, session: &NativePlaybackSession) -> bool {
        self.ready.load(Ordering::Acquire)
            && !*self.stopped.borrow()
            && *self.action.borrow() == SessionAction::Play
            && self.torrent_id == session.target.torrent_id
            && self.profile_id == session.target.profile_id
            && self.issuer_access_token_id == session.issuer_access_token_id
            && *self.current_file.borrow() == session.target.file_id
            && !matches!(
                self.focus.try_send(()),
                Err(mpsc::error::TrySendError::Closed(()))
            )
    }

    async fn finish(&mut self, timeout: Duration) -> Option<PlaybackWarning> {
        let launched = || self.started.load(Ordering::Acquire);
        let warning = match tokio::time::timeout(timeout, &mut self.task).await {
            Ok(Ok(warning)) => return warning,
            Ok(Err(_)) => PlaybackWarning::PlaybackAndProgress,
            Err(_) => {
                self.task.inner().abort();
                PlaybackWarning::Progress
            }
        };
        let _ = tokio::time::timeout(REVOCATION_GRACE, self.revoked.changed()).await;
        launched().then_some(warning)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PlaybackWarning {
    Playback,
    Progress,
    PlaybackAndProgress,
    JournalVersion {
        required: u32,
        playback_failed: bool,
    },
}

impl PlaybackWarning {
    fn from_result(result: Result<()>, progress_unconfirmed: bool) -> Option<Self> {
        match result {
            Err(error) if error.is::<UnconfirmedProgress>() => Some(Self::Progress),
            Err(_) if progress_unconfirmed => Some(Self::PlaybackAndProgress),
            Err(_) => Some(Self::Playback),
            Ok(()) if progress_unconfirmed => Some(Self::Progress),
            Ok(()) => None,
        }
    }

    fn with_journal_version(warning: Option<Self>, required: Option<u32>) -> Option<Self> {
        let Some(required) = required else {
            return warning;
        };
        Some(Self::JournalVersion {
            required,
            playback_failed: matches!(warning, Some(Self::Playback | Self::PlaybackAndProgress)),
        })
    }

    fn message(&self, origin: &Url) -> String {
        match self {
            Self::JournalVersion { required, playback_failed } => {
                let message = crate::progress_recovery::journal_warning(
                    *required, Some(origin), crate::window::locale().as_deref());
                return if *playback_failed {
                    format!("{}\n\n{message}", language(
                        "Could not start or finish playback in TorrPlayer.",
                        "Не удалось начать или завершить воспроизведение в TorrPlayer.",
                    ))
                } else {
                    message
                };
            }
            Self::Playback => language(
                "Could not start or finish playback in TorrPlayer. Check the server connection and try again.",
                "Не удалось начать или завершить воспроизведение в TorrPlayer. Проверьте подключение к серверу и повторите попытку.",
            ),
            Self::Progress => language(
                "TorrPlayer could not confirm that progress was saved.",
                "TorrPlayer не удалось подтвердить сохранение позиции.",
            ),
            Self::PlaybackAndProgress => language(
                "Could not start or finish playback in TorrPlayer. TorrPlayer could not confirm that progress was saved.",
                "Не удалось начать или завершить воспроизведение в TorrPlayer. Сохранение позиции не подтверждено.",
            ),
        }.to_owned()
    }
}

impl Player {
    pub(super) fn new(window: &Window, own: Url) -> Arc<Self> {
        Arc::new(Self {
            own,
            window: window.clone(),
            tasks: Mutex::default(),
            closing: AtomicBool::new(false),
        })
    }

    pub(super) fn play_delegated(
        self: &Arc<Self>,
        reservation: u64,
        session: NativePlaybackSession,
        authorization: PlaybackAuthorization,
    ) -> Result<()> {
        let path = configured_player().context("TorrPlayer is unavailable")?;
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| anyhow::anyhow!("the player session is unavailable"))?;
        ensure!(
            !self.closing.load(Ordering::Acquire),
            "the remote window is closing"
        );
        ensure!(
            tasks
                .active
                .as_ref()
                .is_none_or(|active| *active.settled.borrow()),
            "a native playback session is active"
        );
        authorization.check()?;
        self.start(&mut tasks.active, path, reservation, session, authorization);
        Ok(())
    }

    pub(super) fn focus_delegated(&self, session: &NativePlaybackSession) -> bool {
        let Ok(tasks) = self.tasks.lock() else {
            return false;
        };
        let Some(active) = &tasks.active else {
            return false;
        };
        active.focus_if_matching(session)
    }

    pub(super) fn delegated_state(&self) -> (bool, bool) {
        self.tasks
            .lock()
            .ok()
            .and_then(|tasks| {
                tasks
                    .active
                    .as_ref()
                    .filter(|active| !*active.settled.borrow())
                    .map(|active| (true, active.ready.load(Ordering::Acquire)))
            })
            .unwrap_or_default()
    }

    pub(super) fn stop_delegated(&self, finish: bool) -> Option<watch::Receiver<bool>> {
        if let Ok(tasks) = self.tasks.lock()
            && let Some(active) = &tasks.active
        {
            if finish {
                request_finish(&active.action);
            } else {
                active.action.send_replace(SessionAction::Cancel);
            }
            return Some(
                if finish {
                    &active.settled
                } else {
                    &active.stopped
                }
                .clone(),
            );
        }
        None
    }

    pub(super) async fn wait_for_finish(stopped: Option<watch::Receiver<bool>>) -> Result<()> {
        if let Some(mut settled) = stopped {
            tokio::time::timeout(
                FINISH_TIMEOUT.saturating_add(REVOCATION_GRACE),
                settled.wait_for(|settled| *settled),
            )
            .await
            .context("waiting for TorrPlayer to finish")?
            .context("TorrPlayer stopped before finishing")?;
        }
        Ok(())
    }

    pub(super) fn revoke_approval(&self) {
        self.closing.store(true, Ordering::Release);
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(active) = tasks.active.take()
        {
            active.action.send_replace(SessionAction::Cancel);
            active.task.inner().abort();
        }
    }

    fn with_reservation<T>(
        &self,
        reservation: u64,
        action: impl FnOnce(&Active) -> T,
    ) -> Option<T> {
        let tasks = self.tasks.lock().ok()?;
        let active = tasks.active.as_ref()?;
        (active.reservation == reservation && !*active.settled.borrow()).then(|| action(active))
    }

    pub(super) fn preparation_status(
        &self,
        reservation: u64,
    ) -> (bool, bool, Option<PreloadProgress>) {
        self.with_reservation(reservation, |active| {
            (
                true,
                active.ready.load(Ordering::Acquire),
                active.preload_progress.borrow().clone(),
            )
        })
        .unwrap_or_default()
    }

    pub(super) fn skip_delegated_preload(&self, reservation: u64) {
        self.with_reservation(reservation, |active| {
            active.skip_preload.send_replace(true);
        });
    }

    pub(super) fn cancel_reservation(&self, reservation: u64) {
        self.with_reservation(reservation, |active| {
            active.action.send_replace(SessionAction::Cancel);
        });
    }

    fn start(
        self: &Arc<Self>,
        active: &mut Option<Active>,
        path: std::path::PathBuf,
        reservation: u64,
        session: NativePlaybackSession,
        authorization: PlaybackAuthorization,
    ) {
        let (action, lifecycle) = watch::channel(SessionAction::Play);
        let started = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let (mark_settled, settled) = watch::channel(false);
        let (mark_stopped, stopped) = watch::channel(false);
        let launched = started.clone();
        let player = self.clone();
        let revocation = CredentialRevocation::new();
        let revoked = revocation.finished.clone();
        let (skip_preload, skip_requested) = watch::channel(false);
        let (progress, preload_progress) = watch::channel(None);
        let (focus, focus_requested) = mpsc::channel(1);
        let (current_file, current_episode) = watch::channel(session.target.file_id.clone());
        let torrent_id = session.target.torrent_id.clone();
        let profile_id = session.target.profile_id.clone();
        let issuer_access_token_id = session.issuer_access_token_id.clone();
        let launch = PlaybackLaunch {
            session,
            authorization,
            focus: focus_requested,
            current_file,
            revocation,
            preparation: PreloadPreparation {
                skip: skip_requested,
                progress,
            },
            stopped: mark_stopped,
            ready: ready.clone(),
            started: launched.clone(),
        };
        let mut finishing = action.subscribe();
        let (notification, notice) = watch::channel(NoticeState::Pending);
        let mut displayed = notice.clone();
        let task = tauri::async_runtime::spawn(async move {
            let warning = player
                .run(&path, launch, lifecycle)
                .await
                .unwrap_or(Some(PlaybackWarning::Playback));
            mark_settled.send_replace(true);
            let warning = warning.and_then(|warning| {
                // Closing claims the final outcome under the same lock as launch.
                let _tasks = player.tasks.lock().ok()?;
                let closing = player.closing.load(Ordering::Acquire);
                if !launched.load(Ordering::Acquire) && closing {
                    return None;
                }
                if closing {
                    return Some(warning);
                }
                notification.send_replace(NoticeState::Showing);
                let shown = notification.clone();
                if Self::notice(&player.window, warning.message(&player.own), move || {
                    shown.send_replace(NoticeState::Dismissed);
                }) {
                    None
                } else {
                    notification.send_replace(NoticeState::Pending);
                    Some(warning)
                }
            });
            if *displayed.borrow() == NoticeState::Showing {
                tokio::select! {
                    _ = displayed.wait_for(|state| *state == NoticeState::Dismissed) => {},
                    _ = async {
                        while !player.closing.load(Ordering::Acquire) {
                            if finishing.changed().await.is_err() {
                                break;
                            }
                        }
                    } => {},
                }
            }
            let Ok(mut tasks) = player.tasks.lock() else {
                return warning;
            };
            let active = &mut tasks.active;
            if active
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.started, &launched))
            {
                active.take();
            }
            warning
        });
        *active = Some(Active {
            reservation,
            action,
            focus,
            current_file: current_episode,
            torrent_id,
            profile_id,
            issuer_access_token_id,
            started,
            ready,
            settled,
            stopped,
            notice,
            task,
            revoked,
            skip_preload,
            preload_progress,
        });
    }

    pub(super) fn close(&self, handoff: Option<tauri::async_runtime::JoinHandle<()>>) -> bool {
        #[cfg(target_os = "macos")]
        let (settled, draining) = std::sync::mpsc::channel();
        let active = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|error| error.into_inner());
            if self.closing.swap(true, Ordering::AcqRel) {
                return true;
            }
            let active = tasks.active.take();
            if active.is_none() && handoff.is_none() {
                return false;
            }
            #[cfg(target_os = "macos")]
            {
                tasks.draining = Some(draining);
            }
            active
        };
        if let Some(active) = &active {
            request_finish(&active.action);
        }
        let window = self.window.clone();
        let origin = self.own.clone();
        tauri::async_runtime::spawn(async move {
            let ((), outcome) = tokio::join!(wait_for_handoff(handoff), async {
                let mut active = active?;
                let warning = active.finish(FINISH_TIMEOUT).await;
                Some((active.notice, warning))
            },);
            #[cfg(target_os = "macos")]
            let _ = settled.send(());
            // The save and credential cleanup have finished or timed out. Keep
            // the window open only to let the user acknowledge its diagnostic.
            if let Some((mut notice, warning)) = outcome {
                if *notice.borrow() != NoticeState::Pending {
                    let _ = notice
                        .wait_for(|state| *state == NoticeState::Dismissed)
                        .await;
                } else if let Some(warning) = warning {
                    let closing = window.clone();
                    if Self::notice(&window, warning.message(&origin), move || {
                        let _ = closing.destroy();
                    }) {
                        return;
                    }
                }
            }
            let _ = window.destroy();
        });
        true
    }

    #[cfg(target_os = "macos")]
    pub(super) fn begin_quit(
        &self,
        handoff: Option<tauri::async_runtime::JoinHandle<()>>,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let (active, draining) = {
            let tasks = self.tasks.lock().ok();
            self.closing.store(true, Ordering::Release);
            tasks.map_or((None, None), |mut tasks| {
                (tasks.active.take(), tasks.draining.take())
            })
        };
        if let Some(draining) = draining {
            return Some(Box::new(move || {
                if draining.recv_timeout(QUIT_TIMEOUT).is_err() {
                    tracing::warn!("macOS Quit could not wait for remote TorrPlayer to finish");
                }
            }));
        }
        if active.is_none() && handoff.is_none() {
            return None;
        }
        if let Some(active) = &active {
            request_finish(&active.action);
        }
        let (complete, wait) = std::sync::mpsc::channel();
        tauri::async_runtime::spawn(async move {
            let ((), warning) = tokio::join!(wait_for_handoff(handoff), async {
                active?.finish(FINISH_TIMEOUT).await
            },);
            if let Some(warning) = warning {
                tracing::warn!(?warning, "TorrPlayer did not finish cleanly during Quit");
            }
            let _ = complete.send(());
        });
        Some(Box::new(move || {
            if wait.recv_timeout(QUIT_TIMEOUT).is_err() {
                tracing::warn!("macOS Quit could not wait for remote TorrPlayer to finish");
            }
        }))
    }

    fn notice(
        window: &Window,
        message: impl Into<String>,
        closed: impl FnOnce() + Send + 'static,
    ) -> bool {
        let message = message.into();
        let parent = window.clone();
        window
            .run_on_main_thread(move || {
                #[cfg(target_os = "linux")]
                {
                    use gtk::prelude::*;

                    let Ok(parent) = parent.gtk_window() else {
                        closed();
                        return;
                    };
                    // rfd's GTK message backend ignores the raw parent handle.
                    let dialog = gtk::MessageDialog::builder()
                        .transient_for(&parent)
                        .modal(true)
                        .destroy_with_parent(true)
                        .title("TorrPlayer")
                        .message_type(gtk::MessageType::Warning)
                        .buttons(gtk::ButtonsType::Ok)
                        .text(message)
                        .build();
                    let closed = std::cell::RefCell::new(Some(closed));
                    dialog.connect_destroy(move |_| {
                        let closed = closed.borrow_mut().take();
                        if let Some(closed) = closed {
                            closed();
                        }
                    });
                    dialog.connect_response(|dialog, response| {
                        if response != gtk::ResponseType::DeleteEvent {
                            dialog.close();
                        }
                    });
                    dialog.show();
                }
                #[cfg(not(target_os = "linux"))]
                parent
                    .dialog()
                    .message(message)
                    .title("TorrPlayer")
                    .kind(MessageDialogKind::Warning)
                    .parent(&parent)
                    .show(move |_| closed());
            })
            .is_ok()
    }

    async fn run(
        self: &Arc<Self>,
        path: &std::path::Path,
        launch: PlaybackLaunch,
        mut action: watch::Receiver<SessionAction>,
    ) -> Result<Option<PlaybackWarning>> {
        let PlaybackLaunch {
            session,
            authorization,
            focus,
            current_file,
            revocation,
            mut preparation,
            stopped,
            ready: playback_ready,
            started,
        } = launch;
        let CredentialRevocation {
            request,
            release,
            mut finished,
        } = revocation;
        let app = self.window.app_handle();
        let approval =
            approval_lease(app, &self.own).map_err(|failure| anyhow::anyhow!(failure.message()))?;
        let client = api_client()?;
        let mut preloads = None;
        let requested_action = action.clone();
        let mut progress_unconfirmed = false;
        let mut journal_version = None;
        let _ = request.send((
            client
                .delete(self.own.join("/api/v1/native-playback-sessions/current")?)
                .bearer_auth(&session.token),
            approval.clone(),
        ));
        let playback = async {
            let torrent_id = &session.target.torrent_id;
            let file_id = &session.target.file_id;
            let file_path = format!("/api/v1/torrents/{torrent_id}/files/{file_id}");
            let torrent_path = format!("/api/v1/torrents/{torrent_id}");
            let credential = Some(session.token.as_str());
            let details = async {
                tokio::try_join!(
                    async {
                        json::<TorrentFile>(
                            authorize_secret(client.get(self.own.join(&file_path)?), credential)
                                .send()
                                .await?,
                        )
                        .await
                    },
                    async {
                        json::<Torrent>(
                            authorize_secret(client.get(self.own.join(&torrent_path)?), credential)
                                .send()
                                .await?,
                        )
                        .await
                    },
                )
            };
            let (metadata, torrent) = tokio::select! {
                biased;
                _ = action.changed() => return Ok(()),
                details = details => details?,
            };
            ensure!(
                metadata.id == *file_id
                    && metadata.media_type.starts_with("video/")
                    && torrent.id == *torrent_id,
                "the selected file is not a video"
            );
            let filename: String = metadata
                .path
                .last()
                .context("video name is missing")?
                .chars()
                .filter(|c| !c.is_control())
                .take(512)
                .collect();
            let player = Arc::downgrade(self);
            let data_dir = app.path().app_local_data_dir()?;
            let recovery = ProgressRecovery::for_remote(
                self.own.clone(),
                client.clone(),
                &data_dir,
                move || {
                    let Some(player) = player
                        .upgrade()
                        .filter(|player| !player.closing.load(Ordering::Acquire))
                    else {
                        return false;
                    };
                    Self::notice(
                        &player.window,
                        language(
                            "Another player updated the saved position. You can keep watching, but TorrPlayer will stop saving your position for this video.",
                            "Другой плеер обновил позицию просмотра. Вы можете продолжать просмотр, но TorrPlayer больше не будет сохранять позицию для этого видео.",
                        ),
                        || {},
                    )
                },
            );
            let mut recovery = tokio::select! {
                biased;
                _ = action.changed() => return Ok(()),
                recovery = tokio::time::timeout(super::TIMEOUT, recovery) => recovery?,
            };
            journal_version = Some(recovery.journal_version());
            recovery.bind_remote_authority(approval.clone(), authorization.observer());
            preloads = Some(recovery.remote_preloads()?.clone());
            let mut playback = FilePlayback {
                key: ProgressKey {
                    profile_id: session.target.profile_id.clone(),
                    info_hash: torrent
                        .info_hashes
                        .first()
                        .context("torrent has no info hash")?
                        .value
                        .clone(),
                    file_id: file_id.clone(),
                },
                torrent_id: torrent_id.clone(),
                credential: credential.map(ToOwned::to_owned),
                start_at: None,
                series: torrent.kind == Some(TorrentKind::Series),
                title: Some(filename),
            };
            tokio::select! {
                biased;
                _ = action.changed() => return Ok(()),
                identity = validate_torrent_identity(&recovery, &playback.key, &playback.torrent_id, credential) => identity?,
            }
            recovery.authorize_remote_torrent(&playback.torrent_id, &playback.key.info_hash);
            let eligible = || *action.borrow() == SessionAction::Play;
            let resumed = recovery
                .resume(&playback.key, &playback.torrent_id, credential, eligible)
                .await;
            if !eligible() {
                return Ok(());
            }
            let progress = resumed?;
            let start_at = progress
                .as_ref()
                .map_or(0.0, |progress| progress.position_seconds);
            let offset = progress.as_ref().and_then(|progress| {
                resume_offset(
                    progress.position_seconds,
                    progress.duration_seconds,
                    metadata.size_bytes,
                )
            });
            playback.start_at = Some(start_at);
            let (episodes, mut media) = tokio::select! {
                biased;
                _ = action.changed() => return Ok(()),
                prepared = async {
                    let episodes = if playback.series {
                        EpisodeOrder::read(&recovery, &playback).await.unwrap_or_default()
                    } else {
                        EpisodeOrder::default()
                    };
                    let media = episode_media(&recovery, &self.own, &playback, offset, Some(&mut preparation)).await?;
                    Ok::<_, anyhow::Error>((episodes, media))
                } => prepared?,
            };
            if *action.borrow() != SessionAction::Play {
                return Ok(());
            }
            #[cfg(windows)]
            let _lease = crate::player_choice::windows_player_lease(path)?;
            let companion = Companion::start(
                path,
                media.as_str(),
                start_at,
                playback.title.as_deref(),
                |command| {
                    approval.check()?;
                    // Serialize process admission with cancellation and window close.
                    let _tasks = self
                        .tasks
                        .lock()
                        .map_err(|_| anyhow::anyhow!("the player session is unavailable"))?;
                    ensure!(
                        !self.closing.load(Ordering::Acquire)
                            && *action.borrow() == SessionAction::Play,
                        "the selected video changed"
                    );
                    authorization.check()?;
                    let child = command.spawn()?;
                    started.store(true, Ordering::Release);
                    Ok(child)
                },
            )
            .await?;
            media.dispatched();
            let unconfirmed = Arc::new(AtomicBool::new(recovery.resume_unconfirmed(&playback.key)));
            let (ready, receive) = oneshot::channel();
            let identity = ProgressIdentity::default();
            let (result, ready) = tokio::join!(
                companion.run(
                    &mut recovery,
                    playback,
                    media,
                    EpisodeNavigation::new(episodes, self.own.clone(), current_file),
                    SessionControl {
                        action,
                        focus,
                        ready,
                        allow_startup_recovery: false,
                        unconfirmed: unconfirmed.clone(),
                        authority: identity.authority()
                    },
                ),
                async {
                    let outcome = receive.await;
                    if matches!(outcome, Ok(Ok(()))) {
                        playback_ready.store(true, Ordering::Release);
                    }
                    outcome
                }
            );
            progress_unconfirmed = unconfirmed.load(Ordering::Acquire);
            result?;
            match ready? {
                Err(error) if error.is::<StartupCanceled>() => {
                    // No sample arrived in this launch. Leave any older
                    // pending save in the journal for the next playback.
                    progress_unconfirmed = false;
                    Ok(())
                }
                readiness => readiness,
            }
        };
        let result = tokio::select! {
            biased;
            () = approval.revoked() => Ok(()),
            () = PlaybackAuthorization::revoked(authorization.observer()) => {
                Err(anyhow::anyhow!("remote playback authorization expired"))
            }
            result = until_canceled(requested_action.clone(), playback) => result,
        };
        stopped.send_replace(true);
        if let Some(preloads) = preloads {
            preloads.settle().await;
        }
        drop(authorization);
        drop(release);
        let _ = finished.changed().await;
        if !started.load(Ordering::Acquire) && *requested_action.borrow() != SessionAction::Play {
            return Ok(None);
        }
        Ok(PlaybackWarning::with_journal_version(
            PlaybackWarning::from_result(result, progress_unconfirmed),
            journal_version.and_then(|version| version.required()),
        ))
    }
}

async fn wait_for_handoff(handoff: Option<tauri::async_runtime::JoinHandle<()>>) {
    if let Some(handoff) = handoff {
        let _ = handoff.await;
    }
}

fn authorize_secret(
    request: reqwest::RequestBuilder,
    secret: Option<&str>,
) -> reqwest::RequestBuilder {
    match secret {
        Some(secret) => request.bearer_auth(secret),
        None => request,
    }
}

pub(super) fn api_client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()?)
}

fn client(read_timeout: Duration) -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(REQUEST_TIMEOUT)
        .read_timeout(read_timeout)
        .build()?)
}

pub(crate) async fn json<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let mut response = response.error_for_status()?;
    ensure!(response.status().is_success(), "unexpected remote response");
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= JSON_LIMIT - bytes.len(),
            "remote response is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) fn resume_offset(position: f64, duration: f64, size_bytes: i64) -> Option<i64> {
    if !position.is_finite()
        || !duration.is_finite()
        || position <= 0.0
        || duration <= 0.0
        || size_bytes <= 0
    {
        return None;
    }
    // Match the web player's estimate and keep the byte offset inside the file.
    let offset = (position / duration * size_bytes as f64) as i64;
    Some(offset.min(size_bytes - 1))
}

pub(crate) async fn episode_media(
    recovery: &ProgressRecovery,
    origin: &Url,
    playback: &FilePlayback,
    offset_bytes: Option<i64>,
    preparation: Option<&mut PreloadPreparation>,
) -> Result<NativeMediaUrl> {
    ensure!(
        valid_id(&playback.torrent_id, "trr_") && valid_id(&playback.key.file_id, "fil_"),
        "invalid playback identity"
    );
    let client = api_client()?;
    let credential = playback.credential.as_deref();
    // A failed or expired preload does not establish whether the file can be played.
    let progress = preparation
        .as_ref()
        .map(|preparation| preparation.progress.clone());
    let preload = prepare_preload(
        recovery.remote_preloads()?,
        origin,
        &client,
        credential,
        playback,
        offset_bytes,
        preparation,
    )
    .await
    .ok();
    if let Some(progress) = progress {
        progress.send_replace(None);
    }
    let mut media = retry_media(recovery, origin, playback).await?;
    media.set_preload(preload);
    Ok(media)
}

async fn validate_readiness(recovery: &ProgressRecovery, playback: &FilePlayback) -> Result<()> {
    let credential = playback.credential.as_deref();
    let torrent_path = format!("/api/v1/torrents/{}", playback.torrent_id);
    let config_path = format!("{torrent_path}/configuration");
    let read = |path: String| async move {
        Ok::<_, anyhow::Error>(
            recovery
                .server_request(Method::GET, &path, credential)
                .await?
                .send()
                .await?,
        )
    };
    let (torrent, config) = tokio::try_join!(
        async { json::<Torrent>(read(torrent_path).await?).await },
        async { json::<TorrentConfiguration>(read(config_path).await?).await },
    )?;
    check_torrent_identity(&torrent, &playback.key, &playback.torrent_id)?;
    ensure!(
        config.desired_state == DesiredState::Started
            && matches!(
                torrent.observed_state,
                ObservedState::Downloading | ObservedState::InGrace
            ),
        "the remote torrent is not available for playback"
    );
    Ok(())
}

pub(crate) async fn validate_torrent_identity(
    recovery: &ProgressRecovery,
    key: &ProgressKey,
    torrent_id: &str,
    credential: Option<&str>,
) -> Result<()> {
    let response = torrent_metadata(recovery, torrent_id, credential).await?;
    check_torrent_identity(&json(response).await?, key, torrent_id)
}

async fn torrent_metadata(
    recovery: &ProgressRecovery,
    torrent_id: &str,
    credential: Option<&str>,
) -> Result<reqwest::Response> {
    let path = format!("/api/v1/torrents/{torrent_id}");
    Ok(recovery
        .server_request(Method::GET, &path, credential)
        .await?
        .send()
        .await?)
}

pub(crate) async fn retry_media(
    recovery: &ProgressRecovery,
    origin: &Url,
    playback: &FilePlayback,
) -> Result<NativeMediaUrl> {
    validate_readiness(recovery, playback).await?;
    media_for(recovery, origin, playback).await
}

fn check_torrent_identity(torrent: &Torrent, key: &ProgressKey, torrent_id: &str) -> Result<()> {
    ensure!(
        torrent.id == torrent_id
            && torrent
                .info_hashes
                .first()
                .is_some_and(|hash| hash.value == key.info_hash),
        "the remote torrent changed during playback"
    );
    Ok(())
}

async fn media_for(
    recovery: &ProgressRecovery,
    origin: &Url,
    playback: &FilePlayback,
) -> Result<NativeMediaUrl> {
    let path = format!(
        "/api/v1/torrents/{}/files/{}",
        playback.torrent_id, playback.key.file_id
    );
    let file: TorrentFile = json(
        recovery
            .server_request(Method::GET, &path, playback.credential.as_deref())
            .await?
            .send()
            .await?,
    )
    .await?;
    ensure!(
        file.id == playback.key.file_id && file.media_type.starts_with("video/"),
        "the selected file is not a video"
    );
    let title = file
        .path
        .last()
        .context("video name is missing")?
        .chars()
        .filter(|character| !character.is_control())
        .take(512)
        .collect();
    let relay = super::media::RemoteMedia::start(
        origin.join(&format!("{path}/content"))?,
        client(Duration::from_secs(45))?,
        playback.credential.clone(),
        recovery.remote_preloads()?.approval()?.clone(),
    )?;
    Ok(NativeMediaUrl::remote(relay, title))
}

pub(crate) struct NativePreload(oneshot::Sender<()>);

impl NativePreload {
    pub(crate) fn keep(self) {
        let _ = self.0.send(());
    }
}

#[derive(Clone, Default)]
pub(crate) struct Preloads {
    tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    authority: Option<(ApprovalLease, watch::Receiver<Instant>)>,
}

impl Preloads {
    pub(crate) fn bind_authority(
        &mut self,
        approval: ApprovalLease,
        authorization: watch::Receiver<Instant>,
    ) {
        self.authority = Some((approval, authorization));
    }

    pub(crate) fn approval(&self) -> Result<&ApprovalLease> {
        self.authority
            .as_ref()
            .map(|(approval, _)| approval)
            .context("missing remote playback approval")
    }

    fn create(
        &self,
        create: reqwest::RequestBuilder,
        cancel: impl FnOnce(&str) -> Result<reqwest::RequestBuilder> + Send + 'static,
    ) -> Result<(NativePreload, oneshot::Receiver<Result<Preload>>)> {
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| anyhow::anyhow!("remote preload tasks are unavailable"))?;
        tasks.retain(|task| !task.is_finished());
        let (send, receive) = oneshot::channel();
        let (keep, decision) = oneshot::channel();
        let (approval, authorization) = self
            .authority
            .clone()
            .context("missing remote playback authority")?;
        approval.check()?;
        let work = async move {
            let created = async {
                let preload: Preload = json(create.send().await?).await?;
                ensure!(valid_id(&preload.id, "prl_"), "invalid preload identity");
                let cancel = cancel(&preload.id)?;
                Ok::<_, anyhow::Error>((preload, cancel))
            }
            .await;
            match created {
                Ok((preload, cancel)) => {
                    // Play now can leave the response unread. Only dropping the
                    // dispatch handle without keeping it cancels the preload.
                    let _ = send.send(Ok(preload));
                    if decision.await.is_err() {
                        let _ = cancel.send().await;
                    }
                }
                Err(error) => {
                    let _ = send.send(Err(error));
                }
            }
        };
        tasks.push(tokio::spawn(async move {
            tokio::select! {
                biased;
                () = approval.revoked() => {},
                () = PlaybackAuthorization::revoked(authorization) => {},
                () = work => {},
            }
        }));
        Ok((NativePreload(keep), receive))
    }

    async fn settle(&self) {
        let tasks =
            std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|error| error.into_inner()));
        for task in tasks {
            if let Err(error) = task.await {
                tracing::warn!(%error, "remote preload cleanup task failed");
            }
        }
    }
}

async fn prepare_preload(
    preloads: &Preloads,
    origin: &Url,
    client: &Client,
    credential: Option<&str>,
    playback: &FilePlayback,
    offset_bytes: Option<i64>,
    preparation: Option<&mut PreloadPreparation>,
) -> Result<NativePreload> {
    let path = format!(
        "/api/v1/torrents/{}/files/{}/preloads",
        playback.torrent_id, playback.key.file_id
    );
    let request = {
        let client = client.clone();
        let credential = credential.map(str::to_owned);
        move |method, url| {
            let request = client.request(method, url);
            match &credential {
                Some(secret) => request.bearer_auth(secret),
                None => request,
            }
        }
    };
    let create = request(Method::POST, origin.join(&path)?).json(&PreloadCreation {
        expires_in_seconds: Some(120),
        offset_bytes,
    });
    let cancel = request.clone();
    let cancel_origin = origin.clone();
    let cancel_path = path.clone();
    let (cleanup, result) = preloads.create(create, move |id| {
        Ok(cancel(
            Method::DELETE,
            cancel_origin.join(&format!("{cancel_path}/{id}"))?,
        ))
    })?;
    let (skip, progress) = match preparation {
        Some(PreloadPreparation { skip, progress }) => (Some(skip), Some(progress)),
        None => (None, None),
    };
    let wait = async {
        let mut preload = result.await??;
        let endpoint = origin.join(&format!("{path}/{}", preload.id))?;
        let remaining = std::time::SystemTime::from(preload.expires_at)
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default();
        ensure!(!remaining.is_zero(), "preload expired before readiness");
        tokio::time::timeout(remaining.min(Duration::from_secs(120)), async {
            loop {
                if let Some(progress) = &progress {
                    progress.send_replace(Some(PreloadProgress {
                        state: preload.state.clone(),
                        completed_bytes: preload.completed_bytes,
                        target_bytes: preload.target_bytes,
                    }));
                }
                match preload.state {
                    PreloadState::Ready => return Ok(()),
                    PreloadState::Queued | PreloadState::Downloading => {}
                    _ => anyhow::bail!("preload did not complete"),
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                preload = json(request(Method::GET, endpoint.clone()).send().await?).await?;
            }
        })
        .await?
    };
    // A failed status read ends the wait, not the preload. Keep ownership
    // through the readiness check so only an abandoned dispatch cancels it.
    let ready = if let Some(skip) = skip {
        tokio::select! {
            biased;
            Ok(_) = skip.wait_for(|skip| *skip) => Ok(()),
            result = wait => result,
        }
    } else {
        wait.await
    };
    if ready.is_err() {
        tracing::debug!("checking playback readiness after an unsuccessful preload wait");
    }
    Ok(cleanup)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Drain each fixture request before closing the connection. The headers
    // and JSON body can arrive in separate TCP segments.
    async fn read_preload_request(socket: &mut tokio::net::TcpStream) -> Result<String> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        let mut input = BufReader::new(socket.take(8192));
        let mut request = String::new();
        input.read_line(&mut request).await?;
        let mut length = 0;
        loop {
            let mut header = String::new();
            ensure!(
                input.read_line(&mut header).await? != 0,
                "incomplete request"
            );
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse::<u64>()?;
            }
        }
        let drained = tokio::io::copy(&mut input.take(length), &mut tokio::io::sink()).await?;
        ensure!(drained == length, "incomplete preload body");
        Ok(request)
    }

    #[tokio::test]
    async fn failed_status_poll_leaves_preload_cleanup_to_dispatch() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        for dispatched in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let origin = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
            let (_authority, observer) = watch::channel(Instant::now() + Duration::from_secs(30));
            let mut preloads = Preloads::default();
            preloads.bind_authority(ApprovalLease::default(), observer);
            let playback = FilePlayback {
                key: ProgressKey {
                    profile_id: "person".into(),
                    info_hash: "a".repeat(40),
                    file_id: "episode".into(),
                },
                torrent_id: "torrent".into(),
                credential: None,
                start_at: None,
                series: false,
                title: None,
            };
            let client = api_client()?;
            let launch = async {
                let handle =
                    prepare_preload(&preloads, &origin, &client, None, &playback, None, None)
                        .await?;
                if dispatched {
                    handle.keep();
                } else {
                    drop(handle);
                }
                preloads.settle().await;
                Ok::<_, anyhow::Error>(())
            };
            let serve = async {
                let body = serde_json::json!({
                    "id":"prl_abcdefghijklmnopqrstuvwxyz","state":"downloading","ranges":[],
                    "created_at":"2026-01-01T00:00:00Z","expires_at":"2099-01-01T00:02:00Z",
                    "completed_bytes":0,"target_bytes":1,
                    "links":{"self":"/","content":"/","file":"/","torrent":"/"},
                    "torrent_statistics":{"download_rate_bytes_per_second":0,"peer_count":0}
                })
                .to_string();
                for (method, status, body) in [
                    ("POST", 201, body.as_str()),
                    ("GET", 503, ""),
                    ("DELETE", 204, ""),
                ] {
                    if dispatched && method == "DELETE" {
                        break;
                    }
                    let (mut socket, _) = listener.accept().await?;
                    let request = read_preload_request(&mut socket).await?;
                    assert_eq!(request.split_whitespace().next(), Some(method));
                    let response = format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::time::timeout(Duration::from_secs(4), async {
                tokio::try_join!(launch, serve)
            })
            .await??;
            let listener = listener.into_std()?;
            assert!(
                listener
                    .accept()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn late_preloads_are_deleted_only_while_authorized() -> Result<()> {
        use tokio::io::AsyncWriteExt;
        for expired in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/", listener.local_addr()?);
            let client = api_client()?;
            let (authority, observer) = watch::channel(Instant::now() + Duration::from_secs(30));
            let mut preloads = Preloads::default();
            preloads.bind_authority(ApprovalLease::default(), observer);
            let (handle, reply) = preloads.create(client.post(&url), move |id| {
                Ok(client.delete(format!("{url}{id}")))
            })?;
            let (mut socket, _) = listener.accept().await?;
            assert!(
                read_preload_request(&mut socket)
                    .await?
                    .starts_with("POST ")
            );
            drop(handle);
            drop(reply);
            if expired {
                drop(authority);
            }
            let body = serde_json::json!({
                "id":"prl_abcdefghijklmnopqrstuvwxyz","state":"ready","ranges":[],
                "created_at":"2026-01-01T00:00:00Z","expires_at":"2026-01-01T00:02:00Z",
                "completed_bytes":1,"target_bytes":1,
                "links":{"self":"/","content":"/","file":"/","torrent":"/"},
                "torrent_statistics":{"download_rate_bytes_per_second":0,"peer_count":0}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let sent = socket.write_all(response.as_bytes()).await;
            if !expired {
                sent?;
            }
            drop(socket);
            let mut settle = std::pin::pin!(preloads.settle());
            let deleted = tokio::select! {
                biased;
                incoming=listener.accept()=> {
                    let (mut socket,_)=incoming?;
                    assert!(read_preload_request(&mut socket).await?.starts_with("DELETE /prl_"));
                    socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await?;
                    true
                }
                ()=&mut settle=>false,
            };
            if deleted {
                settle.await;
            }
            assert_eq!(deleted, !expired);
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_stalled_save_but_finish_waits() {
        let (action, observer) = watch::channel(SessionAction::Play);
        let (held, mut released) = tokio::sync::oneshot::channel::<()>();
        let playback = until_canceled(observer, async move {
            let _relay = held;
            std::future::pending().await
        });
        tokio::pin!(playback);
        request_finish(&action);
        tokio::select! {
            biased;
            _ = &mut playback => panic!("finish interrupted the save"),
            () = tokio::task::yield_now() => {}
        }
        assert!(matches!(
            released.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        action.send_replace(SessionAction::Cancel);
        tokio::time::timeout(Duration::from_secs(1), playback)
            .await
            .unwrap()
            .unwrap();
        assert!(released.await.is_err());
    }

    #[test]
    fn resume_preload_offset_uses_a_valid_position_inside_the_file() {
        assert_eq!(resume_offset(25.0, 100.0, 1003), Some(250));
        assert_eq!(resume_offset(100.0, 100.0, 1000), Some(999));
        assert_eq!(resume_offset(110.0, 100.0, 1000), Some(999));
        assert_eq!(resume_offset(1.0, 100.0, 1), Some(0));
        assert_eq!(resume_offset(0.0, 100.0, 1000), None);
        assert_eq!(resume_offset(25.0, 0.0, 1000), None);
        assert_eq!(resume_offset(25.0, 100.0, 0), None);
        assert_eq!(resume_offset(f64::NAN, 100.0, 1000), None);
    }

    #[test]
    fn a_graceful_close_preserves_sign_out_cancellation() {
        let (action, mut observer) = watch::channel(SessionAction::Play);
        request_finish(&action);
        assert_eq!(*observer.borrow(), SessionAction::Finish);

        action.send_replace(SessionAction::Cancel);
        assert_eq!(*observer.borrow_and_update(), SessionAction::Cancel);
        request_finish(&action);
        assert_eq!(*observer.borrow(), SessionAction::Cancel);
        assert!(observer.has_changed().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn playback_keeps_the_authorization_deadline_established_during_reservation() -> Result<()>
    {
        let exchanged_at = Instant::now();
        let (update, reserved) = watch::channel(exchanged_at + Duration::from_secs(15));
        let (checked, mut checks) = mpsc::unbounded_channel();
        let mut first = true;
        let monitor = tokio::spawn(monitor_authorization(
            exchanged_at,
            exchanged_at + Duration::from_secs(60),
            update,
            move || {
                assert!(checked.send(Instant::now()).is_ok());
                std::future::ready(std::mem::take(&mut first).then_some(true))
            },
        ));
        assert_eq!(
            checks.recv().await,
            Some(exchanged_at + Duration::from_secs(5))
        );
        assert_eq!(*reserved.borrow(), exchanged_at + Duration::from_secs(20));
        // Hand off after the first check. Startup keeps the reservation's deadline.
        let starting = reserved.clone();
        drop(reserved);
        assert_eq!(
            checks.recv().await,
            Some(exchanged_at + Duration::from_secs(10))
        );
        assert_eq!(
            checks.recv().await,
            Some(exchanged_at + Duration::from_secs(15))
        );
        PlaybackAuthorization::revoked(starting).await;
        assert_eq!(Instant::now(), exchanged_at + Duration::from_secs(20));
        assert_eq!(checks.recv().await, None);
        monitor.await?;
        Ok(())
    }

    #[tokio::test]
    async fn focus_requires_the_current_episode_profile_and_sign_in() -> Result<()> {
        let (focus, mut requested) = mpsc::channel(1);
        let (current, current_file) = watch::channel("first".to_owned());
        let mut active = Active {
            reservation: 1,
            action: watch::channel(SessionAction::Play).0,
            focus,
            current_file,
            torrent_id: "series".into(),
            profile_id: "ana".into(),
            issuer_access_token_id: Some("access-token-one".into()),
            started: Arc::new(AtomicBool::new(true)),
            ready: Arc::new(AtomicBool::new(true)),
            settled: watch::channel(false).1,
            stopped: watch::channel(false).1,
            notice: watch::channel(NoticeState::Pending).1,
            task: tauri::async_runtime::spawn(async { None }),
            revoked: watch::channel(()).1,
            skip_preload: watch::channel(false).0,
            preload_progress: watch::channel(None).1,
        };
        let mut session = NativePlaybackSession {
            token: "synthetic-session".into(),
            expires_at: std::time::SystemTime::UNIX_EPOCH.into(),
            issuer_access_token_id: Some("access-token-one".into()),
            target: torrplay_api::NativePlaybackTarget {
                torrent_id: "series".into(),
                profile_id: "ana".into(),
                file_id: "first".into(),
            },
        };
        assert!(active.focus_if_matching(&session));
        assert_eq!(requested.try_recv(), Ok(()));
        current.send_replace("second".into());
        assert!(!active.focus_if_matching(&session));
        session.target.file_id = "second".into();
        session.target.profile_id = "sam".into();
        assert!(!active.focus_if_matching(&session));
        session.target.profile_id = "ana".into();
        session.issuer_access_token_id = Some("access-token-two".into());
        assert!(!active.focus_if_matching(&session));
        session.issuer_access_token_id = Some("access-token-one".into());
        assert!(active.focus_if_matching(&session));
        assert_eq!(requested.try_recv(), Ok(()));
        active.action.send_replace(SessionAction::Finish);
        assert!(!active.focus_if_matching(&session));
        assert_eq!((&mut active.task).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn timed_out_playback_still_revokes_its_issued_token() -> Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!(
            "http://{}/api/v1/native-playback-sessions/current",
            listener.local_addr()?
        );
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + REVOCATION_GRACE;
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            socket.set_read_timeout(Some(REQUEST_TIMEOUT))?;
            let mut reader = BufReader::new(&socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            assert!(request.starts_with("DELETE /api/v1/native-playback-sessions/current "));
            assert!(request.contains("authorization: Bearer invented-token\r\n"));
            socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
            Ok(())
        });
        let CredentialRevocation {
            request,
            release,
            finished: revoked,
        } = CredentialRevocation::new();
        let delete = api_client()?.delete(url).bearer_auth("invented-token");
        let (registered, issued) = oneshot::channel();
        let task = tauri::async_runtime::spawn(async move {
            assert!(request.send((delete, ApprovalLease::default())).is_ok());
            let _ = registered.send(());
            std::future::pending::<()>().await;
            drop(release);
            None
        });
        let mut active = Active {
            reservation: 1,
            action: watch::channel(SessionAction::Play).0,
            focus: mpsc::channel(1).0,
            current_file: watch::channel(String::new()).1,
            torrent_id: String::new(),
            profile_id: String::new(),
            issuer_access_token_id: None,
            started: Arc::new(AtomicBool::new(true)),
            ready: Arc::new(AtomicBool::new(true)),
            settled: watch::channel(false).1,
            stopped: watch::channel(false).1,
            notice: watch::channel(NoticeState::Pending).1,
            task,
            revoked,
            skip_preload: watch::channel(false).0,
            preload_progress: watch::channel(None).1,
        };
        issued.await?;
        assert_eq!(
            active.finish(Duration::from_millis(10)).await,
            Some(PlaybackWarning::Progress)
        );
        server.await?
    }

    #[test]
    fn version_warning_preserves_a_concurrent_playback_failure() {
        for (previous, playback_failed) in [
            (None, false),
            (Some(PlaybackWarning::Progress), false),
            (Some(PlaybackWarning::Playback), true),
            (Some(PlaybackWarning::PlaybackAndProgress), true),
        ] {
            assert_eq!(
                PlaybackWarning::with_journal_version(previous, Some(1)),
                Some(PlaybackWarning::JournalVersion {
                    required: 1,
                    playback_failed
                })
            );
        }
        assert_eq!(
            PlaybackWarning::with_journal_version(Some(PlaybackWarning::Progress), None),
            Some(PlaybackWarning::Progress)
        );
    }

    #[test]
    fn one_warning_reports_both_playback_and_progress_failures() {
        let failed = || Err(anyhow::anyhow!("the player returned an invalid event"));
        assert_eq!(
            PlaybackWarning::from_result(failed(), true),
            Some(PlaybackWarning::PlaybackAndProgress)
        );
        assert_eq!(
            PlaybackWarning::from_result(failed(), false),
            Some(PlaybackWarning::Playback)
        );
        assert_eq!(
            PlaybackWarning::from_result(Err(UnconfirmedProgress.into()), true),
            Some(PlaybackWarning::Progress)
        );
        assert_eq!(
            PlaybackWarning::from_result(Ok(()), true),
            Some(PlaybackWarning::Progress)
        );
        assert_eq!(PlaybackWarning::from_result(Ok(()), false), None);
    }
}
