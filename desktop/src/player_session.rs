// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use torrplay_api::{ProgressUpdate, TorrentFilePage};

use crate::player_choice::playback_url;
use crate::progress_recovery::{NativeMediaUrl, ProgressAuthority, ProgressKey, ProgressRecovery};

const START_TIMEOUT: Duration = Duration::from_secs(12);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const SAVE_INTERVAL: Duration = Duration::from_secs(10);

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
        crate::progress_recovery::valid_sample(position, duration).then_some(ProgressUpdate {
            duration_seconds: duration,
            position_seconds: position,
            viewed: false,
        })
    }
}

async fn next_event(
    events: &mut Lines<impl tokio::io::AsyncBufRead + Unpin>,
) -> Result<Option<Event>> {
    events
        .next_line()
        .await?
        .map(|line| serde_json::from_str(&line).context("reading the player's playback event"))
        .transpose()
}

// Keep the last valid sample even if the player fails to close in time.
// Only a Position event after EOF distinguishes a replay from a reset.
#[derive(Default)]
struct ClosingSamples {
    completed: bool,
    replay: bool,
    completion: Option<ProgressUpdate>,
    latest: Option<ProgressUpdate>,
}

impl ClosingSamples {
    async fn drain(
        &mut self,
        sequence: u64,
        mut deferred: Option<Result<Option<Event>>>,
        events: &mut Lines<impl tokio::io::AsyncBufRead + Unpin>,
    ) -> Result<()> {
        loop {
            let event = match deferred.take() {
                Some(event) => event?,
                None => next_event(events).await?,
            };
            let Some(event) = event else { return Ok(()) };
            if event.sequence != sequence {
                continue;
            }
            match event.event {
                EventType::Completed => {
                    if let Some(sample) = event.sample() {
                        self.completion = Some(sample);
                        self.completed = true;
                        self.latest = None;
                        self.replay = false;
                    }
                }
                EventType::Position => {
                    if let Some(sample) = event.sample() {
                        self.replay |= self.completed;
                        self.completed = false;
                        self.latest = Some(sample);
                    }
                }
                EventType::Closed => {
                    if !self.completed
                        && let Some(sample) = event.sample()
                    {
                        self.latest = Some(sample);
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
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
            while let Some(link) = next {
                let page: TorrentFilePage = recovery
                    .server_request(Method::GET, &link, playback.credential.as_deref())
                    .await?
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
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

pub(crate) enum SessionRequest {
    Focus,
    Promoted(String, String, oneshot::Sender<Result<()>>),
}

pub(crate) struct SessionControl {
    pub action: watch::Receiver<SessionAction>,
    pub requests: mpsc::Receiver<SessionRequest>,
    pub ready: oneshot::Sender<Result<()>>,
    pub unconfirmed: Arc<AtomicBool>,
    pub stopped: Arc<AtomicBool>,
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
        if timeout(CLOSE_TIMEOUT, self.child.wait()).await.is_err() {
            self.child.kill().await?;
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

    /// Calls `ready` after the first playback sample or when recovery is available.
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
            mut requests,
            ready,
            unconfirmed,
            stopped,
            authority,
        } = control;
        let first = tokio::select! {
            biased;
            _ = action.changed() => None,
            event = timeout(START_TIMEOUT, next_event(&mut self.events)) => event.ok().and_then(Result::ok).flatten(),
        };
        let lifecycle = action.clone();
        let playing = || *lifecycle.borrow() == SessionAction::Play && authority.admits_write();
        let first = first.filter(|event| event.sequence == 0);
        let mut sample = first
            .as_ref()
            .filter(|event| event.event == EventType::Position)
            .and_then(Event::sample);
        let mut recovery_offer = None;
        if first.is_some_and(|event| event.event == EventType::Failed) {
            recovery_offer = self
                .offer_recovery(recovery, &playback, &navigation, playing)
                .await?;
        }
        if sample.is_none() && recovery_offer.is_none() {
            self.reap().await?;
            let _ = ready.send(Err(anyhow::anyhow!("TorrPlayer did not start")));
            return Ok(());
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
        let mut next_retry = next_save;
        let mut completed = false;
        let mut suspended = unconfirmed.load(Ordering::Acquire);
        let mut changed = false;
        let mut outgoing_unconfirmed = VecDeque::new();
        // A superseded checkpoint leaves the journal immediately. Keep
        // its notice visible until the desktop can collect the failure.
        let profile_id = playback.key.profile_id.clone();
        let publish_status = |recovery: &ProgressRecovery, key: &ProgressKey, pending: bool| {
            stopped.store(!recovery.can_save(key), Ordering::Release);
            unconfirmed.store(
                pending || recovery.has_failure(&profile_id),
                Ordering::Release,
            );
        };
        publish_status(recovery, &playback.key, suspended);
        // Keep the outgoing address valid until the player reports on its new
        // sequence. Unsent or rejected handoffs only drop their staged address.
        let mut outgoing_media = None;
        // A save already in preparation may settle during a graceful close.
        // An identity change still prevents it from proceeding to submission.
        let may_finish =
            || *lifecycle.borrow() != SessionAction::Cancel && authority.admits_write();
        let mut deferred: Option<Result<Option<Event>>> = None;
        let result = async {
            if let Some(buttons) = buttons {
                self.send_command(b'b', buttons).await?;
            }
            while *action.borrow() == SessionAction::Play {
                let event = tokio::select! {
                    biased;
                    _ = std::future::ready(()), if deferred.is_some() => deferred.take().context("missing deferred event")??,
                    _ = action.changed() => break,
                    Some(request) = requests.recv() => {
                        match request {
                            SessionRequest::Focus => self.send(b"f").await?,
                            SessionRequest::Promoted(id, hash, reply) => {
                                let _ = reply.send(recovery.promoted(&id,&hash).await);
                            }
                        }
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
                                outgoing_unconfirmed.retain(|key| key != &playback.key);
                            }
                        }
                        if *action.borrow() == SessionAction::Play
                            && let Some(key) = outgoing_unconfirmed.pop_front()
                            && recovery.recover_outgoing(&key, &playback.torrent_id, credential, playing).await.is_err()
                        {
                            outgoing_unconfirmed.push_back(key);
                        }
                        next_retry = Instant::now() + SAVE_INTERVAL;
                        publish_status(recovery, &playback.key, !outgoing_unconfirmed.is_empty() || suspended);
                        continue;
                    }
                    event = next_event(&mut self.events) => event?,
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
                    // Persist the outgoing position before requesting a playback
                    // token for the incoming episode, which can stall or fail.
                    let had_sample = changed;
                    if changed
                        && *action.borrow() == SessionAction::Play
                        && let Some(sample) = sample.clone()
                    {
                        suspended = recovery
                            .save(
                                &playback.key,
                                credential,
                                sample,
                                true,
                                may_finish,
                            )
                            .await
                            .is_err();
                        if !suspended {
                            outgoing_unconfirmed.retain(|key| key != &playback.key);
                        }
                        changed = false;
                        publish_status(recovery, &playback.key, !outgoing_unconfirmed.is_empty() || suspended);
                    }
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
                    if suspended && !had_sample && *action.borrow() == SessionAction::Play {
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
                            outgoing_unconfirmed.retain(|key| key != &playback.key);
                        }
                        publish_status(recovery, &playback.key, !outgoing_unconfirmed.is_empty() || suspended);
                    }
                    if *action.borrow() != SessionAction::Play {
                        break;
                    }
                    // Keep retrying only actual journal entries. A stale
                    // completion revokes this writer but leaves no pending save.
                    let retry_outgoing = suspended && recovery.has_pending(&playback.key).await.unwrap_or(true);
                    let recovered = match recovery
                        .recover_for_handoff(&incoming.key, &incoming.torrent_id, credential, playing)
                        .await
                    {
                        Ok(recovered) => recovered,
                        Err(error) => {
                            tracing::warn!(%error, "could not verify the local service for the next file");
                            if !playing() {
                                break;
                            }
                            self.send(b"r").await?;
                            continue;
                        }
                    };
                    if retry_outgoing && !outgoing_unconfirmed.contains(&playback.key) {
                        outgoing_unconfirmed.push_back(playback.key.clone());
                    }
                    suspended = !recovery.can_save(&incoming.key);
                    if !suspended {
                        outgoing_unconfirmed.retain(|key| key != &incoming.key);
                    }
                    publish_status(recovery, &incoming.key, !outgoing_unconfirmed.is_empty() || suspended);
                    if *action.borrow() != SessionAction::Play {
                        break;
                    }
                    let start_at = recovered
                        .ok()
                        .flatten()
                        .map_or(0.0, |progress| progress.position_seconds);
                    incoming.start_at = Some(start_at);
                    let load = LoadEpisode {
                        url: url.as_str(),
                        start_at,
                        sequence: sequence + 1,
                        buttons: navigation.order.buttons(file_id),
                    };
                    tokio::select! {
                        biased;
                        _ = action.changed() => break,
                        sent = self.send_command(b'l', &load) => sent?,
                    }
                    sequence = load.sequence;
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
                let Some(position) = event.sample() else {
                    continue;
                };
                if event.event == EventType::Closed {
                    if !completed {
                        sample = Some(position);
                        changed = true;
                    }
                    break;
                }
                let terminal = event.event == EventType::Completed;
                if completed && terminal {
                    continue;
                }
                if completed && !terminal {
                    recovery.replay_started();
                }
                sample = Some(position.clone());
                completed = terminal;
                changed = true;
                if terminal || Instant::now() >= next_save {
                    // Keep reading while a periodic request waits. A close, EOF or
                    // switch takes priority over waiting for the HTTP reply.
                    let (interrupt, signal) = watch::channel(());
                    recovery.interrupt_on((!terminal).then_some(signal));
                    changed = false;
                    suspended = {
                        let save = recovery.save(
                            &playback.key, credential, position,
                            terminal, may_finish,
                        );
                        tokio::pin!(save);
                        loop {
                            tokio::select! {
                                biased;
                                result = &mut save => break result.is_err(),
                                _ = action.changed(), if !terminal => {
                                    interrupt.send_replace(());
                                    break save.await.is_err();
                                }
                                incoming = next_event(&mut self.events), if !terminal => {
                                    match incoming {
                                        Ok(Some(event)) if event.sequence != sequence => continue,
                                        Ok(Some(event)) if event.event == EventType::Position => {
                                            if let Some(position) = event.sample() {
                                                sample = Some(position);
                                                changed = true;
                                            }
                                        }
                                        event => {
                                            interrupt.send_replace(());
                                            let failed = save.await.is_err();
                                            deferred = Some(event);
                                            break failed;
                                        }
                                    }
                                }
                            }
                        }
                    };
                    recovery.interrupt_on(None);
                    if !suspended {
                        outgoing_unconfirmed.retain(|key| key != &playback.key);
                    }
                    next_save = Instant::now() + SAVE_INTERVAL;
                    publish_status(recovery, &playback.key, !outgoing_unconfirmed.is_empty() || suspended);
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let mut closing = ClosingSamples {
            completed,
            ..Default::default()
        };
        if *action.borrow() == SessionAction::Finish {
            drop(self.input.take());
            let _ = timeout(
                CLOSE_TIMEOUT,
                closing.drain(sequence, deferred, &mut self.events),
            )
            .await;
            if let Some(position) = closing.latest.or_else(|| closing.completion.take()) {
                sample = Some(position);
                changed = true;
            }
        }
        recovery.interrupt_on(None);
        if *action.borrow() != SessionAction::Cancel
            && changed
            && let Some(sample) = sample
        {
            let save = async {
                if let Some(eof) = closing.completion {
                    recovery
                        .retain_viewed(&playback.key, eof, &may_finish)
                        .await?;
                }
                if closing.replay {
                    recovery.replay_started();
                }
                recovery
                    .save(&playback.key, credential, sample, true, may_finish)
                    .await
            };
            let (result, reaped) = tokio::join!(save, self.reap());
            reaped?;
            publish_status(
                recovery,
                &playback.key,
                !outgoing_unconfirmed.is_empty() || result.is_err(),
            );
            result?;
            suspended = false;
        } else {
            self.reap().await?;
        }
        if suspended {
            bail!("TorrPlayer could not confirm its last progress save");
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_accepts_durations_that_round_to_one_millisecond() {
        for duration in [0.0004, 0.0005, 0.0008, 0.001] {
            let event = Event {
                event: EventType::Completed,
                position: Some(duration),
                duration: Some(duration),
                sequence: 0,
                direction: None,
                completed: true,
            };
            assert_eq!(event.sample().is_some(), duration >= 0.0005);
        }
    }

    #[tokio::test]
    async fn finishing_uses_the_deferred_terminal_event_before_reading_eof() -> Result<()> {
        for event in [EventType::Completed, EventType::Closed] {
            let deferred = Event {
                event,
                position: Some(90.),
                duration: Some(100.),
                sequence: 7,
                direction: None,
                completed: false,
            };
            let mut closing = ClosingSamples::default();
            closing
                .drain(7, Some(Ok(Some(deferred))), &mut tokio::io::empty().lines())
                .await?;
            let sample = closing.latest.or(closing.completion).unwrap();
            assert_eq!(sample.position_seconds, 90.);
        }
        Ok(())
    }

    #[tokio::test]
    async fn finishing_distinguishes_a_buffered_replay_from_a_reset_after_eof() -> Result<()> {
        let position = r#"{"event":"position","position":3,"duration":100}"#;
        let close = r#"{"event":"closed","position":5,"duration":100}"#;
        for already_completed in [true, false] {
            for replay in [false, true] {
                let deferred = (!already_completed).then_some(Ok(Some(Event {
                    event: EventType::Completed,
                    position: Some(100.),
                    duration: Some(100.),
                    sequence: 0,
                    direction: None,
                    completed: false,
                })));
                let events = if replay {
                    format!("{position}\n{close}\n")
                } else {
                    format!("{close}\n")
                };
                let mut closing = ClosingSamples {
                    completed: already_completed,
                    ..Default::default()
                };
                closing
                    .drain(0, deferred, &mut events.as_bytes().lines())
                    .await?;
                assert_eq!(closing.replay, replay);
                assert_eq!(
                    closing.latest.map(|s| s.position_seconds),
                    replay.then_some(5.)
                );
                assert_eq!(
                    closing.completion.map(|s| s.position_seconds),
                    (!already_completed).then_some(100.)
                );
            }
        }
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
