// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Durable records of progress saves submitted by the desktop player bridge.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use torrplay_api::{
    FileProgressSnapshot, Progress, ProgressSaveReceipt, ProgressSaveRequest, ProgressUpdate,
};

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

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct ProgressKey {
    pub profile_id: String,
    pub info_hash: String,
    pub file_id: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
pub(crate) struct BuiltInVisit {
    pub(crate) document: u64,
    number: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingSave {
    key: ProgressKey,
    torrent_id: String,
    save_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prior_save_ids: Vec<String>,
    base_revision: String,
    sample: ProgressUpdate,
    terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    following_completion: Option<ProgressUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion_resume_revision: Option<String>,
}

fn new_save_id() -> Result<String> {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    ensure!(
        millis <= 0xffff_ffff_ffff,
        "the progress save clock is out of range"
    );
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|error| anyhow::anyhow!("cannot generate a progress save ID: {error}"))?;
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{millis:012x}-{suffix}"))
}

enum SaveAttempt {
    Receipt(Box<ProgressSaveReceipt>),
    Stale,
    Expired,
    IdFromFuture,
}

pub(crate) struct ProgressRetry {
    pub key: ProgressKey,
    pub torrent_id: String,
    pub terminal: bool,
}

const JOURNAL_FORMAT: u32 = 1;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    format_version: u32,
    pending: Vec<PendingSave>,
}

impl Default for Journal {
    fn default() -> Self {
        Self {
            format_version: JOURNAL_FORMAT,
            pending: Vec::new(),
        }
    }
}

impl Journal {
    fn read(path: &Path) -> Result<Self> {
        match File::open(path) {
            Ok(file) => {
                let journal: Self = serde_json::from_reader(BufReader::new(file))
                    .context("reading the progress recovery journal")?;
                ensure!(
                    journal.format_version == JOURNAL_FORMAT,
                    "unsupported progress recovery journal format"
                );
                Ok(journal)
            }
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
    journal_owner: Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
    confirmed: Option<(ProgressKey, FileProgressSnapshot)>,
    remote: Option<RemoteProgress>,
    local_suspended: HashSet<ProgressKey>,
    built_in_visit: Option<BuiltInVisit>,
    on_remote_conflict: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    #[cfg(feature = "service-player")]
    service: Option<(
        std::net::SocketAddr,
        crate::service_playback::ServicePlayback,
    )>,
}

#[derive(Default)]
struct RemoteProgress {
    suspended: HashMap<ProgressKey, RemoteSuspension>,
    pending_this_session: HashSet<ProgressKey>,
    awaiting: Option<ResumeRecovery>,
    authorized_torrent: Option<AuthorizedTorrent>,
    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    preloads: crate::remote::playback::Preloads,
}

struct AuthorizedTorrent {
    id: String,
    info_hash: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteSuspension {
    Unconfirmed,
    ConflictReported,
}

#[derive(Clone)]
struct ResumeRecovery {
    key: ProgressKey,
    revision: String,
    recorded_completion: bool,
}

pub(crate) struct HandoffBaseline {
    confirmed: Option<(ProgressKey, FileProgressSnapshot)>,
    awaiting: Option<ResumeRecovery>,
}

pub(crate) struct NativeMediaUrl {
    url: Url,
    title: Option<String>,
    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    _remote: Option<crate::remote::media::RemoteMedia>,
    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    preload: Option<crate::remote::playback::NativePreload>,
    #[cfg(feature = "service-player")]
    _registration: Option<crate::service_playback::MediaRegistration>,
}

impl NativeMediaUrl {
    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(crate) fn remote(relay: crate::remote::media::RemoteMedia, title: String) -> Self {
        Self {
            url: relay.url().clone(),
            title: Some(title),
            _remote: Some(relay),
            preload: None,
            #[cfg(feature = "service-player")]
            _registration: None,
        }
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(crate) fn set_preload(&mut self, preload: Option<crate::remote::playback::NativePreload>) {
        self.preload = preload;
    }

    pub(crate) fn dispatched(&mut self) {
        #[cfg(any(
            feature = "service-player",
            all(feature = "engine", target_os = "macos")
        ))]
        if let Some(preload) = self.preload.take() {
            preload.keep();
        }
    }

    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.title.as_deref()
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
        let request_timeout = REQUEST_TIMEOUT;
        // Allow time to start the second Windows GUI process while the fixture
        // deliberately blocks the final save. Packaged clients use the normal deadline.
        #[cfg(all(windows, feature = "remote-ipc-smoke"))]
        let request_timeout = if std::env::var_os("TORRPLAY_SMOKE_FIXTURE_PID").is_some() {
            Duration::from_secs(8)
        } else {
            request_timeout
        };
        let client = Client::builder()
            .timeout(request_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        // Keep the record in the edition's data directory so recovery can
        // find it even when the server changes ports.
        Ok(Self {
            origin,
            client,
            path: data_dir.join("player-progress.json"),
            journal_owner: None,
            confirmed: None,
            local_suspended: HashSet::new(),
            built_in_visit: None,
            remote: None,
            on_remote_conflict: None,
            #[cfg(feature = "service-player")]
            service: None,
        })
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub async fn for_remote(
        origin: Url,
        client: Client,
        directory: &Path,
        on_conflict: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        // Hex encoding is injective and leaves the normalized origin out of the
        // platform's path syntax. Chunking handles maximum-length DNS names.
        use std::fmt::Write;
        let mut path = directory.join("remote-player-progress");
        for part in origin.origin().ascii_serialization().as_bytes().chunks(80) {
            let segment = part.iter().fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
            path.push(segment);
        }
        let path = path.join("progress.json");
        let journal_owner = {
            use std::sync::{LazyLock, Weak};
            use tokio::sync::Mutex as AsyncMutex;

            type JournalOwners = Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>;
            static JOURNALS: LazyLock<JournalOwners> = LazyLock::new(Mutex::default);
            let mut journals = JOURNALS.lock().unwrap_or_else(|error| error.into_inner());
            journals.retain(|_, owner| owner.strong_count() != 0);
            let slot = journals.entry(path.clone()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let owner = Arc::new(AsyncMutex::new(()));
                *slot = Arc::downgrade(&owner);
                owner
            })
        };
        let journal_owner = Arc::new(journal_owner.lock_owned().await);
        Self {
            origin,
            client,
            path,
            journal_owner: Some(journal_owner),
            confirmed: None,
            local_suspended: HashSet::new(),
            built_in_visit: None,
            remote: Some(RemoteProgress::default()),
            on_remote_conflict: Some(Box::new(on_conflict)),
            #[cfg(feature = "service-player")]
            service: None,
        }
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(crate) fn authorize_remote_torrent(&mut self, id: &str, info_hash: &str) {
        if let Some(remote) = &mut self.remote {
            remote.authorized_torrent = Some(AuthorizedTorrent {
                id: id.to_owned(),
                info_hash: info_hash.to_owned(),
            });
        }
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(crate) fn remote_preloads(&self) -> Result<&crate::remote::playback::Preloads> {
        self.remote
            .as_ref()
            .map(|remote| &remote.preloads)
            .context("missing remote playback session")
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(crate) fn bind_remote_approval(&mut self, approval: crate::remote::ApprovalLease) {
        if let Some(remote) = &mut self.remote {
            remote.preloads.bind_approval(approval);
        }
    }

    pub(crate) fn begin_local_playback(&mut self) {
        self.local_suspended.clear();
        self.confirmed = None;
        self.built_in_visit = None;
    }

    pub(crate) fn begin_built_in_visit(&mut self, visit: BuiltInVisit) -> Result<()> {
        if self.built_in_visit == Some(visit) {
            return Ok(());
        }
        ensure!(
            self.built_in_visit.is_none_or(|active| {
                active.document < visit.document
                    || (active.document == visit.document && active.number < visit.number)
            }),
            "the built-in playback visit has ended"
        );
        self.begin_local_playback();
        self.built_in_visit = Some(visit);
        Ok(())
    }

    pub(crate) fn saving_suspended(&self, key: &ProgressKey) -> bool {
        self.local_suspended.contains(key) || self.remote_suspension(key).is_some()
    }

    pub(crate) fn conflict_reported(&self, key: &ProgressKey) -> bool {
        self.remote_suspension(key) == Some(RemoteSuspension::ConflictReported)
    }

    fn remote_suspension(&self, key: &ProgressKey) -> Option<RemoteSuspension> {
        self.remote
            .as_ref()
            .and_then(|remote| remote.suspended.get(key).copied())
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(crate) fn resume_unconfirmed(&self, key: &ProgressKey) -> bool {
        self.saving_suspended(key)
            || self.remote.as_ref().is_some_and(|remote| {
                remote
                    .awaiting
                    .as_ref()
                    .is_some_and(|waiting| &waiting.key == key)
            })
    }

    pub(crate) fn handoff_baseline(&self) -> HandoffBaseline {
        HandoffBaseline {
            confirmed: self.confirmed.clone(),
            awaiting: self
                .remote
                .as_ref()
                .and_then(|remote| remote.awaiting.clone()),
        }
    }

    pub(crate) fn restore_handoff(&mut self, baseline: HandoffBaseline) {
        self.confirmed = baseline.confirmed;
        if let Some(remote) = &mut self.remote {
            remote.awaiting = baseline.awaiting;
        }
    }

    async fn response_json<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T> {
        self.decode_response(response.error_for_status()?).await
    }

    async fn decode_response<T: serde::de::DeserializeOwned>(
        &self,
        mut response: reqwest::Response,
    ) -> Result<T> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                chunk.len() <= 64 * 1024 - bytes.len(),
                "progress response is too large"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn snapshot(
        &self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
    ) -> Result<FileProgressSnapshot> {
        let request = self
            .request(Method::GET, key, torrent_id, Some("snapshot"), credential)
            .await?;
        self.response_json(request.send().await?).await
    }

    fn report_remote_conflict(&mut self, key: &ProgressKey) {
        if !self.saving_suspended(key) {
            let reported = self
                .on_remote_conflict
                .as_ref()
                .is_some_and(|notify| notify());
            if let Some(remote) = &mut self.remote {
                let suspension = if reported {
                    RemoteSuspension::ConflictReported
                } else {
                    RemoteSuspension::Unconfirmed
                };
                remote.suspended.insert(key.clone(), suspension);
            } else {
                self.local_suspended.insert(key.clone());
            }
        }
    }

    async fn reconcile(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        admit: &impl Fn() -> Result<()>,
    ) -> Result<Option<Progress>> {
        ensure!(
            !self.saving_suspended(key),
            "saving is suspended for this video"
        );
        let mut journal = self.read().await?;
        admit()?;
        let mut snapshot;
        let active = self.confirmed.as_ref().filter(|(active, _)| active == key);
        let active_write = active.is_some()
            || self
                .remote
                .as_ref()
                .is_some_and(|remote| remote.pending_this_session.contains(key));
        let mut own_resume_completion = false;
        if let Some(index) = journal.pending.iter().position(|entry| entry.key == *key) {
            let mut entry = journal.pending[index].clone();
            entry.torrent_id = torrent_id.to_owned();
            let retrying = entry.save_id.is_some();
            let mut attempt = if let Some(id) = &entry.save_id {
                match self.get_receipt(&entry, id, credential, admit).await? {
                    Some(receipt) => SaveAttempt::Receipt(receipt),
                    None => self.submit(&entry, credential, admit).await?,
                }
            } else {
                entry.save_id = Some(new_save_id()?);
                journal.pending[index] = entry.clone();
                self.persist(&journal).await?;
                self.submit(&entry, credential, admit).await?
            };
            if !matches!(&attempt, SaveAttempt::Receipt(receipt) if receipt.applied) {
                // A clock rejection of a retry cannot settle an earlier
                // request that's still in flight. If a replacement loses
                // the revision race, an older ID may confirm our own write.
                for id in &entry.prior_save_ids {
                    if let Some(receipt) = self.get_receipt(&entry, id, credential, admit).await?
                        && receipt.applied
                    {
                        attempt = SaveAttempt::Receipt(receipt);
                        break;
                    }
                }
            }
            let committed = match attempt {
                SaveAttempt::IdFromFuture => {
                    return self
                        .retry_after_clock_correction(&mut journal, key, retrying)
                        .await;
                }
                SaveAttempt::Receipt(receipt) if receipt.applied => Some(receipt.snapshot),
                SaveAttempt::Receipt(_) | SaveAttempt::Stale => None,
                SaveAttempt::Expired => {
                    self.forget_save(&mut journal, key).await?;
                    if let Some(remote) = &mut self.remote {
                        remote
                            .suspended
                            .insert(key.clone(), RemoteSuspension::Unconfirmed);
                    } else {
                        self.local_suspended.insert(key.clone());
                    }
                    anyhow::bail!(
                        "the outcome of the expired progress save could not be confirmed"
                    );
                }
            };
            // A receipt can confirm the exact old write even after a newer
            // save. Read current progress before authorizing any follow-up.
            snapshot = self.snapshot(key, torrent_id, credential).await?;
            if committed
                .as_ref()
                .is_none_or(|result| result.revision != snapshot.revision)
            {
                #[cfg(any(
                    feature = "service-player",
                    all(feature = "engine", target_os = "macos")
                ))]
                if self.is_remote() {
                    crate::remote::playback::validate_torrent_identity(
                        self, key, torrent_id, credential,
                    )
                    .await?;
                }
                self.forget_save(&mut journal, key).await?;
                if active_write {
                    self.report_remote_conflict(key);
                    anyhow::bail!("another client changed the saved playback progress");
                }
            } else {
                own_resume_completion = self.remote.as_ref().is_some_and(|remote| {
                    remote.awaiting.as_ref().is_some_and(|waiting| {
                        &waiting.key == key
                            && waiting.recorded_completion
                            && entry.completion_resume_revision.as_ref() == Some(&waiting.revision)
                    })
                });
                if let Some(mut completion) = entry.following_completion.take().filter(|_| {
                    entry
                        .completion_resume_revision
                        .as_ref()
                        .is_none_or(|rev| rev == &entry.base_revision || rev == &snapshot.revision)
                }) {
                    completion.viewed =
                        snapshot.progress.as_ref().is_some_and(|saved| saved.viewed);
                    entry.save_id = Some(new_save_id()?);
                    entry.prior_save_ids.clear();
                    entry.base_revision.clone_from(&snapshot.revision);
                    entry.torrent_id = torrent_id.to_owned();
                    entry.sample = completion;
                    entry.terminal = true;
                    journal.pending[index] = entry.clone();
                    self.persist(&journal).await?;
                    match self.submit(&entry, credential, admit).await? {
                        SaveAttempt::Receipt(receipt) if receipt.applied => {
                            snapshot = receipt.snapshot
                        }
                        SaveAttempt::IdFromFuture => {
                            return self
                                .retry_after_clock_correction(&mut journal, key, false)
                                .await;
                        }
                        _ => {
                            self.forget_save(&mut journal, key).await?;
                            self.report_remote_conflict(key);
                            anyhow::bail!("another client changed the saved playback progress");
                        }
                    }
                }
                self.forget_save(&mut journal, key).await?;
            }
        } else {
            snapshot = self.snapshot(key, torrent_id, credential).await?;
            if active.is_some_and(|(_, baseline)| baseline.revision != snapshot.revision) {
                self.report_remote_conflict(key);
                anyhow::bail!("another client changed the saved playback progress");
            }
        }
        if let Some(remote) = &mut self.remote
            && remote
                .awaiting
                .as_ref()
                .is_some_and(|waiting| &waiting.key == key)
        {
            let baseline = remote.awaiting.take().map(|waiting| waiting.revision);
            if !own_resume_completion && baseline.as_deref() != Some(snapshot.revision.as_str()) {
                remote
                    .suspended
                    .entry(key.clone())
                    .or_insert(RemoteSuspension::Unconfirmed);
                anyhow::bail!("the saved playback progress changed since playback started");
            }
        }
        let progress = snapshot.progress.clone();
        self.confirmed = Some((key.clone(), snapshot));
        Ok(progress)
    }

    async fn retry_after_clock_correction<T>(
        &self,
        journal: &mut Journal,
        key: &ProgressKey,
        retrying: bool,
    ) -> Result<T> {
        let entry = journal
            .pending
            .iter_mut()
            .find(|entry| entry.key == *key)
            .context("the rejected save is no longer in the journal")?;
        // Keep the sample and original revision for the next attempt.
        if let Some(id) = entry.save_id.take()
            && retrying
        {
            entry.prior_save_ids.push(id);
        }
        self.persist(journal).await?;
        anyhow::bail!("the progress save ID was rejected because the clocks differ");
    }

    async fn forget_save(&mut self, journal: &mut Journal, key: &ProgressKey) -> Result<()> {
        journal.remove(key);
        self.persist(journal).await?;
        if let Some(remote) = &mut self.remote {
            remote.pending_this_session.remove(key);
        }
        Ok(())
    }

    /// Read the committed position even when recovery cannot settle an older save.
    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    pub(crate) async fn remote_resume(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        self.confirmed = None;
        if let Some(remote) = &mut self.remote {
            remote.awaiting = None;
        }
        if self.saving_suspended(key) {
            ensure!(may_submit(), "playback preparation was canceled");
            let snapshot = self.snapshot(key, torrent_id, credential).await?;
            ensure!(may_submit(), "playback preparation was canceled");
            return Ok(snapshot.progress);
        }
        let recovered = self
            .recover_while(key, torrent_id, credential, &may_submit)
            .await;
        ensure!(may_submit(), "playback preparation was canceled");
        if recovered.is_err() {
            let snapshot = self.snapshot(key, torrent_id, credential).await?;
            ensure!(may_submit(), "playback preparation was canceled");
            if !self.saving_suspended(key)
                && let Some(remote) = &mut self.remote
            {
                remote.awaiting = Some(ResumeRecovery {
                    key: key.clone(),
                    revision: snapshot.revision.clone(),
                    recorded_completion: false,
                });
                self.confirmed = Some((key.clone(), snapshot.clone()));
            }
            return Ok(snapshot.progress);
        }
        recovered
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
                title: None,
                _remote: None,
                preload: None,
                _registration: Some(registration),
            });
        }
        Ok(NativeMediaUrl {
            url,
            title: None,
            #[cfg(any(
                feature = "service-player",
                all(feature = "engine", target_os = "macos")
            ))]
            _remote: None,
            #[cfg(any(
                feature = "service-player",
                all(feature = "engine", target_os = "macos")
            ))]
            preload: None,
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
            url.origin() == self.origin.origin()
                && url.username().is_empty()
                && url.password().is_none(),
            "invalid server request"
        );
        self.authorized_request(method, url, credential).await
    }

    async fn read(&self) -> Result<Journal> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || Journal::read(&path)).await?
    }

    async fn persist(&self, journal: &Journal) -> Result<()> {
        tokio::task::spawn_blocking(self.journal_write(journal)).await?
    }

    fn journal_write(
        &self,
        journal: &Journal,
    ) -> impl FnOnce() -> Result<()> + Send + 'static + use<> {
        let path = self.path.clone();
        let journal = journal.clone();
        let owner = self.journal_owner.clone();
        move || {
            // The write can outlive its canceled async session. Keep the
            // journal reserved until the worker finishes replacing it.
            let _owner = owner;
            journal.write(&path)
        }
    }

    async fn request(
        &self,
        method: Method,
        key: &ProgressKey,
        torrent_id: &str,
        suffix: Option<&str>,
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
            if let Some(suffix) = suffix {
                segments.extend(suffix.split('/'));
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
        #[cfg(any(
            feature = "service-player",
            all(feature = "engine", target_os = "macos")
        ))]
        if let Some(remote) = &self.remote
            && let Ok(approval) = remote.preloads.approval()
        {
            approval.check()?;
        }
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

    async fn get_receipt(
        &self,
        pending: &PendingSave,
        id: &str,
        credential: Option<&str>,
        admit: &impl Fn() -> Result<()>,
    ) -> Result<Option<Box<ProgressSaveReceipt>>> {
        let request = self
            .request(
                Method::GET,
                &pending.key,
                &pending.torrent_id,
                Some(&format!("saves/{id}")),
                credential,
            )
            .await?;
        admit()?;
        let response = request.send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(self.response_json(response).await?))
    }

    async fn submit(
        &self,
        pending: &PendingSave,
        credential: Option<&str>,
        admit: &impl Fn() -> Result<()>,
    ) -> Result<SaveAttempt> {
        let id = pending
            .save_id
            .as_deref()
            .context("the progress save needs an ID")?;
        let request = self
            .request(
                Method::PUT,
                &pending.key,
                &pending.torrent_id,
                Some(&format!("saves/{id}")),
                credential,
            )
            .await?;
        admit()?;
        let response = request
            .json(&ProgressSaveRequest {
                expected_revision: pending.base_revision.clone(),
                progress: pending.sample.clone(),
            })
            .send()
            .await?;
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::CONFLICT
        ) {
            let problem: torrplay_api::Problem = self.decode_response(response).await?;
            return match (status, problem.r#type.as_str()) {
                (
                    reqwest::StatusCode::BAD_REQUEST,
                    "tag:skunkie.github.io,2026:torrplay/problems/progress-save-id-from-future",
                ) => Ok(SaveAttempt::IdFromFuture),
                (
                    reqwest::StatusCode::CONFLICT,
                    "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
                ) => Ok(SaveAttempt::Stale),
                (
                    reqwest::StatusCode::CONFLICT,
                    "tag:skunkie.github.io,2026:torrplay/problems/progress-save-expired",
                ) => Ok(SaveAttempt::Expired),
                _ => anyhow::bail!("the server rejected the progress save"),
            };
        }
        Ok(SaveAttempt::Receipt(self.response_json(response).await?))
    }

    /// Reconciles the exact saved request before granting a new baseline.
    pub async fn recover_while(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        self.reconcile(key, torrent_id, credential, &|| {
            ensure!(may_submit(), "progress recovery was canceled");
            Ok(())
        })
        .await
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

    /// Seed the native session's bounded retry loop from this origin's journal.
    pub async fn remote_retries(&self, profile_id: &str) -> Result<VecDeque<ProgressRetry>> {
        let Some(remote) = &self.remote else {
            return Ok(VecDeque::new());
        };
        let authorized = remote.authorized_torrent.as_ref();
        Ok(self
            .read()
            .await?
            .pending
            .into_iter()
            .filter(|entry| {
                entry.key.profile_id == profile_id
                    && authorized.is_none_or(|torrent| torrent.info_hash == entry.key.info_hash)
            })
            .map(|entry| ProgressRetry {
                key: entry.key,
                torrent_id: authorized.map_or(entry.torrent_id, |torrent| torrent.id.clone()),
                terminal: entry.terminal || entry.following_completion.is_some(),
            })
            .collect())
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
        #[cfg(any(
            feature = "service-player",
            all(feature = "engine", target_os = "macos")
        ))]
        let resolved;
        #[cfg(any(
            feature = "service-player",
            all(feature = "engine", target_os = "macos")
        ))]
        let torrent_id = if self.is_remote() {
            ensure!(may_submit(), "progress recovery was canceled");
            resolved = if let Some(torrent) = self
                .remote
                .as_ref()
                .and_then(|remote| remote.authorized_torrent.as_ref())
            {
                ensure!(
                    torrent.info_hash == key.info_hash,
                    "progress recovery is outside the authorized torrent"
                );
                crate::remote::playback::validate_torrent_identity(
                    self,
                    key,
                    &torrent.id,
                    credential,
                )
                .await?;
                torrent.id.clone()
            } else {
                crate::remote::playback::resolve_progress_torrent(self, key, torrent_id, credential)
                    .await?
            };
            resolved.as_str()
        } else {
            torrent_id
        };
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

    /// Prepare the incoming file's progress state before sending the episode load.
    pub async fn recover_for_handoff(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        completed: bool,
        may_submit: impl Fn() -> bool,
    ) -> Result<Result<Option<Progress>>> {
        #[cfg(any(
            feature = "service-player",
            all(feature = "engine", target_os = "macos")
        ))]
        if self.is_remote() {
            return self
                .remote_resume(key, torrent_id, credential, &may_submit)
                .await
                .map(Ok);
        }
        let result = if completed {
            self.recover_completion(key, torrent_id, credential, &may_submit)
                .await
        } else {
            self.recover_while(key, torrent_id, credential, &may_submit)
                .await
        };
        self.verify_local_service().await?;
        ensure!(may_submit(), "playback handoff was canceled");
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
        ensure!(
            !self.saving_suspended(key),
            "saving is suspended for this video"
        );
        let mut journal = self.read().await?;
        admit()?;
        if let Some(previous) = journal.pending.iter_mut().find(|entry| entry.key == *key) {
            if terminal && !previous.terminal {
                previous.following_completion = Some(sample);
                previous.completion_resume_revision = self
                    .remote
                    .as_ref()
                    .and_then(|remote| remote.awaiting.as_ref())
                    .filter(|waiting| &waiting.key == key)
                    .map(|waiting| waiting.revision.clone());
                self.persist_session_save(&journal, key).await?;
                if let Some(waiting) = self
                    .remote
                    .as_mut()
                    .and_then(|remote| remote.awaiting.as_mut())
                    .filter(|waiting| &waiting.key == key)
                {
                    waiting.recorded_completion = true;
                }
            }
            anyhow::bail!("a previous progress save needs recovery");
        }
        ensure!(
            self.remote.as_ref().is_none_or(|remote| {
                !remote
                    .awaiting
                    .as_ref()
                    .is_some_and(|waiting| &waiting.key == key)
            }),
            "saving is suspended for this video"
        );
        let baseline = if let Some((_, snapshot)) =
            self.confirmed.as_ref().filter(|(active, _)| active == key)
        {
            snapshot.clone()
        } else {
            ensure!(
                self.remote.is_none(),
                "no confirmed snapshot for the current video"
            );
            self.snapshot(key, torrent_id, credential).await?
        };
        sample.viewed = baseline.progress.as_ref().is_some_and(|saved| saved.viewed);
        let pending = PendingSave {
            key: key.clone(),
            torrent_id: torrent_id.to_owned(),
            sample,
            terminal,
            following_completion: None,
            completion_resume_revision: None,
            save_id: Some(new_save_id()?),
            prior_save_ids: Vec::new(),
            base_revision: baseline.revision,
        };
        journal.pending.push(pending.clone());
        self.persist_session_save(&journal, key).await?;
        match self.submit(&pending, credential, &admit).await? {
            SaveAttempt::Receipt(receipt) if receipt.applied => {
                let progress = receipt
                    .snapshot
                    .progress
                    .clone()
                    .context("a committed receipt has no progress")?;
                self.confirmed = Some((key.clone(), receipt.snapshot));
                self.forget_save(&mut journal, key).await?;
                Ok(progress)
            }
            SaveAttempt::Stale | SaveAttempt::Receipt(_) => {
                self.forget_save(&mut journal, key).await?;
                self.report_remote_conflict(key);
                anyhow::bail!("another client changed the saved playback progress");
            }
            SaveAttempt::Expired => {
                anyhow::bail!("the progress save expired before it could be confirmed")
            }
            SaveAttempt::IdFromFuture => {
                self.retry_after_clock_correction(&mut journal, key, false)
                    .await
            }
        }
    }

    async fn persist_session_save(&mut self, journal: &Journal, key: &ProgressKey) -> Result<()> {
        self.persist(journal).await?;
        if let Some(remote) = &mut self.remote {
            remote.pending_this_session.insert(key.clone());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    use serde_json::{Value, json};

    use super::*;

    type MockRequest = (String, Value);

    fn pending(terminal: bool) -> PendingSave {
        PendingSave {
            key: ProgressKey {
                profile_id: "person".into(),
                info_hash: "a".repeat(40),
                file_id: "episode".into(),
            },
            torrent_id: "old-torrent".into(),
            save_id: Some("recorded-save-id".into()),
            prior_save_ids: Vec::new(),
            base_revision: "original-revision".into(),
            sample: ProgressUpdate {
                position_seconds: 95.0,
                duration_seconds: 100.0,
                viewed: false,
            },
            terminal,
            following_completion: None,
            completion_resume_revision: None,
        }
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn scoped_remote_retries_use_the_current_registration_and_leave_other_torrents()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::for_remote(
            "https://remote.example".parse()?,
            Client::new(),
            directory.path(),
            || false,
        )
        .await;
        let episode = pending(true);
        let mut other = pending(false);
        other.key.info_hash = "b".repeat(40);
        let mut other_profile = episode.clone();
        other_profile.key.profile_id = "another-person".into();
        recovery
            .persist(&Journal {
                format_version: JOURNAL_FORMAT,
                pending: vec![episode.clone(), other, other_profile],
            })
            .await?;
        recovery.authorize_remote_torrent("current-torrent", &episode.key.info_hash);

        let retries = recovery.remote_retries(&episode.key.profile_id).await?;
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].key, episode.key);
        assert_eq!(retries[0].torrent_id, "current-torrent");
        assert!(retries[0].terminal);
        assert_eq!(recovery.read().await?.pending.len(), 3);
        Ok(())
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn reopening_a_remote_journal_waits_for_a_detached_write() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let origin: Url = "https://remote.example".parse()?;
        let client = Client::new();
        let old =
            ProgressRecovery::for_remote(origin.clone(), client.clone(), directory.path(), || {
                false
            })
            .await;
        let write = old.journal_write(&Journal {
            format_version: JOURNAL_FORMAT,
            pending: vec![pending(true)],
        });
        let (started, wait_started) = tokio::sync::oneshot::channel();
        let (resume, wait_resume) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || -> Result<()> {
            let _ = started.send(());
            wait_resume.recv_timeout(Duration::from_secs(5))?;
            write()
        });
        wait_started.await?;
        drop(old);

        let mut reopening = std::pin::pin!(ProgressRecovery::for_remote(
            origin,
            client,
            directory.path(),
            || false,
        ));
        let reopened_early = tokio::select! {
            biased;
            _ = &mut reopening => true,
            () = std::future::ready(()) => false,
        };
        resume.send(())?;
        worker.await??;
        assert!(
            !reopened_early,
            "the journal reopened during its previous write"
        );
        let reopened = reopening.await;
        assert!(reopened.read().await?.pending[0].terminal);
        Ok(())
    }

    #[tokio::test]
    async fn the_local_recovery_journal_requires_and_writes_version_one() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:8642/".parse()?, directory.path())?;
        let path = directory.path().join("player-progress.json");
        for unsupported in [r#"{"pending":[]}"#, r#"{"format_version":0,"pending":[]}"#] {
            fs::write(&path, unsupported)?;
            assert!(recovery.read().await.is_err());
            assert_eq!(fs::read_to_string(&path)?, unsupported);
        }
        fs::remove_file(&path)?;
        recovery.persist(&Journal::default()).await?;
        let written: Value = serde_json::from_reader(File::open(path)?)?;
        assert_eq!(written["format_version"], 1);
        assert_eq!(written["pending"], json!([]));
        Ok(())
    }

    #[test]
    fn a_completion_survives_reopening_the_journal() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        Journal {
            format_version: JOURNAL_FORMAT,
            pending: vec![pending(true)],
        }
        .write(&recovery.path)?;
        let reopened = ProgressRecovery::new("http://127.0.0.1:23456/".parse()?, directory.path())?;
        let journal = Journal::read(&reopened.path)?;
        let entry = &journal.pending[0];
        assert_eq!(entry.key, pending(true).key);
        assert_eq!(entry.sample.position_seconds, 95.0);
        assert_eq!(entry.save_id, pending(true).save_id);
        assert_eq!(entry.base_revision, "original-revision");
        assert!(entry.terminal);
        Ok(())
    }

    #[cfg(all(
        unix,
        any(
            feature = "service-player",
            all(feature = "engine", target_os = "macos")
        )
    ))]
    #[tokio::test]
    async fn closing_after_a_reported_conflict_only_surfaces_new_failures() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::{mpsc, oneshot, watch};

        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
            UnconfirmedProgress,
        };

        for (reported, invalid_event, playback_failed, progress_unconfirmed) in [
            (Some(true), false, false, false),
            (Some(true), true, true, false),
            (Some(false), false, true, true),
            (None, false, true, true),
        ] {
            let directory = tempfile::tempdir()?;
            let player = directory.path().join("player");
            let last = if invalid_event {
                "invalid event"
            } else {
                r#"{"event":"closed","position":21,"duration":100}"#
            };
            fs::write(
                &player,
                format!(
                    "#!/bin/sh\nread -r url\nprintf '%s\\n' '{{\"event\":\"position\",\"position\":17,\"duration\":100}}' '{last}'\n"
                ),
            )?;
            fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
            let origin: Url = "http://127.0.0.1:12345/".parse()?;
            let mut recovery = ProgressRecovery::for_remote(
                origin.clone(),
                Client::new(),
                directory.path(),
                move || reported == Some(true),
            )
            .await;
            let file = pending(false);
            if reported.is_some() {
                recovery.report_remote_conflict(&file.key);
            }
            let (current, _) = watch::channel(file.key.file_id.clone());
            let (_action, stop) = watch::channel(SessionAction::Play);
            let (_focus, focus) = mpsc::channel(1);
            let (ready, started) = oneshot::channel();
            let unconfirmed = Arc::new(AtomicBool::new(reported.is_some()));
            let media = recovery.native_media_url(origin.clone())?;
            let companion = start_test_companion(&player, &origin).await?;
            let result = companion
                .run(
                    &mut recovery,
                    FilePlayback {
                        key: file.key,
                        torrent_id: file.torrent_id,
                        credential: None,
                        start_at: Some(17.0),
                        series: false,
                        title: None,
                    },
                    media,
                    EpisodeNavigation::new(EpisodeOrder::default(), origin, current),
                    SessionControl {
                        action: stop,
                        focus,
                        ready,
                        allow_startup_recovery: true,
                        unconfirmed: unconfirmed.clone(),
                        authority: ProgressIdentity::default().authority(),
                    },
                )
                .await;
            started.await??;
            assert_eq!(
                result.is_err(),
                playback_failed,
                "{reported:?} {invalid_event}: {result:?}"
            );
            assert_eq!(
                result
                    .as_ref()
                    .is_err_and(|error| error.is::<UnconfirmedProgress>()),
                progress_unconfirmed,
                "{reported:?} {invalid_event}: {result:?}"
            );
            assert_eq!(
                unconfirmed.load(Ordering::Acquire),
                progress_unconfirmed,
                "{reported:?} {invalid_event}"
            );
        }
        Ok(())
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn remote_retry_rejects_a_replacement_torrent_before_creating_a_media_url() -> Result<()>
    {
        rejected_remote_retry(true).await
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn remote_retry_rejects_a_paused_torrent_before_creating_a_media_url() -> Result<()> {
        rejected_remote_retry(false).await
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    async fn rejected_remote_retry(replaced: bool) -> Result<()> {
        use crate::player_session::FilePlayback;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::for_remote(
            origin.clone(),
            Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .no_proxy()
                .build()?,
            directory.path(),
            || false,
        )
        .await;
        let playback = FilePlayback {
            key: ProgressKey {
                file_id: format!("fil_{}", "b".repeat(26)),
                ..pending(false).key
            },
            torrent_id: format!("trr_{}", "a".repeat(26)),
            credential: None,
            start_at: Some(72.0),
            title: None,
            series: true,
        };
        let torrent_id = playback.torrent_id.clone();
        let info_hash = if replaced {
            "b".repeat(40)
        } else {
            playback.key.info_hash.clone()
        };
        let desired_state = if replaced { "started" } else { "paused" };
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let path = format!("/api/v1/torrents/{torrent_id}");
            let mut endpoints =
                HashSet::from([format!("{path} "), format!("{path}/configuration ")]);
            for _ in 0..2 {
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                let endpoint = endpoints
                    .iter()
                    .find(|endpoint| line.starts_with(&format!("GET {endpoint}")))
                    .cloned()
                    .with_context(|| format!("unexpected request {line}"))?;
                endpoints.remove(&endpoint);
                let body = if endpoint.contains("/configuration") {
                    json!({"desired_state": desired_state, "storage_mode": "memory", "retention": "temporary",
                           "categories": [], "genres": [], "links": {"self": "/", "torrent": "/"}})
                } else {
                    json!({
                        "id": torrent_id, "name": "replacement", "categories": [], "genres": [],
                        "file_count": 1, "created_at": "2026-01-01T00:00:00Z", "kind": "series",
                        "observed_state": "downloading", "storage_mode": "memory", "retention": "temporary",
                        "info_hashes": [{"algorithm": "sha1", "value": info_hash}],
                        "links": {"self": "/", "configuration": "/", "files": "/", "metainfo": "/", "poster": "/", "statistics": "/"}
                    })
                };
                reply(&mut response, body)?;
            }
            Ok(())
        });
        let media = crate::player_choice::playback_url(&recovery, &origin, &playback).await;
        server.await??;
        let message = if replaced {
            "the remote torrent changed during playback"
        } else {
            "the remote torrent is not available for playback"
        };
        assert!(matches!(media, Err(error) if error.to_string() == message));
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
                length = value.trim().parse()?;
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
        reply_status(connection, "200 OK", value)
    }

    fn reply_status(connection: &mut TcpStream, status: &str, value: Value) -> Result<()> {
        let body = serde_json::to_vec(&value)?;
        write!(
            connection,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
    async fn a_startup_cancel_preserves_the_child_exit_status() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::{mpsc, oneshot, watch};

        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
            StartupCanceled,
        };

        for (closing, exit_code, pending_save) in [
            (true, 0, false),
            (true, 0, true),
            (true, 7, false),
            (false, 0, false),
            (false, 7, false),
        ] {
            let directory = tempfile::tempdir()?;
            let player = directory.path().join("player");
            let wait_for_close = if closing {
                "while read -r line; do :; done"
            } else {
                ""
            };
            fs::write(
                &player,
                format!("#!/bin/sh\nread -r url\n{wait_for_close}\nexit {exit_code}\n"),
            )?;
            fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
            let origin: Url = "http://127.0.0.1:12345/".parse()?;
            let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
            let pending = pending(false);
            let (_focus, focus) = mpsc::channel(1);
            let (ready, report) = oneshot::channel();
            let current = watch::channel(pending.key.file_id.clone()).0;
            let (send_action, action) = watch::channel(SessionAction::Play);
            let unconfirmed = Arc::new(AtomicBool::new(pending_save));
            let media = recovery.native_media_url(origin.clone())?;
            let companion = start_test_companion(&player, &origin).await?;
            let (result, close) = tokio::join!(
                companion.run(
                    &mut recovery,
                    FilePlayback {
                        key: pending.key,
                        torrent_id: pending.torrent_id,
                        credential: None,
                        start_at: None,
                        title: None,
                        series: false,
                    },
                    media,
                    EpisodeNavigation::new(EpisodeOrder::default(), origin, current),
                    SessionControl {
                        action,
                        focus,
                        ready,
                        allow_startup_recovery: true,
                        unconfirmed: Arc::clone(&unconfirmed),
                        authority: ProgressIdentity::default().authority(),
                    },
                ),
                async {
                    if closing {
                        tokio::task::yield_now().await;
                        send_action.send(SessionAction::Finish)?;
                    }
                    Ok::<_, anyhow::Error>(())
                },
            );
            close?;
            let error = report.await?.unwrap_err();
            if closing {
                assert!(error.is::<StartupCanceled>());
            } else {
                assert_eq!(error.to_string(), "TorrPlayer did not start");
            }
            if exit_code == 0 {
                result?;
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("exited unsuccessfully")
                );
            }
            assert_eq!(unconfirmed.load(Ordering::Acquire), pending_save);
        }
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

    fn test_progress(position: f64) -> Value {
        json!({
            "position_seconds": position, "duration_seconds": 100.0,
            "viewed": false, "updated_at": "2026-01-01T00:00:00Z",
            "completion_ratio": position / 100.0, "file_id": "episode", "viewed_at": null,
            "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"},
        })
    }

    fn snapshot_at(revision: &str, position: f64) -> Value {
        json!({
            "revision": revision, "progress": test_progress(position),
            "links": {"self": "/snapshot", "progress": "/", "save": "/saves/{save_id}"},
        })
    }

    fn applied_receipt(snapshot: &Value) -> Value {
        json!({
            "applied": true, "snapshot": snapshot,
            "links": {"self": "/saves/example", "snapshot": "/snapshot"},
        })
    }

    #[tokio::test]
    async fn a_committed_save_with_a_lost_response_is_recovered_by_id_after_reopening() -> Result<()>
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let fixture = pending(false);
        let key = fixture.key;
        let torrent_id = fixture.torrent_id;
        let directory = tempfile::tempdir()?;
        let sample = ProgressUpdate {
            position_seconds: 20.0,
            duration_seconds: 100.0,
            viewed: false,
        };
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at("initial-revision", 2.0))?;
            let (response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/saves/"));
            let save = line
                .split_whitespace()
                .nth(1)
                .context("missing receipt URI")?
                .to_owned();
            assert_eq!(body["expected_revision"], "initial-revision");
            assert_eq!(body["progress"]["position_seconds"], 20.0);
            // Commit the save and drop the response. A separate write then
            // advances the position while the receipt remains available.
            drop(response);
            for suffix in [&save, "/snapshot"] {
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(
                    line.starts_with("GET ")
                        && line
                            .split_whitespace()
                            .nth(1)
                            .is_some_and(|path| path.ends_with(suffix)),
                    "{line}"
                );
                let result = if suffix == save {
                    applied_receipt(&snapshot_at("committed-revision", 20.0))
                } else {
                    snapshot_at("newer-revision", 35.0)
                };
                reply(&mut response, result)?;
            }
            Ok(())
        });
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        assert_eq!(
            recovery
                .recover_while(&key, &torrent_id, None, || true)
                .await?
                .unwrap()
                .position_seconds,
            2.0
        );
        assert!(
            recovery
                .save(&key, &torrent_id, None, sample, false, || true)
                .await
                .is_err()
        );
        assert_eq!(recovery.read().await?.pending.len(), 1);
        drop(recovery);
        let mut reopened = ProgressRecovery::new(origin, directory.path())?;
        let current = reopened
            .recover_while(&key, &torrent_id, None, || true)
            .await?;
        assert_eq!(current.unwrap().position_seconds, 35.0);
        assert!(reopened.read().await?.pending.is_empty());
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_receipt_retries_the_same_save_before_submitting_a_queued_completion()
    -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        let mut entry = pending(false);
        entry.sample.position_seconds = 20.0;
        let key = entry.key.clone();
        let torrent_id = entry.torrent_id.clone();
        let save_id = entry.save_id.clone().context("missing test save ID")?;
        recovery
            .persist(&Journal {
                format_version: JOURNAL_FORMAT,
                pending: vec![entry],
            })
            .await?;
        let completion = ProgressUpdate {
            position_seconds: 100.0,
            duration_seconds: 100.0,
            viewed: false,
        };
        assert!(
            recovery
                .save(&key, &torrent_id, None, completion, true, || true)
                .await
                .is_err()
        );

        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains(&format!("/saves/{save_id} ")));
            reply_status(&mut response, "404 Not Found", json!({}))?;
            let (mut response, (line, request)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains(&format!("/saves/{save_id} ")));
            assert_eq!(request["expected_revision"], "original-revision");
            assert_eq!(request["progress"]["position_seconds"], 20.0);
            let saved = snapshot_at("retried", 20.0);
            reply(&mut response, applied_receipt(&saved))?;
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, saved)?;
            let (mut response, (line, request)) = next_request(&listener, deadline)?;
            assert!(
                line.starts_with("PUT ") && line.contains("/saves/") && !line.contains(&save_id)
            );
            assert_eq!(request["expected_revision"], "retried");
            assert_eq!(request["progress"]["position_seconds"], 100.0);
            let mut completion = snapshot_at("completed", 0.0);
            completion["progress"]["viewed"] = json!(true);
            reply(&mut response, applied_receipt(&completion))
        });
        let progress = recovery
            .recover_completion(&key, &torrent_id, None, || true)
            .await?;
        assert!(progress.unwrap().viewed);
        assert!(recovery.read().await?.pending.is_empty());
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_future_save_id_is_replaced_after_clock_correction_and_reopening() -> Result<()> {
        for (first_response_lost, original_commits_late) in
            [(false, false), (true, false), (true, true)]
        {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
            let entry = pending(true);
            let key = entry.key.clone();
            let torrent_id = entry.torrent_id.clone();
            let sample = entry.sample;
            let server = tokio::task::spawn_blocking(move || -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(8);
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                reply(&mut response, snapshot_at("original", 20.0))?;
                let (mut response, (line, original)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT ") && line.contains("/saves/"));
                let original_path = line
                    .split_whitespace()
                    .nth(1)
                    .context("missing original URI")?;
                if first_response_lost {
                    drop(response);
                    let (mut lookup, (line, _)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with(&format!("GET {original_path} ")));
                    reply_status(&mut lookup, "404 Not Found", json!({}))?;
                    let (next, (line, retry)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with(&format!("PUT {original_path} ")));
                    assert_eq!(retry, original);
                    response = next;
                }
                reply_status(
                    &mut response,
                    "400 Bad Request",
                    json!({
                        "type": "tag:skunkie.github.io,2026:torrplay/problems/progress-save-id-from-future",
                        "title": "Progress save ID from the future",
                        "status": 400
                    }),
                )?;
                let (mut response, (line, renewed)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT ") && line.contains("/saves/"));
                assert_ne!(line.split_whitespace().nth(1), Some(original_path));
                assert_eq!(
                    renewed, original,
                    "clock correction must keep the sample and revision"
                );
                let committed = snapshot_at("committed", 95.0);
                let receipt = applied_receipt(&committed);
                if original_commits_late {
                    reply_status(
                        &mut response,
                        "409 Conflict",
                        json!({
                            "type": "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
                            "title": "Stale progress save", "status": 409,
                        }),
                    )?;
                    let (mut lookup, (line, _)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with(&format!("GET {original_path} ")));
                    reply(&mut lookup, receipt)?;
                } else {
                    reply(&mut response, receipt)?;
                }
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                reply(&mut response, committed)
            });

            assert!(
                recovery
                    .save(&key, &torrent_id, None, sample, true, || true)
                    .await
                    .is_err()
            );
            if first_response_lost {
                assert!(
                    recovery.read().await?.pending[0].save_id.is_some(),
                    "a lost response must leave the ID available for lookup"
                );
                assert!(
                    recovery
                        .recover_completion(&key, &torrent_id, None, || true)
                        .await
                        .is_err()
                );
            }
            assert!(
                recovery.read().await?.pending[0].save_id.is_none(),
                "the server's explicit clock rejection permits a new ID"
            );
            assert_eq!(
                recovery.read().await?.pending[0].prior_save_ids.len(),
                usize::from(first_response_lost)
            );
            drop(recovery);
            let mut reopened = ProgressRecovery::new(origin, directory.path())?;
            let progress = reopened
                .recover_completion(&key, &torrent_id, None, || true)
                .await?
                .context("the retained completion should save after clock correction")?;
            assert_eq!(progress.position_seconds, 95.0);
            assert!(reopened.read().await?.pending.is_empty());
            server.await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_stale_save_suspends_only_the_current_built_in_watch_visit() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let fixture = pending(false);
        let key = fixture.key;
        let torrent_id = fixture.torrent_id;
        let directory = tempfile::tempdir()?;
        let server = tokio::task::spawn_blocking(move || -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at("older", 2.0))?;
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/saves/"));
            assert_eq!(body["expected_revision"], "older");
            reply_status(
                &mut response,
                "409 Conflict",
                json!({
                    "type": "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
                    "title": "Stale progress save", "status": 409,
                }),
            )?;
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at("newer", 35.0))?;
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/saves/"));
            assert_eq!(body["expected_revision"], "newer");
            reply(&mut response, applied_receipt(&snapshot_at("saved", 20.0)))?;
            Ok(listener)
        });
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        let first = BuiltInVisit {
            document: 7,
            number: 10,
        };
        recovery.begin_built_in_visit(first)?;
        recovery
            .recover_while(&key, &torrent_id, None, || true)
            .await?;
        let sample = ProgressUpdate {
            position_seconds: 20.0,
            duration_seconds: 100.0,
            viewed: false,
        };
        assert!(
            recovery
                .save(&key, &torrent_id, None, sample.clone(), false, || true)
                .await
                .is_err()
        );
        assert!(recovery.saving_suspended(&key));
        assert!(recovery.read().await?.pending.is_empty());
        for terminal in [false, true] {
            recovery.begin_built_in_visit(first)?;
            assert!(
                recovery
                    .save(&key, &torrent_id, None, sample.clone(), terminal, || true)
                    .await
                    .is_err()
            );
        }
        let next = BuiltInVisit {
            number: first.number + 2,
            ..first
        };
        recovery.begin_built_in_visit(next)?;
        assert!(recovery.begin_built_in_visit(first).is_err());
        assert!(!recovery.saving_suspended(&key));
        assert_eq!(
            recovery
                .save(&key, &torrent_id, None, sample, false, || true)
                .await?
                .position_seconds,
            20.0
        );
        let reloaded = BuiltInVisit {
            document: next.document + 1,
            number: 1,
        };
        recovery.begin_built_in_visit(reloaded)?;
        assert!(recovery.begin_built_in_visit(next).is_err());
        let listener = server.await??;
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        Ok(())
    }
}
