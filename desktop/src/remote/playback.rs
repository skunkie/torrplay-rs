// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Remote player launches are admitted by native controls and own their credentials.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use tauri::{Manager, Window};
#[cfg(not(target_os = "linux"))]
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tokio::sync::{mpsc, oneshot, watch};
use torrplay_api::{
    AccessTokenCreation, AccessTokenCreationScope, CreatedAccessToken, DesiredState, ObservedState,
    Preload, PreloadCreation, PreloadState, ProfileKind, ProfilePage, Torrent,
    TorrentConfiguration, TorrentFile, TorrentKind, TorrentPage,
};

use super::{ApprovalLease, approval_lease, dialog, language, origin};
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WatchFile {
    torrent_id: String,
    file_id: String,
}

fn watched(own: &Url, page: &Url) -> Option<WatchFile> {
    if own.origin() != page.origin() || !page.username().is_empty() || page.password().is_some() {
        return None;
    }
    let mut path = page.path_segments()?;
    match (path.next(), path.next(), path.next(), path.next()) {
        (Some("watch"), Some(torrent_id), Some(file_id), None)
            if valid_id(torrent_id, "trr_") && valid_id(file_id, "fil_") =>
        {
            Some(WatchFile {
                torrent_id: torrent_id.into(),
                file_id: file_id.into(),
            })
        }
        _ => None,
    }
}

pub(super) fn play_label() -> &'static str {
    language("Play in TorrPlayer", "Воспроизвести в TorrPlayer")
}

pub(super) struct Player {
    own: Url,
    window: Window,
    selected: watch::Sender<Option<WatchFile>>,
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
    action: watch::Sender<SessionAction>,
    focus: mpsc::Sender<()>,
    started: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    settled: watch::Receiver<bool>,
    torrent_id: String,
    current_file: watch::Receiver<String>,
    requested: WatchSelection,
    queued: Option<WatchSelection>,
    notice: watch::Receiver<NoticeState>,
    task: tauri::async_runtime::JoinHandle<Option<PlaybackWarning>>,
    revoked: watch::Receiver<()>,
    skip_preload: watch::Sender<bool>,
}

type WatchSelection = watch::Receiver<Option<WatchFile>>;

struct PlaybackTarget {
    file: WatchFile,
    current: watch::Sender<String>,
    revocation: CredentialRevocation,
    delegated: Option<torrplay_api::NativePlaybackSession>,
    selection_owner: Option<watch::Sender<Option<WatchFile>>>,
    skip_preload: watch::Receiver<bool>,
    ready: Arc<AtomicBool>,
}

// Closing or aborting playback drops the release sender. The revocation task
// then owns the request even if media cleanup or a final save never returned.
struct CredentialRevocation {
    request: oneshot::Sender<(reqwest::RequestBuilder, Option<ApprovalLease>)>,
    release: oneshot::Sender<()>,
    finished: watch::Receiver<()>,
}

impl CredentialRevocation {
    fn new() -> Self {
        let (request, registered) =
            oneshot::channel::<(reqwest::RequestBuilder, Option<ApprovalLease>)>();
        let (release, released) = oneshot::channel();
        let (done, finished) = watch::channel(());
        tauri::async_runtime::spawn(async move {
            if let Ok((request, approval)) = registered.await {
                let _ = released.await;
                if let Some(approval) = approval {
                    if approval.check().is_ok() {
                        tokio::select! {
                            biased;
                            () = approval.revoked() => {},
                            _ = request.send() => {},
                        }
                    }
                } else {
                    let _ = request.send().await;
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

impl Active {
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

    fn request_play(&mut self, selection: WatchSelection) {
        if self.started.load(Ordering::Acquire) {
            let same_file = selection.borrow().as_ref().is_some_and(|requested| {
                requested.torrent_id == self.torrent_id
                    && requested.file_id == *self.current_file.borrow()
            });
            if *self.action.borrow() == SessionAction::Play && same_file {
                let _ = self.focus.try_send(());
            } else {
                self.queued = Some(selection);
                self.action.send_replace(SessionAction::Finish);
            }
        } else if matches!(self.requested.has_changed(), Ok(true)) {
            // The obsolete launch can still be revoking its native token.
            self.queued = Some(selection);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PlaybackWarning {
    Playback,
    Progress,
    PlaybackAndProgress,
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

    fn message(&self) -> &'static str {
        match self {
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
        }
    }
}

impl Player {
    pub(super) fn new(window: &Window, own: Url) -> Arc<Self> {
        Arc::new(Self {
            own,
            window: window.clone(),
            selected: watch::channel(None).0,
            tasks: Mutex::default(),
            closing: AtomicBool::new(false),
        })
    }

    pub(super) fn observe(&self, page: Option<&Url>) -> bool {
        let selected = page.and_then(|page| watched(&self.own, page));
        let available = selected.is_some();
        self.selected.send_if_modified(|current| {
            if *current == selected {
                return false;
            }
            *current = selected;
            true
        });
        available
    }

    pub(super) fn play(self: &Arc<Self>) {
        let Some(path) = configured_player() else {
            return;
        };
        let selection = self.selected.subscribe();
        let Ok(mut tasks) = self.tasks.lock() else {
            return;
        };
        if self.closing.load(Ordering::Acquire) || selection.borrow().is_none() {
            return;
        }
        if let Some(previous) = tasks
            .active
            .as_mut()
            .filter(|active| !active.task.inner().is_finished())
        {
            previous.request_play(selection);
            return;
        }
        self.start(&mut tasks.active, path, selection, None, None);
    }

    pub(super) fn play_delegated(
        self: &Arc<Self>,
        session: torrplay_api::NativePlaybackSession,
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
            tasks.active.is_none(),
            "a native playback session is active"
        );
        let file = WatchFile {
            torrent_id: session.target.torrent_id.clone(),
            file_id: session.target.file_id.clone(),
        };
        let (owner, selection) = watch::channel(Some(file));
        self.start(
            &mut tasks.active,
            path,
            selection,
            Some(session),
            Some(owner),
        );
        Ok(())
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
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(active) = &mut tasks.active
        {
            active.queued = None;
            active.action.send_replace(if finish {
                SessionAction::Finish
            } else {
                SessionAction::Cancel
            });
            return Some(active.settled.clone());
        }
        None
    }

    pub(super) async fn finish_delegated(&self) -> Result<()> {
        if let Some(mut settled) = self.stop_delegated(true) {
            // GTK dispatches the bridge on its own event loop.
            tauri::async_runtime::spawn(async move {
                tokio::time::timeout(
                    FINISH_TIMEOUT.saturating_add(REVOCATION_GRACE),
                    settled.wait_for(|settled| *settled),
                )
                .await
                .context("waiting for TorrPlayer to finish")?
                .context("TorrPlayer stopped before finishing")?;
                Ok::<(), anyhow::Error>(())
            })
            .await??;
        }
        Ok(())
    }

    pub(super) fn revoke_approval(&self) {
        self.closing.store(true, Ordering::Release);
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(mut active) = tasks.active.take()
        {
            active.queued = None;
            active.action.send_replace(SessionAction::Cancel);
            active.task.inner().abort();
        }
    }

    pub(super) fn skip_delegated_preload(&self) {
        if let Ok(tasks) = self.tasks.lock()
            && let Some(active) = &tasks.active
        {
            active.skip_preload.send_replace(true);
        }
    }

    fn start(
        self: &Arc<Self>,
        active: &mut Option<Active>,
        path: std::path::PathBuf,
        selection: WatchSelection,
        delegated: Option<torrplay_api::NativePlaybackSession>,
        selection_owner: Option<watch::Sender<Option<WatchFile>>>,
    ) {
        let file = {
            let selected = selection.borrow();
            if !matches!(selection.has_changed(), Ok(false)) {
                return;
            }
            let Some(file) = selected.clone() else { return };
            file
        };
        let (action, lifecycle) = watch::channel(SessionAction::Play);
        let (focus, focus_requests) = mpsc::channel(1);
        let started = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let (mark_settled, settled) = watch::channel(false);
        let launched = started.clone();
        let player = self.clone();
        let requested = selection.clone();
        let torrent_id = file.torrent_id.clone();
        let (current, current_file) = watch::channel(file.file_id.clone());
        let revocation = CredentialRevocation::new();
        let revoked = revocation.finished.clone();
        let (skip_preload, skip_requested) = watch::channel(false);
        let target = PlaybackTarget {
            file,
            current,
            revocation,
            delegated,
            selection_owner,
            skip_preload: skip_requested,
            ready: ready.clone(),
        };
        let warning_selection = requested.clone();
        let mut finishing = action.subscribe();
        let (notification, notice) = watch::channel(NoticeState::Pending);
        let mut displayed = notice.clone();
        let task = tauri::async_runtime::spawn(async move {
            let warning = player
                .run(
                    &path,
                    target,
                    selection,
                    lifecycle,
                    focus_requests,
                    &launched,
                )
                .await
                .unwrap_or(Some(PlaybackWarning::Playback));
            mark_settled.send_replace(true);
            let warning = warning.and_then(|warning| {
                // Closing claims the final outcome under the same lock as launch.
                let _tasks = player.tasks.lock().ok()?;
                let closing = player.closing.load(Ordering::Acquire);
                if !launched.load(Ordering::Acquire)
                    && (closing || !matches!(warning_selection.has_changed(), Ok(false)))
                {
                    return None;
                }
                if closing {
                    return Some(warning);
                }
                notification.send_replace(NoticeState::Showing);
                let shown = notification.clone();
                if Self::notice(&player.window, warning.message(), move || {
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
                let queued = active.take().and_then(|previous| previous.queued);
                if !player.closing.load(Ordering::Acquire)
                    && let Some(request) = queued
                {
                    player.start(active, path, request, None, None);
                }
            }
            warning
        });
        *active = Some(Active {
            action,
            focus,
            started,
            ready,
            settled,
            torrent_id,
            current_file,
            requested,
            queued: None,
            notice,
            task,
            revoked,
            skip_preload,
        });
    }

    pub(super) fn close(&self) -> bool {
        #[cfg(target_os = "macos")]
        let (settled, draining) = std::sync::mpsc::channel();
        let mut active = {
            let tasks = self.tasks.lock().ok();
            if self.closing.swap(true, Ordering::AcqRel) {
                return true;
            }
            let Some(mut tasks) = tasks else { return false };
            let Some(active) = tasks.active.take() else {
                return false;
            };
            #[cfg(target_os = "macos")]
            {
                tasks.draining = Some(draining);
            }
            active
        };
        let _ = active.action.send(SessionAction::Finish);
        let window = self.window.clone();
        tauri::async_runtime::spawn(async move {
            let warning = active.finish(FINISH_TIMEOUT).await;
            #[cfg(target_os = "macos")]
            let _ = settled.send(());
            // The save and credential cleanup have finished or timed out. Keep
            // the window open only to let the user acknowledge its diagnostic.
            let mut notice = active.notice;
            if *notice.borrow() != NoticeState::Pending {
                let _ = notice
                    .wait_for(|state| *state == NoticeState::Dismissed)
                    .await;
            } else if let Some(warning) = warning {
                let closing = window.clone();
                if Self::notice(&window, warning.message(), move || {
                    let _ = closing.destroy();
                }) {
                    return;
                }
            }
            let _ = window.destroy();
        });
        true
    }

    #[cfg(target_os = "macos")]
    pub(super) fn begin_quit(&self) -> Option<Box<dyn FnOnce() + Send>> {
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
        let mut active = active?;
        let _ = active.action.send(SessionAction::Finish);
        let (complete, wait) = std::sync::mpsc::channel();
        tauri::async_runtime::spawn(async move {
            if let Some(warning) = active.finish(FINISH_TIMEOUT).await {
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
        message: &'static str,
        closed: impl FnOnce() + Send + 'static,
    ) -> bool {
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
                        .title(play_label())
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
                    .title(play_label())
                    .kind(MessageDialogKind::Warning)
                    .parent(&parent)
                    .show(move |_| closed());
            })
            .is_ok()
    }

    async fn run(
        self: &Arc<Self>,
        path: &std::path::Path,
        target: PlaybackTarget,
        mut selection: WatchSelection,
        mut action: watch::Receiver<SessionAction>,
        focus: mpsc::Receiver<()>,
        started: &AtomicBool,
    ) -> Result<Option<PlaybackWarning>> {
        let PlaybackTarget {
            file,
            current,
            revocation,
            delegated,
            selection_owner: _selection_owner,
            mut skip_preload,
            ready: playback_ready,
        } = target;
        let CredentialRevocation {
            request,
            release,
            mut finished,
        } = revocation;
        let app = self.window.app_handle();
        let approval =
            approval_lease(app, &self.own).map_err(|failure| anyhow::anyhow!(failure.message()))?;
        let client = api_client()?;
        let mut revocation_request = Some(request);
        let mut preloads = None;
        let requested_selection = selection.clone();
        let requested_action = action.clone();
        let mut progress_unconfirmed = false;
        let playback = async {
            let delegated_token = delegated.as_ref().map(|session| session.token.as_str());
            let mut legacy_revocation = None;
            let mut owned_token = None;
            if let Some(token) = delegated_token
                && let Some(request) = revocation_request.take()
            {
                let _ = request.send((
                    client
                        .delete(self.own.join("/api/v1/native-playback-sessions/current")?)
                        .bearer_auth(token),
                    Some(approval.clone()),
                ));
            }
            let mut profile = delegated
                .as_ref()
                .map(|session| session.target.profile_id.clone());
            if profile.is_none() {
                // The legacy shell action remains separate from delegated launch.
                let mut token = None;
                let profiles = "/api/v1/profiles?page_size=200";
                let first_url = self.own.join(profiles)?;
                let first = tokio::select! {
                    biased;
                    _ = selection.changed() => return Ok(()),
                    _ = action.changed() => return Ok(()),
                    response = client.get(first_url.clone()).send() => response?,
                };
                if first.status() == StatusCode::UNAUTHORIZED {
                    let password = tokio::select! {
                        biased;
                        _ = selection.changed() => return Ok(()),
                        _ = action.changed() => return Ok(()),
                        password = dialog::password(&self.window, origin(&self.own)) => password?,
                    };
                    let Some(password) = password else {
                        return Ok(());
                    };
                    let issued: CreatedAccessToken = json(
                        client
                            .post(self.own.join("/api/v1/access-tokens")?)
                            .json(&AccessTokenCreation {
                                name: "TorrPlayer".into(),
                                password,
                                expires_in_seconds: Some(Some(86_400)),
                                scope: Some(AccessTokenCreationScope::Api),
                            })
                            .send()
                            .await?,
                    )
                    .await?;
                    ensure!(valid_id(&issued.id, "atk_"), "invalid token identity");
                    let endpoint = format!("/api/v1/access-tokens/{}", issued.id);
                    legacy_revocation = Some(
                        client
                            .delete(self.own.join(&endpoint)?)
                            .bearer_auth(&issued.secret),
                    );
                    token = Some(issued);
                }

                if let Some(revoke) = legacy_revocation.take()
                    && let Some(request) = revocation_request.take()
                {
                    let _ = request.send((revoke, Some(approval.clone())));
                }
                owned_token = token;
            }
            let credential =
                delegated_token.or_else(|| owned_token.as_ref().map(|token| token.secret.as_str()));
            let file_path = format!(
                "/api/v1/torrents/{}/files/{}",
                file.torrent_id, file.file_id
            );
            let torrent_path = format!("/api/v1/torrents/{}", file.torrent_id);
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
                _ = selection.changed() => return Ok(()),
                _ = action.changed() => return Ok(()),
                details = details => details?,
            };
            ensure!(
                metadata.id == file.file_id
                    && metadata.media_type.starts_with("video/")
                    && torrent.id == file.torrent_id,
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
            if profile.is_none() {
                let first = authorize_secret(
                    client.get(self.own.join("/api/v1/profiles?page_size=200")?),
                    credential,
                )
                .send()
                .await?;
                let people = self.profiles(&client, first, owned_token.as_ref()).await?;
                ensure!(!people.is_empty(), "no person profiles are available");
                if selection.has_changed()? || *action.borrow() != SessionAction::Play {
                    return Ok(());
                }
                profile = tokio::select! {
                    biased;
                    _ = selection.changed() => return Ok(()),
                    _ = action.changed() => return Ok(()),
                    profile = dialog::pick_profile(&self.window, origin(&self.own), filename.clone(), people) => profile?,
                };
            }
            let Some(profile_id) = profile else {
                return Ok(());
            };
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
                _ = selection.changed() => return Ok(()),
                _ = action.changed() => return Ok(()),
                recovery = tokio::time::timeout(super::TIMEOUT, recovery) => recovery?,
            };
            recovery.bind_remote_approval(approval.clone());
            preloads = Some(recovery.remote_preloads()?.clone());
            let mut playback = FilePlayback {
                key: ProgressKey {
                    profile_id,
                    info_hash: torrent
                        .info_hashes
                        .first()
                        .context("torrent has no info hash")?
                        .value
                        .clone(),
                    file_id: file.file_id,
                },
                torrent_id: file.torrent_id,
                credential: credential.map(ToOwned::to_owned),
                start_at: None,
                series: torrent.kind == Some(TorrentKind::Series),
                title: Some(filename),
            };
            tokio::select! {
                biased;
                _ = selection.changed() => return Ok(()),
                _ = action.changed() => return Ok(()),
                identity = validate_torrent_identity(&recovery, &playback.key, &playback.torrent_id, credential) => identity?,
            }
            if delegated.is_some() {
                recovery.authorize_remote_torrent(&playback.torrent_id, &playback.key.info_hash);
            }
            let eligible = || {
                matches!(selection.has_changed(), Ok(false))
                    && *action.borrow() == SessionAction::Play
            };
            let resumed = recovery
                .remote_resume(&playback.key, &playback.torrent_id, credential, eligible)
                .await;
            if !eligible() {
                return Ok(());
            }
            let start_at = resumed?.map_or(0.0, |progress| progress.position_seconds);
            playback.start_at = Some(start_at);
            let (episodes, mut media) = tokio::select! {
                biased;
                _ = selection.changed() => return Ok(()),
                _ = action.changed() => return Ok(()),
                prepared = async {
                    let episodes = if playback.series {
                        EpisodeOrder::read(&recovery, &playback).await.unwrap_or_default()
                    } else {
                        EpisodeOrder::default()
                    };
                    let media = tokio::select! {
                        biased;
                        () = async { let _ = skip_preload.wait_for(|skip| *skip).await; } => retry_media(&recovery, &self.own, &playback).await,
                        media = episode_media(&recovery, &self.own, &playback) => media,
                    }?;
                    Ok::<_, anyhow::Error>((episodes, media))
                } => prepared?,
            };
            if !matches!(selection.has_changed(), Ok(false))
                || *action.borrow() != SessionAction::Play
            {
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
                    // Serialize the process admission with native Play/Close and
                    // hold the selected Watch route stable until the child exists.
                    let _tasks = self
                        .tasks
                        .lock()
                        .map_err(|_| anyhow::anyhow!("the player session is unavailable"))?;
                    let _selected = selection.borrow();
                    ensure!(
                        !self.closing.load(Ordering::Acquire)
                            && matches!(selection.has_changed(), Ok(false))
                            && *action.borrow() == SessionAction::Play,
                        "the selected video changed"
                    );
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
                    EpisodeNavigation::new(episodes, self.own.clone(), current),
                    SessionControl {
                        action,
                        focus,
                        ready,
                        allow_startup_recovery: delegated.is_none(),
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
            () = async {
                if let Some(session) = &delegated {
                    delegated_deadline(&approval, &self.own, &client, session).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                Err(anyhow::anyhow!("remote playback authorization expired"))
            }
            result = playback => result,
        };
        if let Some(preloads) = preloads {
            preloads.settle().await;
        }
        drop(revocation_request);
        drop(release);
        let _ = finished.changed().await;
        if !started.load(Ordering::Acquire)
            && (matches!(requested_selection.has_changed(), Ok(true))
                || *requested_action.borrow() != SessionAction::Play)
        {
            return Ok(None);
        }
        Ok(PlaybackWarning::from_result(result, progress_unconfirmed))
    }

    async fn profiles(
        &self,
        client: &Client,
        mut response: reqwest::Response,
        token: Option<&CreatedAccessToken>,
    ) -> Result<Vec<(String, String)>> {
        let mut people = Vec::new();
        for _ in 0..10 {
            let page: ProfilePage = json(response).await?;
            people.extend(
                page.items
                    .into_iter()
                    .filter(|profile| {
                        profile.kind == ProfileKind::Person && valid_id(&profile.id, "prf_")
                    })
                    .map(|profile| (profile.id, profile.name)),
            );
            let Some(next) = page.links.next else {
                return Ok(people);
            };
            let url = self.own.join(&next)?;
            ensure!(
                url.origin() == self.own.origin()
                    && url.path() == "/api/v1/profiles"
                    && url.username().is_empty()
                    && url.password().is_none(),
                "invalid profile pagination"
            );
            response = authorized(client.get(url), token).send().await?;
        }
        anyhow::bail!("too many profile pages")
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

async fn delegated_deadline(
    approval: &ApprovalLease,
    own: &Url,
    client: &Client,
    session: &torrplay_api::NativePlaybackSession,
) {
    use tokio::time::{Instant, sleep_until, timeout_at};

    let Ok(endpoint) = own.join("/api/v1/native-playback-sessions/current") else {
        return;
    };
    let remaining = std::time::SystemTime::from(session.expires_at)
        .duration_since(std::time::SystemTime::now())
        .unwrap_or_default();
    let expires = Instant::now() + remaining;
    let mut last_checked = Instant::now();
    loop {
        let deadline = expires.min(last_checked + Duration::from_secs(15));
        sleep_until(deadline.min(Instant::now() + Duration::from_secs(5))).await;
        if Instant::now() >= deadline || approval.check().is_err() {
            return;
        }
        let started = Instant::now();
        match timeout_at(
            deadline,
            client
                .get(endpoint.clone())
                .bearer_auth(&session.token)
                .send(),
        )
        .await
        {
            Ok(Ok(response)) if response.status() == StatusCode::NO_CONTENT => {
                last_checked = started
            }
            Ok(Ok(response)) if response.status().is_client_error() => return,
            Err(_) => return,
            _ => {}
        }
    }
}

fn authorized(
    request: reqwest::RequestBuilder,
    token: Option<&CreatedAccessToken>,
) -> reqwest::RequestBuilder {
    match token {
        Some(token) => request.bearer_auth(&token.secret),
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

pub(crate) async fn episode_media(
    recovery: &ProgressRecovery,
    origin: &Url,
    playback: &FilePlayback,
) -> Result<NativeMediaUrl> {
    ensure!(
        valid_id(&playback.torrent_id, "trr_") && valid_id(&playback.key.file_id, "fil_"),
        "invalid playback identity"
    );
    let client = api_client()?;
    let credential = playback.credential.as_deref();
    // A failed or expired preload does not establish whether the file can be played.
    let preload = prepare_preload(
        recovery.remote_preloads()?,
        origin,
        &client,
        credential,
        playback,
    )
    .await
    .ok();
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

pub(crate) async fn resolve_progress_torrent(
    recovery: &ProgressRecovery,
    key: &ProgressKey,
    recorded_id: &str,
    credential: Option<&str>,
) -> Result<String> {
    let response = torrent_metadata(recovery, recorded_id, credential).await?;
    if response.status() != StatusCode::NOT_FOUND {
        check_torrent_identity(&json(response).await?, key, recorded_id)?;
        return Ok(recorded_id.to_owned());
    }

    // Temporary progress survives re-addition, but the torrent's public ID
    // does not. Only admit an unambiguous match for the recorded hash.
    ensure!(
        key.info_hash.len() == 40 && key.info_hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid recorded torrent hash"
    );
    let path = format!(
        "/api/v1/torrents?info_hash={}&retention=any&page_size=2",
        key.info_hash
    );
    let response = recovery
        .server_request(Method::GET, &path, credential)
        .await?
        .send()
        .await?;
    let page: TorrentPage = json(response).await?;
    let [torrent] = page.items.as_slice() else {
        anyhow::bail!("the recorded torrent is unavailable");
    };
    ensure!(
        page.total_count == 1 && page.links.next.is_none() && valid_id(&torrent.id, "trr_"),
        "invalid torrent lookup result"
    );
    check_torrent_identity(torrent, key, &torrent.id)?;
    Ok(torrent.id.clone())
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
    approval: Option<ApprovalLease>,
}

impl Preloads {
    pub(crate) fn bind_approval(&mut self, approval: ApprovalLease) {
        self.approval = Some(approval);
    }

    pub(crate) fn approval(&self) -> Result<&ApprovalLease> {
        self.approval
            .as_ref()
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
        let approval = self.approval()?.clone();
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
                    // A canceled caller may no longer be waiting for the ID.
                    // Even then, settle the POST and retain the means to delete it.
                    if send.send(Ok(preload)).is_err() || decision.await.is_err() {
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
        offset_bytes: None,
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
    let mut preload = result.await??;
    let endpoint = origin.join(&format!("{path}/{}", preload.id))?;
    tokio::time::timeout(Duration::from_secs(120), async {
        while matches!(
            preload.state,
            PreloadState::Queued | PreloadState::Downloading
        ) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            preload = json(request(Method::GET, endpoint.clone()).send().await?).await?;
        }
        ensure!(
            preload.state == PreloadState::Ready,
            "preload did not complete"
        );
        Ok(cleanup)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timed_out_playback_still_revokes_its_issued_token() -> Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!(
            "http://{}/api/v1/access-tokens/atk_test",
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
            assert!(request.starts_with("DELETE /api/v1/access-tokens/atk_test "));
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
            assert!(request.send((delete, None)).is_ok());
            let _ = registered.send(());
            std::future::pending::<()>().await;
            drop(release);
            None
        });
        let mut active = Active {
            action: watch::channel(SessionAction::Play).0,
            focus: mpsc::channel(1).0,
            started: Arc::new(AtomicBool::new(true)),
            ready: Arc::new(AtomicBool::new(true)),
            settled: watch::channel(false).1,
            torrent_id: "torrent".to_owned(),
            current_file: watch::channel("file".to_owned()).1,
            requested: watch::channel(None).1,
            queued: None,
            notice: watch::channel(NoticeState::Pending).1,
            task,
            revoked,
            skip_preload: watch::channel(false).0,
        };
        issued.await?;
        assert_eq!(
            active.finish(Duration::from_millis(10)).await,
            Some(PlaybackWarning::Progress)
        );
        server.await?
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

    #[test]
    fn a_play_request_focuses_the_current_episode_or_replaces_the_session() {
        let watch_file = |name: &str| WatchFile {
            torrent_id: "torrent".into(),
            file_id: name.into(),
        };
        let (selected, requested) = watch::channel(Some(watch_file("first")));
        let (action, lifecycle) = watch::channel(SessionAction::Play);
        let (current, current_file) = watch::channel("first".to_owned());
        let (focus, mut focused) = mpsc::channel(1);
        let mut active = Active {
            action,
            focus,
            started: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(AtomicBool::new(false)),
            settled: watch::channel(false).1,
            torrent_id: "torrent".to_owned(),
            current_file,
            requested,
            queued: None,
            notice: watch::channel(NoticeState::Pending).1,
            task: tauri::async_runtime::spawn(async { None }),
            revoked: watch::channel(()).1,
            skip_preload: watch::channel(false).0,
        };
        selected.send_replace(Some(watch_file("second")));
        active.request_play(selected.subscribe());
        selected.send_replace(Some(watch_file("third")));
        active.request_play(selected.subscribe());
        assert_eq!(
            *active.queued.take().unwrap().borrow(),
            Some(watch_file("third"))
        );
        assert!(focused.try_recv().is_err());

        active.started.store(true, Ordering::Release);
        current.send_replace("third".to_owned());
        active.request_play(selected.subscribe());
        assert!(active.queued.is_none());
        assert!(focused.try_recv().is_ok());

        selected.send_replace(Some(watch_file("first")));
        active.request_play(selected.subscribe());
        assert_eq!(*lifecycle.borrow(), SessionAction::Finish);
        assert_eq!(
            *active.queued.take().unwrap().borrow(),
            Some(watch_file("first"))
        );
        assert!(focused.try_recv().is_err());
    }
}
