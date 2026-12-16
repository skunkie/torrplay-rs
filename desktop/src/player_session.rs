// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::collections::{HashMap, HashSet, VecDeque};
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
use torrplay_api::{Progress, ProgressUpdate, TorrentFilePage};

use crate::player_choice::playback_url;
use crate::progress_recovery::{
    NativeMediaUrl, ProgressAuthority, ProgressKey, ProgressRecovery, ProgressRetry,
    RecoveryOutcome, Retention, SaveOutcome, marks_viewed,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnretainedFinalSave {
    Position,
    Completion,
}

impl UnretainedFinalSave {
    fn from_sample(sample: &ProgressUpdate, completed: bool) -> Self {
        if completed || marks_viewed(sample) {
            Self::Completion
        } else {
            Self::Position
        }
    }

    fn from_suspended_visit(
        sample: &ProgressUpdate,
        completed: bool,
        start_at: Option<f64>,
    ) -> Option<Self> {
        // Opening and closing at the old resume position produces a sample,
        // but it does not leave a new position to save.
        let moved = (sample.position_seconds * 1000.0).round()
            != (start_at.unwrap_or_default() * 1000.0).round();
        (completed || moved).then(|| Self::from_sample(sample, completed))
    }

    fn remember(self, unretained: &mut HashMap<ProgressKey, Self>, key: &ProgressKey) {
        unretained
            .entry(key.clone())
            .and_modify(|previous| {
                if self == Self::Completion {
                    *previous = self;
                }
            })
            .or_insert(self);
    }
}

impl ProgressRetry {
    fn warning(&self) -> UnretainedFinalSave {
        if self.marks_viewed {
            UnretainedFinalSave::Completion
        } else {
            UnretainedFinalSave::Position
        }
    }
}

#[derive(Default)]
struct WatchProgress {
    sample: Option<ProgressUpdate>,
    held_completion: Option<ProgressUpdate>,
    completed: bool,
    changed: bool,
    suspended: bool,
}

impl WatchProgress {
    fn needs_retry(&self) -> bool {
        (self.completed && self.suspended) || self.held_completion.is_some()
    }

    // Keep a replay position behind an EOF that has not reached the journal.
    fn observe(&mut self, position: &ProgressUpdate, terminal: bool) -> bool {
        if self.completed && terminal {
            return false;
        }
        self.sample = Some(position.clone());
        self.completed = terminal;
        self.changed = !terminal;
        if terminal {
            self.held_completion = Some(position.clone());
        }
        terminal || self.held_completion.is_none()
    }

    // During a switch an unsaved completion must survive until we know
    // whether to transfer its warning to the outgoing episode.
    fn apply_completion(&mut self, saved: &SaveOutcome) {
        self.suspended = saved.result.is_err();
        if !self.suspended || saved.retention == Retention::CurrentSample {
            self.held_completion = None;
        }
    }

    fn blocked_replay(&self, completion_unconfirmed: bool) -> Option<UnretainedFinalSave> {
        if self.changed && completion_unconfirmed {
            return self
                .sample
                .as_ref()
                .map(|sample| UnretainedFinalSave::from_sample(sample, self.completed));
        }
        None
    }

    fn finish_completion(&mut self, saved: &SaveOutcome, saving_suspended: bool) {
        self.apply_completion(saved);
        if saving_suspended {
            self.held_completion = None;
        }
    }
}

#[derive(Default)]
struct PendingProgress {
    outgoing: VecDeque<ProgressRetry>,
    unretained: HashMap<ProgressKey, UnretainedFinalSave>,
}

impl PendingProgress {
    fn publish(
        &self,
        warning: &AtomicBool,
        watch: &WatchProgress,
        recovery: &ProgressRecovery,
        key: &ProgressKey,
    ) {
        warning.store(
            !self.outgoing.is_empty()
                || !self.unretained.is_empty()
                || watch.held_completion.is_some()
                || watch.suspended && !recovery.recovered_after_resume(key),
            Ordering::Release,
        );
    }

    async fn queue_retry(&mut self, recovery: &ProgressRecovery, retry: ProgressRetry) {
        // A failed read leaves retention unknown. Only a confirmed absence
        // turns a retry into a warning that a fresh save can supersede.
        if matches!(recovery.has_pending_final_save(&retry.key).await, Ok(false)) {
            retry.warning().remember(&mut self.unretained, &retry.key);
        } else {
            self.outgoing.push_back(retry);
        }
    }

    fn forget_retry(&mut self, key: &ProgressKey) {
        self.outgoing.retain(|retry| retry.key != *key);
    }

    fn settle(&mut self, key: &ProgressKey, outcome: &RecoveryOutcome) {
        if outcome.settled {
            self.forget_retry(key);
            if let Ok(Some(progress)) = &outcome.result {
                self.acknowledge(key, progress, false);
            }
        }
    }

    fn acknowledge(&mut self, key: &ProgressKey, saved: &Progress, fresh: bool) {
        let completed = saved.viewed && saved.position_seconds == 0.0;
        if self
            .unretained
            .get(key)
            .is_some_and(|warning| match warning {
                UnretainedFinalSave::Position => fresh,
                UnretainedFinalSave::Completion => completed,
            })
        {
            self.unretained.remove(key);
        }
    }

    // A recovered record may predate a position that could not be journaled.
    // A fresh position can supersede it, including once safely in the journal.
    async fn save(
        &mut self,
        recovery: &mut ProgressRecovery,
        playback: &FilePlayback,
        credential: Option<&str>,
        sample: ProgressUpdate,
        terminal: bool,
        may_submit: impl Fn() -> bool,
    ) -> SaveOutcome {
        let outcome = recovery
            .save(
                &playback.key,
                &playback.torrent_id,
                credential,
                sample,
                terminal,
                may_submit,
            )
            .await;
        match &outcome.result {
            Ok(progress) => self.acknowledge(&playback.key, progress, true),
            Err(_)
                if outcome.retention == Retention::CurrentSample
                    && self.unretained.get(&playback.key)
                        == Some(&UnretainedFinalSave::Position) =>
            {
                self.unretained.remove(&playback.key);
            }
            Err(_) => {}
        }
        outcome
    }
}

#[derive(Deserialize)]
struct Event {
    event: EventType,
    position: Option<f64>,
    duration: Option<f64>,
    direction: Option<Direction>,
    #[serde(default)]
    sequence: u64,
    completed: Option<bool>,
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

    fn closing_sample(&self, already_completed: bool) -> Option<(ProgressUpdate, bool)> {
        let completed = match self.event {
            EventType::Position => false,
            EventType::Completed => true,
            EventType::Closed => self.completed.unwrap_or(already_completed),
            _ => return None,
        };
        if already_completed && completed {
            return None;
        }
        let mut sample = self.sample()?;
        if completed {
            sample.position_seconds = sample.duration_seconds;
        }
        Some((sample, completed))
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
pub(crate) struct EpisodeOrder(Vec<EpisodeFile>);

struct EpisodeFile {
    number: (i32, i32),
    id: String,
    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    size_bytes: i64,
}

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
                        .then_some(EpisodeFile {
                            number: (episode.season, episode.number),
                            id: file.id,
                            #[cfg(any(
                                feature = "service-player",
                                all(feature = "engine", target_os = "macos")
                            ))]
                            size_bytes: file.size_bytes,
                        })
                }));
                next = page.links.next;
            }
            Ok(Self::from_numbered(numbered))
        })
        .await?
    }

    fn from_numbered(mut numbered: Vec<EpisodeFile>) -> Self {
        // Stable sort uses metadata order to break ties, just like the built-in player.
        numbered.sort_by_key(|file| file.number);
        Self(numbered)
    }

    fn adjacent(&self, file: &str, direction: Direction) -> Option<&EpisodeFile> {
        let index = self.0.iter().position(|episode| episode.id == file)?;
        let adjacent = match direction {
            Direction::Previous => index.checked_sub(1)?,
            Direction::Next => index + 1,
        };
        self.0.get(adjacent)
    }

    fn buttons(&self, file: &str) -> Option<EpisodeButtons> {
        let index = self.0.iter().position(|episode| episode.id == file)?;
        let (season, number) = self.0[index].number;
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

pub(crate) struct Companion<W = ChildStdin> {
    child: Child,
    input: Option<W>,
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
        command
            .env(
                "TORRPLAY_TITLE_BAR_THEME",
                crate::linux_title_bar::player_title_bar_theme(),
            )
            .env(
                "TORRPLAY_DESKTOP_EDITION",
                if cfg!(feature = "client") {
                    "client"
                } else {
                    "application"
                },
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

    #[cfg(all(test, unix))]
    pub(crate) fn map_input<W>(self, wrap: impl FnOnce(ChildStdin) -> W) -> Companion<W> {
        Companion {
            child: self.child,
            input: self.input.map(wrap),
            events: self.events,
        }
    }
}

impl<W: tokio::io::AsyncWrite + Unpin> Companion<W> {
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
        let sample = first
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
        let mut watch = WatchProgress {
            sample,
            suspended: unconfirmed.load(Ordering::Acquire),
            ..WatchProgress::default()
        };
        let mut player_closed = false;
        let mut pending = PendingProgress {
            outgoing: recovery
                .remote_retries(&playback.key.profile_id)
                .await
                .unwrap_or_default(),
            ..PendingProgress::default()
        };
        let mut next_retry = if pending.outgoing.is_empty() {
            next_save
        } else {
            Instant::now()
        };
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
                        if watch.needs_retry() || !pending.outgoing.is_empty() =>
                    {
                        // At EOF the player stops sending samples. A switch can
                        // also leave a journal entry behind for the outgoing file.
                        if watch.needs_retry()
                            && !recovery.recovered_after_resume(&playback.key)
                        {
                            let retained = recovery.has_pending_final_save(&playback.key).await;
                            let held = if matches!(retained, Ok(false)) {
                                watch.held_completion.clone()
                            } else {
                                None
                            };
                            let outcome = if let Some(completion) = held {
                                let saved = pending.save(recovery, &playback, credential, completion, true, may_finish).await;
                                watch.finish_completion(&saved, recovery.saving_suspended(&playback.key));
                                RecoveryOutcome { settled: saved.result.is_ok(), result: saved.result.map(Some) }
                            } else {
                                recovery
                                    .recover_final_save(&playback.key, &playback.torrent_id, credential, playing)
                                    .await
                            };
                            watch.suspended = watch.held_completion.is_some() || outcome.result.is_err();
                            pending.settle(&playback.key, &outcome);
                        }
                        if *action.borrow() == SessionAction::Play
                            && let Some(retry) = pending.outgoing.pop_front()
                        {
                            let active = retry.key == playback.key && retry.torrent_id == playback.torrent_id;
                            let RecoveryOutcome { result: recovered, settled } = if active {
                                recovery
                                    .recover_final_save(&retry.key, &retry.torrent_id, credential, playing)
                                    .await
                            } else {
                                recovery
                                    .recover_outgoing(&retry.key, &retry.torrent_id, credential, playing)
                                    .await
                            };
                            if active {
                                // Settling an older record leaves a newer EOF in memory.
                                watch.suspended = recovered.is_err() || watch.held_completion.is_some();
                            }
                            match recovered {
                                Ok(Some(progress)) => {
                                    pending.acknowledge(&retry.key, &progress, false);
                                }
                                Err(_) if !settled && !recovery.conflict_reported(&retry.key) => {
                                    pending.queue_retry(recovery, retry).await;
                                }
                                _ => {}
                            }
                        }
                        next_retry = Instant::now() + SAVE_INTERVAL;
                        pending.publish(&unconfirmed, &watch, recovery, &playback.key);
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
                                start_at: if watch.completed {
                                    0.0
                                } else {
                                    watch.sample.as_ref().map_or(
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
                    let Some(episode) = event.direction.and_then(|direction| {
                        navigation.order.adjacent(&playback.key.file_id, direction)
                    }) else {
                        self.send(b"r").await?;
                        continue;
                    };
                    let mut incoming = playback.clone();
                    incoming.key.file_id.clone_from(&episode.id);
                    if let Some(position) = event.sample()
                        && (!watch.completed || !event.completed.unwrap_or(false))
                    {
                        watch.sample = Some(position);
                        watch.changed = true;
                        watch.completed = event.completed.unwrap_or(false);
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
                    if watch.suspended && *action.borrow() == SessionAction::Play
                        && !recovery.recovered_after_resume(&playback.key)
                    {
                        let retained = recovery
                            .has_pending_final_save(&playback.key)
                            .await
                            .unwrap_or(false);
                        if !watch.completed || watch.changed || retained {
                            let outcome = recovery
                                .recover_watch(&playback.key, &playback.torrent_id, credential, playing)
                                .await;
                            watch.suspended = outcome.result.is_err();
                            pending.settle(&playback.key, &outcome);
                        }
                        pending.publish(&unconfirmed, &watch, recovery, &playback.key);
                    }
                    let mut completion_unconfirmed = false;
                    if *action.borrow() == SessionAction::Play
                        && !recovery.recovered_after_resume(&playback.key)
                        && let Some(completion) = watch.held_completion.clone()
                    {
                        let saved = pending.save(recovery, &playback, credential, completion, true, may_finish)
                            .await;
                        watch.apply_completion(&saved);
                        completion_unconfirmed = watch.suspended;
                    }
                    let mut blocked_final = watch.blocked_replay(completion_unconfirmed);
                    if watch.changed
                        && recovery.recovered_after_resume(&playback.key)
                        && let Some(sample) = watch.sample.as_ref()
                    {
                        blocked_final = UnretainedFinalSave::from_suspended_visit(
                            sample, watch.completed, playback.start_at,
                        );
                    } else if watch.changed
                        && !completion_unconfirmed
                        && !recovery.recovered_after_resume(&playback.key)
                        && *action.borrow() == SessionAction::Play
                        && let Some(sample) = watch.sample.clone()
                    {
                        let warning = UnretainedFinalSave::from_sample(&sample, watch.completed);
                        let saved = pending.save(recovery, &playback, credential, sample, true, may_finish).await;
                        watch.suspended = saved.result.is_err();
                        if saved.result.is_ok() {
                            pending.forget_retry(&playback.key);
                        }
                        if watch.suspended && saved.retention == Retention::OlderSample
                            && !recovery.conflict_reported(&playback.key)
                        {
                            blocked_final = Some(warning);
                        } else {
                            watch.changed = false;
                        }
                        pending.publish(&unconfirmed, &watch, recovery, &playback.key);
                    }
                    if *action.borrow() != SessionAction::Play {
                        break;
                    }
                    // Recovery can be persisting a journal entry on a blocking worker.
                    let pending_final_save = pending.outgoing
                        .iter()
                        .find(|retry| retry.key == incoming.key);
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
                    let retained_before = if pending_final_save.is_some() {
                        recovery.has_pending_final_save(&incoming.key).await.ok()
                    } else {
                        None
                    };
                    let unretained_final_save = pending_final_save
                        .filter(|_| retained_before == Some(false))
                        .map(ProgressRetry::warning);
                    let expects_final_save = pending_final_save.is_some() && unretained_final_save.is_none();
                    let (handoff, outcome) = recovery
                        .prepare_episode(
                            &incoming.key, &incoming.torrent_id, credential, expects_final_save,
                            playing,
                        )
                        .await;
                    if outcome.settled {
                        pending.settle(&incoming.key, &outcome);
                        pending.publish(&unconfirmed, &watch, handoff.recovery(), &playback.key);
                    }
                    let progress = match outcome.result {
                        Ok(recovered) => recovered,
                        Err(error) => {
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
                    let next_suspended = handoff.recovery().resume_unconfirmed(&incoming.key);
                    if !playing() {
                        break;
                    }
                    let start_at = progress.as_ref()
                        .map_or(0.0, |progress| progress.position_seconds);
                    incoming.start_at = Some(start_at);
                    let mut url = match prepared_media {
                        Some(url) => url,
                        None => {
                            #[cfg(any(feature = "service-player", all(feature = "engine", target_os = "macos")))]
                            {
                                let offset = progress.as_ref().and_then(|progress| {
                                    crate::remote::playback::resume_offset(
                                        progress.position_seconds, progress.duration_seconds, episode.size_bytes
                                    )
                                });
                                let prepared = tokio::select! {
                                    biased;
                                    _ = action.changed() => break,
                                    exited = self.child.wait() => {
                                        exited?;
                                        // Read any closing sample from the outgoing sequence.
                                        continue;
                                    },
                                    result = crate::remote::playback::episode_media(handoff.recovery(), &navigation.origin, &incoming, offset, None) => result,
                                };
                                match prepared {
                                    Ok(url) => url,
                                    Err(_) => {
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
                        break;
                    }
                    let load = LoadEpisode {
                        url: url.as_str(),
                        start_at,
                        sequence: sequence + 1,
                        buttons: navigation.order.buttons(&episode.id),
                        title: url.title(),
                    };
                    // Once the load is sent, commit the new sequence before reading
                    // close or progress events. A half-sent command cannot retarget saves.
                    self.send_command(b'l', &load).await?;
                    handoff.commit();

                    sequence = load.sequence;
                    if let Some(warning) = blocked_final {
                        warning.remember(&mut pending.unretained, &playback.key);
                    }
                    if watch.held_completion.is_some() && !recovery.conflict_reported(&playback.key) {
                        // An older retained position can settle after the switch.
                        // It cannot account for a newer completion still in memory.
                        UnretainedFinalSave::Completion.remember(&mut pending.unretained, &playback.key);
                    }
                    let retry = (watch.suspended && !recovery.skip_final_save(&playback.key)
                        && !pending.outgoing.iter().any(|retry| retry.key == playback.key))
                        .then(|| ProgressRetry {
                            key: playback.key.clone(),
                            torrent_id: playback.torrent_id.clone(),
                            marks_viewed: watch.completed || completion_unconfirmed || watch.sample.as_ref().is_some_and(marks_viewed),
                        });
                    watch = WatchProgress { suspended: next_suspended, ..Default::default() };
                    if let Some(warning) = unretained_final_save {
                        // A newer position supersedes a lost position. A lost
                        // completion still needs a confirmed viewed state at the start.
                        warning.remember(&mut pending.unretained, &incoming.key);
                    }
                    if !watch.suspended || !expects_final_save || recovery.conflict_reported(&incoming.key) {
                        pending.forget_retry(&incoming.key);
                    }
                    url.dispatched();
                    outgoing_media = Some(std::mem::replace(&mut media, url));
                    playback = incoming;
                    navigation
                        .current
                        .send_replace(playback.key.file_id.clone());
                    if let Some(retry) = retry {
                        pending.queue_retry(recovery, retry).await;
                    }
                    pending.publish(&unconfirmed, &watch, recovery, &playback.key);
                    next_save = Instant::now() + SAVE_INTERVAL;
                    continue;
                }
                if event.event == EventType::Closed {
                    if let Some((position, is_complete)) = event.closing_sample(watch.completed) {
                        watch.sample = Some(position);
                        watch.completed = is_complete;
                        watch.changed = true;
                    }
                    player_closed = true;
                    break;
                }
                let Some(position) = event.sample() else {
                    continue;
                };
                let terminal = event.event == EventType::Completed;
                if !watch.observe(&position, terminal) {
                    continue;
                }
                if recovery.recovered_after_resume(&playback.key) {
                    if watch.held_completion.is_some() {
                        unconfirmed.store(true, Ordering::Release);
                    }
                    continue;
                }
                if terminal || Instant::now() >= next_save {
                    let mut older_final_pending = false;
                    if watch.suspended {
                        let retained = recovery
                            .has_pending_final_save(&playback.key)
                            .await
                            .unwrap_or(false);
                        // Once EOF is available, preserve it before probing the
                        // server unless an older journal entry needs settling.
                        if !terminal || retained {
                            let outcome = recovery
                                .recover_watch(&playback.key, &playback.torrent_id, credential, playing)
                                .await;
                            watch.suspended = outcome.result.is_err();
                            older_final_pending = retained && !outcome.settled && watch.suspended;
                            pending.settle(&playback.key, &outcome);
                        }
                    }
                    if !recovery.recovered_after_resume(&playback.key)
                        && ((terminal && may_finish() && !older_final_pending)
                            || (!terminal && !watch.suspended && playing()))
                    {
                        let saved = pending.save(
                            recovery, &playback, credential, position, terminal,
                            || if terminal { may_finish() } else { playing() },
                        ).await;
                        if saved.result.is_ok() {
                            pending.forget_retry(&playback.key);
                        }
                        if terminal {
                            watch.finish_completion(&saved, recovery.saving_suspended(&playback.key));
                        } else {
                            watch.suspended = saved.result.is_err();
                            watch.changed = watch.suspended;
                        }
                    }
                    next_save = Instant::now() + SAVE_INTERVAL;
                    pending.publish(&unconfirmed, &watch, recovery, &playback.key);
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let mut drained_completion = watch.held_completion.take();
        if *action.borrow() == SessionAction::Finish {
            drop(self.input.take());
            let _ = timeout(CLOSE_TIMEOUT, async {
                while let Some(event) = self.next().await? {
                    if event.sequence != sequence {
                        continue;
                    }
                    if let Some((position, is_complete)) = event.closing_sample(watch.completed) {
                        if is_complete {
                            drained_completion = Some(position.clone());
                        }
                        watch.sample = Some(position);
                        watch.completed = is_complete;
                        watch.changed = true;
                    }
                    if event.event == EventType::Closed {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await;
        }
        // Journal an available close sample before waiting on recovery or reaping.
        // An older pending final save still needs to settle before it can be replaced.
        if (player_closed || *action.borrow() == SessionAction::Finish)
            && watch.suspended
            && may_finish()
            && !recovery.skip_final_save(&playback.key)
            && ((!watch.changed && drained_completion.is_none())
                || recovery
                    .has_pending_final_save(&playback.key)
                    .await
                    .unwrap_or(false))
        {
            let RecoveryOutcome {
                result: recovered,
                settled,
            } = if watch.completed && !watch.changed {
                recovery
                    .recover_final_save(&playback.key, &playback.torrent_id, credential, may_finish)
                    .await
            } else {
                recovery
                    .recover_watch(&playback.key, &playback.torrent_id, credential, may_finish)
                    .await
            };
            watch.suspended = recovered.is_err();
            if settled {
                pending.forget_retry(&playback.key);
            }
            if let Ok(Some(progress)) = recovered {
                pending.acknowledge(&playback.key, &progress, false);
            }
        }
        let mut unretained_final = recovery.recovered_after_resume(&playback.key)
            && may_finish()
            && (drained_completion.is_some()
                || watch.changed
                    && watch.sample.as_ref().is_some_and(|sample| {
                        UnretainedFinalSave::from_suspended_visit(
                            sample,
                            watch.completed,
                            playback.start_at,
                        )
                        .is_some()
                    }));
        // A replay can follow EOF while a network write is in flight. Commit
        // the completion first so the replay inherits its viewed state.
        if !recovery.skip_final_save(&playback.key)
            && may_finish()
            && let Some(completion) = drained_completion
        {
            let saved = pending
                .save(
                    recovery, &playback, credential, completion, true, may_finish,
                )
                .await;
            watch.suspended = saved.result.is_err();

            // A retained completion does not cover a newer replay position.
            unretained_final |= watch.suspended
                && (saved.retention != Retention::CurrentSample
                    || (watch.changed && !watch.completed));
            if watch.suspended || watch.completed {
                // Preserve a completion before writing replay progress.
                watch.changed = false;
            }
        }
        // A process failure does not invalidate an admitted sample. Settle
        // the final save before returning the playback outcome.
        let final_save = if *action.borrow() != SessionAction::Cancel
            && watch.changed
            && !recovery.skip_final_save(&playback.key)
            && let Some(sample) = watch.sample
        {
            let saved = pending
                .save(recovery, &playback, credential, sample, true, may_finish)
                .await;
            unretained_final |=
                saved.result.is_err() && saved.retention != Retention::CurrentSample;
            Some(saved.result)
        } else {
            None
        };
        // A conflict already explained to the user still blocks writes for its
        // file. It does not make playback fail or leave a save unconfirmed.
        unretained_final &= !recovery.conflict_reported(&playback.key);
        let lost_sample = unretained_final
            || pending
                .unretained
                .keys()
                .any(|key| !recovery.conflict_reported(key));
        recovery.record_native_close(&playback.key.profile_id, lost_sample);
        let current_unconfirmed = unretained_final
            || !recovery.skip_final_save(&playback.key)
                && final_save.as_ref().map_or(watch.suspended, Result::is_err);
        unconfirmed.store(
            current_unconfirmed
                || lost_sample
                || pending
                    .outgoing
                    .iter()
                    .any(|retry| !recovery.conflict_reported(&retry.key)),
            Ordering::Release,
        );
        self.reap().await?;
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
    fn replay_waits_for_the_held_completion_and_preserves_its_own_position() {
        let mut watch = WatchProgress::default();
        let mut sample = ProgressUpdate {
            position_seconds: 100.0,
            duration_seconds: 100.0,
            viewed: false,
        };
        assert!(watch.observe(&sample, true));
        assert!(!watch.observe(&sample, true));
        sample.position_seconds = 15.0;
        assert!(!watch.observe(&sample, false));
        assert_eq!(
            watch.held_completion.as_ref().unwrap().position_seconds,
            100.0
        );
        assert_eq!(watch.sample.as_ref().unwrap().position_seconds, 15.0);
        assert!(watch.changed);
        assert!(watch.needs_retry());
    }

    #[tokio::test]
    async fn outgoing_retries_stop_when_the_journal_confirms_the_sample_is_missing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:0/".parse()?, directory.path())?;
        let key = ProgressKey {
            profile_id: "profile".into(),
            info_hash: "a".repeat(40),
            file_id: "episode".into(),
        };
        let journal = directory.path().join("player-progress.json");
        for marks_viewed in [false, true] {
            let mut pending = PendingProgress::default();
            std::fs::write(&journal, b"unreadable")?;
            pending
                .queue_retry(
                    &recovery,
                    ProgressRetry {
                        key: key.clone(),
                        torrent_id: "torrent".into(),
                        marks_viewed,
                    },
                )
                .await;
            let retry = pending
                .outgoing
                .pop_front()
                .context("an unreadable journal needs another attempt")?;
            std::fs::remove_file(&journal)?;
            pending.queue_retry(&recovery, retry).await;
            assert!(pending.outgoing.is_empty());
            let expected = if marks_viewed {
                UnretainedFinalSave::Completion
            } else {
                UnretainedFinalSave::Position
            };
            assert_eq!(pending.unretained.get(&key), Some(&expected));
        }
        Ok(())
    }

    #[test]
    fn journaling_a_held_completion_does_not_cover_a_later_replay() {
        let mut watch = WatchProgress::default();
        let mut sample = ProgressUpdate {
            position_seconds: 100.0,
            duration_seconds: 100.0,
            viewed: false,
        };
        watch.observe(&sample, true);
        watch.apply_completion(&SaveOutcome {
            result: Err(anyhow::anyhow!("disk full")),
            retention: Retention::NotRetained,
        });
        sample.position_seconds = 23.0;
        assert!(!watch.observe(&sample, false));
        watch.apply_completion(&SaveOutcome {
            result: Err(anyhow::anyhow!("offline")),
            retention: Retention::CurrentSample,
        });
        assert!(watch.held_completion.is_none());
        assert_eq!(
            watch.blocked_replay(watch.suspended),
            Some(UnretainedFinalSave::Position)
        );
    }

    #[test]
    fn switching_preserves_a_blocked_completion_until_the_warning_can_transfer() {
        for retention in [
            Retention::NotRetained,
            Retention::OlderSample,
            Retention::CurrentSample,
        ] {
            let mut watch = WatchProgress::default();
            let sample = ProgressUpdate {
                position_seconds: 100.0,
                duration_seconds: 100.0,
                viewed: false,
            };
            let failed = SaveOutcome {
                result: Err(anyhow::anyhow!("unconfirmed")),
                retention,
            };
            watch.observe(&sample, true);
            watch.apply_completion(&failed);
            assert!(watch.suspended);
            assert_eq!(
                watch.held_completion.is_some(),
                retention != Retention::CurrentSample
            );
            watch.finish_completion(&failed, true);
            assert!(watch.held_completion.is_none());
        }
    }

    #[test]
    fn a_new_position_clears_an_old_position_warning_but_a_completion_needs_a_reset() -> Result<()>
    {
        let key = ProgressKey {
            profile_id: "profile".into(),
            info_hash: "a".repeat(40),
            file_id: "episode".into(),
        };
        let mut saved: Progress = serde_json::from_value(serde_json::json!({
            "position_seconds": 31.0, "duration_seconds": 100.0, "completion_ratio": 0.31,
            "viewed": true, "viewed_at": null, "updated_at": "2026-01-01T00:00:00Z",
            "file_id": "episode",
            "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"},
        }))?;
        let mut pending = PendingProgress::default();
        UnretainedFinalSave::Position.remember(&mut pending.unretained, &key);
        pending.acknowledge(&key, &saved, false);
        assert!(
            pending.unretained.contains_key(&key),
            "an older recovery does not cover a new position"
        );
        pending.acknowledge(&key, &saved, true);
        assert!(pending.unretained.is_empty());

        UnretainedFinalSave::Completion.remember(&mut pending.unretained, &key);
        UnretainedFinalSave::Position.remember(&mut pending.unretained, &key);
        pending.acknowledge(&key, &saved, true);
        assert!(pending.unretained.contains_key(&key));
        saved.position_seconds = 0.0;
        pending.acknowledge(&key, &saved, false);
        assert!(pending.unretained.is_empty());
        Ok(())
    }

    #[test]
    fn a_suspended_visit_warns_only_for_new_progress_and_keeps_the_viewed_threshold() {
        for (position, completed, expected) in [
            (17.0004, false, None),
            (61.0, false, Some(UnretainedFinalSave::Position)),
            (95.0, false, Some(UnretainedFinalSave::Completion)),
            (17.0, true, Some(UnretainedFinalSave::Completion)),
        ] {
            let sample = ProgressUpdate {
                position_seconds: position,
                duration_seconds: 100.0,
                viewed: true,
            };
            assert_eq!(
                UnretainedFinalSave::from_suspended_visit(&sample, completed, Some(17.0)),
                expected,
                "incorrect warning at {position} seconds with completed={completed}"
            );
        }
    }

    #[test]
    fn closing_a_replay_uses_its_position_even_when_the_shell_last_saw_eof() {
        let replay_close: Event = serde_json::from_str(
            r#"{"event":"closed","position":31,"duration":100,"completed":false}"#,
        )
        .unwrap();
        let (progress, completed) = replay_close.closing_sample(true).unwrap();
        assert_eq!(progress.position_seconds, 31.0);
        assert!(!completed);

        let eof_close: Event = serde_json::from_str(
            r#"{"event":"closed","position":89,"duration":100,"completed":true}"#,
        )
        .unwrap();
        assert!(eof_close.closing_sample(true).is_none());
        let (progress, completed) = eof_close.closing_sample(false).unwrap();
        assert_eq!(progress.position_seconds, 100.0);
        assert!(completed);
    }

    #[test]
    fn episode_order_breaks_ties_in_metadata_order_and_crosses_seasons() {
        let file = |number, id: &str| EpisodeFile {
            number,
            id: id.to_owned(),
            #[cfg(any(
                feature = "service-player",
                all(feature = "engine", target_os = "macos")
            ))]
            size_bytes: 1000,
        };
        let episodes = EpisodeOrder::from_numbered(vec![
            file((2, 1), "second-season"),
            file((1, 2), "first-copy"),
            file((1, 1), "premiere"),
            file((1, 2), "second-copy"),
        ]);
        let adjacent = |id, direction| {
            episodes
                .adjacent(id, direction)
                .map(|file| file.id.as_str())
        };
        assert_eq!(adjacent("premiere", Direction::Previous), None);
        assert_eq!(adjacent("premiere", Direction::Next), Some("first-copy"));
        assert_eq!(adjacent("first-copy", Direction::Next), Some("second-copy"));
        assert_eq!(
            adjacent("second-copy", Direction::Next),
            Some("second-season")
        );
        assert_eq!(
            adjacent("second-season", Direction::Previous),
            Some("second-copy")
        );
        assert_eq!(adjacent("second-season", Direction::Next), None);
        assert_eq!(adjacent("trailer", Direction::Next), None);
        assert_eq!(episodes.buttons("trailer"), None);
        let only = EpisodeOrder::from_numbered(vec![file((1, 1), "premiere")]);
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
