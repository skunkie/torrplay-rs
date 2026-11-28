// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The standalone player's durable record of a submitted progress save.

use std::fs::{self, File};
use std::io::{self, BufReader};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use torrplay_api::{Progress, ProgressUpdate, ProgressWritePermit};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct ProgressKey {
    pub profile_id: String,
    pub info_hash: String,
    pub file_id: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct PendingSave {
    key: ProgressKey,
    torrent_id: String,
    permit: String,
    base_revision: String,
    sample: ProgressUpdate,
    terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    following_completion: Option<ProgressUpdate>,
}

impl PendingSave {
    fn needs_retry(&self, current: &ProgressWritePermit) -> bool {
        self.terminal && current.revision == self.base_revision
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Journal {
    pending: Vec<PendingSave>,
}

impl Journal {
    fn read(path: &Path) -> Result<Self> {
        match File::open(path) {
            Ok(file) => serde_json::from_reader(BufReader::new(file))
                .context("reading the progress recovery journal"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("opening the progress recovery journal"),
        }
    }

    fn write(&self, path: &Path) -> Result<()> {
        let directory = path
            .parent()
            .context("locating the progress recovery directory")?;
        fs::create_dir_all(directory)?;
        let file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file(), self)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        File::open(directory)?.sync_all()?;
        Ok(())
    }

    fn remove(&mut self, key: &ProgressKey) {
        self.pending.retain(|entry| entry.key != *key);
    }
}

/// All operations run through one owner so a recovery can neither clear nor
/// overwrite another task's pending save. The credential is kept in memory.
pub(crate) struct ProgressRecovery {
    origin: Url,
    client: Client,
    path: PathBuf,
    confirmed: Option<(ProgressKey, String)>,
}

impl ProgressRecovery {
    pub fn new(origin: Url, data_dir: &Path) -> Result<Self> {
        ensure!(
            origin.scheme() == "http"
                && origin
                    .host_str()
                    .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
                    .is_some_and(|host| host.is_loopback()),
            "progress recovery requires the standalone server's loopback origin",
        );
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        // Keep this under the server's data directory. A standalone run on a
        // different port that uses the same progress database can recover it.
        Ok(Self {
            origin,
            client,
            path: data_dir.join("player-progress.json"),
            confirmed: None,
        })
    }

    pub fn server_request(
        &self,
        method: Method,
        path: &str,
        credential: Option<&str>,
    ) -> Result<RequestBuilder> {
        let url = self.origin.join(path)?;
        ensure!(
            url.origin() == self.origin.origin(),
            "invalid local server request"
        );
        let request = self.client.request(method, url);
        Ok(match credential {
            Some(token) => request.bearer_auth(token),
            None => request,
        })
    }

    async fn read(&self) -> Result<Journal> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || Journal::read(&path)).await?
    }

    async fn persist(&self, journal: &Journal) -> Result<()> {
        let path = self.path.clone();
        let journal = journal.clone();
        tokio::task::spawn_blocking(move || journal.write(&path)).await?
    }

    fn request(
        &self,
        method: Method,
        key: &ProgressKey,
        torrent_id: &str,
        issue: bool,
        credential: Option<&str>,
    ) -> Result<RequestBuilder> {
        let mut url = self.origin.clone();
        let mut segments = url
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid progress origin"))?;
        segments.clear().extend([
            "api",
            "v1",
            "profiles",
            &key.profile_id,
            "torrents",
            torrent_id,
            "progress",
            &key.file_id,
        ]);
        if issue {
            segments.push("write-permit");
        }
        drop(segments);
        let request = self.client.request(method, url);
        Ok(match credential {
            Some(token) => request.bearer_auth(token),
            None => request,
        })
    }

    async fn issue(
        &self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
    ) -> Result<ProgressWritePermit> {
        Ok(self
            .request(Method::POST, key, torrent_id, true, credential)?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn submit(&self, pending: &PendingSave, credential: Option<&str>) -> Result<Progress> {
        Ok(self
            .request(
                Method::PUT,
                &pending.key,
                &pending.torrent_id,
                false,
                credential,
            )?
            .header("Progress-Write-Permit", &pending.permit)
            .json(&pending.sample)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    /// Fences a request whose outcome is unknown. A terminal save is retried
    /// only when no save took place since the original permit was issued.
    pub async fn recover(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
    ) -> Result<Option<Progress>> {
        let mut journal = self.read().await?;
        let current = self.issue(key, torrent_id, credential).await?;
        let mut revision = current.revision.clone();
        let Some(entry) = journal.pending.iter_mut().find(|entry| entry.key == *key) else {
            self.confirmed = Some((key.clone(), revision));
            return Ok(current.progress);
        };
        let completion = entry.following_completion.take().filter(|_| {
            current.revision == entry.base_revision || current.revision == entry.permit
        });
        let progress = if completion.is_some() || entry.needs_retry(&current) {
            if let Some(completion) = completion {
                entry.sample = completion;
                entry.terminal = true;
                entry.base_revision.clone_from(&current.revision);
            }
            entry.torrent_id = torrent_id.to_owned();
            entry.permit = current.permit;
            entry.sample.viewed = current.progress.is_some_and(|saved| saved.viewed);
            let entry = entry.clone();
            self.persist(&journal).await?;
            revision.clone_from(&entry.permit);
            Some(self.submit(&entry, credential).await?)
        } else {
            current.progress
        };
        journal.remove(key);
        self.persist(&journal).await?;
        self.confirmed = Some((key.clone(), revision));
        Ok(progress)
    }

    /// Recover saves even when the finished file is no longer open. The
    /// caller only supplies credentials for the current authenticated profile.
    /// A temporary torrent that has disappeared is retried on re-add.
    pub async fn recover_pending(
        &mut self,
        profile_id: &str,
        credential: Option<&str>,
    ) -> Result<Vec<ProgressKey>> {
        let journal = self.read().await?;
        let mut unresolved = Vec::new();
        for entry in journal
            .pending
            .into_iter()
            .filter(|entry| entry.key.profile_id == profile_id)
        {
            if self
                .recover(&entry.key, &entry.torrent_id, credential)
                .await
                .is_err()
            {
                unresolved.push(entry.key);
            }
        }
        Ok(unresolved)
    }

    pub async fn recover_if_pending(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
    ) -> Result<()> {
        if self
            .read()
            .await?
            .pending
            .iter()
            .any(|entry| entry.key == *key)
        {
            self.recover(key, torrent_id, credential).await?;
        }
        Ok(())
    }

    pub async fn save(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        mut sample: ProgressUpdate,
        terminal: bool,
    ) -> Result<Progress> {
        let mut journal = self.read().await?;
        if let Some(previous) = journal.pending.iter_mut().find(|entry| entry.key == *key) {
            if terminal && !previous.terminal {
                previous.following_completion = Some(sample);
                self.persist(&journal).await?;
            }
            anyhow::bail!("a previous progress save needs recovery");
        }
        let current = self.issue(key, torrent_id, credential).await;
        let (permit, base_revision) = match current {
            Ok(current) => {
                sample.viewed = current.progress.is_some_and(|saved| saved.viewed);
                (current.permit, current.revision)
            }
            Err(error) => {
                // A completion may arrive while the local server is restarting.
                // Its last observed revision lets recovery decide if it is still current.
                if terminal
                    && let Some((confirmed_key, revision)) = &self.confirmed
                    && confirmed_key == key
                {
                    journal.pending.push(PendingSave {
                        key: key.clone(),
                        torrent_id: torrent_id.to_owned(),
                        sample,
                        terminal,
                        following_completion: None,
                        permit: String::new(),
                        base_revision: revision.clone(),
                    });
                    self.persist(&journal).await?;
                }
                return Err(error);
            }
        };
        let pending = PendingSave {
            key: key.clone(),
            torrent_id: torrent_id.to_owned(),
            sample,
            terminal,
            following_completion: None,
            permit,
            base_revision,
        };
        journal.pending.push(pending.clone());
        self.persist(&journal).await?;
        let progress = self.submit(&pending, credential).await?;
        self.confirmed = Some((key.clone(), pending.permit));
        journal.remove(key);
        self.persist(&journal).await?;
        Ok(progress)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Read, Write};
    use std::net::{TcpListener, TcpStream};

    use serde_json::{Value, json};

    use super::*;

    fn pending(terminal: bool) -> PendingSave {
        PendingSave {
            key: ProgressKey {
                profile_id: "person".into(),
                info_hash: "a".repeat(40),
                file_id: "episode".into(),
            },
            torrent_id: "old-torrent".into(),
            permit: "first-permit".into(),
            base_revision: "original-revision".into(),
            sample: ProgressUpdate {
                position_seconds: 95.0,
                duration_seconds: 100.0,
                viewed: false,
            },
            terminal,
            following_completion: None,
        }
    }

    #[test]
    fn a_completion_survives_reopening_the_journal() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        Journal {
            pending: vec![pending(true)],
        }
        .write(&recovery.path)?;
        let reopened = ProgressRecovery::new("http://127.0.0.1:23456/".parse()?, directory.path())?;
        let journal = Journal::read(&reopened.path)?;
        let entry = &journal.pending[0];
        assert_eq!(entry.key, pending(true).key);
        assert_eq!(entry.sample.position_seconds, 95.0);
        for (revision, retry) in [
            ("original-revision", true),
            ("first-permit", false),
            ("superseding-revision", false),
        ] {
            let current = ProgressWritePermit {
                permit: "new-permit".into(),
                revision: revision.into(),
                progress: None,
            };
            assert_eq!(entry.needs_retry(&current), retry, "{revision}");
            assert!(!pending(false).needs_retry(&current));
        }
        Ok(())
    }

    fn request_on(connection: &mut TcpStream) -> Result<(String, String, Value)> {
        connection.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        let mut reader = BufReader::new(connection);
        let mut start = String::new();
        reader.read_line(&mut start)?;
        let mut length = 0;
        let mut permit = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.trim().parse::<usize>()?,
                    "progress-write-permit" => permit = value.trim().to_owned(),
                    _ => {}
                }
            }
        }
        let mut contents = vec![0; length];
        reader.read_exact(&mut contents)?;
        let body = if contents.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&contents)?
        };
        Ok((start, permit, body))
    }

    fn reply(connection: &mut TcpStream, value: Value) -> Result<()> {
        let body = serde_json::to_vec(&value)?;
        write!(
            connection,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        connection.write_all(&body)?;
        Ok(())
    }

    #[tokio::test]
    async fn recovery_retries_only_a_completion_whose_first_attempt_did_not_commit() -> Result<()> {
        for (lost_after_commit, subsequent_completion) in
            [(true, false), (false, false), (true, true)]
        {
            let directory = tempfile::tempdir()?;
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
            let confirmed = json!({
                "file_id": "episode", "position_seconds": 0.0, "duration_seconds": 100.0,
                "completion_ratio": 1.0, "viewed": true, "viewed_at": null,
                "updated_at": "2026-10-19T20:15:00Z",
                "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"}
            });
            let server = std::thread::spawn(move || -> Result<()> {
                let mut connections = listener.incoming();
                let mut next = || -> Result<TcpStream> {
                    Ok(connections.next().context("mock server stopped")??)
                };
                let mut issue = next()?;
                let (line, _, _) = request_on(&mut issue)?;
                assert!(line.starts_with("POST ") && line.contains("/old-torrent/progress/"));
                reply(
                    &mut issue,
                    json!({"permit": "first", "revision": "before", "progress": null}),
                )?;
                drop(issue);
                let mut save = next()?;
                let (line, permit, sample) = request_on(&mut save)?;
                assert!(line.starts_with("PUT ") && line.contains("/old-torrent/progress/"));
                assert_eq!(permit, "first");
                assert_eq!(
                    sample["position_seconds"],
                    if subsequent_completion { 30.0 } else { 95.0 }
                );
                drop(save);

                let mut recovery = next()?;
                let (line, _, _) = request_on(&mut recovery)?;
                assert!(line.starts_with("POST ") && line.contains("/old-torrent/progress/"));
                let (revision, progress) = if lost_after_commit {
                    let mut saved = confirmed.clone();
                    if subsequent_completion {
                        saved["viewed"] = json!(false);
                        saved["position_seconds"] = json!(30.0);
                        saved["completion_ratio"] = json!(0.3);
                    }
                    ("first", saved)
                } else {
                    ("before", Value::Null)
                };
                reply(
                    &mut recovery,
                    json!({"permit": "second", "revision": revision, "progress": progress}),
                )?;
                drop(recovery);
                if !lost_after_commit || subsequent_completion {
                    let mut retry = next()?;
                    let (line, permit, sample) = request_on(&mut retry)?;
                    assert!(line.starts_with("PUT ") && line.contains("/old-torrent/progress/"));
                    assert_eq!(permit, "second");
                    assert_eq!(sample["position_seconds"], 95.0);
                    reply(&mut retry, confirmed)?;
                }
                Ok(())
            });
            let file = pending(true);
            let mut first = ProgressRecovery::new(origin.clone(), directory.path())?;
            let mut initial = file.sample.clone();
            if subsequent_completion {
                initial.position_seconds = 30.0;
            }
            assert!(
                first
                    .save(
                        &file.key,
                        &file.torrent_id,
                        None,
                        initial,
                        !subsequent_completion
                    )
                    .await
                    .is_err()
            );
            if subsequent_completion {
                assert!(
                    first
                        .save(&file.key, &file.torrent_id, None, file.sample, true)
                        .await
                        .is_err()
                );
            }
            assert_eq!(first.read().await?.pending.len(), 1);
            drop(first);
            let mut reopened = ProgressRecovery::new(origin, directory.path())?;
            assert!(
                reopened
                    .recover_pending(&file.key.profile_id, None)
                    .await?
                    .is_empty()
            );
            assert!(reopened.read().await?.pending.is_empty());
            server
                .join()
                .map_err(|_| anyhow::anyhow!("mock server failed"))??;
        }
        Ok(())
    }
}
