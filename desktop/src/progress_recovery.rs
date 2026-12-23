// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Durable records of progress saves submitted by the desktop player bridge.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};
use torrplay_api::{FileProgressSnapshot, Progress, ProgressCheckpointRequest, ProgressUpdate};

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

const JOURNAL_ENTRY_LIMIT: usize = 256;
const JOURNAL_MAX_BYTES: usize = 1024 * 1024;
const VERSION: u32 = 1;

#[derive(Clone)]
struct Watch {
    key: ProgressKey,
    torrent_id: String,
    revision: String,
    viewed: bool,
    temporary: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct PendingSave {
    key: ProgressKey,
    torrent_id: String,
    temporary: bool,
    checkpoint: ProgressCheckpointRequest,
    following: Option<ProgressUpdate>,
    // A later seek or replay must not erase the only queued viewed mark.
    after_viewed: Option<ProgressUpdate>,
}

pub(crate) fn valid_sample(position: f64, duration: f64) -> bool {
    (0.0005..=1_000_000.).contains(&duration) && (0.0..=duration).contains(&position)
}

// Match the server's 90% comparison after rounding to milliseconds.
fn reaches_viewed(sample: &ProgressUpdate) -> bool {
    let (position, duration) = sample_ms(sample);
    position.saturating_mul(10) >= duration.saturating_mul(9)
}

fn at_end(sample: &ProgressUpdate) -> bool {
    sample.position_seconds >= sample.duration_seconds
}

fn sample_ms(sample: &ProgressUpdate) -> (u64, u64) {
    (
        (sample.position_seconds * 1000.).round() as u64,
        (sample.duration_seconds * 1000.).round() as u64,
    )
}

fn checkpoint(
    revision: String,
    mut sample: ProgressUpdate,
    viewed: bool,
) -> Result<ProgressCheckpointRequest> {
    sample.viewed = viewed;
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(ProgressCheckpointRequest {
        expected_revision: revision,
        checkpoint_id: format!("{:032x}", u128::from_be_bytes(id)),
        progress: sample,
    })
}

#[derive(Clone, Deserialize, Serialize)]
struct Journal {
    format_version: u32,
    pending: Vec<PendingSave>,
}

impl Journal {
    fn read(path: &Path) -> Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    format_version: VERSION,
                    pending: Vec::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(JOURNAL_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= JOURNAL_MAX_BYTES,
            "progress journal exceeds the size limit"
        );
        let journal: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            journal.format_version == VERSION,
            "unsupported progress journal version"
        );
        ensure!(
            journal.pending.len() <= JOURNAL_ENTRY_LIMIT,
            "too many pending progress saves"
        );
        Ok(journal)
    }

    fn write(&self, path: &Path) -> Result<()> {
        ensure!(
            self.pending.len() <= JOURNAL_ENTRY_LIMIT,
            "progress journal is full"
        );
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            bytes.len() <= JOURNAL_MAX_BYTES,
            "progress journal exceeds the size limit"
        );
        let directory = path
            .parent()
            .context("locating the progress recovery directory")?;
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        #[cfg(unix)]
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

#[derive(Serialize)]
pub(crate) struct RecoveryReport {
    pub pending: bool,
    pub previous_failed: bool,
    pub suspended_writer: Option<u64>,
}

struct BuiltInVisit {
    profile_id: String,
    // The webview retains its original URL even when promotion rebinds writes.
    torrent_id: String,
    writer: u64,
    authority: ProgressAuthority,
    last_sequence: u64,
    last_was_final: bool,
    // A close may be waiting for the lock when a pause or background
    // retry finishes removing its journal entry.
    confirmed_sample_ms: Option<(u64, u64)>,
}

enum Outcome {
    Saved(Box<Progress>),
    Superseded,
    Readded(String),
}

/// All operations run through one owner so a recovery can neither clear nor
/// overwrite another task's pending save. The credential is kept in memory.
pub(crate) struct ProgressRecovery {
    origin: Url,
    client: Client,
    path: PathBuf,
    confirmed: Option<Watch>,
    built_in: Option<BuiltInVisit>,
    // A rejected or unjournaled save cannot be recovered by an empty poll.
    failed_profiles: VecDeque<String>,
    // A definitive rejection needs only local cleanup if journal replacement fails.
    rejected_checkpoints: HashSet<String>,
    interrupt: Option<tokio::sync::watch::Receiver<()>>,
    replaying: bool,
    next_visit: u64,
    cleanup_cursor: usize,
    retry_cursor: usize,
    #[cfg(feature = "service-player")]
    service: Option<(
        std::net::SocketAddr,
        crate::service_playback::ServicePlayback,
    )>,
}

pub(crate) struct NativeMediaUrl {
    url: Url,
    #[cfg(feature = "service-player")]
    _registration: Option<crate::service_playback::MediaRegistration>,
}

impl NativeMediaUrl {
    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    #[cfg(target_os = "linux")]
    pub fn url(&self) -> &Url {
        &self.url
    }

    #[cfg(target_os = "macos")]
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
            "progress recovery requires an HTTP loopback origin",
        );
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        // Keep the record in the edition's data directory so recovery can
        // find it even when the server changes ports.
        Ok(Self {
            origin,
            client,
            path: data_dir.join("player-progress.json"),
            confirmed: None,
            built_in: None,
            failed_profiles: VecDeque::new(),
            rejected_checkpoints: HashSet::new(),
            interrupt: None,
            replaying: false,
            next_visit: 0,
            cleanup_cursor: 0,
            retry_cursor: 0,
            #[cfg(feature = "service-player")]
            service: None,
        })
    }

    #[cfg(feature = "service-player")]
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
        #[cfg(feature = "service-player")]
        if let Some((_, relay)) = &self.service {
            let (url, registration) = relay.media_url(&url)?;
            return Ok(NativeMediaUrl {
                url,
                _registration: Some(registration),
            });
        }
        Ok(NativeMediaUrl {
            url,
            #[cfg(feature = "service-player")]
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
        snapshot: bool,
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
            if snapshot {
                segments.push("snapshot");
            }
        }
        self.authorized_request(method, url, credential).await
    }

    pub async fn verify_local_service(&self) -> Result<()> {
        #[cfg(feature = "service-player")]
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
        #[cfg(feature = "service-player")]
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

    /// Only network waits may yield to a final sample or a foreground watch.
    /// Never cancel a blocking journal replacement or its state transition.
    pub fn interrupt_on(&mut self, signal: Option<tokio::sync::watch::Receiver<()>>) {
        self.interrupt = signal;
    }

    async fn network<T>(&self, request: impl Future<Output = Result<T>>) -> Result<T> {
        let Some(mut signal) = self.interrupt.clone() else {
            return request.await;
        };
        tokio::select! {
            biased;
            _ = signal.changed() => anyhow::bail!("progress request deferred"),
            response = request => response,
        }
    }

    pub fn unreadable_journal(&self) -> bool {
        Journal::read(&self.path).is_err()
    }

    async fn snapshot(
        &self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
    ) -> Result<FileProgressSnapshot> {
        self.request(Method::GET, key, torrent_id, true, credential)
            .await?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .map_err(Into::into)
    }

    async fn gone(&self, collection: &str, id: &str, credential: Option<&str>) -> Result<bool> {
        let mut url = self.origin.clone();
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid local origin"))?
            .clear()
            .extend(["api", "v1", collection, id]);
        let response = self
            .authorized_request(Method::GET, url, credential)
            .await?
            .send()
            .await?;
        Ok(response.status() == StatusCode::NOT_FOUND && problem_is(response, "not-found").await?)
    }

    async fn replacement(
        &self,
        entry: &PendingSave,
        credential: Option<&str>,
    ) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Page {
            items: Vec<Registration>,
        }
        #[derive(Deserialize)]
        struct Registration {
            id: String,
            info_hashes: Vec<Hash>,
        }
        #[derive(Deserialize)]
        struct Hash {
            value: String,
        }

        let mut url = self.origin.join("/api/v1/torrents")?;
        url.query_pairs_mut()
            .append_pair("retention", "any")
            .append_pair("info_hash", &entry.key.info_hash);
        let page = self
            .authorized_request(Method::GET, url, credential)
            .await?
            .send()
            .await?
            .error_for_status()?
            .json::<Page>()
            .await?;
        Ok(page
            .items
            .into_iter()
            .find(|item| {
                item.id != entry.torrent_id
                    && item
                        .info_hashes
                        .iter()
                        .any(|hash| hash.value == entry.key.info_hash)
            })
            .map(|item| item.id))
    }

    async fn submit(
        &self,
        entry: &PendingSave,
        credential: Option<&str>,
        admit: &impl Fn() -> bool,
    ) -> Result<Outcome> {
        for attempt in 0..2 {
            let request = self
                .request(
                    Method::PUT,
                    &entry.key,
                    &entry.torrent_id,
                    false,
                    credential,
                )
                .await?;
            ensure!(admit(), "progress save was canceled");
            let response = match request.json(&entry.checkpoint).send().await {
                Ok(response) => response,
                Err(_) if attempt == 0 => continue,
                Err(error) => return Err(error.into()),
            };
            match response.status() {
                StatusCode::CONFLICT => {
                    ensure!(
                        problem_is(response, "stale-progress-save").await?,
                        "progress is temporarily unavailable"
                    );
                    return Ok(Outcome::Superseded);
                }
                StatusCode::NOT_FOUND => {
                    ensure!(admit(), "progress recovery was canceled");
                    if self
                        .gone("profiles", &entry.key.profile_id, credential)
                        .await?
                        || (!entry.temporary
                            && admit()
                            && self.gone("torrents", &entry.torrent_id, credential).await?)
                    {
                        return Ok(Outcome::Superseded);
                    }
                    if entry.temporary
                        && admit()
                        && problem_is(response, "not-found").await?
                        && let Some(id) = self.replacement(entry, credential).await?
                    {
                        return Ok(Outcome::Readded(id));
                    }
                    anyhow::bail!("progress target is unavailable")
                }
                StatusCode::OK | StatusCode::CREATED => {
                    if let Ok(saved) = response.json::<Progress>().await
                        && saved.revision.is_some()
                        && saved.file_id == entry.key.file_id
                    {
                        return Ok(Outcome::Saved(Box::new(saved)));
                    }
                }
                _ => anyhow::bail!("progress request failed with {}", response.status()),
            }
        }
        anyhow::bail!("progress reply was not confirmed")
    }

    async fn remove_rejected(&mut self, journal: &mut Journal, index: usize) -> Result<()> {
        let id = journal.pending.remove(index).checkpoint.checkpoint_id;
        if let Err(error) = self.persist(journal).await {
            // Bound the set by the journal even if a failed sync actually
            // replaced the file or the user removed it between attempts.
            self.rejected_checkpoints.retain(|known| {
                journal
                    .pending
                    .iter()
                    .any(|other| other.checkpoint.checkpoint_id == *known)
            });
            self.rejected_checkpoints.insert(id);
            return Err(error);
        }
        self.rejected_checkpoints.remove(&id);
        Ok(())
    }

    // Advance atomically from the dispatched request to a queued final
    // sample, then to the optional position after the viewed mark.
    async fn settle(
        &mut self,
        journal: &mut Journal,
        index: usize,
        credential: Option<&str>,
        admit: &impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        let mut rebound = false;
        loop {
            let entry = &mut journal.pending[index];
            if self
                .rejected_checkpoints
                .contains(&entry.checkpoint.checkpoint_id)
            {
                self.remove_rejected(journal, index).await?;
                return Ok(None);
            }
            let result = self.network(self.submit(entry, credential, admit)).await?;
            if let Outcome::Readded(id) = result {
                ensure!(!rebound && admit(), "temporary registration changed again");
                rebound = true;
                entry.torrent_id = id;
                self.persist(journal).await?;
                continue;
            }
            let active = self.confirmed.as_ref().is_some_and(|watch| {
                watch.key == entry.key && watch.revision == entry.checkpoint.expected_revision
            });
            let Outcome::Saved(progress) = result else {
                // Active built-in writers receive a specific suspension notice.
                if !active || self.built_in.is_none() {
                    self.record_failure(&entry.key.profile_id);
                }
                if active {
                    self.confirmed = None;
                }
                self.remove_rejected(journal, index).await?;
                return Ok(None);
            };
            let revision = progress
                .revision
                .clone()
                .context("missing checkpoint revision")?;
            let next = entry
                .following
                .take()
                .map(|sample| checkpoint(revision.clone(), sample, progress.viewed))
                .transpose()?;
            let done = next.is_none();
            let confirmed_sample = done.then(|| sample_ms(&entry.checkpoint.progress));
            if let Some(next) = next {
                entry.checkpoint = next;
                entry.following = entry.after_viewed.take();
            } else {
                journal.pending.remove(index);
            }
            self.persist(journal).await?;
            if active && let Some(watch) = &mut self.confirmed {
                watch.revision = revision;
                watch.viewed = progress.viewed;
                if let Some(visit) = &mut self.built_in {
                    visit.confirmed_sample_ms = confirmed_sample;
                }
            }
            if done {
                return Ok(Some(*progress));
            }
        }
    }

    // Only a new watch may adopt an unrelated revision. Recovery of a
    // competing save must never authorize the old watch to write again.
    pub async fn begin_watch(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        admit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        if let Some(visit) = self.built_in.take()
            && self.confirmed.is_none()
        {
            // A new watch replaces the writer before its suspension was reported.
            self.record_failure(&visit.profile_id);
        }
        self.replaying = false;
        self.confirmed = None;
        let settled = self
            .retry_pending(key, torrent_id, credential, &admit)
            .await;
        ensure!(admit(), "progress recovery was canceled");
        let snapshot = self.snapshot(key, torrent_id, credential).await?;
        if settled.is_ok() && admit() {
            self.confirmed = Some(Watch {
                torrent_id: torrent_id.to_owned(),
                key: key.clone(),
                revision: snapshot.revision,
                viewed: snapshot.progress.as_ref().is_some_and(|p| p.viewed),
                temporary: snapshot.temporary,
            });
        }
        Ok(snapshot.progress)
    }

    pub fn built_in_visit(
        &mut self,
        key: &ProgressKey,
        authority: ProgressAuthority,
    ) -> Option<u64> {
        let watch = self.confirmed.as_ref().filter(|watch| watch.key == *key)?;
        self.next_visit = self.next_visit.checked_add(1)?;
        self.built_in = Some(BuiltInVisit {
            profile_id: key.profile_id.clone(),
            torrent_id: watch.torrent_id.clone(),
            writer: self.next_visit,
            authority,
            last_sequence: 0,
            last_was_final: false,
            confirmed_sample_ms: None,
        });
        Some(self.next_visit)
    }

    pub fn visit_key(
        &self,
        visit: u64,
        profile: &str,
        torrent: &str,
        file: &str,
    ) -> Option<ProgressKey> {
        let watch = self.confirmed.as_ref()?;
        let current = self.built_in.as_ref()?;
        (current.writer == visit
            && current.authority.admits_write()
            && watch.key.profile_id == profile
            && current.torrent_id == torrent
            && watch.key.file_id == file)
            .then(|| watch.key.clone())
    }

    // Called under the recovery lock after validating the visit. IPC dispatch
    // can deliver an interrupted periodic save after the final sample.
    pub fn is_new_sequence(&self, sequence: u64) -> bool {
        self.built_in
            .as_ref()
            .is_some_and(|visit| sequence > visit.last_sequence)
    }

    // Only durable samples can supersede an earlier IPC delivery. A failed
    // journal write must leave its sequence eligible for a later retry.
    pub fn record_sequence(&mut self, sequence: u64, terminal: bool) {
        if let Some(visit) = &mut self.built_in {
            visit.last_sequence = sequence;
            visit.last_was_final = terminal;
        }
    }

    fn record_failure(&mut self, profile: &str) {
        // Coalesce notices by profile and bound history even across profile deletion.
        self.failed_profiles.retain(|id| id != profile);
        if self.failed_profiles.len() == JOURNAL_ENTRY_LIMIT {
            self.failed_profiles.pop_front();
        }
        self.failed_profiles.push_back(profile.to_owned());
    }

    // A rejected report belongs to the outgoing identity. Preserve the
    // warning for its profile without targeting a writer from that session.
    pub fn retain_undelivered_report(&mut self, profile: &str, report: RecoveryReport) {
        if report.previous_failed || report.suspended_writer.is_some() {
            self.record_failure(profile);
        }
    }

    pub fn has_failure(&self, profile: &str) -> bool {
        self.failed_profiles.iter().any(|id| id == profile)
    }

    // A stale response revokes the watch before journal cleanup. Keep the
    // visit until a save response or a successful poll can report suspension.
    pub fn take_suspended_writer(&mut self, profile: &str) -> Option<u64> {
        if self.confirmed.is_some() || self.built_in.as_ref()?.profile_id != profile {
            return None;
        }
        let visit = self.built_in.take()?;
        if visit.authority.admits_write() {
            Some(visit.writer)
        } else {
            self.record_failure(profile);
            None
        }
    }

    pub fn can_save(&self, key: &ProgressKey) -> bool {
        self.watch_revision(key).is_some()
    }

    pub fn watch_revision(&self, key: &ProgressKey) -> Option<&str> {
        self.confirmed
            .as_ref()
            .filter(|watch| watch.key == *key)
            .map(|watch| watch.revision.as_str())
    }

    async fn retry_pending(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        admit: &impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        let mut journal = self.read().await?;
        let Some(index) = journal.pending.iter().position(|entry| entry.key == *key) else {
            return Ok(None);
        };
        if journal.pending[index].temporary && journal.pending[index].torrent_id != torrent_id {
            journal.pending[index].torrent_id = torrent_id.to_owned();
            self.persist(&journal).await?;
        }
        self.settle(&mut journal, index, credential, admit).await
    }

    pub async fn recover_while(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        admit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        let saved = self
            .retry_pending(key, torrent_id, credential, &admit)
            .await?;
        ensure!(
            self.can_save(key),
            "progress saving is suspended for this watch"
        );
        Ok(saved)
    }

    /// Recover saves even when the finished file is no longer open. The
    /// caller only supplies credentials for the current authenticated profile.
    /// A temporary torrent that has disappeared is retried on re-add.
    pub async fn recover_pending(
        &mut self,
        profile_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<RecoveryReport> {
        let mut journal = self.read().await?;
        ensure!(may_submit(), "progress recovery was canceled");
        // A deleted profile cannot become active again. If the journal fills,
        // check one other entry for permanent removal without ever submitting
        // its progress under the active profile.
        // Cleanup can fail before we attempt a replay. Advance each
        // cursor only when selecting work for that operation.
        if journal.pending.len() == JOURNAL_ENTRY_LIMIT {
            let index = self.cleanup_cursor % JOURNAL_ENTRY_LIMIT;
            self.cleanup_cursor = self.cleanup_cursor.wrapping_add(1);
            let entry = &journal.pending[index];
            if entry.key.profile_id != profile_id
                && (self
                    .rejected_checkpoints
                    .contains(&entry.checkpoint.checkpoint_id)
                    || self
                        .network(self.gone("profiles", &entry.key.profile_id, credential))
                        .await?
                    || (!entry.temporary
                        && may_submit()
                        && self
                            .network(self.gone("torrents", &entry.torrent_id, credential))
                            .await?))
            {
                self.remove_rejected(&mut journal, index).await?;
            }
        }
        // Limit each background poll to one replay so a slow endpoint cannot
        // monopolize the player lock for the entire backlog.
        let candidates = journal
            .pending
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| (entry.key.profile_id == profile_id).then_some(i))
            .collect::<Vec<_>>();
        if !candidates.is_empty() {
            let index = candidates[self.retry_cursor % candidates.len()];
            self.retry_cursor = self.retry_cursor.wrapping_add(1);
            // Failed saves stay pending. Re-read the journal below because
            // settlement may have advanced to a queued final save.
            let _ = self
                .settle(&mut journal, index, credential, &may_submit)
                .await;
        }
        ensure!(may_submit(), "progress recovery was canceled");
        let remaining = self.read().await?;
        ensure!(may_submit(), "progress recovery was canceled");
        let pending = remaining.pending.len() == JOURNAL_ENTRY_LIMIT
            || remaining
                .pending
                .iter()
                .any(|entry| entry.key.profile_id == profile_id);
        let suspended_writer = self.take_suspended_writer(profile_id);
        let previous_failed = self
            .failed_profiles
            .iter()
            .position(|id| id == profile_id)
            .and_then(|i| self.failed_profiles.remove(i))
            .is_some();
        Ok(RecoveryReport {
            pending,
            previous_failed,
            suspended_writer,
        })
    }

    /// Recovery for another file must preserve the active file's revision
    /// in case its next completion arrives while the server is unreachable.
    pub async fn recover_outgoing(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<()> {
        self.retry_pending(key, torrent_id, credential, &may_submit)
            .await
            .map(|_| ())
    }

    /// Keep the outgoing file's revision if the service can no longer receive
    /// the incoming file's playback request. A recovery failure alone still
    /// permits playback with an unconfirmed progress save.
    pub async fn recover_for_handoff(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<Result<Option<Progress>>> {
        let outgoing_revision = self.confirmed.clone();
        let replaying = self.replaying;
        // Reopening an episode starts a new watch. Only a checkpoint still
        // in the journal can block it. A superseded save is reported through
        // failed_profiles and must not suppress the winner's snapshot.
        let result = self
            .begin_watch(key, torrent_id, credential, &may_submit)
            .await;
        let handoff = self.verify_local_service().await.and_then(|()| {
            ensure!(may_submit(), "playback handoff was canceled");
            Ok(())
        });
        if let Err(error) = handoff {
            self.confirmed = outgoing_revision;
            self.replaying = replaying;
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

    pub async fn has_pending(&self, key: &ProgressKey) -> Result<bool> {
        Ok(self
            .read()
            .await?
            .pending
            .iter()
            .any(|entry| entry.key == *key))
    }

    pub async fn has_retained_completion(&self, key: &ProgressKey) -> Result<bool> {
        Ok(self.read().await?.pending.iter().any(|entry| {
            entry.key == *key
                && (at_end(&entry.checkpoint.progress)
                    || entry.following.as_ref().is_some_and(at_end))
        }))
    }

    #[cfg(test)]
    pub fn seed_watch(&mut self, key: &ProgressKey, torrent_id: &str) {
        self.confirmed = Some(Watch {
            key: key.clone(),
            torrent_id: torrent_id.into(),
            revision: "original".into(),
            viewed: false,
            temporary: true,
        });
    }

    pub fn replay_started(&mut self) {
        self.replaying = true;
    }

    /// Promotion preserves the revision across re-addition. Future writes
    /// and queued retries must target the promoted registration.
    pub async fn promoted(&mut self, torrent_id: &str, info_hash: &str) -> Result<()> {
        if let Some(watch) = &mut self.confirmed
            && watch.key.info_hash == info_hash
            && watch.temporary
        {
            watch.torrent_id = torrent_id.to_owned();
            watch.temporary = false;
        }
        let mut journal = self.read().await?;
        let mut changed = false;
        for entry in &mut journal.pending {
            if entry.temporary && entry.key.info_hash == info_hash {
                entry.torrent_id = torrent_id.to_owned();
                entry.temporary = false;
                changed = true;
            }
        }
        if changed {
            self.persist(&journal).await?;
        }
        Ok(())
    }

    /// Journal a viewed sample overtaken by a backward seek or replay.
    pub async fn retain_viewed(
        &mut self,
        key: &ProgressKey,
        sample: ProgressUpdate,
        admit: &impl Fn() -> bool,
    ) -> Result<()> {
        ensure!(
            valid_sample(sample.position_seconds, sample.duration_seconds)
                && reaches_viewed(&sample),
            "invalid viewed sample"
        );
        if sample.position_seconds >= sample.duration_seconds {
            self.replaying = false;
        }
        self.stage_save(key, None, sample, true, admit).await?;
        Ok(())
    }

    pub async fn save(
        &mut self,
        key: &ProgressKey,
        credential: Option<&str>,
        sample: ProgressUpdate,
        terminal: bool,
        may_submit: impl Fn() -> bool,
    ) -> Result<Progress> {
        self.save_at_sequence(key, credential, sample, terminal, None, may_submit)
            .await?
            .context("missing progress for a companion save")
    }

    pub async fn save_at_sequence(
        &mut self,
        key: &ProgressKey,
        credential: Option<&str>,
        sample: ProgressUpdate,
        terminal: bool,
        sequence: Option<u64>,
        may_submit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        // An invalid checkpoint would be retried indefinitely, blocking later saves.
        ensure!(
            valid_sample(sample.position_seconds, sample.duration_seconds),
            "invalid playback sample"
        );
        if sample.position_seconds >= sample.duration_seconds {
            self.replaying = false;
        }
        if terminal
            && let Some(sequence) = sequence
            && self
                .built_in
                .as_ref()
                // Only a periodic save can be promoted by an unchanged close.
                // Separate final events must still check the server revision.
                .filter(|visit| !visit.last_was_final)
                .and_then(|visit| visit.confirmed_sample_ms)
                == Some(sample_ms(&sample))
        {
            self.record_sequence(sequence, true);
            return Ok(None);
        }
        // A periodic viewed mark must reach the journal before waiting on
        // an older checkpoint. A seek or close can interrupt that wait.
        let retain = terminal || reaches_viewed(&sample);
        let (mut journal, index) = self
            .stage_save(key, credential, sample, retain, &may_submit)
            .await?;
        if let Some(sequence) = sequence {
            self.record_sequence(sequence, terminal);
        }
        self.settle(&mut journal, index, credential, &may_submit)
            .await?
            .context("another save superseded this checkpoint")
            .map(Some)
    }

    // A lost final or viewed sample has no journal entry to warn about on
    // the next poll. Keep the failure visible even if storage recovers.
    async fn stage_save(
        &mut self,
        key: &ProgressKey,
        credential: Option<&str>,
        sample: ProgressUpdate,
        terminal: bool,
        may_submit: &impl Fn() -> bool,
    ) -> Result<(Journal, usize)> {
        let prepared = self
            .prepare_save(key, credential, sample, terminal, may_submit)
            .await;
        // A queued viewed mark must be followed by a backward seek even
        // if it lands exactly on the previous confirmed position.
        if prepared.is_ok()
            && let Some(visit) = &mut self.built_in
        {
            visit.confirmed_sample_ms = None;
        }
        if terminal && prepared.is_err() && may_submit() && self.can_save(key) {
            self.record_failure(&key.profile_id);
        }
        prepared
    }

    async fn prepare_save(
        &mut self,
        key: &ProgressKey,
        credential: Option<&str>,
        sample: ProgressUpdate,
        terminal: bool,
        may_submit: &impl Fn() -> bool,
    ) -> Result<(Journal, usize)> {
        let mut journal = self.read().await?;
        ensure!(may_submit(), "progress save was canceled");
        // Retrying a previous save cannot acknowledge a newer periodic sample.
        // Keep the new sample in memory until the earlier revision is confirmed.
        if !terminal && let Some(index) = journal.pending.iter().position(|entry| entry.key == *key)
        {
            ensure!(
                self.watch_revision(key)
                    == Some(journal.pending[index].checkpoint.expected_revision.as_str()),
                "a different watch has a pending save"
            );
            self.settle(&mut journal, index, credential, may_submit)
                .await?
                .context("another save superseded this checkpoint")?;
            ensure!(may_submit(), "progress save was canceled");
        }
        let watch = self
            .confirmed
            .as_ref()
            .filter(|watch| watch.key == *key)
            .context("progress saving is suspended for this watch")?;
        let index = if let Some(index) = journal.pending.iter().position(|entry| entry.key == *key)
        {
            let previous = &mut journal.pending[index];
            ensure!(
                previous.checkpoint.expected_revision == watch.revision,
                "a different watch has a pending save"
            );
            let sent = &previous.checkpoint.progress;
            let queued_eof = previous.following.as_ref().is_some_and(at_end);
            // Pausing and closing can flush the same position twice. A
            // near-end position can round to the same millisecond as EOF.
            if terminal
                && previous.following.is_none()
                && sample_ms(sent) == sample_ms(&sample)
                && at_end(sent) == at_end(&sample)
            {
                return Ok((journal, index));
            }
            // A reset position after EOF is not a replay. Only a new playback
            // event permits a later position to follow an unconfirmed EOF.
            if terminal
                && self.replaying
                && sample.position_seconds > 0.
                && (at_end(sent) || queued_eof)
            {
                if queued_eof {
                    previous.after_viewed = Some(sample);
                } else {
                    previous.following = Some(sample);
                }
                self.persist(&journal).await?;
            } else if terminal && !at_end(sent) && !queued_eof {
                let only_viewed_mark = !sent.viewed
                    && !reaches_viewed(sent)
                    && previous.following.as_ref().is_some_and(reaches_viewed);
                if only_viewed_mark && !reaches_viewed(&sample) {
                    previous.after_viewed = Some(sample);
                } else {
                    previous.following = Some(sample);
                    previous.after_viewed = None;
                }
                self.persist(&journal).await?;
            } else if terminal && at_end(&sample) {
                // A second completion supersedes a partial replay.
                let partial = if queued_eof {
                    &mut previous.after_viewed
                } else {
                    &mut previous.following
                };
                if partial.take().is_some() {
                    self.persist(&journal).await?;
                }
            }
            index
        } else {
            let index = journal.pending.len();
            journal.pending.push(PendingSave {
                key: key.clone(),
                torrent_id: watch.torrent_id.clone(),
                temporary: watch.temporary,
                checkpoint: checkpoint(watch.revision.clone(), sample, watch.viewed)?,
                following: None,
                after_viewed: None,
            });
            self.persist(&journal).await?;
            index
        };
        Ok((journal, index))
    }
}

async fn problem_is(response: reqwest::Response, kind: &str) -> Result<bool> {
    let problem = response.json::<serde_json::Value>().await?;
    Ok(problem["type"] == format!("tag:skunkie.github.io,2026:torrplay/problems/{kind}"))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    use serde_json::{Value, json};

    use super::*;

    type MockRequest = (String, Value);

    fn pending() -> PendingSave {
        PendingSave {
            key: ProgressKey {
                profile_id: "person".into(),
                info_hash: "a".repeat(40),
                file_id: "episode".into(),
            },
            torrent_id: "old-torrent".into(),
            temporary: true,
            checkpoint: checkpoint(
                "original".into(),
                ProgressUpdate {
                    position_seconds: 95.,
                    duration_seconds: 100.,
                    viewed: false,
                },
                false,
            )
            .unwrap(),
            following: None,
            after_viewed: None,
        }
    }

    #[test]
    fn a_viewed_sample_survives_reopening_the_journal() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        Journal {
            format_version: VERSION,
            pending: vec![pending()],
        }
        .write(&recovery.path)?;
        let reopened = ProgressRecovery::new("http://127.0.0.1:23456/".parse()?, directory.path())?;
        let journal = Journal::read(&reopened.path)?;
        let entry = &journal.pending[0];
        assert_eq!(entry.key, pending().key);
        assert_eq!(entry.checkpoint.progress.position_seconds, 95.);
        Ok(())
    }

    fn request_on(connection: &mut TcpStream) -> Result<MockRequest> {
        connection.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        let mut reader = BufReader::new(connection);
        let mut start = String::new();
        reader.read_line(&mut start)?;
        let mut length = 0;

        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse::<usize>()?;
            }
        }
        let mut contents = vec![0; length];
        reader.read_exact(&mut contents)?;
        let body = if contents.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&contents)?
        };
        Ok((start, body))
    }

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
printf '%s\n' '{"event":"switch","direction":"next","position":42,"duration":100}'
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
                let (mut inspect, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET /api/v1/torrents/old-torrent "));
                reply(&mut inspect, json!({}))?;
            }

            if failure == FailedDuring::EpisodeSwitch {
                let (mut outgoing, (line, body)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT "));
                assert_eq!(body["progress"]["position_seconds"], 42.);
                reply(&mut outgoing, saved("outgoing", 42.))?;
            }
            let (mut issue, (line, request)) = next_request(&listener, deadline)?;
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

            let (mut missing, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET /api/v1/torrents/old-torrent "));
            missing.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            Ok(())
        });

        let fixture = pending();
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
        let (_sender, requests) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let (file, _current) = watch::channel(playback.key.file_id.clone());
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        let order = if playback.series {
            recovery.confirmed = Some(Watch {
                key: playback.key.clone(),
                torrent_id: playback.torrent_id.clone(),
                revision: "original".into(),
                viewed: false,
                temporary: true,
            });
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
                requests,
                ready,
                unconfirmed: Arc::default(),
                stopped: Arc::default(),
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
        let journal_path = directory.path().join("player-progress.json");
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(17);
            let next = || next_request(&listener, deadline);
            let mut revision = "original";
            for (next_revision, position) in [("periodic", 20.0), ("closing", 42.0)] {
                let (mut save, (line, body)) = next()?;
                assert!(line.starts_with("PUT "));
                if next_revision == "periodic" {
                    request_finish.send(SessionAction::Finish)?;
                    // Withhold the original reply. Before retrying, a crash must
                    // already be recoverable from the on-disk pair of samples.
                    let (retry, (_, replay)) = next()?;
                    assert_eq!(replay, body);
                    let retained = Journal::read(&journal_path)?;
                    assert_eq!(
                        retained.pending[0]
                            .following
                            .as_ref()
                            .unwrap()
                            .position_seconds,
                        42.
                    );
                    save = retry;
                }
                assert_eq!(body["expected_revision"], revision);
                assert_eq!(body["progress"]["position_seconds"], position);
                reply(
                    &mut save,
                    json!({
                        "revision":next_revision,"file_id": "episode", "position_seconds": position, "duration_seconds": 100.0,
                        "completion_ratio": position / 100.0, "viewed": false, "viewed_at": null,
                        "updated_at": "2026-10-19T20:15:00Z",
                        "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"}
                    }),
                )?;
                revision = next_revision;
            }
            Ok(())
        });
        let fixture = pending();
        let playback = FilePlayback {
            key: fixture.key,
            torrent_id: fixture.torrent_id,
            credential: None,
            start_at: None,
            title: None,
            series: false,
        };
        let companion = start_test_companion(&player, &origin).await?;
        let (_sender, requests) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let (file, _current) = watch::channel(playback.key.file_id.clone());
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        recovery.confirmed = Some(Watch {
            torrent_id: playback.torrent_id.clone(),
            key: playback.key.clone(),
            revision: "original".into(),
            viewed: false,
            temporary: true,
        });
        let media = recovery.native_media_url(origin.clone())?;
        let session = companion.run(
            &mut recovery,
            playback,
            media,
            EpisodeNavigation::new(EpisodeOrder::default(), origin, file),
            SessionControl {
                action: stop,
                requests,
                ready,
                unconfirmed: Arc::default(),
                stopped: Arc::default(),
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
    async fn an_exact_completion_survives_a_pending_position_in_the_same_millisecond() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let mut recovery =
            ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        let entry = pending();
        recovery.seed_watch(&entry.key, &entry.torrent_id);
        let mut sample = entry.checkpoint.progress;
        sample.position_seconds = 99.9999;
        recovery
            .retain_viewed(&entry.key, sample.clone(), &|| true)
            .await?;
        assert!(!recovery.has_retained_completion(&entry.key).await?);
        sample.position_seconds = sample.duration_seconds;
        recovery.retain_viewed(&entry.key, sample, &|| true).await?;
        assert!(recovery.has_retained_completion(&entry.key).await?);
        Ok(())
    }

    #[tokio::test]
    async fn only_a_retained_eof_can_confirm_completion() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        for queued in [false, true] {
            let mut entry = pending();
            let key = entry.key.clone();
            if queued {
                entry.following = Some(entry.checkpoint.progress.clone());
                entry.checkpoint.progress.position_seconds = 30.;
            }
            for position in [95., 100.] {
                let last = entry
                    .following
                    .as_mut()
                    .unwrap_or(&mut entry.checkpoint.progress);
                last.position_seconds = position;
                Journal {
                    format_version: VERSION,
                    pending: vec![entry.clone()],
                }
                .write(&recovery.path)?;
                assert!(recovery.has_pending(&key).await?);
                assert_eq!(
                    recovery.has_retained_completion(&key).await?,
                    position == 100.,
                    "queued={queued}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_empty_journal_does_not_confirm_a_lost_completion() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut recovery =
            ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        let fixture = pending();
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
            let (save, (line, first)) = next()?;
            assert!(line.starts_with("PUT "));
            assert_eq!(first["progress"]["position_seconds"], 100.0);
            drop(save);
            let (lost, (_, retry)) = next()?;
            assert_eq!(retry, first);
            drop(lost);
            if switch_episodes {
                let (mut grant, (line, _)) = next()?;
                assert!(line.starts_with("POST /api/v1/playback-tokens "));
                grant.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
                drop(grant);
                for _ in 0..2 {
                    let (unavailable, (line, retry)) = next()?;
                    assert!(line.contains("/progress/episode "));
                    assert_eq!(retry, first);
                    drop(unavailable);
                }
                let (mut incoming, (line, _)) = next()?;
                assert!(line.contains("/progress/next-episode/snapshot"));
                reply(&mut incoming, snapshot("incoming-revision"))?;
            }
            let (mut retry, (line, body)) = next()?;
            assert!(line.starts_with("PUT "));
            assert_eq!(body, first);
            reply(
                &mut retry,
                json!({
                    "revision":"completed","file_id": "episode", "position_seconds": 0.0, "duration_seconds": 100.0,
                    "completion_ratio": 1.0, "viewed": true, "viewed_at": null,
                    "updated_at": "2026-10-19T20:15:00Z",
                    "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"}
                }),
            )?;
            Ok(())
        });
        let recovery = run_completion_session(
            directory.path(),
            origin,
            server,
            switch_episodes,
            Default::default(),
            Default::default(),
        )
        .await?;
        if switch_episodes {
            let watch = recovery
                .confirmed
                .context("the active episode's revision")?;
            assert_eq!(watch.key.file_id, "next-episode");
            assert_eq!(watch.revision, "incoming-revision");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stale_completion_reopens_from_the_competing_save_after_switching_back() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            r#"#!/bin/sh
set -eu
read -r url
printf '%s\n' '{"event":"position","position":20,"duration":100}'
read -r buttons
printf '%s\n' '{"event":"completed","position":100,"duration":100}' '{"event":"switch","direction":"next","completed":true}'
read -r next
printf '%s\n' '{"event":"switch","direction":"previous","sequence":1}'
read -r previous
case "$previous" in l*'"start_at":37.0'*) ;; *) exit 2 ;; esac
printf '%s\n' '{"event":"closed","position":42,"duration":100,"sequence":2}'
"#,
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let unconfirmed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let status = unconfirmed.clone();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saving_stopped = stopped.clone();
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let next = || next_request(&listener, deadline);
            let (mut save, (_, body)) = next()?;
            assert_eq!(body["progress"]["position_seconds"], 100.);
            problem(&mut save, 409, "stale-progress-save")?;
            for file in ["next-episode", "episode"] {
                let (mut grant, (line, _)) = next()?;
                // The stale writer stops before switching, while the next
                // episode gets a new writer despite the previous failure.
                assert_eq!(
                    saving_stopped.load(std::sync::atomic::Ordering::Acquire),
                    file == "next-episode"
                );
                if file == "episode" {
                    // The companion loaded the next file and is still running.
                    assert!(status.load(std::sync::atomic::Ordering::Acquire));
                }
                assert!(line.starts_with("POST /api/v1/playback-tokens "));
                grant.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
                drop(grant);
                let (mut request, (line, _)) = next()?;
                assert!(line.contains(&format!("/progress/{file}/snapshot")));
                let mut response = snapshot("competitor");
                if file == "episode" {
                    response["progress"] = saved("competitor", 37.);
                }
                reply(&mut request, response)?;
            }
            let (mut close, (line, body)) = next()?;
            assert!(line.contains("/progress/episode "));
            assert_eq!(body["expected_revision"], "competitor");
            assert_eq!(body["progress"]["position_seconds"], 42.);
            reply(&mut close, saved("final", 42.))
        });
        let recovery =
            run_completion_session(directory.path(), origin, server, true, unconfirmed, stopped)
                .await?;
        assert!(recovery.has_failure("person"));
        assert_eq!(recovery.watch_revision(&pending().key), Some("final"));
        Ok(())
    }

    #[cfg(unix)]
    async fn run_completion_session(
        directory: &Path,
        origin: Url,
        server: tokio::task::JoinHandle<Result<()>>,
        switch_episodes: bool,
        unconfirmed: Arc<std::sync::atomic::AtomicBool>,
        stopped: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<ProgressRecovery> {
        use tokio::sync::{mpsc, oneshot, watch};

        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
        };

        let fixture = pending();
        let playback = FilePlayback {
            key: fixture.key,
            torrent_id: fixture.torrent_id,
            credential: None,
            start_at: None,
            title: None,
            series: false,
        };
        let companion = start_test_companion(&directory.join("player"), &origin).await?;
        let (action, stop) = watch::channel(SessionAction::Play);
        let (_sender, requests) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let (file, _current) = watch::channel(playback.key.file_id.clone());
        let mut recovery = ProgressRecovery::new(origin.clone(), directory)?;
        recovery.confirmed = Some(Watch {
            torrent_id: playback.torrent_id.clone(),
            key: playback.key.clone(),
            revision: "original".into(),
            viewed: false,
            temporary: true,
        });
        let order = if switch_episodes {
            EpisodeOrder::from_numbered(vec![
                ((1, 1), playback.key.file_id.clone()),
                ((1, 2), "next-episode".into()),
            ])
        } else {
            EpisodeOrder::default()
        };
        let control = SessionControl {
            action: stop,
            requests,
            ready,
            unconfirmed,
            stopped,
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
        Ok(recovery)
    }

    fn snapshot(revision: &str) -> Value {
        json!({"revision":revision,"temporary":true,"progress":null,"links":{"self":"/snapshot","progress":"/"}})
    }

    fn saved(revision: &str, position: f64) -> Value {
        json!({"revision":revision,"file_id":"episode","position_seconds":position,"duration_seconds":100.0,"completion_ratio":position/100.0,
            "viewed":true,"viewed_at":"2026-10-19T20:15:00Z","updated_at":"2026-10-19T20:15:00Z",
            "links":{"self":"/","profile":"/","torrent":"/","file":"/","content":"/"}})
    }

    #[test]
    fn incompatible_and_full_journals_preserve_existing_saves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("player-progress.json");
        for bytes in [r#"{"pending":[]}"#, r#"{"format_version":2,"pending":[]}"#] {
            fs::write(&path, bytes)?;
            assert!(Journal::read(&path).is_err());
            assert_eq!(fs::read_to_string(&path)?, bytes);
        }
        let mut journal = Journal {
            format_version: VERSION,
            pending: vec![pending(); JOURNAL_ENTRY_LIMIT],
        };
        journal.write(&path)?;
        journal.pending.push(pending());
        assert!(journal.write(&path).is_err());
        assert_eq!(Journal::read(&path)?.pending.len(), JOURNAL_ENTRY_LIMIT);
        Ok(())
    }

    fn problem(stream: &mut TcpStream, status: u16, name: &str) -> Result<()> {
        let body = serde_json::to_vec(
            &json!({"type":format!("tag:skunkie.github.io,2026:torrplay/problems/{name}")}),
        )?;
        write!(
            stream,
            "HTTP/1.1 {status} Error\r\nContent-Length: {}\r\nContent-Type: application/problem+json\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        stream.write_all(&body)?;
        Ok(())
    }

    #[tokio::test]
    async fn an_unresolved_save_blocks_a_reopened_watch_even_after_background_recovery()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin, dir.path())?;
        let entry = pending();
        let key = entry.key.clone();
        Journal {
            format_version: VERSION,
            pending: vec![entry],
        }
        .write(&recovery.path)?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(10);
            let next = || next_request(&listener, deadline);
            let (mut missing, (_, original)) = next()?;
            problem(&mut missing, 404, "not-found")?;
            let (mut profile, (url, _)) = next()?;
            assert!(url.starts_with("GET /api/v1/profiles/person "));
            reply(&mut profile, json!({}))?;
            let (mut listing, (url, _)) = next()?;
            assert!(url.contains("retention=any&info_hash="));
            reply(&mut listing, json!({"items":[]}))?;
            let (mut unavailable, (url, body)) = next()?;
            assert!(url.contains("/readded/"));
            assert_eq!(body, original);
            problem(&mut unavailable, 409, "lifecycle-conflict")?;
            let (mut read, (url, _)) = next()?;
            assert!(url.contains("/snapshot "));
            reply(&mut read, snapshot("original"))?;
            let (mut retry, (_, body)) = next()?;
            assert_eq!(body, original);
            problem(&mut retry, 409, "stale-progress-save")?;
            Ok(())
        });
        assert!(
            recovery
                .recover_pending("person", None, || true)
                .await?
                .pending
        );
        recovery.begin_watch(&key, "readded", None, || true).await?;
        assert!(!recovery.can_save(&key));
        assert!(
            !recovery
                .recover_pending("person", None, || true)
                .await?
                .pending
        );
        server.await??;
        assert!(!recovery.can_save(&key));
        assert!(recovery.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_samples_cannot_create_or_extend_a_pending_checkpoint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, dir.path())?;
        let entry = pending();
        recovery.seed_watch(&entry.key, &entry.torrent_id);
        let (interrupt, signal) = tokio::sync::watch::channel(());
        interrupt.send_replace(());
        recovery.interrupt_on(Some(signal));
        for existing in [false, true] {
            for (position_seconds, duration_seconds) in [
                (1., 1_000_001.),
                (0., 0.0001),
                (-1., 2.),
                (3., 2.),
                (f64::NAN, 1.),
                (1., f64::INFINITY),
            ] {
                let sample = ProgressUpdate {
                    position_seconds,
                    duration_seconds,
                    viewed: false,
                };
                assert!(
                    recovery
                        .save(&entry.key, None, sample, true, || true)
                        .await
                        .is_err()
                );
            }
            let saved = recovery.read().await?;
            assert_eq!(saved.pending.len(), usize::from(existing));
            if existing {
                assert!(saved.pending[0].following.is_none());
            } else {
                assert!(
                    recovery
                        .save(
                            &entry.key,
                            None,
                            entry.checkpoint.progress.clone(),
                            false,
                            || true
                        )
                        .await
                        .is_err()
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_independent_registration_defers_both_samples_until_temporary_readdition()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin, dir.path())?;
        let mut entry = pending();
        let key = entry.key.clone();
        let mut last = entry.checkpoint.progress.clone();
        last.position_seconds = 25.;
        entry.following = Some(last);
        Journal {
            format_version: VERSION,
            pending: vec![entry],
        }
        .write(&recovery.path)?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(10);
            let next = || next_request(&listener, deadline);
            let (mut first, (url, body)) = next()?;
            assert!(url.contains("/independent/"));
            problem(&mut first, 409, "lifecycle-conflict")?;
            let (mut retry, (_, retried)) = next()?;
            assert_eq!(body, retried);
            problem(&mut retry, 409, "lifecycle-conflict")?;
            let (mut replay, (url, retried)) = next()?;
            assert!(url.contains("/readded/"));
            assert_eq!(body, retried);
            reply(&mut replay, saved("viewed", 0.))?;
            let (mut close, (_, last)) = next()?;
            assert_eq!(last["expected_revision"], "viewed");
            assert_eq!(last["progress"]["position_seconds"], 25.);
            reply(&mut close, saved("closed", 25.))
        });
        assert!(
            recovery
                .retry_pending(&key, "independent", None, &|| true)
                .await
                .is_err()
        );
        let report = recovery.recover_pending("person", None, || true).await?;
        assert!(report.pending && !report.previous_failed);
        recovery
            .retry_pending(&key, "readded", None, &|| true)
            .await?;
        server.await??;
        assert!(recovery.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_full_journal_reports_rejected_finals_once_for_each_affected_profile() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, dir.path())?;
        let entry = pending();
        // A full journal rejects the new final without displacing another save.
        let mut full = Journal {
            format_version: VERSION,
            pending: vec![entry.clone(); JOURNAL_ENTRY_LIMIT],
        };
        for (index, pending) in full.pending.iter_mut().enumerate() {
            pending.key.file_id = format!("other-{index}");
        }
        full.write(&recovery.path)?;
        for profile in ["person", "second"] {
            let mut entry = entry.clone();
            entry.key.profile_id = profile.into();
            recovery.seed_watch(&entry.key, &entry.torrent_id);
            assert!(
                recovery
                    .save(&entry.key, None, entry.checkpoint.progress, true, || true)
                    .await
                    .is_err()
            );
        }
        assert_eq!(recovery.read().await?.pending.len(), JOURNAL_ENTRY_LIMIT);
        full.pending.clear();
        full.write(&recovery.path)?;
        assert!(recovery.has_failure("person"));
        assert!(recovery.has_failure("second"));
        assert!(!recovery.has_failure("other"));
        assert!(
            !recovery
                .recover_pending("other", None, || true)
                .await?
                .previous_failed
        );
        let report = recovery.recover_pending("person", None, || true).await?;
        assert!(!report.pending && report.previous_failed);
        assert!(
            !recovery
                .recover_pending("person", None, || true)
                .await?
                .previous_failed
        );
        assert!(
            recovery
                .recover_pending("second", None, || true)
                .await?
                .previous_failed
        );
        assert!(!recovery.has_failure("person"));
        assert!(!recovery.has_failure("second"));
        Ok(())
    }

    #[tokio::test]
    async fn stale_companion_close_survives_an_empty_background_poll() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin, dir.path())?;
        let entry = pending();
        recovery.seed_watch(&entry.key, &entry.torrent_id);
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let (mut request, _) =
                next_request(&listener, Instant::now() + Duration::from_secs(5))?;
            problem(&mut request, 409, "stale-progress-save")
        });
        assert!(
            recovery
                .save(&entry.key, None, entry.checkpoint.progress, true, || true)
                .await
                .is_err()
        );
        server.await??;
        assert!(recovery.read().await?.pending.is_empty());
        let report = recovery.recover_pending("person", None, || true).await?;
        assert!(report.previous_failed && !report.pending);
        assert_eq!(report.suspended_writer, None);
        Ok(())
    }

    #[tokio::test]
    async fn canceled_poll_and_rejected_report_preserve_the_profile_warning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, dir.path())?;
        recovery.record_failure("person");
        // Revoke admission at the final read, after both earlier checks.
        let checks = std::cell::Cell::new(0);
        let canceled = recovery
            .recover_pending("person", None, || {
                checks.set(checks.get() + 1);
                checks.get() <= 2
            })
            .await;
        assert!(canceled.is_err());
        let report = recovery.recover_pending("person", None, || true).await?;
        assert!(report.previous_failed);
        recovery.retain_undelivered_report("person", report);
        assert!(
            !recovery
                .recover_pending("other", None, || true)
                .await?
                .previous_failed
        );
        assert!(
            recovery
                .recover_pending("person", None, || true)
                .await?
                .previous_failed
        );
        assert!(
            !recovery
                .recover_pending("person", None, || true)
                .await?
                .previous_failed
        );
        Ok(())
    }

    #[tokio::test]
    async fn stale_background_retry_reports_the_revoked_writer() -> Result<()> {
        stale_background_retry(Cleanup::Clean).await
    }

    #[tokio::test]
    async fn stale_writer_is_reported_after_journal_cleanup_fails() -> Result<()> {
        stale_background_retry(Cleanup::Retry).await
    }

    #[tokio::test]
    async fn switching_files_preserves_unreported_suspension_as_previous_failure() -> Result<()> {
        stale_background_retry(Cleanup::SwitchFile).await
    }

    #[tokio::test]
    async fn returning_to_profile_reports_unacknowledged_suspension_as_previous_failure()
    -> Result<()> {
        stale_background_retry(Cleanup::ChangeIdentity).await
    }

    #[tokio::test]
    async fn a_preserved_stale_checkpoint_needs_only_local_cleanup() -> Result<()> {
        stale_background_retry(Cleanup::Preserved).await
    }

    enum Cleanup {
        Preserved,
        Clean,
        Retry,
        SwitchFile,
        ChangeIdentity,
    }

    async fn stale_background_retry(cleanup: Cleanup) -> Result<()> {
        let fail_cleanup = !matches!(cleanup, Cleanup::Clean);
        let switch = matches!(cleanup, Cleanup::SwitchFile);
        let change_identity = matches!(cleanup, Cleanup::ChangeIdentity);
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin, dir.path())?;
        let entry = pending();
        let key = entry.key.clone();
        recovery.seed_watch(&key, &entry.torrent_id);
        let identity = ProgressIdentity::default();
        let writer = recovery.built_in_visit(&key, identity.authority()).unwrap();
        Journal {
            format_version: VERSION,
            pending: vec![entry],
        }
        .write(&recovery.path)?;
        let original = fs::read(&recovery.path)?;
        let path = recovery.path.clone();
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let (mut request, _) =
                next_request(&listener, Instant::now() + Duration::from_secs(5))?;
            if fail_cleanup {
                // Make the journal unavailable after the request was sent.
                fs::remove_file(&path)?;
                fs::create_dir(path)?;
            }
            problem(&mut request, 409, "stale-progress-save")?;
            if switch {
                let (mut read, _) =
                    next_request(&listener, Instant::now() + Duration::from_secs(5))?;
                reply(&mut read, snapshot("new"))?;
            }
            Ok(())
        });
        let result = recovery.recover_pending("person", None, || true).await;
        let report = if fail_cleanup {
            assert!(result.is_err());
            assert!(!recovery.can_save(&key));
            fs::remove_dir(&recovery.path)?;
            if matches!(cleanup, Cleanup::Preserved) {
                // A failed atomic replacement can leave the old bytes readable.
                // The server has closed, so cleanup must succeed offline.
                fs::write(&recovery.path, original)?;
            }
            if change_identity {
                identity.invalidate();
            }
            if switch {
                let mut other = key.clone();
                other.file_id = "next".into();
                recovery
                    .begin_watch(&other, "old-torrent", None, || true)
                    .await?;
                assert!(recovery.can_save(&other));
            }
            recovery.recover_pending("person", None, || true).await?
        } else {
            result?
        };
        server.await??;
        assert!(!report.pending);
        assert_eq!(report.previous_failed, switch || change_identity);
        assert_eq!(
            report.suspended_writer,
            (!switch && !change_identity).then_some(writer)
        );
        let next = recovery.recover_pending("person", None, || true).await?;
        assert!(!next.previous_failed);
        assert_eq!(next.suspended_writer, None);
        assert!(!recovery.can_save(&key));
        Ok(())
    }

    #[test]
    fn invalidating_identity_revokes_the_writer_even_if_the_profile_is_unchanged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, dir.path())?;
        let identity = ProgressIdentity::default();
        let entry = pending();
        recovery.confirmed = Some(Watch {
            key: entry.key.clone(),
            torrent_id: entry.torrent_id.clone(),
            revision: "original".into(),
            viewed: false,
            temporary: true,
        });
        let writer = recovery
            .built_in_visit(&entry.key, identity.authority())
            .unwrap();
        let valid = || {
            recovery
                .visit_key(writer, "person", "old-torrent", "episode")
                .is_some()
        };
        assert!(valid());
        identity.invalidate();
        assert!(identity.authority().admits_write());
        assert!(!valid());
        Ok(())
    }

    #[tokio::test]
    async fn a_background_retry_follows_a_temporary_readdition_without_opening_a_watch()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut recovery = ProgressRecovery::new(
            format!("http://{}/", listener.local_addr()?).parse()?,
            dir.path(),
        )?;
        Journal {
            format_version: VERSION,
            pending: vec![pending()],
        }
        .write(&recovery.path)?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(10);
            let next = || next_request(&listener, deadline);
            let (mut old, (_, original)) = next()?;
            problem(&mut old, 404, "not-found")?;
            let (mut profile, _) = next()?;
            reply(&mut profile, json!({}))?;
            let (mut listing, (url, _)) = next()?;
            assert!(url.contains(&format!("retention=any&info_hash={}", "a".repeat(40))));
            reply(
                &mut listing,
                json!({"items":[
                  {"id":"other","info_hashes":[{"value":"b".repeat(40)}]},
                  {"id":"new","info_hashes":[{"value":"a".repeat(40)}]}
                ]}),
            )?;
            for ready in [false, true] {
                let (mut save, (url, body)) = next()?;
                assert!(url.contains("/new/progress/episode "));
                assert_eq!(body, original);
                if ready {
                    reply(&mut save, saved("ok", 95.))?;
                } else {
                    problem(&mut save, 409, "lifecycle-conflict")?;
                }
            }
            Ok(())
        });
        assert!(
            recovery
                .recover_pending("person", None, || true)
                .await?
                .pending
        );
        assert_eq!(recovery.read().await?.pending[0].torrent_id, "new");
        assert!(
            !recovery
                .recover_pending("person", None, || true)
                .await?
                .pending
        );
        server.await??;
        assert!(recovery.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_stalled_replay_yields_to_an_unrelated_foreground_watch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut recovery = ProgressRecovery::new(
            format!("http://{}/", listener.local_addr()?).parse()?,
            dir.path(),
        )?;
        let mut key = pending().key;
        key.file_id = "another".into();
        Journal {
            format_version: VERSION,
            pending: vec![pending()],
        }
        .write(&recovery.path)?;
        let (interrupt, signal) = tokio::sync::watch::channel(());
        recovery.interrupt_on(Some(signal));
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let (_stalled, (put, _)) = next_request(&listener, deadline)?;
            assert!(put.starts_with("PUT "));
            interrupt.send(())?;
            let (mut get, (url, _)) = next_request(&listener, deadline)?;
            assert!(url.contains("another/snapshot"));
            reply(&mut get, snapshot("ready"))
        });
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                recovery.recover_pending("person", None, || true)
            )
            .await??
            .pending
        );
        recovery.interrupt_on(None);
        recovery
            .begin_watch(&key, "old-torrent", None, || true)
            .await?;
        server.await??;
        assert!(recovery.can_save(&key));
        assert_eq!(recovery.read().await?.pending[0].key.file_id, "episode");
        Ok(())
    }

    #[tokio::test]
    async fn backward_seek_after_a_queued_viewed_mark_survives_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), dir.path())?;
        let mut entry = pending();
        entry.checkpoint.progress.position_seconds = 20.;
        let key = entry.key.clone();
        recovery.seed_watch(&key, &entry.torrent_id);
        let mut sample = entry.checkpoint.progress.clone();
        Journal {
            format_version: VERSION,
            pending: vec![entry],
        }
        .write(&recovery.path)?;
        let (interrupt, signal) = tokio::sync::watch::channel(());
        recovery.interrupt_on(Some(signal));
        interrupt.send(())?;
        for (position, terminal) in [(95., false), (15., true)] {
            sample.position_seconds = position;
            assert!(
                recovery
                    .save(&key, None, sample.clone(), terminal, || true)
                    .await
                    .is_err()
            );
        }
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            for (position, base, revision) in [
                (20., "original", "periodic"),
                (95., "periodic", "viewed"),
                (15., "viewed", "final"),
            ] {
                let (mut request, (_, body)) = next_request(&listener, deadline)?;
                assert_eq!(body["progress"]["position_seconds"], position);
                assert_eq!(body["expected_revision"], base);
                assert_eq!(body["progress"]["viewed"], position == 15.);
                let mut response = saved(revision, if position == 95. { 0. } else { position });
                if position == 20. {
                    response["viewed"] = json!(false);
                    response["viewed_at"] = Value::Null;
                }
                reply(&mut request, response)?;
            }
            Ok(())
        });
        let mut reopened = ProgressRecovery::new(origin, dir.path())?;
        let result = reopened
            .retry_pending(&key, "old-torrent", None, &|| true)
            .await;
        server.await??;
        let last = result?.unwrap();
        assert!(last.viewed);
        assert_eq!(last.position_seconds, 15.);
        assert!(reopened.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn close_replaces_a_failed_switch_position_but_never_a_queued_completion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, dir.path())?;
        let mut entry = pending();
        entry.checkpoint.progress.position_seconds = 20.;
        let key = entry.key.clone();
        let mut sample = entry.checkpoint.progress.clone();
        entry.following = Some(sample.clone());
        recovery.confirmed = Some(Watch {
            key: key.clone(),
            torrent_id: entry.torrent_id.clone(),
            revision: "original".into(),
            viewed: false,
            temporary: true,
        });
        Journal {
            format_version: VERSION,
            pending: vec![entry],
        }
        .write(&recovery.path)?;
        let (interrupt, signal) = tokio::sync::watch::channel(());
        recovery.interrupt_on(Some(signal));
        interrupt.send(())?;
        for (position, expected) in [
            (30., 30.),
            (89.999, 89.999),
            (50., 50.),
            (95., 95.),
            (15., 95.),
            (100., 100.),
            (0., 100.),
        ] {
            sample.position_seconds = position;
            assert!(
                recovery
                    .save(&key, None, sample.clone(), true, || true)
                    .await
                    .is_err()
            );
            let journal = Journal::read(&recovery.path)?;
            assert_eq!(journal.pending[0].checkpoint.progress.position_seconds, 20.);
            assert_eq!(
                journal.pending[0]
                    .after_viewed
                    .as_ref()
                    .map(|s| s.position_seconds),
                (position == 15.).then_some(15.)
            );
            assert_eq!(
                journal.pending[0]
                    .following
                    .as_ref()
                    .unwrap()
                    .position_seconds,
                expected
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn full_journal_reclaims_only_confirmed_removals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin, dir.path())?;
        let mut entries = vec![pending(); JOURNAL_ENTRY_LIMIT];
        for (i, entry) in entries.iter_mut().enumerate() {
            entry.key.file_id = format!("file-{i}");
        }
        entries[1].key.profile_id = "deleted".into();
        Journal {
            format_version: VERSION,
            pending: entries,
        }
        .write(&recovery.path)?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(10);
            for (id, gone) in [("person", false), ("deleted", true)] {
                let (mut profile, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with(&format!("GET /api/v1/profiles/{id} ")));
                if gone {
                    problem(&mut profile, 404, "not-found")?;
                } else {
                    reply(&mut profile, json!({}))?;
                }
            }
            Ok(())
        });
        assert!(
            recovery
                .recover_pending("other", None, || true)
                .await?
                .pending
        );
        assert!(
            !recovery
                .recover_pending("other", None, || true)
                .await?
                .pending
        );
        server.await??;
        let journal = recovery.read().await?;
        assert_eq!(journal.pending.len(), JOURNAL_ENTRY_LIMIT - 1);
        assert!(journal.pending.iter().all(|e| e.key.profile_id == "person"));
        Ok(())
    }

    #[tokio::test]
    async fn unchanged_close_confirms_only_the_original_checkpoint() -> Result<()> {
        unchanged_close(false).await
    }

    #[tokio::test]
    async fn unchanged_close_after_background_confirmation_does_not_save_again() -> Result<()> {
        unchanged_close(true).await
    }

    async fn unchanged_close(recover_first: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut recovery = ProgressRecovery::new(
            format!("http://{}/", listener.local_addr()?).parse()?,
            dir.path(),
        )?;
        let mut entry = pending();
        entry.checkpoint.progress.position_seconds = 20.;
        let key = entry.key.clone();
        let sample = entry.checkpoint.progress;
        recovery.seed_watch(&key, &entry.torrent_id);
        recovery
            .built_in_visit(&key, ProgressIdentity::default().authority())
            .unwrap();
        let (interrupt, signal) = tokio::sync::watch::channel(());
        interrupt.send_replace(());
        recovery.interrupt_on(Some(signal));
        assert!(
            recovery
                .save_at_sequence(&key, None, sample.clone(), false, Some(1), || true)
                .await
                .is_err()
        );
        recovery.interrupt_on(None);
        let original = recovery.read().await?.pending[0]
            .checkpoint
            .checkpoint_id
            .clone();
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let (mut put, (_, body)) =
                next_request(&listener, Instant::now() + Duration::from_secs(5))?;
            assert_eq!(body["checkpoint_id"], original);
            reply(&mut put, saved("confirmed", 20.))
        });
        if recover_first {
            let report = recovery
                .recover_pending(&key.profile_id, None, || true)
                .await?;
            assert!(!report.pending);
        }
        let result = recovery
            .save_at_sequence(&key, None, sample, true, Some(2), || true)
            .await;
        server.await??;
        result?;
        assert_eq!(recovery.watch_revision(&key), Some("confirmed"));
        assert!(!recovery.is_new_sequence(2));
        assert!(recovery.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_half_millisecond_viewed_sample_can_be_retained_and_saved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, dir.path())?;
        let entry = pending();
        recovery.seed_watch(&entry.key, &entry.torrent_id);
        let sample = ProgressUpdate {
            position_seconds: 0.0005,
            duration_seconds: 0.0005,
            viewed: false,
        };
        recovery
            .retain_viewed(&entry.key, sample.clone(), &|| true)
            .await?;
        assert!(recovery.has_retained_completion(&entry.key).await?);
        std::fs::remove_file(&recovery.path)?;
        let (interrupt, signal) = tokio::sync::watch::channel(());
        interrupt.send_replace(());
        recovery.interrupt_on(Some(signal));
        assert!(
            recovery
                .save(&entry.key, None, sample, true, || true)
                .await
                .is_err()
        );
        assert!(recovery.has_retained_completion(&entry.key).await?);
        Ok(())
    }

    #[tokio::test]
    async fn a_new_periodic_sample_follows_the_confirmed_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut recovery = ProgressRecovery::new(
            format!("http://{}/", listener.local_addr()?).parse()?,
            dir.path(),
        )?;
        let mut entry = pending();
        let key = entry.key.clone();
        entry.checkpoint.progress.position_seconds = 10.;
        let mut sample = entry.checkpoint.progress.clone();
        sample.position_seconds = 50.;
        recovery.confirmed = Some(Watch {
            key: key.clone(),
            torrent_id: entry.torrent_id.clone(),
            revision: "original".into(),
            viewed: false,
            temporary: true,
        });
        Journal {
            format_version: VERSION,
            pending: vec![entry],
        }
        .write(&recovery.path)?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            for (expected, position, revision) in
                [("original", 10., "first"), ("first", 50., "second")]
            {
                let (mut put, (_, body)) = next_request(&listener, deadline)?;
                assert_eq!(body["expected_revision"], expected);
                assert_eq!(body["progress"]["position_seconds"], position);
                reply(&mut put, saved(revision, position))?;
            }
            Ok(())
        });
        let result = recovery.save(&key, None, sample, false, || true).await?;
        server.await??;
        assert_eq!(result.position_seconds, 50.);
        Ok(())
    }

    #[tokio::test]
    async fn replay_close_follows_an_unconfirmed_eof_but_a_reset_does_not() -> Result<()> {
        for queued in [false, true] {
            let dir = tempfile::tempdir()?;
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
            let mut recovery = ProgressRecovery::new(origin.clone(), dir.path())?;
            let mut entry = pending();
            let key = entry.key.clone();
            let mut sample = entry.checkpoint.progress.clone();
            sample.position_seconds = 100.;
            if queued {
                entry.checkpoint.progress.position_seconds = 30.;
                entry.following = Some(sample.clone());
            } else {
                entry.checkpoint.progress = sample.clone();
            }
            recovery.seed_watch(&key, &entry.torrent_id);
            Journal {
                format_version: VERSION,
                pending: vec![entry],
            }
            .write(&recovery.path)?;
            let (interrupt, signal) = tokio::sync::watch::channel(());
            recovery.interrupt_on(Some(signal));
            interrupt.send_replace(());
            sample.position_seconds = 2.;
            assert!(
                recovery
                    .save(&key, None, sample.clone(), true, || true)
                    .await
                    .is_err()
            );
            let retained = recovery.read().await?;
            assert!(retained.pending[0].after_viewed.is_none());
            assert_eq!(
                retained.pending[0]
                    .following
                    .as_ref()
                    .map(|p| p.position_seconds),
                queued.then_some(100.)
            );
            recovery.replay_started();
            sample.position_seconds = 5.;
            assert!(
                recovery
                    .save(&key, None, sample, true, || true)
                    .await
                    .is_err()
            );
            let server = tokio::task::spawn_blocking(move || -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(8);
                let next = || next_request(&listener, deadline);
                if queued {
                    let (mut request, (_, body)) = next()?;
                    assert_eq!(body["progress"]["position_seconds"], 30.);
                    let mut progress = saved("periodic", 30.);
                    progress["viewed"] = json!(false);
                    progress["viewed_at"] = Value::Null;
                    reply(&mut request, progress)?;
                }
                let (mut request, (_, body)) = next()?;
                assert_eq!(body["progress"]["position_seconds"], 100.);
                reply(&mut request, saved("eof", 0.))?;
                let (mut request, (_, body)) = next()?;
                assert_eq!(body["expected_revision"], "eof");
                assert_eq!(body["progress"]["viewed"], true);
                assert_eq!(body["progress"]["position_seconds"], 5.);
                reply(&mut request, saved("replay", 5.))
            });
            let mut reopened = ProgressRecovery::new(origin, dir.path())?;
            assert!(
                !reopened
                    .recover_pending("person", None, || true)
                    .await?
                    .pending
            );
            server.await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_live_visit_keeps_its_identity_but_writes_to_the_promoted_registration() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut recovery = ProgressRecovery::new(
            format!("http://{}/", listener.local_addr()?).parse()?,
            dir.path(),
        )?;
        let entry = pending();
        let key = entry.key;
        recovery.seed_watch(&key, "old-torrent");
        let writer = recovery
            .built_in_visit(&key, ProgressIdentity::default().authority())
            .unwrap();
        recovery.promoted("readded", &key.info_hash).await?;
        assert_eq!(
            recovery
                .visit_key(writer, "person", "old-torrent", "episode")
                .as_ref(),
            Some(&key)
        );
        assert!(
            recovery
                .visit_key(writer, "person", "readded", "episode")
                .is_none()
        );
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(6);
            let (mut request, (url, body)) = next_request(&listener, deadline)?;
            assert!(url.contains("/torrents/readded/"));
            assert_eq!(body["expected_revision"], "original");
            reply(&mut request, saved("final", 0.))
        });
        let result = recovery
            .save(&key, None, entry.checkpoint.progress, true, || true)
            .await;
        server.await??;
        assert_eq!(result?.revision.as_deref(), Some("final"));
        Ok(())
    }

    #[tokio::test]
    async fn promotion_after_readdition_rebinds_inactive_profiles_only_for_the_same_hash()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), dir.path())?;
        let entry = pending();
        let mut other = entry.clone();
        other.key.info_hash = "b".repeat(40);
        other.key.profile_id = "other".into();
        other.torrent_id = "unrelated".into();
        let active = ProgressKey {
            profile_id: "other".into(),
            ..entry.key.clone()
        };
        recovery.seed_watch(&active, "readded");
        Journal {
            format_version: VERSION,
            pending: vec![entry, other],
        }
        .write(&recovery.path)?;
        recovery.promoted("readded", &active.info_hash).await?;
        let mut reopened = ProgressRecovery::new(origin, dir.path())?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let next = || next_request(&listener, deadline);
            let (mut request, (url, _)) = next()?;
            assert!(url.contains("/profiles/person/torrents/readded/"));
            problem(&mut request, 404, "not-found")?;
            let (mut request, _) = next()?;
            reply(&mut request, json!({}))?;
            let (mut request, (url, _)) = next()?;
            assert!(url.contains("/torrents/readded "));
            problem(&mut request, 404, "not-found")
        });
        let report = reopened.recover_pending("person", None, || true).await?;
        server.await??;
        assert!(!report.pending);
        let journal = reopened.read().await?;
        assert_eq!(journal.pending.len(), 1);
        assert!(journal.pending[0].temporary);
        assert_eq!(journal.pending[0].torrent_id, "unrelated");
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_inactive_profile_probe_does_not_starve_active_recovery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let mut recovery = ProgressRecovery::new(
            format!("http://{}/", listener.local_addr()?).parse()?,
            dir.path(),
        )?;
        let mut entries = vec![pending(); JOURNAL_ENTRY_LIMIT];
        for (i, entry) in entries.iter_mut().enumerate() {
            entry.key.profile_id = format!("inactive-{i}");
        }
        // If a failed probe advances the replay cursor too, only the
        // second active file gets a turn on odd-numbered polls.
        entries[1].key.profile_id = "active".into();
        entries[3].key.profile_id = "active".into();
        entries[3].key.file_id = "offline".into();
        Journal {
            format_version: VERSION,
            pending: entries,
        }
        .write(&recovery.path)?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (lost, (url, _)) = next_request(&listener, deadline)?;
            assert!(url.contains("/profiles/inactive-0 "));
            drop(lost);
            let (mut request, (url, _)) = next_request(&listener, deadline)?;
            assert!(url.contains("/profiles/active/torrents/"));
            assert!(url.contains("/progress/episode "));
            reply(&mut request, saved("confirmed", 0.))
        });
        assert!(
            recovery
                .recover_pending("active", None, || true)
                .await
                .is_err()
        );
        let result = recovery.recover_pending("active", None, || true).await;
        server.await??;
        assert!(result?.pending);
        let journal = recovery.read().await?;
        assert_eq!(journal.pending.len(), JOURNAL_ENTRY_LIMIT - 1);
        assert_eq!(journal.pending[0].key.profile_id, "inactive-0");
        assert!(
            journal
                .pending
                .iter()
                .any(|entry| entry.key.file_id == "offline")
        );
        Ok(())
    }

    #[tokio::test]
    async fn promotion_preserves_the_writer_and_allows_confirmed_deletion_to_retire_a_save()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), dir.path())?;
        let entry = pending();
        let key = entry.key.clone();
        recovery.seed_watch(&key, &entry.torrent_id);
        Journal {
            format_version: VERSION,
            pending: vec![entry],
        }
        .write(&recovery.path)?;
        recovery.promoted("old-torrent", &key.info_hash).await?;
        assert!(!recovery.read().await?.pending[0].temporary);
        assert!(!recovery.confirmed.as_ref().unwrap().temporary);
        assert_eq!(recovery.watch_revision(&key), Some("original"));
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let next = || next_request(&listener, deadline);
            let (mut request, _) = next()?;
            problem(&mut request, 404, "not-found")?;
            let (mut request, (url, _)) = next()?;
            assert!(url.contains("/profiles/person "));
            reply(&mut request, json!({}))?;
            let (mut request, (url, _)) = next()?;
            assert!(url.contains("/torrents/old-torrent "));
            problem(&mut request, 404, "not-found")
        });
        let mut reopened = ProgressRecovery::new(origin, dir.path())?;
        assert!(
            !reopened
                .recover_pending("person", None, || true)
                .await?
                .pending
        );
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_revoked_credential_preserves_a_lost_reply_for_authorized_replay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), dir.path())?;
        let entry = pending();
        let key = entry.key.clone();
        recovery.seed_watch(&key, &entry.torrent_id);
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let next = || next_request(&listener, deadline);
            let (lost, (_, committed)) = next()?;
            drop(lost);
            let (mut denied, (_, retry)) = next()?;
            assert_eq!(retry, committed);
            problem(&mut denied, 401, "invalid-token")?;
            let (mut authorized, (_, replayed)) = next()?;
            assert_eq!(replayed, committed);
            reply(&mut authorized, saved("original-receipt", 0.))
        });
        assert!(
            recovery
                .save(
                    &key,
                    Some("revoked"),
                    entry.checkpoint.progress,
                    true,
                    || true
                )
                .await
                .is_err()
        );
        assert_eq!(recovery.read().await?.pending.len(), 1);
        let mut reopened = ProgressRecovery::new(origin, dir.path())?;
        let confirmed = reopened
            .retry_pending(&key, &entry.torrent_id, Some("replacement"), &|| true)
            .await?
            .unwrap();
        server.await??;
        assert_eq!(confirmed.revision.as_deref(), Some("original-receipt"));
        assert!(reopened.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn queued_seek_survives_lost_completion_and_final_replies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), dir.path())?;
        let entry = pending();
        let key = entry.key.clone();
        let path = recovery.path.clone();
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(12);
            let next = || next_request(&listener, deadline);
            let (mut read, (line, _)) = next()?;
            assert!(line.contains("/snapshot "));
            reply(&mut read, snapshot("original"))?;
            drop(read);
            let (lost, (_, first)) = next()?;
            assert_eq!(
                serde_json::to_value(&Journal::read(&path)?.pending[0].checkpoint)?,
                first
            );
            drop(lost);
            for _ in 0..5 {
                let (lost, (_, body)) = next()?;
                assert_eq!(body, first);
                drop(lost);
            }
            let (mut retry, (line, body)) = next()?;
            assert!(line.contains("/readded/"));
            assert_eq!(body, first);
            reply(&mut retry, saved("viewed", 0.))?;
            drop(retry);
            let (lost, (_, last)) = next()?;
            assert_eq!(last["expected_revision"], "viewed");
            assert_eq!(last["progress"]["viewed"], true);
            assert_eq!(last["progress"]["position_seconds"], 25.);
            assert_ne!(last["checkpoint_id"], first["checkpoint_id"]);
            assert_eq!(
                serde_json::to_value(&Journal::read(&path)?.pending[0].checkpoint)?,
                last
            );
            drop(lost);
            let (lost, (_, body)) = next()?;
            assert_eq!(body, last);
            drop(lost);
            let (mut retry, (_, body)) = next()?;
            assert_eq!(body, last);
            reply(&mut retry, saved("closed", 25.))?;
            Ok(())
        });
        recovery.begin_watch(&key, "old", None, || true).await?;
        let mut sample = entry.checkpoint.progress;
        sample.position_seconds = 92.;
        assert!(
            recovery
                .save(&key, None, sample.clone(), false, || true)
                .await
                .is_err()
        );
        // The reply to the 92% checkpoint was lost. A failed switch queues
        // 95%, then the viewer seeks back before finally closing.
        sample.position_seconds = 95.;
        assert!(
            recovery
                .save(&key, None, sample.clone(), true, || true)
                .await
                .is_err()
        );
        sample.position_seconds = 25.;
        assert!(
            recovery
                .save(&key, None, sample, true, || true)
                .await
                .is_err()
        );
        let mut reopened = ProgressRecovery::new(origin.clone(), dir.path())?;
        assert!(
            reopened
                .retry_pending(&key, "readded", None, &|| true)
                .await
                .is_err()
        );
        let mut reopened = ProgressRecovery::new(origin, dir.path())?;
        let result = reopened
            .retry_pending(&key, "readded", None, &|| true)
            .await?;
        server.await??;
        assert_eq!(result.unwrap().position_seconds, 25.);
        assert!(reopened.read().await?.pending.is_empty());
        Ok(())
    }
}
