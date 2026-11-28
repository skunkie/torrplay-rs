// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::path::Path;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use torrplay_api::ProgressUpdate;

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
}

#[derive(Deserialize)]
struct Event {
    event: EventType,
    position: f64,
    duration: f64,
}

impl Event {
    fn sample(&self) -> Option<ProgressUpdate> {
        (self.duration >= 0.001
            && self.duration <= 1_000_000.0
            && self.position >= 0.0
            && self.position <= self.duration)
            .then_some(ProgressUpdate {
                duration_seconds: self.duration,
                position_seconds: self.position,
                viewed: false,
            })
    }
}

pub(crate) struct FilePlayback {
    pub key: ProgressKey,
    pub torrent_id: String,
    pub credential: Option<String>,
    pub start_at: Option<f64>,
}

pub(crate) struct Companion {
    child: Child,
    input: Option<ChildStdin>,
    events: Lines<BufReader<ChildStdout>>,
}

impl Companion {
    pub async fn start(path: &Path, url: &str, start_at: f64) -> Result<Self> {
        let mut child = Command::new(path)
            .arg("--desktop-session")
            .arg(start_at.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting TorrPlay Player")?;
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
        playback: &FilePlayback,
        mut action: watch::Receiver<SessionAction>,
        mut focus: mpsc::Receiver<()>,
        ready: oneshot::Sender<Result<()>>,
        unconfirmed: Arc<AtomicBool>,
    ) -> Result<()> {
        let first = tokio::select! {
            biased;
            _ = action.changed() => None,
            event = timeout(START_TIMEOUT, self.next()) => event.ok().and_then(Result::ok).flatten(),
        };
        let Some(mut sample) = first
            .as_ref()
            .filter(|event| event.event == EventType::Position)
            .and_then(Event::sample)
        else {
            self.reap().await?;
            let _ = ready.send(Err(anyhow::anyhow!("TorrPlay Player did not start")));
            return Ok(());
        };
        if ready.send(Ok(())).is_err() {
            self.reap().await?;
            return Ok(());
        }
        let credential = playback.credential.as_deref();
        let mut next_save = Instant::now() + SAVE_INTERVAL;
        let mut completed = false;
        let mut suspended = unconfirmed.load(Ordering::Acquire);
        let mut changed = false;
        let result = async {
            loop {
                let event = tokio::select! {
                    biased;
                    _ = action.changed() => break,
                    Some(()) = focus.recv() => {
                        if let Some(input) = &mut self.input {
                            let _ = timeout(CLOSE_TIMEOUT, input.write_all(b"f")).await;
                        }
                        continue;
                    }
                    event = self.next() => event?,
                };
                let Some(event) = event else {
                    break;
                };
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
                    unconfirmed.store(suspended, Ordering::Release);
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if *action.borrow() == SessionAction::Finish {
            drop(self.input.take());
            let closing = timeout(CLOSE_TIMEOUT, async {
                while let Some(event) = self.next().await? {
                    if matches!(event.event, EventType::Completed | EventType::Closed)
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
            unconfirmed.store(result.is_err(), Ordering::Release);
            result?;
        }
        if suspended {
            bail!("TorrPlay Player could not confirm its last progress save");
        }
        result
    }
}
