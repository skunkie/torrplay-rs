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

use anyhow::{Context, Result, bail};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use torrplay_api::{ProgressUpdate, TorrentFilePage};

use crate::player_choice::playback_url;
use crate::progress_recovery::{ProgressKey, ProgressRecovery};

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
            while let Some(link) = next {
                let page: TorrentFilePage = recovery
                    .server_request(Method::GET, &link, playback.credential.as_deref())?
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

    fn from_numbered(mut numbered: Vec<((i32, i32), String)>) -> Self {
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
}

impl EpisodeNavigation {
    pub fn new(order: EpisodeOrder, origin: Url, current: watch::Sender<String>) -> Self {
        Self {
            order,
            origin,
            current,
        }
    }
}

pub(crate) struct SessionControl {
    pub action: watch::Receiver<SessionAction>,
    pub focus: mpsc::Receiver<()>,
    pub ready: oneshot::Sender<Result<()>>,
    pub unconfirmed: Arc<AtomicBool>,
}

pub(crate) struct Companion {
    child: Child,
    input: Option<ChildStdin>,
    events: Lines<BufReader<ChildStdout>>,
}

impl Companion {
    pub async fn start(path: &Path, url: &str, start_at: f64, title: Option<&str>) -> Result<Self> {
        let mut child = Command::new(path)
            .arg("--desktop-session")
            .arg(start_at.to_string())
            .env("TORRPLAY_PLAYBACK_TITLE", title.unwrap_or_default())
            .env(
                "TORRPLAY_TITLE_BAR_THEME",
                crate::linux_title_bar::player_title_bar_theme(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting TorrPlayer")?;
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
        if timeout(CLOSE_TIMEOUT, self.child.wait()).await.is_err() {
            self.child.kill().await?;
        }
        Ok(())
    }

    /// Calls `ready` once the child reports its first valid playback sample.
    /// All subsequent progress writes and close-time writes share this task.
    pub async fn run(
        mut self,
        recovery: &mut ProgressRecovery,
        mut playback: FilePlayback,
        navigation: EpisodeNavigation,
        control: SessionControl,
    ) -> Result<()> {
        let SessionControl {
            mut action,
            mut focus,
            ready,
            unconfirmed,
        } = control;
        let first = tokio::select! {
            biased;
            _ = action.changed() => None,
            event = timeout(START_TIMEOUT, self.next()) => event.ok().and_then(Result::ok).flatten(),
        };
        let Some(mut sample) = first
            .as_ref()
            .filter(|event| event.event == EventType::Position && event.sequence == 0)
            .and_then(Event::sample)
        else {
            self.reap().await?;
            let _ = ready.send(Err(anyhow::anyhow!("TorrPlayer did not start")));
            return Ok(());
        };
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
        let mut outgoing_unconfirmed = HashSet::new();
        let result = async {
            if let Some(buttons) = buttons {
                self.send_command(b'b', buttons).await?;
            }
            while *action.borrow() == SessionAction::Play {
                let event = tokio::select! {
                    biased;
                    _ = action.changed() => break,
                    Some(()) = focus.recv() => {
                        self.send(b"f").await?;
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
                if event.event == EventType::Switch {
                    let Some(file_id) = event.direction.and_then(|direction| {
                        navigation.order.adjacent(&playback.key.file_id, direction)
                    }) else {
                        self.send(b"r").await?;
                        continue;
                    };
                    let mut incoming = playback.clone();
                    incoming.key.file_id = file_id.to_owned();
                    incoming.start_at = None;
                    if let Some(position) = event.sample()
                        && (!completed || !event.completed)
                    {
                        sample = position;
                        changed = true;
                        completed = event.completed;
                    }
                    let url = tokio::select! {
                        biased;
                        _ = action.changed() => break,
                        url = playback_url(recovery, &navigation.origin, &incoming) => url,
                    };
                    let Ok(url) = url else {
                        self.send(b"r").await?;
                        continue;
                    };
                    if suspended && *action.borrow() == SessionAction::Play {
                        suspended = recovery
                            .recover(&playback.key, &playback.torrent_id, credential)
                            .await
                            .is_err();
                        unconfirmed.store(
                            !outgoing_unconfirmed.is_empty() || suspended,
                            Ordering::Release,
                        );
                    }
                    if changed
                        && (!suspended || completed)
                        && *action.borrow() == SessionAction::Play
                    {
                        suspended = recovery
                            .save(
                                &playback.key,
                                &playback.torrent_id,
                                credential,
                                sample.clone(),
                                completed,
                            )
                            .await
                            .is_err();
                        changed = false;
                        unconfirmed.store(
                            !outgoing_unconfirmed.is_empty() || suspended,
                            Ordering::Release,
                        );
                    }
                    if *action.borrow() != SessionAction::Play {
                        break;
                    }
                    if suspended {
                        outgoing_unconfirmed.insert(playback.key.file_id.clone());
                    }
                    // Recovery can be persisting a journal entry on a blocking worker.
                    let recovered = recovery
                        .recover(&incoming.key, &incoming.torrent_id, credential)
                        .await;
                    suspended = recovered.is_err();
                    outgoing_unconfirmed.remove(file_id);
                    unconfirmed.store(
                        !outgoing_unconfirmed.is_empty() || suspended,
                        Ordering::Release,
                    );
                    if *action.borrow() != SessionAction::Play {
                        break;
                    }
                    let load = LoadEpisode {
                        url: url.as_str(),
                        start_at: recovered
                            .ok()
                            .flatten()
                            .map_or(0.0, |progress| progress.position_seconds),
                        sequence: sequence + 1,
                        buttons: navigation.order.buttons(file_id),
                    };
                    tokio::select! {
                        biased;
                        _ = action.changed() => break,
                        sent = self.send_command(b'l', &load) => sent?,
                    }
                    sequence = load.sequence;
                    playback = incoming;
                    navigation
                        .current
                        .send_replace(playback.key.file_id.clone());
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
                        sample = position;
                        changed = true;
                    }
                    break;
                }
                let terminal = event.event == EventType::Completed;
                if completed && terminal {
                    continue;
                }
                sample = position;
                completed = terminal;
                changed = true;
                if terminal || Instant::now() >= next_save {
                    if suspended {
                        suspended = recovery
                            .recover(&playback.key, &playback.torrent_id, credential)
                            .await
                            .is_err();
                    }
                    if (!suspended || terminal) && *action.borrow() == SessionAction::Play {
                        suspended = recovery
                            .save(
                                &playback.key,
                                &playback.torrent_id,
                                credential,
                                sample.clone(),
                                terminal,
                            )
                            .await
                            .is_err();
                        changed = false;
                    }
                    next_save = Instant::now() + SAVE_INTERVAL;
                    unconfirmed.store(
                        !outgoing_unconfirmed.is_empty() || suspended,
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
                sample = position;
                completed = event == EventType::Completed;
                changed = true;
            }
        }
        self.reap().await?;
        if *action.borrow() != SessionAction::Cancel && changed && (!suspended || completed) {
            let result = recovery
                .save(
                    &playback.key,
                    &playback.torrent_id,
                    credential,
                    sample,
                    completed,
                )
                .await;
            unconfirmed.store(
                !outgoing_unconfirmed.is_empty() || result.is_err(),
                Ordering::Release,
            );
            result?;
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
