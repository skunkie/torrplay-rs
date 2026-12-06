// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The standalone player's durable record of a submitted progress save.

use std::fs::{self, File};
use std::io::{self, BufReader};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use torrplay_api::{Progress, ProgressUpdate, ProgressWritePermit};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(crate) struct ProgressIdentity(Arc<Mutex<u64>>);

pub(crate) struct ProgressAuthority {
    identity: Arc<Mutex<u64>>,
    generation: Option<u64>,
}

impl ProgressIdentity {
    pub fn authority(&self) -> ProgressAuthority {
        ProgressAuthority {
            identity: self.0.clone(),
            generation: self.0.lock().ok().map(|value| *value),
        }
    }

    pub fn invalidate(&self) {
        if let Ok(mut generation) = self.0.lock() {
            *generation += 1;
        }
    }
}

impl ProgressAuthority {
    /// Admission and invalidation share a lock. Once admitted, a submission
    /// must settle through its journal even if the identity changes.
    pub fn admits_write(&self) -> bool {
        self.identity
            .lock()
            .is_ok_and(|generation| self.generation == Some(*generation))
    }
}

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
        #[cfg(unix)]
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
    #[cfg(all(windows, feature = "windows-client-player"))]
    service: Option<(
        std::net::SocketAddr,
        crate::service_playback::ServicePlayback,
    )>,
}

pub(crate) struct NativeMediaUrl {
    url: Url,
    #[cfg(all(windows, feature = "windows-client-player"))]
    _registration: Option<crate::service_playback::MediaRegistration>,
}

impl NativeMediaUrl {
    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    #[cfg(unix)]
    pub fn into_url(self) -> Url {
        self.url
    }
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
            #[cfg(all(windows, feature = "windows-client-player"))]
            service: None,
        })
    }

    #[cfg(all(windows, feature = "windows-client-player"))]
    pub fn require_local_service(&mut self) -> Result<()> {
        let address = self
            .origin
            .socket_addrs(|| None)?
            .into_iter()
            .next()
            .context("the local service has no address")?;
        let relay = crate::service_playback::ServicePlayback::start(
            address,
            crate::owner::trusted_connection,
        )?;
        self.service = Some((address, relay));
        Ok(())
    }

    pub fn native_media_url(&self, url: Url) -> Result<NativeMediaUrl> {
        #[cfg(all(windows, feature = "windows-client-player"))]
        if let Some((_, relay)) = &self.service {
            let (url, registration) = relay.media_url(&url)?;
            return Ok(NativeMediaUrl {
                url,
                _registration: Some(registration),
            });
        }
        Ok(NativeMediaUrl {
            url,
            #[cfg(all(windows, feature = "windows-client-player"))]
            _registration: None,
        })
    }

    pub async fn server_request(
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
        self.authorized_request(method, url, credential).await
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

    async fn request(
        &self,
        method: Method,
        key: &ProgressKey,
        torrent_id: &str,
        issue: bool,
        credential: Option<&str>,
    ) -> Result<RequestBuilder> {
        let mut url = self.origin.clone();
        {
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
        }
        self.authorized_request(method, url, credential).await
    }

    pub async fn verify_local_service(&self) -> Result<()> {
        #[cfg(all(windows, feature = "windows-client-player"))]
        if let Some((address, _)) = &self.service {
            let address = *address;
            ensure!(
                tokio::task::spawn_blocking(move || crate::owner::trusted(address)).await??,
                "the TorrPlay service no longer owns its listen address"
            );
        }
        Ok(())
    }

    async fn authorized_request(
        &self,
        method: Method,
        url: Url,
        credential: Option<&str>,
    ) -> Result<RequestBuilder> {
        #[cfg(all(windows, feature = "windows-client-player"))]
        let url = match &self.service {
            Some((_, relay)) => relay.api_url(&url),
            None => url,
        };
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
        admit: &impl Fn() -> Result<()>,
    ) -> Result<ProgressWritePermit> {
        let request = self
            .request(Method::POST, key, torrent_id, true, credential)
            .await?;
        admit()?;
        Ok(request.send().await?.error_for_status()?.json().await?)
    }

    async fn submit(
        &self,
        pending: &PendingSave,
        credential: Option<&str>,
        admit: &impl Fn() -> Result<()>,
    ) -> Result<Progress> {
        let request = self
            .request(
                Method::PUT,
                &pending.key,
                &pending.torrent_id,
                false,
                credential,
            )
            .await?;
        // The ownership probe can finish after playback was canceled. Leave
        // the journal recoverable and check admission immediately before PUT.
        admit()?;
        Ok(request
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
    pub async fn recover_while(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        let admit = || {
            ensure!(may_submit(), "progress recovery was canceled");
            Ok(())
        };
        let mut journal = self.read().await?;
        admit()?;
        let current = self.issue(key, torrent_id, credential, &admit).await?;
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
            Some(self.submit(&entry, credential, &admit).await?)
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
        may_submit: impl Fn() -> bool,
    ) -> Result<Vec<ProgressKey>> {
        let journal = self.read().await?;
        let mut unresolved = Vec::new();
        for entry in journal
            .pending
            .into_iter()
            .filter(|entry| entry.key.profile_id == profile_id)
        {
            ensure!(may_submit(), "progress recovery was canceled");
            if self
                .recover_while(&entry.key, &entry.torrent_id, credential, &may_submit)
                .await
                .is_err()
            {
                unresolved.push(entry.key);
            }
        }
        ensure!(may_submit(), "progress recovery was canceled");
        Ok(unresolved)
    }

    /// Recovery for another file must preserve the active file's revision
    /// in case its next completion arrives while the server is unreachable.
    pub async fn recover_outgoing(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        completed: bool,
        may_submit: impl Fn() -> bool,
    ) -> Result<()> {
        let active_revision = self.confirmed.take();
        let result = if completed {
            self.recover_completion(key, torrent_id, credential, may_submit)
                .await
                .map(|_| ())
        } else {
            self.recover_while(key, torrent_id, credential, may_submit)
                .await
                .map(|_| ())
        };
        self.confirmed = active_revision;
        result
    }

    /// Keep the outgoing file's revision if the service can no longer receive
    /// the incoming file's playback request. A recovery failure alone still
    /// permits playback with an unconfirmed progress save.
    pub async fn recover_for_handoff(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        completed: bool,
        may_submit: impl Fn() -> bool,
    ) -> Result<Result<Option<Progress>>> {
        let outgoing_revision = self.confirmed.clone();
        let result = if completed {
            self.recover_completion(key, torrent_id, credential, &may_submit)
                .await
        } else {
            self.recover_while(key, torrent_id, credential, &may_submit)
                .await
        };
        let handoff = self.verify_local_service().await.and_then(|()| {
            ensure!(may_submit(), "playback handoff was canceled");
            Ok(())
        });
        if let Err(error) = handoff {
            self.confirmed = outgoing_revision;
            return Err(error);
        }
        Ok(result)
    }

    /// An empty journal cannot confirm a completion that failed before its
    /// sample was recorded. Keep reporting an unconfirmed save in that case.
    pub async fn recover_completion(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        ensure!(
            self.has_retained_completion(key).await?,
            "the unconfirmed completion was not retained"
        );
        self.recover_while(key, torrent_id, credential, may_submit)
            .await
    }

    pub async fn has_retained_completion(&self, key: &ProgressKey) -> Result<bool> {
        Ok(self.read().await?.pending.iter().any(|entry| {
            entry.key == *key && (entry.terminal || entry.following_completion.is_some())
        }))
    }

    pub async fn recover_if_pending(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<()> {
        if self
            .read()
            .await?
            .pending
            .iter()
            .any(|entry| entry.key == *key)
        {
            self.recover_while(key, torrent_id, credential, may_submit)
                .await?;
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
        may_submit: impl Fn() -> bool,
    ) -> Result<Progress> {
        let admit = || {
            ensure!(may_submit(), "progress save was canceled");
            Ok(())
        };
        let mut journal = self.read().await?;
        admit()?;
        if let Some(previous) = journal.pending.iter_mut().find(|entry| entry.key == *key) {
            if terminal && !previous.terminal {
                previous.following_completion = Some(sample);
                self.persist(&journal).await?;
            }
            anyhow::bail!("a previous progress save needs recovery");
        }
        let current = self.issue(key, torrent_id, credential, &admit).await;
        let (permit, base_revision) = match current {
            Ok(current) => {
                sample.viewed = current.progress.is_some_and(|saved| saved.viewed);
                (current.permit, current.revision)
            }
            Err(error) => {
                admit()?;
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
        let progress = self.submit(&pending, credential, &admit).await?;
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
    #[cfg(unix)]
    use std::time::Instant;

    use serde_json::{Value, json};

    use super::*;

    type MockRequest = (String, String, Value);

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

    fn request_on(connection: &mut TcpStream) -> Result<MockRequest> {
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

    #[cfg(unix)]
    fn next_request(listener: &TcpListener, deadline: Instant) -> Result<(TcpStream, MockRequest)> {
        loop {
            match listener.accept() {
                Ok((mut connection, _)) => {
                    connection.set_nonblocking(false)?;
                    let request = request_on(&mut connection)?;
                    return Ok((connection, request));
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error).context("waiting for a progress request"),
            }
        }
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

    #[cfg(unix)]
    async fn start_test_companion(
        player: &Path,
        origin: &Url,
    ) -> Result<crate::player_session::Companion> {
        // A concurrent test can briefly inherit a script's write descriptor
        // between fork and exec, even when the creating test closed it.
        for _ in 0..5 {
            match crate::player_session::Companion::start(
                player,
                origin.as_str(),
                0.0,
                None,
                |command| Ok(command.spawn()?),
            )
            .await
            {
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::ExecutableFileBusy) =>
                {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                result => return result,
            }
        }
        crate::player_session::Companion::start(player, origin.as_str(), 0.0, None, |command| {
            Ok(command.spawn()?)
        })
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_companion_retries_a_dropped_completion_without_more_samples() -> Result<()> {
        check_open_companion_retry(false).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_companion_retries_an_outgoing_completion_after_switching_episodes() -> Result<()> {
        check_open_companion_retry(true).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn companion_retries_with_a_fresh_grant_and_offers_add_after_removal() -> Result<()> {
        check_companion_grace_recovery(FailedDuring::Playback).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn companion_recovers_before_its_first_playback_sample() -> Result<()> {
        check_companion_grace_recovery(FailedDuring::Launch).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn companion_offers_add_if_the_torrent_is_removed_during_an_episode_switch() -> Result<()>
    {
        check_companion_grace_recovery(FailedDuring::EpisodeSwitch).await
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FailedDuring {
        Launch,
        Playback,
        EpisodeSwitch,
    }

    #[cfg(unix)]
    async fn check_companion_grace_recovery(failure: FailedDuring) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::sync::{mpsc, oneshot, watch};

        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
        };

        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        let header = "#!/bin/sh\nset -eu\nread -r url\n";
        let sample = r#"printf '%s\n' '{"event":"position","position":12,"duration":100}'"#;
        let recover = r#"printf '%s\n' '{"event":"failed"}'
test "$(dd bs=1 count=1 2>/dev/null)" = y
printf '%s\n' '{"event":"retry"}'
IFS= read -r command
case "$command" in l*token=fresh-grant*'"start_at":EXPECTED_START'*) ;; *) exit 2 ;; esac
printf '%s\n' '{"event":"failed","sequence":1}'
test "$(dd bs=1 count=1 2>/dev/null)" = a
printf '%s\n' '{"event":"add","sequence":1}'
"#;
        let switch = r#"IFS= read -r buttons
case "$buttons" in b*) ;; *) exit 2 ;; esac
printf '%s\n' '{"event":"switch","direction":"next"}'
test "$(dd bs=1 count=1 2>/dev/null)" = a
printf '%s\n' '{"event":"add"}'
"#;
        let script = match failure {
            FailedDuring::Launch => recover.replace("EXPECTED_START", "31.0"),
            FailedDuring::Playback => {
                format!("{sample}\n{}", recover.replace("EXPECTED_START", "12.0"))
            }
            FailedDuring::EpisodeSwitch => format!("{sample}\n{switch}"),
        };
        fs::write(&player, format!("{header}{script}"))?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(10);
            if failure != FailedDuring::EpisodeSwitch {
                let (mut inspect, (line, _, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET /api/v1/torrents/old-torrent "));
                reply(&mut inspect, json!({}))?;
            }

            let (mut issue, (line, _, request)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("POST /api/v1/playback-tokens "));
            assert_eq!(request["torrent_id"], "old-torrent");
            if failure == FailedDuring::EpisodeSwitch {
                issue.write_all(
                    b"HTTP/1.1 422 Unprocessable Entity\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?;
            } else {
                reply(
                    &mut issue,
                    json!({
                        "token": "fresh-grant",
                        "expires_at": "2026-12-05T00:00:00Z"
                    }),
                )?;
            }
            drop(issue);

            let (mut missing, (line, _, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET /api/v1/torrents/old-torrent "));
            missing.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            Ok(())
        });

        let fixture = pending(false);
        let playback = FilePlayback {
            key: fixture.key,
            torrent_id: fixture.torrent_id,
            credential: (failure == FailedDuring::EpisodeSwitch)
                .then(|| "test-credential".to_owned()),
            start_at: Some(31.0),
            title: None,
            series: failure == FailedDuring::EpisodeSwitch,
        };
        let companion = start_test_companion(&player, &origin).await?;
        let (_action, stop) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let (file, _current) = watch::channel(playback.key.file_id.clone());
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        let order = if playback.series {
            EpisodeOrder::from_numbered(vec![
                ((1, 1), playback.key.file_id.clone()),
                ((1, 2), "next-episode".to_owned()),
            ])
        } else {
            EpisodeOrder::default()
        };
        let media = recovery.native_media_url(origin.clone())?;
        let mut navigation = EpisodeNavigation::new(order, origin, file);
        let opened = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called = Arc::clone(&opened);
        navigation.set_open_add(move || {
            called.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let session = companion.run(
            &mut recovery,
            playback,
            media,
            navigation,
            SessionControl {
                action: stop,
                focus,
                ready,
                unconfirmed: Arc::default(),
                authority: ProgressIdentity::default().authority(),
            },
        );
        let (session, ready, server) = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(session, started, server)
        })
        .await?;
        ready??;
        server??;
        session?;
        assert!(opened.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_finish_saves_the_close_position_after_a_pending_save() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        use tokio::sync::{mpsc, oneshot, watch};

        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
        };

        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            concat!(
                "#!/bin/sh\n",
                "read -r url\n",
                "printf '%s\\n' '{\"event\":\"position\",\"position\":1,\"duration\":100}'\n",
                "sleep 11\n",
                "printf '%s\\n' '{\"event\":\"position\",\"position\":20,\"duration\":100}'\n",
                "read -r rest || :\n",
                "printf '%s\\n' '{\"event\":\"closed\",\"position\":42,\"duration\":100}'\n",
            ),
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let (action, stop) = watch::channel(SessionAction::Play);
        let request_finish = action.clone();
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(17);
            let next = || next_request(&listener, deadline);
            let mut revision = "original";
            for (permit, position) in [("periodic", 20.0), ("closing", 42.0)] {
                let (mut issue, (line, _, _)) = next()?;
                assert!(line.starts_with("POST "));
                if permit == "periodic" {
                    request_finish.send(SessionAction::Finish)?;
                }
                reply(
                    &mut issue,
                    json!({"permit": permit, "revision": revision, "progress": null}),
                )?;
                drop(issue);
                let (mut save, (line, supplied_permit, sample)) = next()?;
                assert!(line.starts_with("PUT "));
                assert_eq!(supplied_permit, permit);
                assert_eq!(sample["position_seconds"], position);
                reply(
                    &mut save,
                    json!({
                        "file_id": "episode", "position_seconds": position, "duration_seconds": 100.0,
                        "completion_ratio": position / 100.0, "viewed": false, "viewed_at": null,
                        "updated_at": "2026-10-19T20:15:00Z",
                        "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"}
                    }),
                )?;
                revision = permit;
            }
            Ok(())
        });
        let fixture = pending(false);
        let playback = FilePlayback {
            key: fixture.key,
            torrent_id: fixture.torrent_id,
            credential: None,
            start_at: None,
            title: None,
            series: false,
        };
        let companion = start_test_companion(&player, &origin).await?;
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let (file, _current) = watch::channel(playback.key.file_id.clone());
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        let media = recovery.native_media_url(origin.clone())?;
        let session = companion.run(
            &mut recovery,
            playback,
            media,
            EpisodeNavigation::new(EpisodeOrder::default(), origin, file),
            SessionControl {
                action: stop,
                focus,
                ready,
                unconfirmed: Arc::default(),
                authority: ProgressIdentity::default().authority(),
            },
        );
        let observe = async {
            let result = async {
                started.await??;
                server.await??;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let _ = action.send(SessionAction::Finish);
            result
        };
        let (session, observed) = tokio::join!(session, observe);
        observed?;
        session?;
        assert!(recovery.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_empty_journal_does_not_confirm_a_lost_completion() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut recovery =
            ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        let fixture = pending(true);
        let result = recovery
            .recover_completion(&fixture.key, &fixture.torrent_id, None, || true)
            .await;
        match result {
            Err(error) => assert_eq!(
                error.to_string(),
                "the unconfirmed completion was not retained"
            ),
            Ok(_) => anyhow::bail!("an empty journal confirmed a completion"),
        }
        Ok(())
    }

    #[cfg(unix)]
    async fn check_open_companion_retry(switch_episodes: bool) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        use tokio::sync::{mpsc, oneshot, watch};

        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
        };

        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        let mut script = String::from(concat!(
            "#!/bin/sh\n",
            "read -r url\n",
            "printf '%s\\n' ",
            "'{\"event\":\"position\",\"position\":20,\"duration\":100}' ",
            "'{\"event\":\"completed\",\"position\":100,\"duration\":100}'\n",
        ));
        if switch_episodes {
            script.push_str(concat!(
                "read -r buttons\n",
                "printf '%s\\n' '{\"event\":\"switch\",\"direction\":\"next\"}'\n",
                "read -r episode\n",
            ));
        }
        script.push_str("read -r rest || :\n");
        fs::write(&player, script)?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(16);
            let next = || next_request(&listener, deadline);
            let (mut issue, (line, _, _)) = next()?;
            assert!(line.starts_with("POST "));
            reply(
                &mut issue,
                json!({"permit": "first", "revision": "before", "progress": null}),
            )?;
            drop(issue);
            let (save, (line, permit, sample)) = next()?;
            assert!(line.starts_with("PUT "));
            assert_eq!(permit, "first");
            assert_eq!(sample["position_seconds"], 100.0);
            drop(save);
            if switch_episodes {
                let (mut grant, (line, _, _)) = next()?;
                assert!(line.starts_with("POST /api/v1/playback-tokens "));
                grant.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
                drop(grant);
                let (unavailable, (line, _, _)) = next()?;
                assert!(line.starts_with("POST ") && line.contains("/progress/episode/"));
                drop(unavailable);
                let (mut incoming, (line, _, _)) = next()?;
                assert!(line.starts_with("POST ") && line.contains("/progress/next-episode/"));
                reply(
                    &mut incoming,
                    json!({"permit": "incoming", "revision": "incoming-revision", "progress": null}),
                )?;
            }
            let (mut reissue, (line, _, _)) = next()?;
            assert!(line.starts_with("POST ") && line.contains("/progress/episode/"));
            reply(
                &mut reissue,
                json!({"permit": "second", "revision": "before", "progress": null}),
            )?;
            drop(reissue);
            let (mut retry, (line, permit, sample)) = next()?;
            assert!(line.starts_with("PUT "));
            assert_eq!(permit, "second");
            assert_eq!(sample["position_seconds"], 100.0);
            reply(
                &mut retry,
                json!({
                    "file_id": "episode", "position_seconds": 0.0, "duration_seconds": 100.0,
                    "completion_ratio": 1.0, "viewed": true, "viewed_at": null,
                    "updated_at": "2026-10-19T20:15:00Z",
                    "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"}
                }),
            )?;
            Ok(())
        });
        let fixture = pending(true);
        let playback = FilePlayback {
            key: fixture.key,
            torrent_id: fixture.torrent_id,
            credential: None,
            start_at: None,
            title: None,
            series: false,
        };
        let companion = start_test_companion(&player, &origin).await?;
        let (action, stop) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let (file, _current) = watch::channel(playback.key.file_id.clone());
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        let order = if switch_episodes {
            EpisodeOrder::from_numbered(vec![
                ((1, 1), playback.key.file_id.clone()),
                ((1, 2), "next-episode".into()),
            ])
        } else {
            EpisodeOrder::default()
        };
        let unconfirmed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let control = SessionControl {
            action: stop,
            focus,
            ready,
            unconfirmed,
            authority: ProgressIdentity::default().authority(),
        };
        let media = recovery.native_media_url(origin.clone())?;
        let session = companion.run(
            &mut recovery,
            playback,
            media,
            EpisodeNavigation::new(order, origin, file),
            control,
        );
        let observe = async {
            let result = async {
                started.await??;
                server.await??;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let _ = action.send(SessionAction::Finish);
            result
        };
        let (session, observed) = tokio::join!(session, observe);
        observed?;
        session?;
        assert!(recovery.read().await?.pending.is_empty());
        if switch_episodes {
            let (key, revision) = recovery
                .confirmed
                .context("the active episode's revision")?;
            assert_eq!(key.file_id, "next-episode");
            assert_eq!(revision, "incoming-revision");
        }
        Ok(())
    }

    #[tokio::test]
    async fn recovery_retries_only_a_completion_whose_first_attempt_did_not_commit() -> Result<()> {
        for (lost_after_commit, subsequent_completion, cancel) in [
            (true, false, false),
            (false, false, false),
            (true, true, false),
            (false, false, true),
        ] {
            let directory = tempfile::tempdir()?;
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
            let confirmed = json!({
                "file_id": "episode", "position_seconds": 0.0, "duration_seconds": 100.0,
                "completion_ratio": 1.0, "viewed": true, "viewed_at": null,
                "updated_at": "2026-10-19T20:15:00Z",
                "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"}
            });
            let identity = Arc::new(ProgressIdentity::default());
            let authority = identity.authority();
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
                if cancel {
                    identity.invalidate();
                }
                reply(
                    &mut recovery,
                    json!({"permit": "second", "revision": revision, "progress": progress}),
                )?;
                drop(recovery);
                if !cancel && (!lost_after_commit || subsequent_completion) {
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
                        !subsequent_completion,
                        || true,
                    )
                    .await
                    .is_err()
            );
            if subsequent_completion {
                assert!(
                    first
                        .save(&file.key, &file.torrent_id, None, file.sample, true, || {
                            true
                        })
                        .await
                        .is_err()
                );
            }
            assert_eq!(first.read().await?.pending.len(), 1);
            drop(first);
            let mut reopened = ProgressRecovery::new(origin, directory.path())?;
            if cancel {
                let result = reopened
                    .recover_while(&file.key, &file.torrent_id, None, || {
                        authority.admits_write()
                    })
                    .await;
                match result {
                    Err(error) => assert_eq!(error.to_string(), "progress recovery was canceled"),
                    Ok(_) => anyhow::bail!("recovery submitted after cancellation"),
                }
                let journal = reopened.read().await?;
                assert_eq!(journal.pending.len(), 1);
                assert_eq!(journal.pending[0].permit, "second");
                assert!(journal.pending[0].terminal);
            } else {
                assert!(
                    reopened
                        .recover_pending(&file.key.profile_id, None, || true)
                        .await?
                        .is_empty()
                );
                assert!(reopened.read().await?.pending.is_empty());
            }
            server
                .join()
                .map_err(|_| anyhow::anyhow!("mock server failed"))??;
        }
        Ok(())
    }
}
