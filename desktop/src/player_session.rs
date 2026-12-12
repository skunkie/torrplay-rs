// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use torrplay_api::{ProgressUpdate, TorrentFilePage};

use crate::player_choice::playback_url;
use crate::progress_recovery::{
    NativeMediaUrl, ProgressAuthority, ProgressKey, ProgressRecovery, ProgressRetry,
};

const START_TIMEOUT: Duration = Duration::from_secs(12);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const SAVE_INTERVAL: Duration = Duration::from_secs(10);
const REMOTE_EPISODE_PAGE_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionAction {
    Play,
    Finish,
    Cancel,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum EventType {
    Position,
    Completed,
    Closed,
    Switch,
    Failed,
    Retry,
    Add,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Previous,
    Next,
}

#[derive(Deserialize)]
struct Event {
    event: EventType,
    position: Option<f64>,
    duration: Option<f64>,
    direction: Option<Direction>,
    #[serde(default)]
    sequence: u64,
    #[serde(default)]
    completed: bool,
}

impl Event {
    fn sample(&self) -> Option<ProgressUpdate> {
        let duration = self.duration?;
        let position = self.position?;
        ((0.001..=1_000_000.0).contains(&duration) && (0.0..=duration).contains(&position))
            .then_some(ProgressUpdate {
                duration_seconds: duration,
                position_seconds: position,
                viewed: false,
            })
    }
}

#[derive(Clone)]
pub(crate) struct FilePlayback {
    pub key: ProgressKey,
    pub torrent_id: String,
    pub credential: Option<String>,
    pub start_at: Option<f64>,
    pub series: bool,
    pub title: Option<String>,
}

#[derive(Default)]
pub(crate) struct EpisodeOrder(Vec<((i32, i32), String)>);

impl EpisodeOrder {
    pub async fn read(recovery: &ProgressRecovery, playback: &FilePlayback) -> Result<Self> {
        timeout(Duration::from_secs(5), async {
            let path = format!("/api/v1/torrents/{}/files", playback.torrent_id);
            let mut next = Some(format!("{path}?page_size=200"));
            let mut numbered = Vec::new();
            let mut visited = HashSet::new();
            while let Some(link) = next {
                if recovery.is_remote() {
                    ensure!(
                        visited.len() < REMOTE_EPISODE_PAGE_LIMIT,
                        "too many episode pages"
                    );
                    ensure!(visited.insert(link.clone()), "repeated episode page");
                }
                let response = recovery
                    .server_request(Method::GET, &link, playback.credential.as_deref())
                    .await?
                    .send()
                    .await?;
                #[cfg(any(
                    feature = "service-player",
                    all(feature = "engine", target_os = "macos")
                ))]
                let page: TorrentFilePage = if recovery.is_remote() {
                    crate::remote::playback::json(response).await?
                } else {
                    response.error_for_status()?.json().await?
                };
                #[cfg(not(any(
                    feature = "service-player",
                    all(feature = "engine", target_os = "macos")
                )))]
                let page: TorrentFilePage = response.error_for_status()?.json().await?;
                if recovery.is_remote() {
                    ensure!(page.items.len() <= 200, "too many files in an episode page");
                }
                numbered.extend(page.items.into_iter().filter_map(|file| {
                    let episode = file.episode?;
                    file.media_type
                        .starts_with("video/")
                        .then_some(((episode.season, episode.number), file.id))
                }));
                next = page.links.next;
            }
            Ok(Self::from_numbered(numbered))
        })
        .await?
    }

    pub(super) fn from_numbered(mut numbered: Vec<((i32, i32), String)>) -> Self {
        // Stable sort uses metadata order to break ties, just like the built-in player.
        numbered.sort_by_key(|(episode, _)| *episode);
        Self(numbered)
    }

    fn adjacent(&self, file: &str, direction: Direction) -> Option<&str> {
        let index = self.0.iter().position(|(_, id)| id == file)?;
        let adjacent = match direction {
            Direction::Previous => index.checked_sub(1)?,
            Direction::Next => index + 1,
        };
        self.0.get(adjacent).map(|(_, id)| id.as_str())
    }

    fn buttons(&self, file: &str) -> Option<EpisodeButtons> {
        let index = self.0.iter().position(|(_, id)| id == file)?;
        let (season, number) = self.0[index].0;
        Some(EpisodeButtons {
            previous: index > 0,
            next: index + 1 < self.0.len(),
            season,
            number,
        })
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct EpisodeButtons {
    previous: bool,
    next: bool,
    season: i32,
    number: i32,
}

#[derive(Serialize)]
struct LoadEpisode<'a> {
    url: &'a str,
    start_at: f64,
    sequence: u64,
    buttons: Option<EpisodeButtons>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
}

pub(crate) struct EpisodeNavigation {
    order: EpisodeOrder,
    origin: Url,
    current: watch::Sender<String>,
    open_add: Option<Box<dyn Fn() -> Result<()> + Send + Sync>>,
}

impl EpisodeNavigation {
    pub fn new(order: EpisodeOrder, origin: Url, current: watch::Sender<String>) -> Self {
        Self {
            order,
            origin,
            current,
            open_add: None,
        }
    }
    pub(crate) fn with_window(mut self, window: Option<tauri::WebviewWindow>) -> Self {
        if let Some(window) = window {
            let origin = self.origin.clone();
            self.set_open_add(move || {
                anyhow::ensure!(
                    window.url()?.origin() == origin.origin(),
                    "the main window changed"
                );
                window.navigate(origin.join("/add")?)?;
                window.show()?;
                window.set_focus()?;
                Ok(())
            });
        }
        self
    }

    pub(crate) fn set_open_add(&mut self, open: impl Fn() -> Result<()> + Send + Sync + 'static) {
        self.open_add = Some(Box::new(open));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryAction {
    Retry,
    Add,
}

#[derive(Debug)]
pub(crate) struct StartupCanceled;

impl std::fmt::Display for StartupCanceled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TorrPlayer startup was canceled")
    }
}

impl std::error::Error for StartupCanceled {}

#[derive(Debug)]
pub(crate) struct UnconfirmedProgress;

impl std::fmt::Display for UnconfirmedProgress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TorrPlayer could not confirm its last progress save")
    }
}

impl std::error::Error for UnconfirmedProgress {}

async fn recovery_action(
    recovery: &ProgressRecovery,
    playback: &FilePlayback,
) -> Option<RecoveryAction> {
    let path = format!("/api/v1/torrents/{}", playback.torrent_id);
    let request = recovery
        .server_request(Method::GET, &path, playback.credential.as_deref())
        .await
        .ok()?;
    let response = timeout(Duration::from_secs(5), request.send())
        .await
        .ok()?
        .ok()?;
    match response.status() {
        reqwest::StatusCode::OK => Some(RecoveryAction::Retry),
        reqwest::StatusCode::NOT_FOUND => Some(RecoveryAction::Add),
        _ => None,
    }
}

pub(crate) struct SessionControl {
    pub action: watch::Receiver<SessionAction>,
    pub focus: mpsc::Receiver<()>,
    pub ready: oneshot::Sender<Result<()>>,
    pub allow_startup_recovery: bool,
    pub unconfirmed: Arc<AtomicBool>,
    pub authority: ProgressAuthority,
}

pub(crate) struct Companion {
    child: Child,
    input: Option<ChildStdin>,
    events: Lines<BufReader<ChildStdout>>,
}

impl Companion {
    pub async fn start(
        path: &Path,
        url: &str,
        start_at: f64,
        title: Option<&str>,
        spawn: impl FnOnce(&mut Command) -> Result<Child>,
    ) -> Result<Self> {
        let mut command = Command::new(path);
        command
            .arg("--desktop-session")
            .arg(start_at.to_string())
            .env("TORRPLAY_PLAYBACK_TITLE", title.unwrap_or_default());
        #[cfg(target_os = "linux")]
        command.env(
            "TORRPLAY_TITLE_BAR_THEME",
            crate::linux_title_bar::player_title_bar_theme(),
        );
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = spawn(&mut command)?;
        let mut input = child.stdin.take().context("opening the player's input")?;
        let sent = timeout(CLOSE_TIMEOUT, async {
            input.write_all(url.as_bytes()).await?;
            input.write_all(b"\n").await
        })
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            child.kill().await?;
            bail!("the player did not receive its input");
        }
        let output = child.stdout.take().context("opening the player's output")?;
        Ok(Self {
            child,
            input: Some(input),
            events: BufReader::new(output).lines(),
        })
    }

    async fn next(&mut self) -> Result<Option<Event>> {
        self.events
            .next_line()
            .await?
            .map(|line| serde_json::from_str(&line).context("reading the player's playback event"))
            .transpose()
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        let input = self.input.as_mut().context("the player input is closed")?;
        timeout(CLOSE_TIMEOUT, input.write_all(bytes)).await??;
        Ok(())
    }

    async fn send_command(&mut self, command: u8, value: impl Serialize) -> Result<()> {
        let mut bytes = vec![command];
        serde_json::to_writer(&mut bytes, &value)?;
        bytes.push(b'\n');
        self.send(&bytes).await
    }

    async fn reap(&mut self) -> Result<()> {
        drop(self.input.take());
        match timeout(CLOSE_TIMEOUT, self.child.wait()).await {
            Ok(status) => {
                let status = status.context("waiting for TorrPlayer to exit")?;
                if !status.success() {
                    bail!("TorrPlayer exited unsuccessfully ({status})");
                }
            }
            Err(_) => {
                self.child.kill().await.context("stopping TorrPlayer")?;
                bail!("TorrPlayer did not exit in time");
            }
        }
        Ok(())
    }

    async fn offer_recovery(
        &mut self,
        recovery: &ProgressRecovery,
        playback: &FilePlayback,
        navigation: &EpisodeNavigation,
        playing: impl Fn() -> bool,
    ) -> Result<Option<RecoveryAction>> {
        let command = match recovery_action(recovery, playback).await {
            Some(RecoveryAction::Retry) if playing() => (RecoveryAction::Retry, b"y"),
            Some(RecoveryAction::Add) if playing() && navigation.open_add.is_some() => {
                (RecoveryAction::Add, b"a")
            }
            _ => return Ok(None),
        };
        self.send(command.1).await?;
        Ok(Some(command.0))
    }

    /// Calls `ready` after the first playback sample or when startup recovery is allowed.
    /// All subsequent progress writes and close-time writes share this task.
    pub async fn run(
        mut self,
        recovery: &mut ProgressRecovery,
        mut playback: FilePlayback,
        mut media: NativeMediaUrl,
        navigation: EpisodeNavigation,
        control: SessionControl,
    ) -> Result<()> {
        let SessionControl {
            mut action,
            mut focus,
            ready,
            allow_startup_recovery,
            unconfirmed,
            authority,
        } = control;
        let (first, canceled) = tokio::select! {
            biased;
            _ = action.wait_for(|action| *action != SessionAction::Play) => (None, true),
            event = timeout(START_TIMEOUT, self.next()) => (event.ok().and_then(Result::ok).flatten(), false),
        };
        let lifecycle = action.clone();
        let playing = || *lifecycle.borrow() == SessionAction::Play && authority.admits_write();
        let first = first.filter(|event| event.sequence == 0);
        let mut sample = first
            .as_ref()
            .filter(|event| event.event == EventType::Position)
            .and_then(Event::sample);
        let mut recovery_offer = None;
        let failed_to_load = first.is_some_and(|event| event.event == EventType::Failed);
        if failed_to_load && allow_startup_recovery {
            recovery_offer = self
                .offer_recovery(recovery, &playback, &navigation, playing)
                .await?;
        }
        if sample.is_none() && recovery_offer.is_none() {
            let error = if canceled || (failed_to_load && *action.borrow() != SessionAction::Play) {
                StartupCanceled.into()
            } else {
                anyhow::anyhow!("TorrPlayer did not start")
            };
            let reaped = self.reap().await;
            let _ = ready.send(Err(error));
            return reaped;
        }
        if ready.send(Ok(())).is_err() {
            self.reap().await?;
            return Ok(());
        }
        let credential = playback.credential.clone();
        let credential = credential.as_deref();
        let mut sequence = 0;
        let buttons = navigation.order.buttons(&playback.key.file_id);
        let mut next_save = Instant::now() + SAVE_INTERVAL;
        let mut completed = false;
        let mut suspended = unconfirmed.load(Ordering::Acquire);
        let mut changed = false;
        let mut player_closed = false;
        let mut outgoing_unconfirmed = recovery
            .remote_retries(&playback.key.profile_id)
            .await
            .unwrap_or_default();
        let mut next_retry = if outgoing_unconfirmed.is_empty() {
            next_save
        } else {
            Instant::now()
        };
        let mut unretained_completions = HashSet::new();
        // Keep the outgoing address valid until the player reports on its new
        // sequence. Unsent or rejected handoffs only drop their staged address.
        let mut outgoing_media = None;
        // A save already in preparation may settle during a graceful close.
        // An identity change still prevents it from proceeding to submission.
        let may_finish =
            || *lifecycle.borrow() != SessionAction::Cancel && authority.admits_write();
        let result = async {
            if let Some(buttons) = buttons {
                self.send_command(b'b', buttons).await?;
            }
            while *action.borrow() == SessionAction::Play {
                let event = tokio::select! {
                    biased;
                    _ = action.changed() => break,
                    Some(()) = focus.recv() => {
                        // A closing player can stop accepting commands before
                        // its final playback sample is ready to read.
                        let _ = self.send(b"f").await;
                        continue;
                    }
                    () = tokio::time::sleep_until(next_retry.into()),
                        if (completed && suspended) || !outgoing_unconfirmed.is_empty() =>
                    {
                        // At EOF the player stops sending samples. A switch can
                        // also leave a journal entry behind for the outgoing file.
                        if completed && suspended {
                            suspended = recovery
                                .recover_completion(&playback.key, &playback.torrent_id, credential, playing)
                                .await
                                .is_err();
                            if !suspended {
                                outgoing_unconfirmed.retain(|retry| retry.key != playback.key);
                                unretained_completions.remove(&playback.key);
                            }
                        }
                        if *action.borrow() == SessionAction::Play
                            && let Some(retry) = outgoing_unconfirmed.pop_front()
                        {
                            let failed = if retry.key == playback.key && retry.torrent_id == playback.torrent_id {
                                let result = if retry.terminal || completed {
                                    recovery
                                        .recover_completion(&retry.key, &retry.torrent_id, credential, playing)
                                        .await
                                } else {
                                    recovery
                                        .recover_while(&retry.key, &retry.torrent_id, credential, playing)
                                        .await
                                };
                                suspended = result.is_err();
                                suspended
                            } else {
                                recovery
                                    .recover_outgoing(&retry.key, &retry.torrent_id, credential, retry.terminal, playing)
                                    .await
                                    .is_err()
                            };
                            if failed && !recovery.conflict_reported(&retry.key) {
                                outgoing_unconfirmed.push_back(retry);
                            }
                        }
                        next_retry = Instant::now() + SAVE_INTERVAL;
                        unconfirmed.store(
                            !outgoing_unconfirmed.is_empty() || !unretained_completions.is_empty() || suspended,
                            Ordering::Release,
                        );
                        continue;
                    }
                    event = self.next() => event?,
                };
                let Some(event) = event else {
                    break;
                };
                if event.sequence != sequence {
                    continue;
                }
                drop(outgoing_media.take());
                match event.event {
                    EventType::Failed => {
                        recovery_offer = self.offer_recovery(recovery, &playback, &navigation, playing).await?;
                        continue;
                    }
                    EventType::Retry if recovery_offer == Some(RecoveryAction::Retry) && playing() => {
                        let url = timeout(START_TIMEOUT, playback_url(recovery, &navigation.origin, &playback)).await;
                        if !playing() {
                            break;
                        }
                        if let Ok(Ok(url)) = url
                            && recovery.verify_local_service().await.is_ok()
                        {
                            if !playing() {
                                break;
                            }
                            let load = LoadEpisode {
                                url: url.as_str(),
                                start_at: if completed {
                                    0.0
                                } else {
                                    sample.as_ref().map_or(
                                        playback.start_at.unwrap_or_default(),
                                        |sample| sample.position_seconds,
                                    )
                                },
                                sequence: sequence + 1,
                                buttons: navigation.order.buttons(&playback.key.file_id),
                                title: None,
                            };
                            self.send_command(b'l', &load).await?;
                            sequence = load.sequence;
                            outgoing_media = Some(std::mem::replace(&mut media, url));
                            recovery_offer = None;
                        } else {
                            let missing = recovery_action(recovery, &playback).await == Some(RecoveryAction::Add);
                            if !playing() {
                                break;
                            }
                            if missing && navigation.open_add.is_some() {
                                recovery_offer = Some(RecoveryAction::Add);
                                self.send(b"a").await?;
                            } else {
                                self.send(b"y").await?;
                            }
                        }
                        continue;
                    }
                    EventType::Add if recovery_offer == Some(RecoveryAction::Add) && playing() => {
                        if let Some(open) = &navigation.open_add {
                            open()?;
                            break;
                        }
                    }
                    EventType::Add | EventType::Retry => continue,
                    _ => {}
                }
                if event.event == EventType::Switch {
                    let Some(file_id) = event.direction.and_then(|direction| {
                        navigation.order.adjacent(&playback.key.file_id, direction)
                    }) else {
                        self.send(b"r").await?;
                        continue;
                    };
                    let mut incoming = playback.clone();
                    incoming.key.file_id = file_id.to_owned();
                    if let Some(position) = event.sample()
                        && (!completed || !event.completed)
                    {
                        sample = Some(position);
                        changed = true;
                        completed = event.completed;
                    }
                    let remote = recovery.is_remote();
                    let mut prepared_media = None;
                    if !remote {
                        let url = tokio::select! {
                        biased;
                        _ = action.changed() => break,
                        url = playback_url(recovery, &navigation.origin, &incoming) => url,
                    };
                    let Ok(url) = url else {
                        let missing = navigation.open_add.is_some()
                            && recovery_action(recovery, &incoming).await == Some(RecoveryAction::Add);
                        if !playing() {
                            break;
                        }
                        if missing {
                            recovery_offer = Some(RecoveryAction::Add);
                            self.send(b"a").await?;
                        } else {
                            self.send(b"r").await?;
                        }
                        continue;
                    };
                        prepared_media = Some(url);
                    }
                    if suspended && *action.borrow() == SessionAction::Play {
                        let retained = recovery
                            .has_retained_completion(&playback.key)
                            .await
                            .unwrap_or(false);
                        suspended = (completed && !changed && !retained)
                            || recovery
                                .recover_while(&playback.key, &playback.torrent_id, credential, playing)
                                .await
                                .is_err();
                        if retained && !suspended {
                            outgoing_unconfirmed.retain(|retry| retry.key != playback.key);
                        }
                        unconfirmed.store(
                            !outgoing_unconfirmed.is_empty() || !unretained_completions.is_empty() || suspended,
                            Ordering::Release,
                        );
                    }
                    if changed
                        && (!suspended || completed)
                        && *action.borrow() == SessionAction::Play
                        && let Some(sample) = sample.clone()
                    {
                        suspended = recovery
                            .save(
                                &playback.key,
                                &playback.torrent_id,
                                credential,
                                sample,
                                completed,
                                may_finish,
                            )
                            .await
                            .is_err();
                        if !suspended {
                            outgoing_unconfirmed.retain(|retry| retry.key != playback.key);
                            if completed {
                                unretained_completions.remove(&playback.key);
                            }
                        }
                        changed = false;
                        unconfirmed.store(
                            !outgoing_unconfirmed.is_empty() || !unretained_completions.is_empty() || suspended,
                            Ordering::Release,
                        );
                    }
                    if *action.borrow() != SessionAction::Play {
                        break;
                    }
                    // Recovery can be persisting a journal entry on a blocking worker.
                    let pending_completion = outgoing_unconfirmed
                        .iter()
                        .any(|retry| retry.terminal && retry.key == incoming.key);
                    #[cfg(any(feature = "service-player", all(feature = "engine", target_os = "macos")))]
                    if remote {
                        let identity = tokio::select! {
                            biased;
                            _ = action.changed() => break,
                            result = crate::remote::playback::validate_torrent_identity(recovery, &incoming.key, &incoming.torrent_id, credential) => result,
                        };
                        if identity.is_err() {
                            if !playing() { break; }
                            self.send(b"r").await?;
                            continue;
                        }
                    }
                    let unretained_completion = remote && pending_completion
                        && !recovery.has_retained_completion(&incoming.key).await.unwrap_or(false);
                    let previous_baseline = recovery.handoff_baseline();
                    let recovered = match recovery
                        .recover_for_handoff(&incoming.key, &incoming.torrent_id, credential, pending_completion, playing)
                        .await
                    {
                        Ok(recovered) => recovered,
                        Err(error) => {
                            recovery.restore_handoff(previous_baseline);
                            if remote {
                                tracing::warn!("could not read progress for the remote episode");
                            } else {
                                tracing::warn!(%error, "could not verify the local service for the next file");
                            }
                            if !playing() {
                                break;
                            }
                            self.send(b"r").await?;
                            continue;
                        }
                    };
                    #[cfg(any(feature = "service-player", all(feature = "engine", target_os = "macos")))]
                    let incoming_suspended = recovery.resume_unconfirmed(&incoming.key);
                    #[cfg(not(any(feature = "service-player", all(feature = "engine", target_os = "macos"))))]
                    let incoming_suspended = false;
                    let next_suspended = recovered.is_err() || incoming_suspended;
                    if !playing() {
                        recovery.restore_handoff(previous_baseline);
                        break;
                    }
                    let start_at = recovered
                        .ok()
                        .flatten()
                        .map_or(0.0, |progress| progress.position_seconds);
                    incoming.start_at = Some(start_at);
                    let mut url = match prepared_media {
                        Some(url) => url,
                        None => {
                            #[cfg(any(feature = "service-player", all(feature = "engine", target_os = "macos")))]
                            {
                                let prepared = tokio::select! {
                                    biased;
                                    _ = action.changed() => {
                                        recovery.restore_handoff(previous_baseline);
                                        break;
                                    },
                                    exited = self.child.wait() => {
                                        recovery.restore_handoff(previous_baseline);
                                        exited?;
                                        // Read any closing sample from the outgoing sequence.
                                        continue;
                                    },
                                    result = crate::remote::playback::episode_media(recovery, &navigation.origin, &incoming) => result,
                                };
                                match prepared {
                                    Ok(url) => url,
                                    Err(_) => {
                                        // We have not sent an episode change. Restore the
                                        // outgoing file's baseline without adopting newer progress.
                                        recovery.restore_handoff(previous_baseline);
                                        if !playing() { break; }
                                        self.send(b"r").await?;
                                        continue;
                                    }
                                }
                            }
                            #[cfg(not(any(feature = "service-player", all(feature = "engine", target_os = "macos"))))]
                            unreachable!("local episode media was prepared above")
                        }
                    };
                    if !playing() {
                        recovery.restore_handoff(previous_baseline);
                        break;
                    }
                    let load = LoadEpisode {
                        url: url.as_str(),
                        start_at,
                        sequence: sequence + 1,
                        buttons: navigation.order.buttons(file_id),
                        title: url.title(),
                    };
                    // Once the load is sent, commit the new sequence before reading
                    // close or progress events. A half-sent command cannot retarget saves.
                    self.send_command(b'l', &load)
                        .await
                        .inspect_err(|_| recovery.restore_handoff(previous_baseline))?;
                    sequence = load.sequence;
                    if suspended && !recovery.conflict_reported(&playback.key) {
                        if let Some(retry) = outgoing_unconfirmed
                            .iter_mut()
                            .find(|retry| retry.key == playback.key)
                        {
                            retry.terminal |= completed;
                        } else {
                            outgoing_unconfirmed.push_back(ProgressRetry {
                                key: playback.key.clone(),
                                torrent_id: playback.torrent_id.clone(),
                                terminal: completed,
                            });
                        }
                    }
                    suspended = next_suspended;
                    if unretained_completion {
                        // The snapshot can still resume this file. It cannot
                        // prove a completion that never reached the journal.
                        unretained_completions.insert(incoming.key.clone());
                    }
                    if !suspended || !pending_completion || recovery.conflict_reported(&incoming.key) {
                        outgoing_unconfirmed.retain(|retry| retry.key != incoming.key);
                    }
                    unconfirmed.store(!outgoing_unconfirmed.is_empty() || !unretained_completions.is_empty() || suspended, Ordering::Release);
                    url.dispatched();
                    outgoing_media = Some(std::mem::replace(&mut media, url));
                    playback = incoming;
                    navigation
                        .current
                        .send_replace(playback.key.file_id.clone());
                    sample = None;
                    changed = false;
                    completed = false;
                    next_save = Instant::now() + SAVE_INTERVAL;
                    continue;
                }
                if event.event == EventType::Closed {
                    if !completed && let Some(position) = event.sample() {
                        sample = Some(position);
                        changed = true;
                    }
                    player_closed = true;
                    break;
                }
                let Some(position) = event.sample() else {
                    continue;
                };
                let terminal = event.event == EventType::Completed;
                if completed && terminal {
                    continue;
                }
                sample = Some(position.clone());
                completed = terminal;
                changed = true;
                if terminal || Instant::now() >= next_save {
                    if suspended {
                        let retained = recovery
                            .has_retained_completion(&playback.key)
                            .await
                            .unwrap_or(false);
                        suspended = recovery
                            .recover_while(&playback.key, &playback.torrent_id, credential, playing)
                            .await
                            .is_err();
                        if retained && !suspended {
                            outgoing_unconfirmed.retain(|retry| retry.key != playback.key);
                        }
                    }
                    if (!suspended || terminal) && *action.borrow() == SessionAction::Play {
                        suspended = recovery
                            .save(
                                &playback.key,
                                &playback.torrent_id,
                                credential,
                                position,
                                terminal,
                                may_finish,
                            )
                            .await
                            .is_err();
                        if !suspended {
                            outgoing_unconfirmed.retain(|retry| retry.key != playback.key);
                            if terminal {
                                unretained_completions.remove(&playback.key);
                            }
                        }
                        changed = false;
                    }
                    next_save = Instant::now() + SAVE_INTERVAL;
                    unconfirmed.store(
                        !outgoing_unconfirmed.is_empty() || !unretained_completions.is_empty() || suspended,
                        Ordering::Release,
                    );
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if *action.borrow() == SessionAction::Finish {
            drop(self.input.take());
            let closing = timeout(CLOSE_TIMEOUT, async {
                while let Some(event) = self.next().await? {
                    if event.sequence == sequence
                        && matches!(event.event, EventType::Completed | EventType::Closed)
                        && let Some(position) = event.sample()
                    {
                        return Ok::<_, anyhow::Error>(Some((event.event, position)));
                    }
                }
                Ok(None)
            })
            .await;
            if let Ok(Ok(Some((event, position)))) = closing
                && !completed
            {
                sample = Some(position);
                completed = event == EventType::Completed;
                changed = true;
            }
        }
        let reaped = self.reap().await;
        if (player_closed || *action.borrow() == SessionAction::Finish)
            && suspended
            && may_finish()
            && !recovery.conflict_reported(&playback.key)
        {
            suspended = if completed && !changed {
                recovery
                    .recover_completion(&playback.key, &playback.torrent_id, credential, may_finish)
                    .await
            } else {
                recovery
                    .recover_while(&playback.key, &playback.torrent_id, credential, may_finish)
                    .await
            }
            .is_err();
            if !suspended {
                outgoing_unconfirmed.retain(|retry| retry.key != playback.key);
            }
        }
        // A process failure does not invalidate an admitted sample. Settle
        // the final save before returning the playback outcome.
        let final_save = if *action.borrow() != SessionAction::Cancel
            && changed
            && (!suspended || completed)
            && !recovery.conflict_reported(&playback.key)
            && let Some(sample) = sample
        {
            Some(
                recovery
                    .save(
                        &playback.key,
                        &playback.torrent_id,
                        credential,
                        sample,
                        completed,
                        may_finish,
                    )
                    .await,
            )
        } else {
            None
        };
        // A conflict already explained to the user still blocks writes for its
        // file. It does not make playback fail or leave a save unconfirmed.
        let current_unconfirmed = !recovery.conflict_reported(&playback.key)
            && final_save.as_ref().map_or(suspended, Result::is_err);
        if completed && final_save.as_ref().is_some_and(Result::is_ok) {
            unretained_completions.remove(&playback.key);
        }
        unconfirmed.store(
            current_unconfirmed
                || unretained_completions
                    .iter()
                    .any(|key| !recovery.conflict_reported(key))
                || outgoing_unconfirmed
                    .iter()
                    .any(|retry| !recovery.conflict_reported(&retry.key)),
            Ordering::Release,
        );
        reaped?;
        result?;
        if current_unconfirmed {
            final_save.transpose().context(UnconfirmedProgress)?;
            return Err(UnconfirmedProgress.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn a_remote_episode_list_stops_at_a_repeated_page() -> Result<()> {
        use tokio::io::AsyncReadExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = Url::parse(&format!("http://{}", listener.local_addr()?))?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut bytes = Vec::new();
            loop {
                ensure!(bytes.len() < 8192, "fixture request was too large");
                bytes.push(socket.read_u8().await?);
                if bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let response = r#"{"items":[],"links":{"self":"/api/v1/torrents/series/files?page_size=200","next":"/api/v1/torrents/series/files?page_size=200"}}"#;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(header.as_bytes()).await?;
            socket.write_all(response.as_bytes()).await?;
            Ok::<(), anyhow::Error>(())
        });
        let directory = tempfile::tempdir()?;
        let client = reqwest::Client::builder().no_proxy().build()?;
        let recovery =
            ProgressRecovery::for_remote(origin, client, directory.path(), || false).await;
        let playback = FilePlayback {
            key: ProgressKey {
                profile_id: "viewer".into(),
                info_hash: "series-hash".into(),
                file_id: "episode".into(),
            },
            torrent_id: "series".into(),
            credential: None,
            start_at: None,
            series: true,
            title: None,
        };
        let result = EpisodeOrder::read(&recovery, &playback).await;
        timeout(Duration::from_secs(5), server).await???;
        assert!(matches!(result, Err(error) if error.to_string() == "repeated episode page"));
        Ok(())
    }

    #[test]
    fn episode_order_breaks_ties_in_metadata_order_and_crosses_seasons() {
        let episodes = EpisodeOrder::from_numbered(vec![
            ((2, 1), "second-season".into()),
            ((1, 2), "first-copy".into()),
            ((1, 1), "premiere".into()),
            ((1, 2), "second-copy".into()),
        ]);
        assert_eq!(episodes.adjacent("premiere", Direction::Previous), None);
        assert_eq!(
            episodes.adjacent("premiere", Direction::Next),
            Some("first-copy")
        );
        assert_eq!(
            episodes.adjacent("first-copy", Direction::Next),
            Some("second-copy")
        );
        assert_eq!(
            episodes.adjacent("second-copy", Direction::Next),
            Some("second-season")
        );
        assert_eq!(
            episodes.adjacent("second-season", Direction::Previous),
            Some("second-copy")
        );
        assert_eq!(episodes.adjacent("second-season", Direction::Next), None);
        assert_eq!(episodes.adjacent("trailer", Direction::Next), None);
        assert_eq!(episodes.buttons("trailer"), None);
        let only = EpisodeOrder::from_numbered(vec![((1, 1), "premiere".into())]);
        assert_eq!(
            only.buttons("premiere"),
            Some(EpisodeButtons {
                previous: false,
                next: false,
                season: 1,
                number: 1,
            })
        );
    }
}
